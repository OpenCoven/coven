use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    thread,
};

use super::*;

struct Fixture {
    scratch: tempfile::TempDir,
    db: PathBuf,
    conn: Connection,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let scratch = tempfile::tempdir()?;
        let db = scratch.path().join("home/coven.sqlite3");
        let conn = crate::store::open_store_from_initialized_template(&db)?;
        Ok(Self { scratch, db, conn })
    }

    fn directory(&self, name: &str) -> anyhow::Result<PathBuf> {
        let path = self.scratch.path().join(name);
        fs::create_dir(&path)?;
        Ok(path)
    }
}

#[test]
fn checkouts_start_separate_and_share_only_by_explicit_binding() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let first = f.directory("checkout-a")?;
    let second = f.directory("checkout-b")?;
    let third = f.directory("checkout-c")?;
    let a = create(&f.conn, "Coven", &first)?;
    let b = create(&f.conn, "Coven", &second)?;
    assert_ne!(a.project_id, b.project_id);
    assert_ne!(a.roots[0].workspace_id, b.roots[0].workspace_id);
    assert_eq!(a.schema_version, 1);
    assert_eq!(
        a.refs,
        vec![ProjectRef {
            source: "coven".into(),
            reference: a.project_id.clone()
        }]
    );
    assert_eq!(
        resolve_ref(&f.conn, "coven", &a.project_id)?,
        Some(a.clone())
    );
    assert!(matches!(
        bind(&f.conn, &a.project_id, &second),
        Err(ProjectError::Conflict(_))
    ));
    assert!(matches!(
        create(&f.conn, "Duplicate", &first),
        Err(ProjectError::Conflict(_))
    ));
    assert_eq!(list(&f.conn, 100, None)?.projects.len(), 2);
    fs::write(first.join("tracked-work"), "ordinary checkout edit")?;
    assert_eq!(
        resolve_root(&f.conn, &first)?.unwrap().workspace_id,
        a.roots[0].workspace_id
    );
    let shared = bind(&f.conn, &a.project_id, &third)?;
    assert_eq!(shared.roots.len(), 2);
    let third_enrollment = resolve_root(&f.conn, &third)?.unwrap();
    assert_eq!(third_enrollment.project_id, a.project_id);
    assert_ne!(third_enrollment.workspace_id, a.roots[0].workspace_id);
    let renamed = rename(&f.conn, &a.project_id, "A new name")?;
    assert_eq!(renamed.display_name, "A new name");
    assert_eq!(renamed.project_id, a.project_id);
    assert_eq!(renamed.roots, shared.roots);
    assert_eq!(get(&f.conn, &b.project_id)?, b);
    Ok(())
}

#[test]
fn moves_replacements_and_retired_enrollments_fail_closed() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let original = f.directory("checkout")?;
    let moved = f.scratch.path().join("renamed");
    let project = create(&f.conn, "Move", &original)?;
    let first_enrollment = resolve_root(&f.conn, &original)?.unwrap();
    fs::rename(&original, &moved)?;
    assert!(resolve_root(&f.conn, &original)?.is_none());
    assert!(resolve_root(&f.conn, &moved)?.is_none());
    assert_eq!(get(&f.conn, &project.project_id)?, project);

    // A second directory now occupies the old name. Neither it nor the
    // original directory at its new name inherits a live grant.
    fs::create_dir(&original)?;
    assert!(resolve_root(&f.conn, &original)?.is_none());
    assert!(matches!(
        create(&f.conn, "Replacement", &original),
        Err(ProjectError::Conflict(_))
    ));
    let relocated = relocate(
        &f.conn,
        &project.project_id,
        &first_enrollment.workspace_id,
        &moved,
    )?;
    assert_eq!(relocated.project_id, project.project_id);
    let current = resolve_root(&f.conn, &moved)?.unwrap();
    assert_ne!(current.workspace_id, first_enrollment.workspace_id);
    assert!(matches!(
        relocate(
            &f.conn,
            &project.project_id,
            &first_enrollment.workspace_id,
            &original
        ),
        Err(ProjectError::NotFound)
    ));
    let replacement = create(&f.conn, "New project", &original)?;
    assert_ne!(replacement.project_id, project.project_id);
    assert!(matches!(
        relocate(
            &f.conn,
            &project.project_id,
            &current.workspace_id,
            &original
        ),
        Err(ProjectError::Conflict(_))
    ));
    assert_eq!(resolve_root(&f.conn, &moved)?.unwrap(), current);

    fs::rename(&moved, f.scratch.path().join("retired"))?;
    fs::create_dir(&moved)?;
    assert!(resolve_root(&f.conn, &moved)?.is_none());
    let renewed = relocate(&f.conn, &project.project_id, &current.workspace_id, &moved)?;
    assert_ne!(renewed.roots[0].workspace_id, current.workspace_id);
    let reopened = crate::store::open_store(&f.db)?;
    assert_eq!(get(&reopened, &project.project_id)?, renewed);
    assert_eq!(
        resolve_root(&reopened, &moved)?.unwrap().workspace_id,
        renewed.roots[0].workspace_id
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_reader_holding_the_replacement_directory_cannot_use_the_original_enrollment(
) -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let root = f.directory("checkout")?;
    create(&f.conn, "Bound", &root)?;
    let grant = resolve_root(&f.conn, &root)?.unwrap();
    let old_handle = fs::File::open(&root)?;
    fs::rename(&root, f.scratch.path().join("elsewhere"))?;
    fs::create_dir(&root)?;
    assert!(grant.matches_directory(&old_handle)?);
    assert!(!grant.matches_directory(&fs::File::open(&root)?)?);
    Ok(())
}

#[test]
fn concurrent_associations_are_idempotent_and_never_steal_a_reference() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let a = create(&f.conn, "A", &f.directory("a")?)?.project_id;
    let b = create(&f.conn, "B", &f.directory("b")?)?.project_id;

    let race = |reference: &'static str, projects: [String; 2]| {
        let ready = Arc::new(Barrier::new(2));
        let [a, b] = projects;
        let contenders = [
            (a, crate::store::open_initialized_store(&f.db)?),
            (b, crate::store::open_initialized_store(&f.db)?),
        ];
        let jobs = contenders.map(|(id, conn)| {
            let ready = Arc::clone(&ready);
            thread::spawn(move || {
                ready.wait();
                associate(&conn, &id, "cave", reference).map(|record| record.project_id)
            })
        });
        anyhow::Ok(jobs.map(|job| job.join().unwrap()))
    };

    for same in race("same", [a.clone(), a.clone()])? {
        assert_eq!(same?, a);
    }
    let results = race("contended", [a.clone(), b.clone()])?;
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(ProjectError::Conflict(_))))
            .count(),
        1
    );
    let winner = results.into_iter().find_map(Result::ok).unwrap();
    let other = if a == winner { b } else { a };
    drop(f.conn);
    let reopened = crate::store::open_store(&f.db)?;
    let record = resolve_ref(&reopened, "cave", "contended")?.unwrap();
    assert_eq!(record.project_id, winner);
    assert_eq!(associate(&reopened, &winner, "cave", "contended")?, record);
    assert!(matches!(
        associate(&reopened, &other, "cave", "contended"),
        Err(ProjectError::Conflict(_))
    ));
    assert_eq!(resolve_ref(&reopened, "cave", "unknown")?, None);
    reopened.execute_batch("DROP TABLE project_refs")?;
    assert!(matches!(
        resolve_ref(&reopened, "cave", "unknown"),
        Err(ProjectError::Store(_))
    ));
    Ok(())
}

#[test]
fn bounded_reads_and_input_validation() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let root = f.directory("checkout")?;
    let a = create(&f.conn, "A", &root)?;
    let b = create(&f.conn, "B", &f.directory("other")?)?;
    let first = list(&f.conn, 1, None)?;
    assert_eq!(first.projects.len(), 1);
    assert_eq!(
        first.next_cursor.as_deref(),
        Some(first.projects[0].project_id.as_str())
    );
    let last = list(&f.conn, 1, first.next_cursor.as_deref())?;
    assert_eq!(last.next_cursor, None);
    assert_ne!(first.projects[0], last.projects[0]);
    let ordered = list(&f.conn, 100, None)?;
    assert_eq!(
        ordered.projects,
        [first.projects[0].clone(), last.projects[0].clone()]
    );
    assert_eq!(ordered.next_cursor, None);
    assert!(matches!(
        list(&f.conn, 0, None),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        list(&f.conn, 101, None),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        list(&f.conn, 1, Some("x")),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        resolve_ref(&f.conn, "unknown", "x"),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        associate(&f.conn, &b.project_id, "coven", &a.project_id),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        associate(&f.conn, &b.project_id, "cave", &"x".repeat(257)),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        rename(&f.conn, &b.project_id, "invalid\nname"),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        create(&f.conn, "Bad", Path::new("relative")),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        create(&f.conn, "Bad", f.db.parent().unwrap()),
        Err(ProjectError::Invalid(_))
    ));
    assert!(matches!(
        create(&f.conn, "Bad", &f.db),
        Err(ProjectError::Invalid(_))
    ));
    for i in 1..MAX_ROOTS {
        bind(&f.conn, &a.project_id, &f.directory(&format!("root-{i}"))?)?;
    }
    assert!(matches!(
        bind(&f.conn, &a.project_id, &f.directory("extra-root")?),
        Err(ProjectError::Conflict(_))
    ));
    for i in 0..MAX_ALIASES {
        associate(&f.conn, &a.project_id, "cave", &format!("cave-{i}"))?;
    }
    assert!(matches!(
        associate(&f.conn, &a.project_id, "cave", "overflow"),
        Err(ProjectError::Conflict(_))
    ));
    assert_eq!(
        associate(&f.conn, &a.project_id, "cave", "cave-0")?
            .refs
            .len(),
        MAX_ALIASES + 1
    );
    Ok(())
}

#[test]
fn additive_migration_does_not_enroll_historical_paths() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let root = f.directory("old-checkout")?;
    f.conn
        .execute_batch("DROP TABLE project_refs; DROP TABLE project_roots; DROP TABLE projects;")?;
    f.conn.execute(
        "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at) VALUES ('old', ?1, 'codex', 'old', 'created', '0', '0')",
        [root.to_str().unwrap()],
    )?;
    drop(f.conn);
    crate::store::initialize_store(&f.db)?;
    let reopened = crate::store::open_store(&f.db)?;
    assert!(list(&reopened, 1, None)?.projects.is_empty());
    assert!(resolve_root(&reopened, &root)?.is_none());
    assert_eq!(
        reopened.query_row(
            "SELECT project_root FROM sessions WHERE id = 'old'",
            [],
            |row| row.get::<_, String>(0)
        )?,
        root.to_str().unwrap()
    );
    Ok(())
}

#[test]
fn byte_bounded_pages_resume_at_the_first_record_that_would_not_fit() -> anyhow::Result<()> {
    let mut f = Fixture::new()?;
    let tx = f.conn.transaction()?;
    let mut ids = Vec::new();
    for _ in 0..24 {
        let id = format!("project:{}", Uuid::new_v4());
        tx.execute("INSERT INTO projects VALUES (?1, 1, 'large')", [&id])?;
        for _ in 0..MAX_ROOTS {
            let workspace_id = format!("workspace:{}", Uuid::new_v4());
            // Quotes double in size during JSON encoding. These records fit
            // the storage limits but their full page exceeds the IPC budget.
            let path = format!("/{workspace_id}/{}", "\"".repeat(4000));
            tx.execute(
                "INSERT INTO project_roots VALUES (?1, ?2, ?3, ?4, 1)",
                params![workspace_id, id, path, workspace_id.as_bytes()],
            )?;
        }
        ids.push(id);
    }
    tx.commit()?;
    ids.sort_unstable();
    let first = list(&f.conn, 100, None)?;
    assert!(serde_json::to_vec(&first)?.len() <= coven_client::MAX_RESPONSE_BODY_BYTES);
    assert!(first.next_cursor.is_some());
    assert_eq!(
        first.next_cursor.as_deref(),
        first
            .projects
            .last()
            .map(|project| project.project_id.as_str())
    );
    let second = list(&f.conn, 100, first.next_cursor.as_deref())?;
    assert!(second.next_cursor.is_none());
    assert_eq!(
        first
            .projects
            .into_iter()
            .chain(second.projects)
            .map(|project| project.project_id)
            .collect::<Vec<_>>(),
        ids
    );
    Ok(())
}

#[test]
fn a_project_cannot_enclose_an_owner_or_daemon_home() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let filesystem = f.scratch.path().ancestors().last().unwrap();
    for root in [filesystem, f.scratch.path(), f.db.parent().unwrap()] {
        assert!(matches!(
            create(&f.conn, "Too broad", root),
            Err(ProjectError::Invalid(_))
        ));
    }
    if let Some(owner) = dirs_next::home_dir() {
        assert!(matches!(
            create(&f.conn, "Owner home", &owner),
            Err(ProjectError::Invalid(_))
        ));
    }
    assert!(list(&f.conn, 1, None)?.projects.is_empty());
    Ok(())
}

#[test]
fn simultaneous_relocations_can_consume_an_enrollment_only_once() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let original = f.directory("checkout")?;
    let project = create(&f.conn, "Shared", &original)?;
    let old = project.roots[0].workspace_id.clone();
    let ready = Arc::new(Barrier::new(2));
    let roots = [
        (
            f.directory("first")?,
            crate::store::open_initialized_store(&f.db)?,
        ),
        (
            f.directory("second")?,
            crate::store::open_initialized_store(&f.db)?,
        ),
    ];
    let contenders = roots.map(|(candidate, conn)| {
        let project_id = project.project_id.clone();
        let old = old.clone();
        let ready = Arc::clone(&ready);
        thread::spawn(move || {
            ready.wait();
            (relocate(&conn, &project_id, &old, &candidate), candidate)
        })
    });
    let results = contenders.map(|job| job.join().unwrap());
    assert_eq!(
        results.iter().filter(|(result, _)| result.is_ok()).count(),
        1
    );
    assert!(resolve_root(&f.conn, &original)?.is_none());
    for (result, candidate) in results {
        match result {
            Ok(record) => {
                assert_eq!(record.roots.len(), 1);
                let enrollment = resolve_root(&f.conn, &candidate)?.unwrap();
                assert_eq!(enrollment.workspace_id, record.roots[0].workspace_id);
                assert_ne!(enrollment.workspace_id, old);
            }
            Err(ProjectError::NotFound) => assert!(resolve_root(&f.conn, &candidate)?.is_none()),
            Err(other) => return Err(other.into()),
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn canonical_name_and_filesystem_identity_prevent_alias_enrollment() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;
    let f = Fixture::new()?;
    let protected = f.db.parent().unwrap();
    let alias = f.scratch.path().join("alias");
    fs::create_dir(protected.join("secret"))?;
    symlink(protected, &alias)?;
    assert!(matches!(
        create(&f.conn, "Bad", &alias.join("secret")),
        Err(ProjectError::Invalid(_))
    ));
    let root = f.directory("real")?;
    let link = f.scratch.path().join("linked");
    symlink(&root, &link)?;
    let p = create(&f.conn, "Real", &root)?;
    assert_eq!(
        resolve_root(&f.conn, &link)?.unwrap().workspace_id,
        p.roots[0].workspace_id
    );
    assert!(matches!(
        create(&f.conn, "Alias", &link),
        Err(ProjectError::Conflict(_))
    ));
    Ok(())
}

#[test]
fn deleting_and_recreating_the_directory_during_downtime_needs_reenrollment() -> anyhow::Result<()>
{
    let f = Fixture::new()?;
    let checkout = f.directory("checkout")?;
    let project = create(&f.conn, "Original", &checkout)?;
    drop(f.conn);
    fs::remove_dir(&checkout)?;
    fs::create_dir(&checkout)?;
    let reopened = crate::store::open_store(&f.db)?;
    assert!(resolve_root(&reopened, &checkout)?.is_none());
    let renewed = relocate(
        &reopened,
        &project.project_id,
        &project.roots[0].workspace_id,
        &checkout,
    )?;
    assert_eq!(renewed.project_id, project.project_id);
    assert_ne!(renewed.roots[0].workspace_id, project.roots[0].workspace_id);
    Ok(())
}

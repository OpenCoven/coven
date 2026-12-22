//! How a damaged window ends after its deadline (#2169). The daemon
//! journeys in `threads_audit_lifecycle_cases.rs` cover the main sequences
//! with a real crash.
use super::*;

const TARGET: &str = "output-format.json";
const BEFORE: &str = r#"{"schema":"coven.output-format/v1","indent":2,"final_newline":true}"#;
const AFTER: &str = r#"{"schema":"coven.output-format/v1","indent":4,"final_newline":false}"#;
const DAMAGED: &[u8] = b"never trust this body";
const FAMILIARS: &str = r#"[[familiar]]
id = "sage"
name = "Synthetic-format"
display_name = "Synthetic-format"
person = "Example principal"
role = "Synthetic fixture"
description = "Synthetic."
"#;
const WARD: &str = r#"principal_key_fingerprint = "fpr-val"
protected_surface = ["SOUL.md", "IDENTITY.md", "MEMORY.md", "ward.toml"]
[[identity_invariant]]
fact = "name"
operator = "equals"
expected = "Synthetic-format"
[[identity_invariant]]
fact = "person"
operator = "equals"
expected = "Example principal"
[[surface]]
path = "SOUL.md"
tier = 0
[[surface]]
path = "IDENTITY.md"
tier = 0
[[surface]]
path = "MEMORY.md"
tier = 0
[[surface]]
path = "ward.toml"
tier = 0
[[surface]]
path = "output-format.json"
tier = 2
[editable]
harness_blocks = ["output_format"]
[approval_tiers.auto]
blocks = ["output_format"]
gate = "regression_suite"
human_veto_window_hours = 1
min_visible_seconds = 60
[[probe]]
surface = "output-format.json"
id = "parse"
format = "json"
"#;

/// The only artifact a damaged window keeps on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    Quarantined,
    Untrusted,
}
use Kept::{Quarantined, Untrusted};

/// A one-hour window whose only file is damaged.
struct DamagedWindow {
    _temp: tempfile::TempDir,
    home: PathBuf,
    workspace: PathBuf,
    pending: PathBuf,
    damaged: PathBuf,
    /// The staged envelope, before the damage.
    original: Vec<u8>,
    id: String,
    opened: time::OffsetDateTime,
}

impl DamagedWindow {
    fn new(kept: Kept) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let workspace = home.join("familiars/sage");
        fs::create_dir_all(&workspace)?;
        fs::write(home.join("familiars.toml"), FAMILIARS)?;
        for (name, contents) in [
            ("SOUL.md", "# I am Synthetic-format\n"),
            (
                "IDENTITY.md",
                "# IDENTITY.md - Synthetic-format\n- **Name:** Synthetic-format\n",
            ),
            ("MEMORY.md", "Synthetic memory.\n"),
            (TARGET, BEFORE),
            ("ward.toml", WARD),
        ] {
            fs::write(workspace.join(name), contents)?;
        }
        let opened = time::OffsetDateTime::now_utc();
        let (id, pending) = crate::threads_clock::with_test_time(&home, opened, || {
            let staged = handle_request_with_body(
                "POST",
                "/api/v1/familiars/sage/edits",
                &home,
                None,
                Some(&json!({"edits":[{"target":TARGET,"contents":AFTER}]}).to_string()),
            )?;
            anyhow::ensure!(staged.status == 202, "stage: {}", staged.body);
            process_due_threads_proposals(&home)?;
            let staged: Value = serde_json::from_str(&staged.body)?;
            let text = |key: &str| staged[key].as_str().unwrap_or_default().to_owned();
            Ok((text("proposalId"), PathBuf::from(text("pendingPath"))))
        })?;
        let original = fs::read(&pending)?;
        let damaged = match kept {
            Untrusted => pending.with_extension("json.partial"),
            Quarantined => quarantine_name(&home, &pending, "invalid")?,
        };
        fs::rename(&pending, &damaged)?;
        fs::write(&damaged, DAMAGED)?;
        Ok(Self {
            _temp: temp,
            home,
            workspace,
            pending,
            damaged,
            original,
            id,
            opened,
        })
    }

    fn at<T>(&self, minutes: i64, action: impl FnOnce() -> Result<T>) -> Result<T> {
        let now = self.opened + time::Duration::minutes(minutes);
        crate::threads_clock::with_test_time(&self.home, now, action)
    }

    fn store(&self) -> Result<rusqlite::Connection> {
        store::open_store(&store_path(&self.home))
    }

    /// Run the scheduler twice and list every close so far. A held
    /// window lists none, and no pass may touch the retained files.
    fn closes_at(&self, minutes: i64) -> Result<Vec<String>> {
        let retained = self.retained()?;
        self.at(minutes, || {
            for _ in 0..2 {
                process_due_threads_proposals(&self.home)?;
            }
            Ok(())
        })?;
        anyhow::ensure!(self.retained()? == retained, "a pass changed the evidence");
        let conn = self.store()?;
        let mut query = conn.prepare(
            "SELECT event_type,json_extract(detail,'$.reason'),json_extract(detail,'$.replay_hash_matched')
             FROM ward_audit WHERE proposal_id=?1
             AND event_type NOT IN ('proposal_submitted','proposal_window_opened','validation_verdict')",
        )?;
        let closes = query
            .query_map([&self.id], |row| {
                let (event, reason): (String, String) = (row.get(0)?, row.get(1)?);
                let matched: bool = row.get(2)?;
                Ok(format!("{event} {reason} matched={matched}"))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(closes)
    }

    /// Every file on disk that names this proposal, with its bytes.
    fn retained(&self) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
        let pending = self.home.join("pending");
        let mut found = BTreeMap::new();
        for directory in [pending.clone(), pending.join("quarantine")] {
            if !directory.exists() {
                continue;
            }
            for entry in fs::read_dir(directory)? {
                let path = entry?.path();
                if path.to_string_lossy().contains(&self.id) {
                    let bytes = fs::read(&path)?;
                    found.insert(path, bytes);
                }
            }
        }
        Ok(found)
    }

    fn change_target(&self) -> Result<()> {
        Ok(fs::write(
            self.workspace.join(TARGET),
            format!("{BEFORE} "),
        )?)
    }

    fn change_ward(&self, from: &str, to: &str) -> Result<()> {
        anyhow::ensure!(WARD.contains(from));
        Ok(fs::write(
            self.workspace.join("ward.toml"),
            WARD.replace(from, to),
        )?)
    }

    fn execute(&self, sql: &str) -> Result<()> {
        let changed = self.store()?.execute(sql, [&self.id])?;
        anyhow::ensure!(changed == 1, "changed {changed} rows: {sql}");
        Ok(())
    }
}

fn quarantine_name(home: &Path, pending: &Path, reason: &str) -> Result<PathBuf> {
    let quarantine = home.join("pending/quarantine");
    fs::create_dir_all(&quarantine)?;
    let name = pending.file_name().context("pending name")?;
    Ok(quarantine.join(format!(
        "{}.{reason}.{}",
        name.to_string_lossy(),
        Uuid::new_v4()
    )))
}

const HELD: &[&str] = &[];
const DIVERGED: &[&str] = &["proposal_rejected evidence_diverged matched=false"];
const UNPROVABLE: &[&str] = &["proposal_rejected revalidation_failed matched=false"];

struct Row {
    name: &'static str,
    arrange: fn(&DamagedWindow) -> Result<()>,
    quarantined: &'static [&'static str],
    untrusted: &'static [&'static str],
}

/// Every row of the owner's decision on #2169, then the states that hold a
/// window whatever its evidence says.
const ROWS: &[Row] = &[
    Row {
        name: "replay still matches",
        arrange: |_| Ok(()),
        quarantined: HELD,
        untrusted: HELD,
    },
    Row {
        name: "diverged: target changed",
        arrange: |window| window.change_target(),
        quarantined: DIVERGED,
        untrusted: DIVERGED,
    },
    Row {
        name: "diverged: live approval policy changed",
        arrange: |window| {
            window.change_ward("human_veto_window_hours = 1", "human_veto_window_hours = 2")
        },
        quarantined: DIVERGED,
        untrusted: DIVERGED,
    },
    Row {
        name: "diverged: regression check changed",
        arrange: |window| {
            window.change_ward(
                "[[probe]]",
                "[[probe]]\nsurface = \"*.json\"\nid = \"size-delta\"\n[[probe]]",
            )
        },
        quarantined: DIVERGED,
        untrusted: DIVERGED,
    },
    Row {
        name: "undetermined: target cannot be read",
        arrange: |window| {
            let target = window.workspace.join(TARGET);
            fs::remove_file(&target)?;
            Ok(fs::create_dir(&target)?)
        },
        quarantined: HELD,
        untrusted: HELD,
    },
    Row {
        name: "undetermined: live policy missing",
        arrange: |window| {
            window.change_target()?;
            Ok(fs::remove_file(window.workspace.join("ward.toml"))?)
        },
        quarantined: HELD,
        untrusted: HELD,
    },
    Row {
        name: "authority no longer proves out",
        arrange: |window| {
            window.change_target()?;
            contradict_submission(window)
        },
        quarantined: HELD,
        untrusted: HELD,
    },
    Row {
        name: "replay copy missing",
        arrange: |window| window.execute("DELETE FROM coven_window_replay WHERE proposal_id=?1"),
        quarantined: UNPROVABLE,
        untrusted: UNPROVABLE,
    },
    Row {
        name: "replay copy does not match the receipt",
        arrange: |window| {
            window.execute("UPDATE coven_window_replay SET envelope=x'1234' WHERE proposal_id=?1")
        },
        quarantined: UNPROVABLE,
        untrusted: UNPROVABLE,
    },
    // The exact staged bytes hold a quarantined window, because they are read
    // and their record is gone. Under an untrusted name they are never read.
    Row {
        name: "replay copy missing, staged bytes on disk",
        arrange: |window| {
            fs::write(&window.damaged, &window.original)?;
            window.execute("DELETE FROM coven_window_replay WHERE proposal_id=?1")
        },
        quarantined: HELD,
        untrusted: UNPROVABLE,
    },
    Row {
        name: "diverged, with a retained claim",
        arrange: |window| {
            window.change_target()?;
            let claim = quarantine_name(&window.home, &window.pending, "approve.deciding.invalid")?;
            Ok(fs::write(claim, DAMAGED)?)
        },
        quarantined: HELD,
        untrusted: HELD,
    },
    Row {
        name: "diverged, with a reservation",
        arrange: |window| {
            window.change_target()?;
            window.execute(
                "INSERT INTO coven_ward_audit_reservations(token,purpose,reserved_bytes)
                 VALUES ('proposal:'||?1||':approve','proposal-approval-automatic',4096)",
            )
        },
        quarantined: HELD,
        untrusted: HELD,
    },
    Row {
        name: "diverged, with an apply intent",
        arrange: |window| {
            window.change_target()?;
            window.execute(
                "INSERT INTO ward_audit (event_type,proposal_id,familiar_id,ward_hash,decision,files_touched,submitted_at,decided_at)
                 SELECT 'validation_verdict',proposal_id,familiar_id,ward_hash,'proposal-apply-intent',files_touched,submitted_at,decided_at
                 FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
            )
        },
        quarantined: HELD,
        untrusted: HELD,
    },
];

/// Make the submission receipt contradict the envelope it binds. The audit is
/// append-only, so this lifts its update guard and puts it back.
fn contradict_submission(window: &DamagedWindow) -> Result<()> {
    let conn = window.store()?;
    let guards = conn
        .prepare("SELECT name,sql FROM sqlite_schema WHERE type='trigger' AND tbl_name='ward_audit' AND sql LIKE '%BEFORE UPDATE%'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    for (name, _) in &guards {
        conn.execute_batch(&format!("DROP TRIGGER {name}"))?;
    }
    let changed = conn.execute(
        "UPDATE ward_audit SET detail=json_set(detail,'$.synthetic',1)
         WHERE proposal_id=?1 AND event_type='proposal_submitted'",
        [&window.id],
    )?;
    anyhow::ensure!(changed == 1);
    for (_, sql) in &guards {
        conn.execute_batch(sql)?;
    }
    Ok(())
}

/// Each row, for both kinds of damaged window. All rows run before the
/// assertion, so a failure names every row that differs.
fn check_rows(open: fn(Kept) -> Result<DamagedWindow>) -> Result<()> {
    let mut wrong = Vec::new();
    for row in ROWS {
        for (kept, expected) in [(Quarantined, row.quarantined), (Untrusted, row.untrusted)] {
            let window = open(kept)?;
            (row.arrange)(&window).with_context(|| row.name)?;
            if expected != HELD {
                let early = window.closes_at(59)?;
                if early != HELD {
                    wrong.push(format!("{} ({kept:?}): closed early: {early:?}", row.name));
                }
            }
            let closes = window.closes_at(120)?;
            if closes != expected {
                wrong.push(format!(
                    "{} ({kept:?}): expected {expected:?}, got {closes:?}",
                    row.name
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    Ok(())
}

#[test]
fn a_damaged_window_settles_by_its_evidence() -> Result<()> {
    check_rows(DamagedWindow::new)
}

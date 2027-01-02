use super::*;
use tempfile::TempDir;

// Exact Cave b0fa4d073e7651ca94e55941e09ee39f27892dee script, under LICENSE-MIT.
const SCRIPT: &[u8] = include_bytes!("journal-context.sh.fixture");
#[cfg(unix)]
const OWNER: CommandAuthority = CommandAuthority::OwnerLocal;
const NOW: &str = "2026-12-01T12:00:00Z";

fn profile() -> (TempDir, Connection, RoutineDefinition, Value) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let scripts = home.join("routine-scripts");
    let journal = home.join("Nova's journal");
    std::fs::create_dir(&scripts).unwrap();
    std::fs::create_dir(&journal).unwrap();
    let script = scripts.join("journal-context.sh");
    std::fs::write(&script, SCRIPT).unwrap();
    let invocation = Invocation {
        script: script.to_str().unwrap().into(),
        sha256: sha256_hex(SCRIPT),
        args: [
            "nova".into(),
            journal.to_str().unwrap().into(),
            "-".into(),
            "-".into(),
        ],
    };
    let routine=RoutineDefinition::from_json(&json!({
        "schemaVersion":1,"id":"journal-reflection-nova","name":"Reflection","status":"ACTIVE",
        "rrule":"FREQ=DAILY;BYHOUR=9","timezone":"utc","misfire":"latest","overlap":"forbid",
        "timeoutMinutes":30,"runtime":"coven-code","cwd":journal,"familiarId":"nova","tags":["journal"],
        "prompt":format!("Reflect.\n{}\nStep 2. Decide.",invocation.step())
    })).unwrap();
    let db = home.join("store.sqlite");
    crate::store::initialize_store(&db).unwrap();
    let conn = crate::store::open_store(&db).unwrap();
    let record = store::insert_definition(&conn, &routine).unwrap();
    let request = json!({"action":ACTION,"id":routine.id,"operation":{"kind":"approve","revision":record.revision,
        "digest":record.definition_digest,"generation":0,"invocation":invocation}});
    (
        temp,
        conn,
        serde_json::from_str(&record.definition_json).unwrap(),
        request,
    )
}

#[test]
fn cave_words_preserve_argument_boundaries() {
    assert_eq!(
        shell_word("/Users/Nova's journal"),
        r"'/Users/Nova'\''s journal'"
    );
    assert_eq!(shell_word("nova-1"), "nova-1");
    assert_eq!(shell_word("-"), "-");
    assert_eq!(sha256_hex(SCRIPT), SCRIPT_SHA256);
}

#[test]
fn save_and_non_owner_requests_never_grant() {
    let (_temp, conn, routine, request) = profile();
    assert!(lookup(&conn, &routine.id).unwrap().is_none());
    assert!(execute(&request, &conn, CommandAuthority::Unauthenticated, NOW).is_err());
    assert!(lookup(&conn, &routine.id).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn approval_cannot_change_the_saved_command_or_scope() {
    let (_temp, conn, routine, request) = profile();
    for index in 0..4 {
        let mut wrong = request.clone();
        wrong["operation"]["invocation"]["args"][index] = json!("/another");
        assert!(execute(&wrong, &conn, OWNER, NOW).is_err());
    }
    let mut stale = request.clone();
    stale["operation"]["revision"] = json!(2);
    assert!(execute(&stale, &conn, OWNER, NOW).is_err());
    let mut future = request.clone();
    future["action"] = json!("coven.automations.journal.v2");
    assert!(execute(&future, &conn, OWNER, NOW).is_err());
    assert!(lookup(&conn, &routine.id).unwrap().is_none());
    assert_eq!(
        execute(&request, &conn, OWNER, NOW).unwrap()["generation"],
        1
    );
}

#[cfg(unix)]
#[test]
fn revocation_survives_restart_and_rejects_replay() {
    let (temp, conn, routine, request) = profile();
    execute(&request, &conn, OWNER, NOW).unwrap();
    let revoke =
        json!({"action":ACTION,"id":routine.id,"operation":{"kind":"revoke","generation":1}});
    assert_eq!(
        execute(&revoke, &conn, OWNER, NOW).unwrap()["generation"],
        2
    );
    drop(conn);
    let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
    assert!(execute(&request, &conn, OWNER, NOW).is_err());
    assert!(lookup(&conn, &routine.id)
        .unwrap()
        .unwrap()
        .invocation
        .is_none());
}

#[cfg(unix)]
#[test]
fn linked_entry_cannot_expand_read_scope() {
    let (temp, conn, routine, request) = profile();
    let link = Path::new(routine.cwd.as_ref().unwrap()).join("2026-12-01.md");
    std::os::unix::fs::symlink(temp.path().join("store.sqlite"), link).unwrap();
    assert!(execute(&request, &conn, OWNER, NOW).is_err());
}

#[cfg(unix)]
#[test]
fn replacement_after_approval_is_refused_before_launch() {
    let (_temp, conn, routine, request) = profile();
    execute(&request, &conn, OWNER, NOW).unwrap();
    let mut launch =
        super::super::runner::build_session_launch(&routine, routine.cwd.as_ref().unwrap())
            .unwrap();
    let script = request["operation"]["invocation"]["script"]
        .as_str()
        .unwrap();
    std::fs::write(script, b"changed").unwrap();
    let err = prepare(&conn, &routine, &mut launch, &|| false, || Ok(())).unwrap_err();
    assert_eq!(err.to_string(), "journal script changed");
    assert_eq!(launch.prompt, routine.prompt);
}

#[cfg(unix)]
#[test]
fn another_routine_or_familiar_cannot_consume_a_grant() {
    let (_temp, conn, routine, request) = profile();
    execute(&request, &conn, OWNER, NOW).unwrap();
    let grant = lookup(&conn, &routine.id).unwrap().unwrap();
    let mut other = routine.clone();
    other.id = "journal-reflection-ember".to_owned();
    assert!(validate_grant(&conn, &other, &grant).is_err());
    let mut launch =
        super::super::runner::build_session_launch(&routine, routine.cwd.as_ref().unwrap())
            .unwrap();
    launch.familiar_id = Some("ember".to_owned());
    assert_eq!(
        prepare(&conn, &routine, &mut launch, &|| false, || Ok(()))
            .unwrap_err()
            .to_string(),
        "journal launch mismatch"
    );
}

#[cfg(unix)]
#[test]
fn real_cave_script_uses_the_verified_snapshot_and_exact_arguments() {
    use std::os::unix::fs::PermissionsExt;
    let (temp, conn, routine, request) = profile();
    execute(&request, &conn, OWNER, NOW).unwrap();
    let grant = lookup(&conn, &routine.id).unwrap().unwrap();
    let invocation = validate_grant(&conn, &routine, &grant).unwrap();
    let source = invocation.verified_source().unwrap();
    let ledger = temp.path().join("test-ledger");
    std::fs::write(
        &ledger,
        r#"#!/bin/sh
[ "$#" = 3 ] && [ "$1" = sessions ] && [ "$2" = --all ] && [ "$3" = --json ] || exit 1
echo '{"sessions":[]}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Replace the on-disk file between verification and spawn. The shell
    // should only see the earlier verified bytes, with spaces kept intact.
    std::fs::write(&invocation.script, b"exit 99").unwrap();
    let facts = run::gather(&invocation, &source, &|| false, &ledger).unwrap();
    for section in ["DATES", "ENTRIES", "PREV", "SESSIONS", "BOARD", "FILES"] {
        assert!(
            facts.lines().any(|line| line == format!("== {section}")),
            "{section}"
        );
    }
}

#[test]
fn missing_approval_stops_v4_without_changing_ordinary_dispatch() {
    let (_temp, conn, mut routine, _) = profile();
    let mut launch =
        super::super::runner::build_session_launch(&routine, routine.cwd.as_ref().unwrap())
            .unwrap();
    assert_eq!(
        prepare(&conn, &routine, &mut launch, &|| false, || Ok(()))
            .unwrap_err()
            .to_string(),
        "journal approval missing"
    );
    routine.prompt = "ordinary reflection".to_string();
    launch.prompt = routine.prompt.clone();
    prepare(&conn, &routine, &mut launch, &|| false, || Ok(())).unwrap();
    assert_eq!(launch.prompt, routine.prompt);
    assert!(launch.launch_policy.is_none());
}

#[cfg(unix)]
#[test]
fn only_owner_control_can_record_approval() {
    use crate::{api::NoopSessionRuntime, control_plane::route_action_with_authority};
    let (_temp, conn, routine, request) = profile();
    let route =
        |auth| route_action_with_authority(request.clone(), &conn, &NoopSessionRuntime, auth);
    assert!(!route(CommandAuthority::Unauthenticated).1.accepted);
    assert!(lookup(&conn, &routine.id).unwrap().is_none());
    let (status, response) = route(OWNER);
    assert_eq!(status, 200);
    assert!(response.accepted && response.event.is_none());
    let mut launch =
        super::super::runner::build_session_launch(&routine, routine.cwd.as_ref().unwrap())
            .unwrap();
    assert_eq!(
        prepare(&conn, &routine, &mut launch, &|| true, || Ok(()))
            .unwrap_err()
            .to_string(),
        "journal cancelled"
    );
    assert!(!route(OWNER).1.accepted);
}

#[cfg(unix)]
#[test]
fn revoked_while_validating_inputs_never_reaches_the_child() {
    let (_temp, conn, routine, request) = profile();
    execute(&request, &conn, OWNER, NOW).unwrap();
    let mut launch =
        super::super::runner::build_session_launch(&routine, routine.cwd.as_ref().unwrap())
            .unwrap();
    let revoke =
        json!({"action":ACTION,"id":routine.id,"operation":{"kind":"revoke","generation":1}});
    let err = prepare(&conn, &routine, &mut launch, &|| false, || {
        execute(&revoke, &conn, OWNER, NOW)?;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "journal approval changed before execution");
    assert_eq!(launch.prompt, routine.prompt);
}

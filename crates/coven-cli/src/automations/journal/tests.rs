use super::*;
use tempfile::TempDir;

// Exact Cave b0fa4d073e7651ca94e55941e09ee39f27892dee script, under LICENSE-MIT.
const SCRIPT: &[u8] = include_bytes!("journal-context.sh.fixture");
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

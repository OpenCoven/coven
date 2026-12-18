use super::*;
use crate::familiar_ledger::tests::Home;

fn prepare(conn: &Connection, home: &Path, selection: &Selection) -> Result<Ticket> {
    super::prepare(conn, home, |_| Ok(selection.clone()))
}

fn fixture(home: &Home) -> Selection {
    let now = UtcTime::now();
    authority_keys::ensure_role_keys(&home.conn, home.path(), now).unwrap();
    ensure_threads_decisions_schema(&home.conn).unwrap();
    let owner = owner_grants::owner_principal_id(&home.conn, &timestamp(now)).unwrap();
    let pin = |input: &str| hash(input.as_bytes());
    Selection {
        principal: owner,
        familiar: "familiar:sage".into(),
        embodiment: pin("familiar-1"),
        project: "project:disposable".into(),
        workspace: "workspace:disposable".into(),
        operation: uuid::Uuid::new_v4(),
        agreement: pin("intent-1"),
        criteria: pin("criteria-1"),
        candidate: pin("implementation"),
        comparison: pin("selected"),
        inputs: pin("inputs-1"),
        verifier: pin("checker"),
        evidence: pin("terminal"),
        runtime: pin("runtime"),
        revision: 0,
        previous: hash(&[]),
        bytes: b"local mode".to_vec(),
        expires: now + jiff::SignedDuration::from_secs(60),
    }
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM rehearsal_state_v1", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn application_requires_exact_current_selection_and_a_fresh_single_use_decision() {
    let home = Home::new();
    let c = &home.conn;
    let s = fixture(&home);
    let ticket = prepare(c, home.path(), &s).unwrap();
    let decision = recorded(c, &ticket.decision_id).unwrap().unwrap();
    let event = request(c, &ticket).unwrap();
    assert_eq!(decision.request["action"]["risk_class"], "R3");
    assert_eq!(decision.request["scopes"][0]["recursive"], false);
    assert_eq!(decision.request["action"]["digest"], ticket.action);
    assert!(protected::consent(c, home.path(), &decision, &event, UtcTime::now()).is_err());
    assert_eq!(count(c), 0);
    let owner = CommandAuthority::OwnerLocal;
    assert!(apply(
        c,
        home.path(),
        CommandAuthority::Unauthenticated,
        &ticket,
        |_| Ok(s.clone())
    )
    .is_err());
    assert!(apply(c, home.path(), owner, &ticket, |_| anyhow::bail!(
        "withdrawn"
    ))
    .is_err());
    let mut wrong = ticket.clone();
    wrong.approval_id.push('x');
    assert!(apply(c, home.path(), owner, &wrong, |_| Ok(s.clone())).is_err());
    for field in 0..13 {
        let mut altered = s.clone();
        let other = hash(b"other");
        match field {
            0 => altered.embodiment = other,
            1 => altered.principal = "principal:other".into(),
            2 => altered.agreement = other,
            3 => altered.criteria = other,
            4 => altered.inputs = other,
            5 => altered.previous = other,
            6 => altered.evidence = other,
            7 => altered.verifier = other,
            8 => altered.bytes.push(0),
            9 => altered.revision += 1,
            10 => altered.comparison = other,
            11 => altered.candidate = other,
            _ => altered.runtime = other,
        }
        assert!(apply(c, home.path(), owner, &ticket, |_| Ok(altered)).is_err());
    }
    assert_eq!(count(c), 0);
    assert!(!consumed(c, &ticket.decision_id).unwrap());
    c.execute_batch("CREATE TEMP TRIGGER interrupt BEFORE INSERT ON rehearsal_state_v1 BEGIN SELECT RAISE(ABORT,'before state'); END;").unwrap();
    assert!(apply(c, home.path(), owner, &ticket, |_| Ok(s.clone())).is_err());
    assert!(!consumed(c, &ticket.decision_id).unwrap());
    c.execute_batch("DROP TRIGGER interrupt").unwrap();
    let receipt = apply(c, home.path(), owner, &ticket, |_| Ok(s.clone())).unwrap();
    assert_eq!(receipt.revision, 1);
    assert_eq!(receipt.artifact, hash(&s.bytes));
    assert!(consumed(c, &ticket.decision_id).unwrap());
    let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
    let replay = apply(&reopened, home.path(), owner, &ticket, |_| {
        anyhow::bail!("must not execute again")
    })
    .unwrap();
    assert_eq!(replay, receipt);
    assert_eq!(count(&reopened), 1);
    assert!(apply(&reopened, home.path(), owner, &wrong, |_| Ok(s.clone())).is_err());
    assert!(prepare(&reopened, home.path(), &s).is_err());
}

#[test]
fn stale_target_withdrawal_and_limits_do_not_consume_approval() {
    let home = Home::new();
    let c = &home.conn;
    let mut s = fixture(&home);
    let owner = CommandAuthority::OwnerLocal;
    let first = prepare(c, home.path(), &s).unwrap();
    let withdrawn = s.clone();
    s.operation = uuid::Uuid::new_v4();
    let second = prepare(c, home.path(), &s).unwrap();
    s.operation = uuid::Uuid::new_v4();
    let third = prepare(c, home.path(), &s).unwrap();
    withdraw(c, owner, &first).unwrap();
    assert!(apply(c, home.path(), owner, &first, |_| Ok(withdrawn)).is_err());
    apply(c, home.path(), owner, &third, |_| Ok(s.clone())).unwrap();
    let mut original = s.clone();
    original.operation = second.operation;
    assert!(apply(c, home.path(), owner, &second, |_| Ok(original)).is_err());
    assert!(!consumed(c, &second.decision_id).unwrap());
    assert_eq!(count(c), 1);
    s.revision = 1;
    s.previous = hash(&s.bytes);
    s.operation = uuid::Uuid::new_v4();
    s.bytes = vec![1; 4097];
    assert!(prepare(c, home.path(), &s).is_err());
    s.bytes.pop();
    let mut expired = s.clone();
    expired.expires = UtcTime::now();
    assert!(prepare(c, home.path(), &expired).is_err());
    let fresh = prepare(c, home.path(), &s).unwrap();
    assert_ne!(fresh.approval_id, third.approval_id);
    apply(c, home.path(), owner, &fresh, |_| Ok(s.clone())).unwrap();
    assert_eq!(count(c), 2);
}

#[test]
fn missing_withdrawal_history_cannot_be_reinitialized() {
    let home = Home::new();
    let c = &home.conn;
    let mut s = fixture(&home);
    let ticket = prepare(c, home.path(), &s).unwrap();
    withdraw(c, CommandAuthority::OwnerLocal, &ticket).unwrap();
    c.execute_batch("DROP TABLE rehearsal_withdrawals_v1")
        .unwrap();
    assert!(apply(
        c,
        home.path(),
        CommandAuthority::OwnerLocal,
        &ticket,
        |_| Ok(s.clone())
    )
    .is_err());
    s.operation = Uuid::new_v4();
    assert!(prepare(c, home.path(), &s).is_err());
    assert!(!consumed(c, &ticket.decision_id).unwrap());
    assert_eq!(count(c), 0);
}

#[test]
fn simultaneous_confirmations_reopen_one_exact_revision() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Barrier,
    };
    let home = Home::new();
    let selection = fixture(&home);
    let ticket = prepare(&home.conn, home.path(), &selection).unwrap();
    let gate = Barrier::new(2);
    let reads = AtomicUsize::new(0);
    let path = home.path();
    let connect = || crate::store::open_store(&crate::api::store_path(path)).unwrap();
    let one = connect();
    let two = connect();
    let confirm = |conn: Connection| {
        gate.wait();
        apply(&conn, path, CommandAuthority::OwnerLocal, &ticket, |_| {
            reads.fetch_add(1, Ordering::SeqCst);
            Ok(selection.clone())
        })
        .unwrap()
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| confirm(one));
        assert_eq!(confirm(two), worker.join().unwrap());
    });
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(count(&home.conn), 1);
    let bytes: Vec<u8> = home
        .conn
        .query_row("SELECT artifact FROM rehearsal_state_v1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bytes, selection.bytes);
    assert!(withdraw(&home.conn, CommandAuthority::OwnerLocal, &ticket).is_err());
}

fn two_revisions(home: &Home) -> (Selection, Ticket, Ticket) {
    let mut s = fixture(home);
    let c = &home.conn;
    let owner = CommandAuthority::OwnerLocal;
    let first = prepare(c, home.path(), &s).unwrap();
    apply(c, home.path(), owner, &first, |_| Ok(s.clone())).unwrap();
    s.revision = 1;
    s.previous = hash(&s.bytes);
    s.operation = Uuid::new_v4();
    s.bytes = b"second revision".to_vec();
    let second = prepare(c, home.path(), &s).unwrap();
    apply(c, home.path(), owner, &second, |_| Ok(s.clone())).unwrap();
    s.revision = 2;
    s.previous = hash(&s.bytes);
    s.operation = Uuid::new_v4();
    s.bytes = b"third revision".to_vec();
    (s, first, second)
}

#[test]
fn recovery_authenticates_the_entire_requested_prefix() {
    let home = Home::new();
    let c = &home.conn;
    let (_, first, second) = two_revisions(&home);
    let recover = |t| {
        apply(c, home.path(), CommandAuthority::OwnerLocal, t, |_| {
            panic!("no new application")
        })
    };
    assert_eq!(recover(&first).unwrap().revision, 1);
    assert_eq!(recover(&second).unwrap().revision, 2);
    c.execute_batch("DROP TRIGGER rehearsal_no_change; UPDATE rehearsal_state_v1 SET artifact=X'78' WHERE revision=1;").unwrap();
    c.execute_batch(DDL).unwrap();
    assert!(recover(&first).is_err());
    assert!(recover(&second).is_err());
}

#[test]
fn previously_prepared_successor_cannot_extend_damaged_history() {
    let home = Home::new();
    let c = &home.conn;
    let (s, _, _) = two_revisions(&home);
    let third = prepare(c, home.path(), &s).unwrap();
    c.execute_batch(
        "DROP TRIGGER rehearsal_no_delete; DELETE FROM rehearsal_state_v1 WHERE revision=1;",
    )
    .unwrap();
    c.execute_batch(DDL).unwrap();
    assert!(apply(
        c,
        home.path(),
        CommandAuthority::OwnerLocal,
        &third,
        |_| Ok(s.clone())
    )
    .is_err());
    assert!(!consumed(c, &third.decision_id).unwrap());
    assert_eq!(count(c), 1);
}

#[test]
fn missing_tail_with_spent_decisions_cannot_be_reissued() {
    let home = Home::new();
    let c = &home.conn;
    let (mut s, _, _) = two_revisions(&home);
    c.execute_batch("DROP TRIGGER rehearsal_no_delete; DELETE FROM rehearsal_state_v1;")
        .unwrap();
    c.execute_batch(DDL).unwrap();
    s.revision = 0;
    s.previous = hash(&[]);
    assert!(prepare(c, home.path(), &s).is_err());
    assert_eq!(count(c), 0);
}

#[test]
fn missing_threads_guard_must_not_be_recreated() {
    let home = Home::new();
    let c = &home.conn;
    let (s, first, _) = two_revisions(&home);
    c.execute_batch("DROP TRIGGER automation_threads_store_events_retained;")
        .unwrap();
    let recover = apply(c, home.path(), CommandAuthority::OwnerLocal, &first, |_| {
        panic!("no repeat")
    });
    let issue = prepare(c, home.path(), &s);
    let guard: i64 = c.query_row("SELECT count(*) FROM sqlite_schema WHERE name='automation_threads_store_events_retained'",[],|r|r.get(0)).unwrap();
    assert!(recover.is_err() && issue.is_err() && guard == 0);
}

#[test]
fn damaged_adoption_cannot_confirm_or_recover() {
    for damage in [
        "DROP TRIGGER automation_threads_store_events_retained; DELETE FROM automation_threads_store_events WHERE kind='adoption' AND revision=1;",
        "DROP TRIGGER automation_threads_decisions_immutable; UPDATE automation_threads_decisions SET adoption_key='rehearsal:other' WHERE rowid=1;",
        "DROP TRIGGER automation_threads_decisions_immutable; UPDATE automation_threads_decisions SET request_digest=replace(request_digest,'sha256:','sha257:') WHERE rowid=1;",
        "DROP TRIGGER rehearsal_request_no_change; UPDATE rehearsal_requests_v1 SET event='{}' WHERE rowid=1;",
        "DROP TRIGGER rehearsal_no_change; UPDATE rehearsal_state_v1 SET bundle='{}' WHERE revision=1;",
        "INSERT INTO rehearsal_withdrawals_v1(operation) SELECT operation FROM rehearsal_state_v1 WHERE revision=1;",
    ] {
        let home = Home::new();
        let c = &home.conn;
        let (s, _, second) = two_revisions(&home);
        let third = prepare(c, home.path(), &s).unwrap();
        let before = c.total_changes();
        c.execute_batch(damage).unwrap();
        assert_eq!(c.total_changes() - before, 1);
        c.execute_batch(DDL).unwrap();
        c.execute_batch(AUTOMATION_THREADS_DECISIONS_SCHEMA_SQL).unwrap();
        let owner = CommandAuthority::OwnerLocal;
        assert!(apply(c, home.path(), owner, &second, |_| panic!("replay")).is_err(), "{damage}");
        assert!(apply(c, home.path(), owner, &third, |_| Ok(s.clone())).is_err(), "{damage}");
        assert!(!consumed(c,&third.decision_id).unwrap());
        assert_eq!(count(c), 2);
    }
}

#[test]
fn other_slots_and_earlier_receipts_survive_a_damaged_later_artifact() {
    let home = Home::new();
    let c = &home.conn;
    let (s, first, second) = two_revisions(&home);
    let mut other = s.clone();
    other.workspace = "workspace:independent".to_owned();
    other.revision = 0;
    other.previous = hash(&[]);
    other.operation = Uuid::new_v4();
    let owner = CommandAuthority::OwnerLocal;
    let ticket = prepare(c, home.path(), &other).unwrap();
    let independent = apply(c, home.path(), owner, &ticket, |_| Ok(other.clone())).unwrap();
    c.execute_batch("DROP TRIGGER rehearsal_no_change; UPDATE rehearsal_state_v1 SET artifact=X'00' WHERE revision=2;").unwrap();
    c.execute_batch(DDL).unwrap();
    let recover = |t| apply(c, home.path(), owner, t, |_| panic!("already applied"));
    assert_eq!(recover(&ticket).unwrap(), independent);
    assert_eq!(recover(&first).unwrap().revision, 1);
    assert!(recover(&second).is_err());
    assert!(prepare(c, home.path(), &s).is_err());
    other.revision = 1;
    other.previous = hash(&other.bytes);
    other.operation = Uuid::new_v4();
    let next = prepare(c, home.path(), &other).unwrap();
    assert_eq!(
        apply(c, home.path(), owner, &next, |_| Ok(other))
            .unwrap()
            .revision,
        2
    );
}

#[test]
fn reservations_share_the_writer_and_rollback_on_refusal() {
    let home = Home::new();
    let c = &home.conn;
    let s = fixture(&home);
    c.execute_batch("CREATE TEMP TABLE reservations(value INTEGER)")
        .unwrap();
    let reserve = |tx: &rusqlite::Transaction<'_>| -> Result<Selection> {
        assert!(!tx.is_autocommit());
        tx.execute("INSERT INTO reservations VALUES(1)", [])?;
        Ok(s.clone())
    };
    let reservations = || {
        c.query_row("SELECT count(*) FROM reservations", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert!(super::prepare(c, home.path(), |tx| {
        let mut stale = reserve(tx)?;
        stale.revision = 1;
        Ok(stale)
    })
    .is_err());
    assert_eq!(reservations(), 0);
    let ticket = super::prepare(c, home.path(), reserve).unwrap();
    assert_eq!(reservations(), 1);
    let owner = CommandAuthority::OwnerLocal;
    assert!(apply(c, home.path(), owner, &ticket, |tx| {
        let mut stale = reserve(tx)?;
        stale.bytes.push(0);
        Ok(stale)
    })
    .is_err());
    assert_eq!(reservations(), 1);
    let receipt = apply(c, home.path(), owner, &ticket, reserve).unwrap();
    assert_eq!(reservations(), 2);
    assert_eq!(
        apply(c, home.path(), owner, &ticket, reserve).unwrap(),
        receipt
    );
    assert_eq!(reservations(), 2);
}

#[test]
fn moving_the_index_cannot_reopen_a_spent_slot() {
    for damage in [
        "UPDATE rehearsal_state_v1 SET slot='moved';",
        "UPDATE rehearsal_state_v1 SET slot='moved',binding=json_set(binding,'$.slot','moved');",
    ] {
        let home = Home::new();
        let c = &home.conn;
        let (mut s, _, _) = two_revisions(&home);
        c.execute_batch("DROP TRIGGER rehearsal_no_change;")
            .unwrap();
        c.execute_batch(damage).unwrap();
        c.execute_batch(DDL).unwrap();
        s.revision = 0;
        s.previous = hash(&[]);
        assert!(prepare(c, home.path(), &s).is_err(), "{damage}");
        assert_eq!(count(c), 2);
    }
}

#[test]
fn adoption_must_precede_its_own_consumption_with_interleaved_decisions() {
    let home = Home::new();
    let c = &home.conn;
    let mut s = fixture(&home);
    let first = prepare(c, home.path(), &s).unwrap();
    let mut other = s.clone();
    other.operation = Uuid::new_v4();
    prepare(c, home.path(), &other).unwrap();
    let owner = CommandAuthority::OwnerLocal;
    apply(c, home.path(), owner, &first, |_| Ok(s.clone())).unwrap();
    s.previous = hash(&s.bytes);
    s.operation = Uuid::new_v4();
    s.revision = 1;
    let ticket = prepare(c, home.path(), &s).unwrap();
    c.execute_batch("DROP TRIGGER automation_threads_store_events_immutable;")
        .unwrap();
    assert_eq!(c.execute("UPDATE automation_threads_store_events SET revision=5 WHERE revision=1 AND kind='adoption' AND decision_id=?1", [&first.decision_id]).unwrap(),1);
    c.execute_batch(AUTOMATION_THREADS_DECISIONS_SCHEMA_SQL)
        .unwrap();
    assert!(apply(c, home.path(), owner, &first, |_| panic!("replay")).is_err());
    assert!(apply(c, home.path(), owner, &ticket, |_| Ok(s.clone())).is_err());
    assert!(!consumed(c, &ticket.decision_id).unwrap());
    assert_eq!(count(c), 1);
}

#[test]
fn a_missing_consumption_cannot_turn_an_application_into_a_withdrawal() {
    let home = Home::new();
    let c = &home.conn;
    let s = fixture(&home);
    let ticket = prepare(c, home.path(), &s).unwrap();
    let owner = CommandAuthority::OwnerLocal;
    apply(c, home.path(), owner, &ticket, |_| Ok(s.clone())).unwrap();
    c.execute_batch("DROP TRIGGER automation_threads_store_events_retained;")
        .unwrap();
    assert_eq!(c.execute("DELETE FROM automation_threads_store_events WHERE kind='consumption' AND decision_id=?1",[&ticket.decision_id]).unwrap(),1);
    c.execute_batch(AUTOMATION_THREADS_DECISIONS_SCHEMA_SQL)
        .unwrap();
    assert!(withdraw(c, owner, &ticket).is_err());
    assert!(request(c, &ticket).is_ok());
    assert_eq!(count(c), 1);
}

#[test]
fn a_pending_withdrawal_requires_an_authentic_adoption() {
    let home = Home::new();
    let c = &home.conn;
    let s = fixture(&home);
    let ticket = prepare(c, home.path(), &s).unwrap();
    c.execute_batch("DROP TRIGGER automation_threads_store_events_immutable; UPDATE automation_threads_store_events SET revision=0;").unwrap();
    c.execute_batch(AUTOMATION_THREADS_DECISIONS_SCHEMA_SQL)
        .unwrap();
    assert!(withdraw(c, CommandAuthority::OwnerLocal, &ticket).is_err());
    assert!(request(c, &ticket).is_ok());
    assert!(!consumed(c, &ticket.decision_id).unwrap());
}

#[test]
fn a_changed_approval_event_cannot_be_withdrawn_as_a_different_request() {
    let home = Home::new();
    let c = &home.conn;
    let s = fixture(&home);
    let ticket = prepare(c, home.path(), &s).unwrap();
    c.execute_batch("DROP TRIGGER rehearsal_request_no_change; UPDATE rehearsal_requests_v1 SET event=json_set(event,'$.event_id','event:wrong');").unwrap();
    c.execute_batch(DDL).unwrap();
    assert!(withdraw(c, CommandAuthority::OwnerLocal, &ticket).is_err());
    assert!(request(c, &ticket).is_ok());
    assert!(!consumed(c, &ticket.decision_id).unwrap());
}

mod lookup;

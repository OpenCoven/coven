use super::*;
use crate::familiar_ledger::tests::Home;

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

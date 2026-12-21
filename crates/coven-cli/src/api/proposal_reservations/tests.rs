//! A proposal holds Ward audit capacity under `proposal:<id>:<decision>`
//! reservations until it is decided; these pin how that capacity is released
//! or handed to an expiry, and that the reservation currently in use is never
//! released out from under its writer.
use super::*;

fn store() -> (tempfile::TempDir, rusqlite::Connection) {
    let home = tempfile::tempdir().unwrap();
    let conn = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
    (home, conn)
}

fn token(proposal: uuid::Uuid, decision: &str) -> String {
    format!("proposal:{proposal}:{decision}")
}

fn reserve(conn: &rusqlite::Connection, token: &str, purpose: &str, bytes: i64) {
    conn.execute(
        "INSERT INTO coven_ward_audit_reservations (token, purpose, reserved_bytes)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![token, purpose, bytes],
    )
    .unwrap();
}

fn activate(conn: &rusqlite::Connection, token: &str) {
    conn.execute(
        "INSERT INTO temp.coven_active_ward_audit_reservation (singleton, token)
         VALUES (1, ?1)
         ON CONFLICT(singleton) DO UPDATE SET token = ?1",
        [token],
    )
    .unwrap();
}

fn reservations(conn: &rusqlite::Connection) -> Vec<(String, String, i64)> {
    let mut statement = conn
        .prepare(
            "SELECT token, purpose, reserved_bytes FROM coven_ward_audit_reservations
             ORDER BY token",
        )
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn seed(conn: &rusqlite::Connection, proposal: uuid::Uuid) {
    for decision in ["approve", "reject", "expiry"] {
        reserve(conn, &token(proposal, decision), decision, 10);
    }
    reserve(conn, &token(uuid::Uuid::nil(), "approve"), "other", 10);
}

#[test]
fn proposal_reservations_release_superseded_decisions_but_keep_expiry_and_others() {
    let (_home, conn) = store();
    let proposal = uuid::Uuid::new_v4();
    seed(&conn, proposal);
    release_superseded_proposal_reservations(&conn, proposal).unwrap();
    assert_eq!(
        reservations(&conn)
            .into_iter()
            .map(|(token, ..)| token)
            .collect::<Vec<_>>(),
        {
            let mut kept = vec![
                token(proposal, "expiry"),
                token(uuid::Uuid::nil(), "approve"),
            ];
            kept.sort();
            kept
        }
    );
}

#[test]
fn proposal_reservations_release_every_terminal_decision() {
    let (_home, conn) = store();
    let proposal = uuid::Uuid::new_v4();
    seed(&conn, proposal);
    release_terminal_proposal_reservations(&conn, proposal).unwrap();
    assert_eq!(
        reservations(&conn),
        [(token(uuid::Uuid::nil(), "approve"), "other".to_string(), 10)]
    );
}

#[test]
fn proposal_reservations_never_release_the_active_reservation() {
    let (_home, conn) = store();
    let proposal = uuid::Uuid::new_v4();
    seed(&conn, proposal);
    activate(&conn, &token(proposal, "reject"));
    release_superseded_proposal_reservations(&conn, proposal).unwrap();
    release_terminal_proposal_reservations(&conn, proposal).unwrap();
    let tokens: Vec<_> = reservations(&conn)
        .into_iter()
        .map(|(token, ..)| token)
        .collect();
    assert!(tokens.contains(&token(proposal, "reject")), "{tokens:?}");
    assert!(!tokens.contains(&token(proposal, "approve")), "{tokens:?}");
    assert!(!tokens.contains(&token(proposal, "expiry")), "{tokens:?}");
}

#[test]
fn proposal_reservations_hand_decision_capacity_to_an_expiry_idempotently() {
    let (_home, conn) = store();
    let proposal = uuid::Uuid::new_v4();
    seed(&conn, proposal);
    let id = proposal.to_string();
    mark_proposal_reservations_superseded_by_expiry(&conn, &id, "proposal-expiry:abc").unwrap();
    mark_proposal_reservations_superseded_by_expiry(&conn, &id, "proposal-expiry:abc").unwrap();
    let mut expected = vec![
        (
            token(proposal, "approve"),
            "approve|superseded-by:proposal-expiry:abc".to_string(),
            0,
        ),
        (token(proposal, "expiry"), "expiry".to_string(), 10),
        (
            token(proposal, "reject"),
            "reject|superseded-by:proposal-expiry:abc".to_string(),
            0,
        ),
        (token(uuid::Uuid::nil(), "approve"), "other".to_string(), 10),
    ];
    expected.sort();
    assert_eq!(reservations(&conn), expected);
}

#[test]
fn proposal_reservation_decision_names_an_expiry_apart_from_its_decision() {
    assert_eq!(proposal_reservation_decision("approve", false), "approve");
    assert_eq!(proposal_reservation_decision("reject", false), "reject");
    assert_eq!(proposal_reservation_decision("reject", true), "expiry");
    assert_eq!(proposal_reservation_decision("approve", true), "expiry");
}

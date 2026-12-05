//! Classify the complete adjunct before creating anything. SQLite's own
//! parser normalizes the canonical declarations in the reference database.
use anyhow::{ensure, Result};
use rusqlite::Connection;
use std::sync::OnceLock;

type Form = (String, String, String, Option<String>);
fn forms(conn: &Connection) -> Result<Vec<Form>> {
    let mut stmt = conn.prepare(
        "SELECT type,name,tbl_name,sql FROM main.sqlite_schema
         WHERE lower(name) GLOB 'automation_psyche_*' OR lower(tbl_name) GLOB 'automation_psyche_*'
         ORDER BY name",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Generation {
    Empty,
    Base,
    Recovery,
    Stop,
}

pub(super) fn generation(conn: &Connection) -> Result<Generation> {
    static FORMS: OnceLock<[Vec<Form>; 3]> = OnceLock::new();
    let actual = forms(conn)?;
    if actual.is_empty() {
        return Ok(Generation::Empty);
    }
    if FORMS.get().is_none() {
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(super::SCHEMA)?;
        let base = forms(&reference)?;
        reference.execute_batch(super::recovery::SCHEMA)?;
        let recovery = forms(&reference)?;
        reference.execute_batch(super::stop::SCHEMA)?;
        let _ = FORMS.set([base, recovery, forms(&reference)?]);
    }
    let [base, recovery, stop] = FORMS.get().expect("canonical forms initialized");
    if &actual == stop {
        return Ok(Generation::Stop);
    }
    if &actual == recovery {
        return Ok(Generation::Recovery);
    }
    ensure!(
        &actual == base,
        "unsupported Psyche bridge schema fingerprint"
    );
    Ok(Generation::Base)
}

pub(super) fn installed(conn: &Connection) -> Result<bool> {
    Ok(generation(conn)? != Generation::Empty)
}
pub(crate) fn check_existing_schema(conn: &Connection) -> Result<()> {
    generation(conn).map(|_| ())
}

pub(super) fn ensure_schema(conn: &Connection) -> Result<()> {
    ensure!(
        !conn.is_autocommit(),
        "Psyche schema creation requires the reservation transaction"
    );
    let before = generation(conn)?;
    if matches!(before, Generation::Recovery | Generation::Stop) {
        return Ok(());
    }
    if before == Generation::Empty {
        conn.execute_batch(super::SCHEMA)?;
    }
    conn.execute_batch(super::recovery::SCHEMA)?;
    ensure!(
        generation(conn)? == Generation::Recovery,
        "missing Psyche recovery schema"
    );
    Ok(())
}

pub(super) fn ensure_stop_schema(conn: &Connection) -> Result<()> {
    if generation(conn)? == Generation::Stop {
        return Ok(());
    }
    ensure_schema(conn)?;
    conn.execute_batch(super::stop::SCHEMA)?;
    ensure!(
        generation(conn)? == Generation::Stop,
        "missing exact-attempt stop schema"
    );
    Ok(())
}

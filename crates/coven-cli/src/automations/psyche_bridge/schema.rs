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
fn expected() -> Result<&'static [Form]> {
    static FORMS: OnceLock<Vec<Form>> = OnceLock::new();
    if let Some(forms) = FORMS.get() {
        return Ok(forms);
    }
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(super::SCHEMA)?;
    let _ = FORMS.set(forms(&reference)?);
    Ok(FORMS.get().expect("canonical forms initialized"))
}
pub(super) fn installed(conn: &Connection) -> Result<bool> {
    let actual = forms(conn)?;
    if actual.is_empty() {
        return Ok(false);
    }
    ensure!(
        actual == expected()?,
        "unsupported Psyche bridge schema fingerprint"
    );
    Ok(true)
}
pub(crate) fn check_existing_schema(conn: &Connection) -> Result<()> {
    installed(conn).map(|_| ())
}
pub(super) fn ensure_schema(conn: &Connection) -> Result<()> {
    ensure!(
        !conn.is_autocommit(),
        "Psyche schema creation requires the reservation transaction"
    );
    if !installed(conn)? {
        conn.execute_batch(super::SCHEMA)?;
        ensure!(installed(conn)?, "missing Psyche schema");
    }
    Ok(())
}

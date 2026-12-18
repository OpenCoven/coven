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
    Protected,
    Recoverable,
}

/// A table installed on its first use, beside any recovery-capable generation.
/// Each one is fingerprinted on its own, so the generations stay a single chain.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Adjunct {
    /// Owner stop fences for exact sessionless attempts.
    Stop,
    /// Authenticated host terminations that confirm a stop of a running worker.
    Termination,
    Finite,
    Acceptance,
}

impl Adjunct {
    const ALL: [Self; 4] = [
        Self::Stop,
        Self::Termination,
        Self::Finite,
        Self::Acceptance,
    ];

    /// The exact table every object of this adjunct belongs to.
    fn table(self) -> &'static str {
        match self {
            Self::Stop => "automation_psyche_stops_v1",
            Self::Termination => "automation_psyche_terminations_v1",
            Self::Finite => "automation_psyche_finite_v1",
            Self::Acceptance => "automation_psyche_acceptance_v1",
        }
    }

    fn ddl(self) -> &'static str {
        match self {
            Self::Stop => super::stop::SCHEMA,
            Self::Termination => super::stop::TERMINATION_SCHEMA,
            Self::Finite => super::finite::SCHEMA,
            Self::Acceptance => super::finite::acceptance::SCHEMA,
        }
    }
}

struct Canonical {
    chain: [Vec<Form>; 4],
    adjuncts: [Vec<Form>; Adjunct::ALL.len()],
}

struct Layout {
    generation: Generation,
    adjuncts: [bool; Adjunct::ALL.len()],
}

/// Objects of an adjunct table leave `all`. A case alias never matches the exact name,
/// so it stays behind and fails the generation fingerprint.
fn take(all: &mut Vec<Form>, adjunct: Adjunct) -> Vec<Form> {
    let (own, rest) = std::mem::take(all)
        .into_iter()
        .partition(|form| form.2 == adjunct.table());
    *all = rest;
    own
}

fn canonical() -> Result<&'static Canonical> {
    static FORMS: OnceLock<Canonical> = OnceLock::new();
    if let Some(known) = FORMS.get() {
        return Ok(known);
    }
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(super::SCHEMA)?;
    let base = forms(&reference)?;
    reference.execute_batch(super::recovery::SCHEMA)?;
    let recovery = forms(&reference)?;
    reference.execute_batch(super::protected::DDL)?;
    let protected = forms(&reference)?;
    reference.execute_batch(super::protected::closure::DDL)?;
    let recoverable = forms(&reference)?;
    let mut adjuncts: [Vec<Form>; Adjunct::ALL.len()] = Default::default();
    for (index, adjunct) in Adjunct::ALL.into_iter().enumerate() {
        reference.execute_batch(adjunct.ddl())?;
        adjuncts[index] = take(&mut forms(&reference)?, adjunct);
        ensure!(!adjuncts[index].is_empty(), "adjunct declares no table");
    }
    Ok(FORMS.get_or_init(|| Canonical {
        chain: [base, recovery, protected, recoverable],
        adjuncts,
    }))
}

/// Only an exact fingerprint rejection has rollback guidance. I/O and SQLite
/// errors must retain their own classification.
#[derive(Debug)]
pub(crate) struct UnsupportedBridgeSchema;

impl std::fmt::Display for UnsupportedBridgeSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsupported Psyche bridge schema fingerprint")
    }
}

impl std::error::Error for UnsupportedBridgeSchema {}

fn layout(conn: &Connection) -> Result<Layout> {
    let mut actual = forms(conn)?;
    if actual.is_empty() {
        return Ok(Layout {
            generation: Generation::Empty,
            adjuncts: [false; Adjunct::ALL.len()],
        });
    }
    let known = canonical()?;
    let mut adjuncts = [false; Adjunct::ALL.len()];
    for (index, adjunct) in Adjunct::ALL.into_iter().enumerate() {
        let own = take(&mut actual, adjunct);
        ensure!(
            own.is_empty() || own == known.adjuncts[index],
            UnsupportedBridgeSchema
        );
        adjuncts[index] = !own.is_empty();
    }
    let [base, recovery, protected, recoverable] = &known.chain;
    let generation = if &actual == recoverable {
        Generation::Recoverable
    } else if &actual == protected {
        Generation::Protected
    } else if &actual == recovery {
        Generation::Recovery
    } else {
        ensure!(&actual == base, UnsupportedBridgeSchema);
        Generation::Base
    };
    // An adjunct is only ever installed after the recovery tables it relies on.
    ensure!(
        generation != Generation::Base || adjuncts == [false; Adjunct::ALL.len()],
        UnsupportedBridgeSchema
    );
    // A termination only ever confirms a retained stop.
    let [stop, termination, ..] = adjuncts;
    ensure!(stop || !termination, UnsupportedBridgeSchema);
    Ok(Layout {
        generation,
        adjuncts,
    })
}

pub(super) fn generation(conn: &Connection) -> Result<Generation> {
    Ok(layout(conn)?.generation)
}

/// Whether this adjunct's table exists, in its exact canonical form.
pub(super) fn has(conn: &Connection, adjunct: Adjunct) -> Result<bool> {
    let index = Adjunct::ALL
        .iter()
        .position(|known| *known == adjunct)
        .expect("listed adjunct");
    Ok(layout(conn)?.adjuncts[index])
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
    if matches!(
        before,
        Generation::Recovery | Generation::Protected | Generation::Recoverable
    ) {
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

/// Installs one adjunct in the caller's transaction, leaving the generation as it was.
pub(super) fn ensure_adjunct(conn: &Connection, adjunct: Adjunct) -> Result<()> {
    if has(conn, adjunct)? {
        return Ok(());
    }
    ensure_schema(conn)?;
    let before = generation(conn)?;
    conn.execute_batch(adjunct.ddl())?;
    ensure!(
        has(conn, adjunct)? && generation(conn)? == before,
        "missing Psyche bridge adjunct schema"
    );
    Ok(())
}

//! Historical evidence for exactly one selected, signed report agreement.
//! Never consult the current mutable report, issue a permit or return keys.
use super::*;
use crate::automations::contract::canonical_json::MAX_SAFE_INTEGER;
use std::collections::BTreeMap;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    attempt_id: String,
    packet_digest: String,
    report_revision: u64,
    source_digest: String,
    reported_dependencies: String,
    #[serde(flatten)]
    settlement: Settlement,
}

#[derive(serde::Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Settlement {
    Unsettled,
    Settled {
        receipt_id: String,
        produced_at: String,
        outcome: &'static str,
    },
}

struct Attempt {
    key: String,
    run: String,
    id: String,
    run_receipt: Option<String>,
    archived_receipt: Option<String>,
}

fn identifier(id: &str) -> bool {
    (1..=160).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// Start with the attempts for this accepted definition, independently of the
// charge rows. A missing invocation cannot make an old attempt disappear.
// The primary and unique keys bind one run, attempt, invocation and receipt.
fn attempts(tx: &Transaction<'_>, t: &Terms, revision: u64) -> Result<Vec<Attempt>> {
    let mut statement = tx.prepare(
        "SELECT a.adoption_key, r.id, a.id, r.receipt_id, c.id
         FROM automation_runs r
         LEFT JOIN automation_attempts a ON a.run_id=r.id
         LEFT JOIN automation_receipts c ON c.run_id=r.id
         WHERE r.automation_id=?1 AND r.automation_revision=?2
           AND r.definition_digest=?3 AND r.runtime='psyche'
         LIMIT ?4",
    )?;
    let rows = statement.query_map(
        params![
            t.automation,
            i64::try_from(revision)?,
            t.definition,
            t.checks + 1
        ],
        |row| {
            Ok(Attempt {
                key: row.get(0)?,
                run: row.get(1)?,
                id: row.get(2)?,
                run_receipt: row.get(3)?,
                archived_receipt: row.get(4)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

impl Attempt {
    fn sample(self, tx: &Transaction<'_>, home: &Path, terms: &Terms) -> Result<Sample> {
        let packet = stored_packet(tx, &self.key)?.context("missing packet")?;
        let proof = checker::verified_report(tx, &self.key, &packet)?.context("unsigned sample")?;
        let base = &packet["executionBinding"]["base"];
        ensure!(
            proof["agreement"] == terms.pin
                && proof["agreementRevision"] == terms.revision
                && base["runId"] == self.run
                && base["attemptId"] == self.id
                && identifier(&self.id),
            "crossed selection"
        );
        let settlement = match read_receipt(tx, home, &packet, &self.key)? {
            None => {
                ensure!(
                    self.run_receipt.is_none() && self.archived_receipt.is_none(),
                    "missing settlement"
                );
                stop::verify_charge_state(tx, &packet, None)?;
                Settlement::Unsettled
            }
            Some(receipt) => {
                let outcome = if settles_failed(&packet)?.is_some() {
                    "failed"
                } else {
                    "succeeded"
                };
                let base = &receipt["baseReceipt"];
                let id = text(base, "receiptId")?;
                let time = text(base, "producedAt")?;
                ensure!(
                    identifier(id)
                        && time.parse::<UtcTime>()?.millis_z() == time
                        && receipt["result"]["outcome"] == outcome
                        && self.run_receipt.as_deref() == Some(id)
                        && self.archived_receipt.as_deref() == Some(id),
                    "inconsistent settlement"
                );
                stop::verify_charge_state(tx, &packet, Some(outcome))?;
                Settlement::Settled {
                    receipt_id: id.into(),
                    produced_at: time.into(),
                    outcome,
                }
            }
        };
        Ok(Sample {
            attempt_id: self.id,
            packet_digest: pin(&proof, "packetDigest")?,
            report_revision: proof["revision"]
                .as_u64()
                .context("missing report revision")?,
            source_digest: pin(&proof, "sourceDigest")?,
            reported_dependencies: pin(&proof, "dependencies")?,
            settlement,
        })
    }
}

pub(super) fn inspect(
    conn: &Connection,
    home: &Path,
    automation: &str,
    revision: u64,
    agreement_revision: u8,
    expected: &str,
) -> Result<Value> {
    let tx = conn.unchecked_transaction()?;
    let (terms, view) = inspection::selected(&tx, automation, revision, Some(agreement_revision))?;
    ensure!(
        revision <= MAX_SAFE_INTEGER
            && terms.pin == expected
            && (1..=report::MAX_CHECKS).contains(&terms.checks)
            && terms.repairs == 0
            && view["response"] == "Observe",
        "inapplicable agreement"
    );
    let accepted = view["acceptedDefinitionRevision"]
        .as_u64()
        .context("missing revision")?;
    let rows = attempts(&tx, &terms, accepted)?;
    // The empty state belongs to finite.inspect. Without a signed sample we
    // cannot distinguish an old literal registration from a report by count.
    ensure!(
        (1..=terms.checks as usize).contains(&rows.len()) && view["checks"]["spent"] == rows.len(),
        "incomplete sample history"
    );
    let mut samples = Vec::with_capacity(rows.len());
    let mut revisions = BTreeMap::new();
    for row in rows {
        let sample = row.sample(&tx, home, &terms)?;
        ensure!(
            revisions
                .insert(sample.report_revision, sample.source_digest.clone())
                .is_none_or(|previous| previous == sample.source_digest),
            "conflicting source"
        );
        samples.push(sample);
    }
    samples.sort_by(|a, b| {
        (a.report_revision, &a.attempt_id).cmp(&(b.report_revision, &b.attempt_id))
    });
    let unsettled = samples
        .iter()
        .filter(|s| matches!(s.settlement, Settlement::Unsettled))
        .count();
    ensure!(
        view["checksWithoutSettlement"] == unsettled,
        "inconsistent accounting"
    );
    let result = json!({
        "automationId":terms.automation,"definitionRevision":revision,
        "acceptedDefinitionRevision":accepted,"agreementRevision":agreement_revision,
        "fingerprint":terms.pin,"checksSpent":samples.len(),"checksWithoutSettlement":unsettled,
        "samples":samples
    });
    ensure!(
        serde_json::to_vec(&result)?.len() <= 16384,
        "oversized sample history"
    );
    tx.commit()?;
    Ok(result)
}

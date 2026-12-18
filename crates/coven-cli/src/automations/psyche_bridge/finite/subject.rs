//! Inspect current inputs for authoring. A subject is neither an accepted
//! intent nor a reservation. Confirmation derives the binding again.
use super::*;

pub(super) fn negotiate(installed: &host::Installed, home: &Path) -> Result<Value> {
    installed.exchange(
        home,
        &Value::Null,
        HostOperation::NegotiatePair(OUTCOME_PAIR_PROFILE),
    )
}

fn checker_pin(capabilities: &Value) -> Result<String> {
    ensure!(
        capabilities["profile"] == OUTCOME_PAIR_PROFILE
            && capabilities["workerAdmission"] == WORKER_ADMISSION,
        "current outcome worker admission required"
    );
    let enrollment = &capabilities["workerEnrollment"];
    Workers::parse(enrollment)?;
    digest(enrollment)
}

/// Recheck new consent against the same pinned installation as the intent
/// reader. Historical receipts do not require an available host.
pub(in crate::automations::psyche_bridge) fn check_readback(
    report: &Value,
    capabilities: &Value,
) -> Result<()> {
    ensure!(
        report["terms"]["checker"] == checker_pin(capabilities)?,
        "different current checker"
    );
    Ok(())
}

pub(in crate::automations::psyche_bridge) fn observe(
    conn: &Connection,
    automation: &str,
    revision: u64,
    reference: &str,
    negotiate: impl FnOnce() -> Result<Value>,
) -> Result<Value> {
    let read = || -> Result<Value> {
        let tx = conn.unchecked_transaction()?;
        let subject = registration::current_subject(&tx, automation, revision, reference)?;
        tx.commit()?;
        Ok(subject)
    };
    let subject = read()?;
    // Host I/O must not hold a SQLite snapshot or writer lock. Only the
    // existing pair-host-count negotiation runs. No attempt is allocated.
    let checker = checker_pin(&negotiate()?)?;
    ensure!(read()? == subject, "owner changed during negotiation");
    let result = json!({
        "profile": "psyche.finite-subject.v1",
        "status": "observed",
        "reference": reference,
        "principal": registration::principal_pin(&subject)?,
        "familiar": digest(&json!(["psyche.finite-subject.v1", subject]))?,
        "checker": checker,
        "subject": subject
    });
    ensure!(
        serde_json::to_vec(&result)?.len() <= 8192,
        "oversized subject"
    );
    Ok(result)
}

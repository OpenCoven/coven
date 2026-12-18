//! Owner-local producer for the negotiated Psyche digest operation.
use crate::timestamp::UtcTime;
use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use uuid::Uuid;

use super::authority_keys::{self, AuthorityKeyRole};
use super::contract::{
    authority::*,
    error::{ErrorCode, ErrorEnvelope},
    psyche::*,
    types::AdoptionKey,
};
use super::definition::RoutineDefinition;
use super::owner_grants::CommandAuthority;
use super::runner::{
    AutomationAuthorityRequest, AutomationDispatchAuthority, AutomationTerminalAuthorityRequest,
};
use super::scoped_read::{
    self,
    open::{Body, ScopedReader},
    scope::RootKind,
    R0_READ_POLICY,
};
use super::trusted_authority::TrustedAuthority;
use super::{occurrences, receipts, runs};
use crate::timestamp::Rfc3339;
mod checker;
mod events;
mod finite;
mod host;
mod protected;
mod recovery;
mod report;
mod schema;
pub(super) mod stop;
mod worker;
use schema::ensure_schema;
pub(crate) use schema::{check_existing_schema, UnsupportedBridgeSchema};

pub(crate) const ACTIONS: &[&str] = &[
    "coven.automations.psyche.finite.subject.v1",
    "coven.automations.psyche.finite.prepare.v1",
    "coven.automations.psyche.finite.approve.v1",
    "coven.automations.psyche.finite.withdraw.v1",
    "coven.automations.psyche.finite.lookup.v1",
    "coven.automations.psyche.finite.inspect.v1",
    "coven.automations.psyche.finite.status.v1",
    "coven.automations.psyche.finite.revoke.v1",
    "coven.automations.psyche.protected.prepare.v1",
    "coven.automations.psyche.protected.approve.v1",
    "coven.automations.psyche.protected.expire.v1",
    "coven.automations.psyche.protected.withdraw.v1",
    "coven.automations.psyche.protected.lookup.v1",
    "coven.automations.psyche.protected.reconcile.v1",
    "coven.automations.psyche.inspectMissionAttempt.v1",
    "coven.automations.psyche.events.v1",
    "coven.automations.psyche.pin.v1",
    "coven.automations.psyche.dispatch.v1",
    "coven.automations.psyche.lookup.v1",
    report::LOOKUP,
    "coven.automations.psyche.reconcile.v1",
    "coven.automations.psyche.settle.v1",
];
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS automation_psyche_invocations_v1 (
    adoption_key TEXT PRIMARY KEY NOT NULL REFERENCES automation_attempts(adoption_key),
    attempt_id TEXT NOT NULL UNIQUE REFERENCES automation_attempts(id),
    packet TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS automation_psyche_invocation_immutable BEFORE UPDATE ON automation_psyche_invocations_v1
BEGIN SELECT RAISE(ABORT,'immutable Psyche invocation'); END;
CREATE TRIGGER IF NOT EXISTS automation_psyche_invocation_retained BEFORE DELETE ON automation_psyche_invocations_v1
BEGIN SELECT RAISE(ABORT,'retained Psyche invocation'); END;
CREATE TABLE IF NOT EXISTS automation_psyche_results_v1 (
    adoption_key TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_invocations_v1(adoption_key),
    receipt_id TEXT NOT NULL UNIQUE REFERENCES automation_receipts(id),
    result TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS automation_psyche_result_immutable BEFORE UPDATE ON automation_psyche_results_v1
BEGIN SELECT RAISE(ABORT,'immutable Psyche result'); END;
CREATE TRIGGER IF NOT EXISTS automation_psyche_result_retained BEFORE DELETE ON automation_psyche_results_v1
BEGIN SELECT RAISE(ABORT,'retained Psyche result'); END;
";

#[derive(Deserialize)]
#[serde(tag = "action", deny_unknown_fields, rename_all_fields = "camelCase")]
enum Command {
    #[serde(rename = "coven.automations.psyche.inspectMissionAttempt.v1")]
    InspectMissionAttempt {
        profile: String,
        expected_principal_id: String,
        mission_id: String,
        attempt_id: String,
    },
    #[serde(rename = "coven.automations.psyche.pin.v1")]
    Pin {
        profile: String,
        #[serde(
            default,
            deserialize_with = "super::contract::types::deserialize_non_null_option"
        )]
        key_id: Option<String>,
    },
    #[serde(rename = "coven.automations.psyche.dispatch.v1")]
    Dispatch {
        profile: String,
        adoption_key: AdoptionKey,
        automation_id: String,
        expected_revision: u64,
    },
    #[serde(rename = "coven.automations.psyche.events.v1")]
    Events {
        profile: String,
        adoption_key: AdoptionKey,
        execution_id: String,
        limit: u8,
        reset: bool,
    },
    #[serde(rename = "coven.automations.psyche.lookup.v1")]
    Lookup {
        profile: String,
        adoption_key: AdoptionKey,
    },
    #[serde(rename = "coven.automations.psyche.report.lookup.v1")]
    ReportLookup {
        profile: String,
        adoption_key: AdoptionKey,
        expected_fingerprint: String,
    },
    #[serde(rename = "coven.automations.psyche.reconcile.v1")]
    Reconcile {
        profile: String,
        adoption_key: AdoptionKey,
    },
    #[serde(rename = "coven.automations.psyche.settle.v1")]
    Settle {
        profile: String,
        adoption_key: AdoptionKey,
        result: Value,
    },
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostResult {
    profile: String,
    producer_instance: String,
    invocation_key: String,
    attempt_id: String,
    execution_id: String,
    request_digest: String,
    output_digest: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::contract::types::deserialize_non_null_option"
    )]
    report: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::contract::types::deserialize_non_null_option"
    )]
    workers: Option<Vec<Value>>,
    /// Aggregate outcome of the outcome pair profile. No other profile carries it.
    #[serde(
        default,
        deserialize_with = "super::contract::types::deserialize_non_null_option"
    )]
    outcome: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::contract::types::deserialize_non_null_option"
    )]
    failed_dependency: Option<Value>,
    /// Commitments of the role-catalog profile. No other profile carries them.
    #[serde(
        default,
        deserialize_with = "super::contract::types::deserialize_non_null_option"
    )]
    catalog_digest: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::contract::types::deserialize_non_null_option"
    )]
    admitted_digest: Option<String>,
}

fn rejection(code: ErrorCode, reason: &str) -> ErrorEnvelope {
    crate::control_plane::automation_error(code, reason)
}

pub(crate) fn execute(
    payload: &Value,
    conn: &Connection,
    authority: CommandAuthority,
) -> Result<Value, ErrorEnvelope> {
    if authority != CommandAuthority::OwnerLocal {
        return Err(rejection(
            ErrorCode::AuthorityRequired,
            "Psyche bridge requires owner-local IPC.",
        ));
    }
    if payload["action"]
        .as_str()
        .is_some_and(|s| s.starts_with("coven.automations.psyche.finite."))
    {
        return finite::acceptance::execute(conn, payload).map_err(|_| {
            rejection(
                ErrorCode::AuthorityRequired,
                "Finite agreement or owner approval unavailable.",
            )
        });
    }
    if payload["profile"] == PROTECTED_PROFILE || payload["profile"] == RECOVERABLE_PROFILE {
        return protected::execute(payload, conn).map_err(|e| {
            let (code, msg) = e
                .downcast_ref::<Refused>()
                .map(|v| (v.0, v.1))
                .unwrap_or((ErrorCode::Internal, "Protected step evidence unavailable."));
            rejection(code, msg)
        });
    }
    if !(payload["profile"].as_str().is_some_and(bridge_profile)
        || (payload["action"] == report::LOOKUP && payload["profile"] == report::PROFILE))
    {
        return Err(rejection(
            ErrorCode::CapabilityUnsupported,
            "Psyche bridge profile is unsupported.",
        ));
    }
    let command = serde_json::from_value(payload.clone()).map_err(|_| {
        rejection(
            ErrorCode::ValidationFailed,
            "Invalid Psyche bridge command.",
        )
    })?;
    let home = authority_keys::store_home(conn)
        .ok_or_else(|| rejection(ErrorCode::Internal, "No persistent controller home."))?;
    {
        let mut installed = None;
        run(command, conn, &home, |home, packet, mode| {
            if installed.is_none() {
                installed = Some(host::Installed::prepare(home)?);
            }
            installed
                .as_ref()
                .context("missing verified installation")?
                .exchange(home, packet, mode)
        })
    }
    .map_err(|e| {
        let (code, msg) = e
            .downcast_ref::<Refused>()
            .map(|v| (v.0, v.1))
            .unwrap_or((ErrorCode::Internal, "Psyche bridge evidence unavailable."));
        rejection(code, msg)
    })
}

#[derive(Debug)]
struct Refused(ErrorCode, &'static str);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}
impl std::error::Error for Refused {}
fn refused(code: ErrorCode, message: &'static str) -> anyhow::Error {
    Refused(code, message).into()
}
/// The digest profile and the four separately enrolled pair profiles.
fn bridge_profile(profile: &str) -> bool {
    profile == PROFILE || pair_profile(profile)
}

fn pair_profile(profile: &str) -> bool {
    profile == PAIR_PROFILE || profile == OUTCOME_PAIR_PROFILE || catalog(profile).is_some()
}

#[derive(Clone, Copy)]
enum HostOperation<'a> {
    Negotiate,
    /// Names the exact pair profile the host must advertise with its enrollment.
    NegotiatePair(&'a str),
    NegotiateProtected,
    FiniteRead,
    ProtectedStep,
    ProtectedLookup,
    ProtectedClose,
    ProtectedReserve,
    Events(&'a Value),
    Adopt(&'a Connection, &'a Delivery),
    Lookup,
    Inspect,
}

/// What only the process delivering a fresh permit knows.
#[derive(Default)]
struct Delivery {
    /// The host permit may have reached the child.
    started: std::cell::Cell<bool>,
    /// Set when the host advertised one admission per worker assignment. Each lane is
    /// then decided on its own and the host permit enters no worker.
    lanes: Option<worker::Sequence>,
}

fn run(
    command: Command,
    conn: &Connection,
    home: &Path,
    mut exchange: impl FnMut(&Path, &Value, HostOperation<'_>) -> Result<Value>,
) -> Result<Value> {
    let check = |p: String| {
        ensure!(bridge_profile(&p), "profile mismatch");
        Ok::<_, anyhow::Error>(())
    };
    match command {
        Command::InspectMissionAttempt {
            profile,
            expected_principal_id,
            mission_id,
            attempt_id,
        } => {
            if profile != PROFILE {
                return Err(refused(
                    ErrorCode::CapabilityUnsupported,
                    "Mission inspection requires the single-operation Psyche profile.",
                ));
            }
            let inaccessible = || refused(ErrorCode::NotFound, "Mission attempt unavailable.");
            let tx = conn.unchecked_transaction()?;
            let principal = super::missions::checked_owner(
                &tx,
                CommandAuthority::OwnerLocal,
                Some(&json!(expected_principal_id)),
            )
            .map_err(|_| inaccessible())?;
            let attempt = bound_mission_attempt(&tx, &mission_id, &principal, Some(&attempt_id))?
                .ok_or_else(inaccessible)?;
            let packet = attempt.checked_packet(&tx, &mission_id, &principal)?;
            let mut result = json!({"principalId":principal,"missionId":mission_id,"attemptId":attempt_id,"verdict":"unresolved"});
            if let Some(receipt) = read_receipt(&tx, home, &packet, &attempt.key)? {
                let checked = exchange(home, &packet, HostOperation::Inspect)?;
                check_mission_receipt(attempt.receipt_id.as_deref(), &receipt, &checked)?;
                result["verdict"] = json!("verified");
                result["receiptId"] = checked["receiptId"].clone();
                result["report"] = receipt["result"]["report"].clone();
                result["receiptDigest"] = json!(format!(
                    "sha256:{}",
                    receipt["baseReceipt"]["integrity"]["value"]
                        .as_str()
                        .context("missing receipt digest")?
                ));
            }
            tx.commit()?;
            Ok(result)
        }
        Command::Events {
            profile,
            adoption_key,
            execution_id,
            limit,
            reset,
        } => {
            check(profile)?;
            events::poll(
                conn,
                adoption_key.as_str(),
                &execution_id,
                limit,
                reset,
                |packet, query| {
                    let capabilities = exchange(home, &Value::Null, HostOperation::Negotiate)?;
                    if capabilities["eventProfile"] != events::PAGE_PROFILE {
                        return Err(refused(
                            ErrorCode::CapabilityUnsupported,
                            "The installed Psyche does not advertise event pages v1.",
                        ));
                    }
                    exchange(home, packet, HostOperation::Events(query))
                },
            )
        }
        Command::Pin { profile, key_id } => {
            check(profile)?;
            let record = match key_id {
                Some(id) => recovery::named_record(conn, &id)?,
                None => authority_keys::current_signing_key(
                    conn,
                    home,
                    AuthorityKeyRole::DispatchAuthority,
                    UtcTime::now(),
                )?
                .record()
                .clone(),
            };
            Ok(recovery::public_pin(&record))
        }
        Command::Reconcile {
            profile,
            adoption_key,
        } => {
            check(profile.clone())?;
            recovery::reconcile(conn, home, adoption_key.as_str(), &profile, exchange)
        }
        Command::Dispatch {
            profile,
            adoption_key,
            automation_id,
            expected_revision,
        } => {
            check(profile.clone())?;
            let key = adoption_key.as_str();
            // Key creation takes its own transaction. Historical reads never provision
            // a replacement key, even if a signing role has since been revoked.
            // An exact concurrent delivery can publish the attempt and packet
            // between two separate autocommit reads. Classify both in one snapshot.
            let preflight = conn.unchecked_transaction()?;
            let missing = packet(&preflight, key)?.is_none();
            let mut restrictions = None;
            if missing {
                check_unclaimed_key(&preflight, key)?;
                if !cfg!(unix) {
                    return Err(unsupported_host_platform());
                }
                let (definition, _) =
                    definition_at_revision(&preflight, &automation_id, expected_revision)?;
                profile_request(&definition, &profile)?;
                restrictions = definition
                    .authority
                    .as_ref()
                    .and_then(|a| a.psyche_familiar_restrictions.clone());
            }
            preflight.commit()?;
            let mut negotiated = HostNegotiation::default();
            if missing {
                let negotiation = if pair_profile(&profile) {
                    HostOperation::NegotiatePair(&profile)
                } else {
                    HostOperation::Negotiate
                };
                let advertised = exchange(home, &Value::Null, negotiation).map_err(|_| {
                    refused(
                        ErrorCode::CapabilityUnsupported,
                        "Installed Psyche does not support the negotiated profile.",
                    )
                })?;
                if pair_profile(&profile) {
                    // An earlier host advertises nothing and runs both lanes under the host
                    // permit. A version this producer does not know is never guessed at.
                    negotiated.worker_admission =
                        match advertised.get("workerAdmission") {
                            None => false,
                            Some(known) if known == WORKER_ADMISSION => true,
                            Some(_) => return Err(refused(
                                ErrorCode::CapabilityUnsupported,
                                "Installed Psyche advertises an unknown worker admission profile.",
                            )),
                        };
                }
                if let Some(pinned) = catalog(&profile) {
                    // Psyche advertises its owner's enrollment. Coven signs those workers
                    // with exactly the restrictions this definition declares. The host
                    // must support the one catalog this profile pins.
                    let supported = advertised["supportedCatalogs"]
                        .as_array()
                        .is_some_and(|catalogs| catalogs.iter().any(|c| c == pinned.pin()));
                    let catalog = RoleCatalog::parse(&profile, &advertised["workerEnrollment"])
                        .ok()
                        .filter(|_| supported)
                        .ok_or_else(|| {
                            refused(
                                ErrorCode::CapabilityUnsupported,
                                "Installed Psyche has no valid role enrollment for the pinned catalog.",
                            )
                        })?;
                    negotiated.workers = Some(PairEnrollment::RoleCatalog(
                        catalog.declared(restrictions.as_ref()),
                    ));
                } else if pair_profile(&profile) {
                    negotiated.workers = Some(PairEnrollment::TwoLane(
                        Workers::parse(&advertised["workerEnrollment"]).map_err(|_| {
                            refused(
                                ErrorCode::CapabilityUnsupported,
                                "Installed Psyche has no valid two-worker enrollment.",
                            )
                        })?,
                    ));
                } else {
                    negotiated.retention_supported = advertised["operationDescriptors"]
                        .as_array()
                        .is_some_and(|operations| {
                            operations
                                .iter()
                                .any(|operation| operation == Operation::RetentionReport.version())
                        });
                }
                authority_keys::ensure_role_keys(conn, home, UtcTime::now())?;
            }
            let (packet, fresh) = crate::store::durable_transaction(conn, || {
                let found = match packet(conn, key)? {
                    Some(packet) => {
                        check_packet_profile(&packet, &profile)?;
                        if packet["invocation"]["automationId"] != automation_id
                            || packet["invocation"]["automationRevision"] != expected_revision
                        {
                            return Err(refused(
                                ErrorCode::AdoptionReplayMismatch,
                                "Psyche adoption key already identifies another revision.",
                            ));
                        }
                        (packet, false)
                    }
                    None => (
                        reserve(
                            conn,
                            home,
                            key,
                            &automation_id,
                            expected_revision,
                            &profile,
                            &negotiated,
                        )?,
                        true,
                    ),
                };
                Ok(found)
            })?;
            crate::store::durable_barrier(conn)?;
            // Only the process that just created this exact new packet can request a challenge.
            let delivery = Delivery {
                started: std::cell::Cell::new(false),
                lanes: negotiated
                    .worker_admission
                    .then(worker::Sequence::negotiated),
            };
            let operation = if fresh {
                HostOperation::Adopt(conn, &delivery)
            } else {
                HostOperation::Lookup
            };
            let result = match exchange(home, &packet, operation) {
                Ok(result) => result,
                Err(error) => {
                    if fresh && !delivery.started.get() {
                        recovery::record_withholding(conn, &packet)?;
                    }
                    // Only the live, authenticated answer to the one stop this process wrote
                    // confirms it. A replayed lookup, a lost answer or a report for another
                    // worker leaves the stop pending.
                    if let (
                        Some(host::LookupFailure::Terminated(report)),
                        Some(stopped),
                        HostOperation::Adopt(..),
                    ) = (
                        error.downcast_ref::<host::LookupFailure>(),
                        delivery.lanes.as_ref().and_then(worker::Sequence::stopped),
                        operation,
                    ) {
                        if stop::acknowledge_terminated(conn, &packet, &stopped, report)? {
                            return Err(refused(
                                ErrorCode::CancelPending,
                                "Owner stop terminated the running Psyche worker. Replay the stop for its confirmation.",
                            ));
                        }
                    }
                    if error.downcast_ref::<Refused>().is_some() {
                        return Err(error);
                    }
                    return Err(refused(
                        ErrorCode::IllegalTransition,
                        "Psyche execution indeterminate. Reconcile the retained attempt.",
                    ));
                }
            };
            validate_result(&packet, &result)?;
            // Reopen the registration and issuance together after the exchange.
            // A replay can race a restore or a change of signer trust.
            let tx = conn.unchecked_transaction()?;
            ensure_same(&required_packet(&tx, key)?, &packet)?;
            recovery::check_observation(&tx, &packet)?;
            tx.commit()?;
            Ok(json!({"packet":packet,"result":result}))
        }
        Command::ReportLookup {
            profile,
            adoption_key,
            expected_fingerprint,
        } => report::lookup(
            conn,
            home,
            &profile,
            adoption_key.as_str(),
            &expected_fingerprint,
        ),
        Command::Lookup {
            profile,
            adoption_key,
        } => {
            check(profile.clone())?;
            let tx = conn.unchecked_transaction()?;
            let packet = required_packet(&tx, adoption_key.as_str())?;
            check_packet_profile(&packet, &profile)?;
            let receipt = read_receipt(&tx, home, &packet, adoption_key.as_str())?;
            tx.commit()?;
            crate::store::durable_barrier(conn)?;
            Ok(json!({"packet":packet,"receipt":receipt}))
        }
        Command::Settle {
            profile,
            adoption_key,
            result,
        } => {
            check(profile.clone())?;
            let key = adoption_key.as_str();
            let packet = required_packet(conn, key)?;
            check_packet_profile(&packet, &profile)?;
            validate_result(&packet, &result)?;
            if let Some(existing) = read_receipt(conn, home, &packet, key)? {
                ensure_same(&existing["result"], &result)?;
                crate::store::durable_barrier(conn)?;
                return Ok(existing);
            }
            let observed = exchange(home, &packet, HostOperation::Inspect).map_err(|_| {
                refused(
                    ErrorCode::IllegalTransition,
                    "Psyche result is unavailable.",
                )
            })?;
            ensure_same(&result, &observed["result"])?;
            let evidence = crate::store::durable_transaction(conn, || {
                ensure_same(&required_packet(conn, key)?, &packet)?;
                recovery::check_observation(conn, &packet)?;
                if let Some(existing) = read_receipt(conn, home, &packet, key)? {
                    ensure_same(&existing["result"], &result)?;
                    if !observed["receiptId"].is_null() {
                        ensure_same(
                            &existing["baseReceipt"]["receiptId"],
                            &observed["receiptId"],
                        )?;
                    }
                    return Ok(existing);
                }
                if !observed["receiptId"].is_null() {
                    return Err(refused(
                        ErrorCode::IllegalTransition,
                        "Host retains a receipt absent from this producer. Preserve the original.",
                    ));
                }
                settle(
                    conn,
                    home,
                    &packet,
                    &result,
                    key,
                    observed.get("protectedStepDigest"),
                )?;
                read_receipt(conn, home, &packet, key)?.context("receipt not committed")
            })?;
            crate::store::durable_barrier(conn)?;
            Ok(evidence)
        }
    }
}

fn check_mission_receipt(
    attempt_receipt_id: Option<&str>,
    receipt: &Value,
    checked: &Value,
) -> Result<()> {
    let id = &receipt["baseReceipt"]["receiptId"];
    ensure!(
        id.as_str().is_some_and(|id| !id.is_empty())
            && id.as_str() == attempt_receipt_id
            && receipt["result"].is_object()
            && checked["result"] == receipt["result"],
        "mission receipt evidence mismatch"
    );
    // Inspect normalizes a matching result without host verification to an explicit null.
    if checked.get("receiptId") == Some(&Value::Null) {
        return Err(refused(
            ErrorCode::IllegalTransition,
            "The installed Psyche has not yet verified this mission receipt.",
        ));
    }
    ensure!(
        checked.get("receiptId") == Some(id),
        "receipt not verified by pinned host"
    );
    Ok(())
}

/// Select the owner's exact attempt, or the sole settlement of the one-shot retention mission.
struct BoundMissionAttempt {
    key: String,
    id: String,
    occurrence_id: String,
    run_id: String,
    receipt_id: Option<String>,
}

impl BoundMissionAttempt {
    fn checked_packet(
        &self,
        conn: &Connection,
        mission_id: &str,
        principal: &str,
    ) -> Result<Value> {
        let packet = required_packet(conn, &self.key)?;
        let binding = &packet["executionBinding"];
        ensure!(
            binding["base"]["automationId"] == mission_id
                && binding["base"]["attemptId"] == self.id
                && binding["base"]["adoptionKey"] == self.key
                && binding["base"]["occurrenceId"] == self.occurrence_id
                && binding["base"]["runId"] == self.run_id
                && binding["principal"]["principalId"] == principal,
            "mission binding differs"
        );
        Ok(packet)
    }
}

fn bound_mission_attempt(
    conn: &Connection,
    mission_id: &str,
    principal: &str,
    attempt_id: Option<&str>,
) -> Result<Option<BoundMissionAttempt>> {
    Ok(conn
        .query_row(
            "SELECT a.adoption_key, a.id, m.occurrence_id, r.id, r.receipt_id
             FROM automation_missions m
             JOIN automation_attempts a ON a.occurrence_id = m.occurrence_id
             JOIN automation_runs r ON r.id = a.run_id AND r.occurrence_id = m.occurrence_id
                                                   AND r.automation_id = m.automation_id
             WHERE m.mission_id = ?1 AND m.principal_id = ?2 AND m.envelope_id = ?3
               AND (a.id = ?4 OR (?4 IS NULL AND a.attempt_number = 1 AND a.state = 'succeeded'))",
            params![
                mission_id,
                principal,
                Operation::RetentionReport.version(),
                attempt_id
            ],
            |row| {
                Ok(BoundMissionAttempt {
                    key: row.get(0)?,
                    id: row.get(1)?,
                    occurrence_id: row.get(2)?,
                    run_id: row.get(3)?,
                    receipt_id: row.get(4)?,
                })
            },
        )
        .optional()?)
}

pub(super) enum RetainedMissionReport {
    Missing,
    Withheld,
    Verified { receipt_id: String, content: String },
}

/// Reuse the producer's signed receipt and deterministic report check. This opens
/// no host process and is safe inside the caller's existing SQLite snapshot.
pub(super) fn retained_mission_report(
    conn: &Connection,
    mission_id: &str,
    principal: &str,
) -> Result<RetainedMissionReport> {
    let Some(attempt) = bound_mission_attempt(conn, mission_id, principal, None)? else {
        return Ok(RetainedMissionReport::Missing);
    };
    let Some(receipt_id) = attempt.receipt_id.as_deref() else {
        return Ok(RetainedMissionReport::Missing);
    };
    let verified = (|| {
        let home = authority_keys::store_home(conn).context("no persistent controller home")?;
        let packet = attempt.checked_packet(conn, mission_id, principal)?;
        read_receipt(conn, &home, &packet, &attempt.key)
    })();
    let receipt = match verified {
        Ok(Some(receipt)) => receipt,
        Err(error) if error.is::<rusqlite::Error>() => return Err(error),
        // The successful attempt and its receipt were committed together. Later
        // trust loss withholds the artifact without changing that settlement.
        _ => return Ok(RetainedMissionReport::Withheld),
    };
    let content = receipt["result"]["report"].as_str();
    Ok(match content {
        Some(content) if receipt["baseReceipt"]["receiptId"] == receipt_id => {
            RetainedMissionReport::Verified {
                receipt_id: receipt_id.to_owned(),
                content: content.to_owned(),
            }
        }
        _ => RetainedMissionReport::Withheld,
    })
}

fn unsupported_host_platform() -> anyhow::Error {
    refused(
        ErrorCode::CapabilityUnsupported,
        "This platform does not support owner-local Psyche host admission.",
    )
}

#[cfg(not(unix))]
fn authorize_host_entry(_conn: &Connection, _packet: &Value) -> Result<()> {
    Err(unsupported_host_platform())
}

#[cfg(unix)]
fn authorize_host_entry(conn: &Connection, packet: &Value) -> Result<()> {
    let binding = &packet["executionBinding"];
    let decision = binding["threads"]["decisionId"]
        .as_str()
        .context("missing decision")?;
    let now = UtcTime::now();
    let refused_grant = || {
        refused(
            ErrorCode::AuthorityRequired,
            "Current Psyche dispatch authority was withdrawn.",
        )
    };
    let record =
        super::threads_decisions::valid_at(conn, decision, now)?.map_err(|_| refused_grant())?;
    ensure!(
        record.outcome == "permit" && super::threads_decisions::consumed(conn, decision)?,
        "decision unavailable"
    );
    let base = &binding["base"];
    let (pinned,deadline):(String,Option<String>)=conn.query_row(
        "SELECT a.authority_extension_json,r.timeout_at FROM automation_attempts a JOIN automation_runs r ON r.id=a.run_id JOIN automation_occurrences o ON o.id=r.occurrence_id WHERE a.id=?1 AND a.run_id=?2 AND a.occurrence_id=o.id AND a.occurrence_fence_generation=o.attempt AND o.state='running' AND r.status='running' AND r.runtime='psyche' AND a.state='started' AND a.session_id IS NULL AND r.session_id IS NULL",
        params![base["attemptId"].as_str(),base["runId"].as_str()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or_else(refused_grant)?;
    let ext: Value = serde_json::from_str(&pinned)?;
    ensure!(
        &ext["executionBinding"] == binding,
        "pinned binding mismatch"
    );
    let held =
        super::store_gate::Held::new(&pinned, binding, "", &record.decision, &record.request)?;
    super::store_gate::authorized_live_attempt(conn, &held, deadline, now)?
        .map_err(|_| refused_grant())?;
    finite::entry(conn, packet).map_err(|_| refused_grant())?;
    Ok(())
}

/// A nonce reaches this function only from the verified child process. The gate
/// keeps revocation and cancellation serialized with both signing and host entry.
fn host_admission(tx: &Connection, home: &Path, packet: &Value, nonce: &str) -> Result<Value> {
    ensure!(
        nonce.len() == 64
            && nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid host challenge"
    );
    let inv = &packet["invocation"];
    let key = inv["invocationKey"]
        .as_str()
        .context("missing invocation key")?;
    ensure!(
        required_packet(tx, key)? == *packet,
        "unreserved invocation"
    );
    stop::check(tx, packet)?;
    authorize_host_entry(tx, packet)?;
    let now = UtcTime::now();
    let binding = &packet["executionBinding"];
    let until = binding["authorization"]["validUntil"]
        .as_str()
        .context("missing authority deadline")?
        .parse::<UtcTime>()?;
    ensure!(now < until, "authorization window closed");
    recovery::require_original_signer(tx, home, packet)?;
    TrustedAuthority::new(tx, home, now).psyche_host_admission(inv, nonce)
}

fn ensure_same(a: &Value, b: &Value) -> Result<()> {
    if a != b {
        return Err(refused(
            ErrorCode::AdoptionReplayMismatch,
            "Psyche result differs from the retained execution.",
        ));
    }
    Ok(())
}
fn packet(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let stored = stored_packet(conn, key)?;
    if let Some(packet) = &stored {
        checker::verify(conn, key, packet)?;
    }
    Ok(stored)
}

// Callers must verify this packet before use. Only reconciliation may inspect
// unauthenticated metadata, to report a retained ID after signer revocation.
fn stored_packet(conn: &Connection, key: &str) -> Result<Option<Value>> {
    if !schema::installed(conn)? {
        return Ok(None);
    }
    let text: Option<String> = conn
        .query_row(
            "SELECT packet FROM automation_psyche_invocations_v1 WHERE adoption_key=?1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(text.map(|s| serde_json::from_str(&s)).transpose()?)
}
fn required_packet(conn: &Connection, key: &str) -> Result<Value> {
    packet(conn, key)?.ok_or_else(|| refused(ErrorCode::NotFound, "Unknown Psyche invocation."))
}
fn validate_result(packet: &Value, result: &Value) -> Result<()> {
    let r: HostResult = serde_json::from_value(result.clone())?;
    let invocation = &packet["invocation"];
    let request: PsycheRequest = serde_json::from_value(packet["request"].clone())?;
    let text = request
        .text()
        .context("worker result requires a read-only request")?;
    let expected_report = request
        .is_retention()
        .then(|| retention_report(text))
        .transpose()?;
    let output = expected_report.as_deref().unwrap_or(text);
    let expected = format!(
        "sha256:{}",
        super::contract::canonical_json::sha256_hex(output.as_bytes())
    );
    let id = r
        .execution_id
        .strip_prefix("psyche-execution:")
        .unwrap_or_default();
    let versioned = r.outcome.is_some() || r.failed_dependency.is_some();
    let catalogued = r.catalog_digest.is_some() || r.admitted_digest.is_some();
    let correct_profile =
        match (&request, invocation["profile"].as_str()) {
            (PsycheRequest::Pair(pair), Some(ROLE_CATALOG_PROFILE))
                if pair.profile() == ROLE_CATALOG_PROFILE =>
            {
                // The admitted set is recomputed from catalog v1, the signed enrollment and
                // the binding's grant. The result contributes only its entry digests.
                !versioned
                    && RoleCatalog::parse(ROLE_CATALOG_PROFILE, &invocation["workerEnrollment"])?
                        .validates_result(invocation, result, &expected, PAIR_CAPABILITIES)?
            }
            (PsycheRequest::Pair(pair), Some(REVIEW_PROFILE))
                if pair.profile() == REVIEW_PROFILE =>
            {
                // The whole aggregate, including the reviewer's verdict, is recomputed from
                // the signed request, catalog v2 and the signed enrollment. An implementer
                // result with no matching review is never a result.
                RoleCatalog::parse(REVIEW_PROFILE, &invocation["workerEnrollment"])?
                    .validates_review(invocation, pair, result, PAIR_CAPABILITIES)?
            }
            (PsycheRequest::Pair(pair), Some(PAIR_PROFILE)) if pair.profile() == PAIR_PROFILE => {
                let workers = Workers::parse(&invocation["workerEnrollment"])?;
                !versioned
                    && !catalogued
                    && r.workers.is_some()
                    && workers.validates_result(invocation, result, &expected)?
            }
            (PsycheRequest::Pair(pair), Some(OUTCOME_PAIR_PROFILE))
                if pair.profile() == OUTCOME_PAIR_PROFILE =>
            {
                // The whole aggregate, including which lane failed, is recomputed from the
                // signed request. The presented result only contributes its entry digests.
                !catalogued
                    && Workers::parse(&invocation["workerEnrollment"])?
                        .validates_outcome(invocation, pair, result)?
            }
            (PsycheRequest::Digest(_), Some(PROFILE)) => {
                !versioned
                    && !catalogued
                    && r.profile == "psyche.automation.result.v1"
                    && r.workers.is_none()
            }
            _ => false,
        };
    if !correct_profile
        || invocation["producerInstance"] != r.producer_instance
        || invocation["invocationKey"] != r.invocation_key
        || invocation["attemptId"] != r.attempt_id
        || invocation["requestDigest"] != r.request_digest
        || expected_report != r.report
        || expected != r.output_digest
        || id.len() != 26
        || !id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(refused(
            ErrorCode::AdoptionReplayMismatch,
            "Psyche result correlation or digest mismatch.",
        ));
    }
    Ok(())
}

/// Mirror the store-wide uniqueness guard, including a command still awaiting adoption.
fn check_unclaimed_key(conn: &Connection, key: &str) -> Result<()> {
    let taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_attempts WHERE adoption_key=?1)
             OR EXISTS(SELECT 1 FROM automation_command_reservations WHERE adoption_key=?1)
             OR EXISTS(SELECT 1 FROM automation_command_adoptions WHERE adoption_key=?1)",
        [key],
        |row| row.get(0),
    )?;
    let protected = matches!(schema::generation(conn)?,schema::Generation::Protected|schema::Generation::Recoverable) && conn.query_row("SELECT EXISTS (SELECT 1 FROM automation_psyche_protected_requests_v1 WHERE adoption_key=?1)", [key], |r| r.get::<_,bool>(0))?;
    if taken || protected {
        return Err(refused(
            ErrorCode::AdoptionReplayMismatch,
            "Adoption key already belongs to another automation command or attempt.",
        ));
    }
    Ok(())
}

pub(super) fn read_operation_input(
    home: &Path,
    project: &Path,
    scopes: &[Value],
    path: &str,
) -> Result<String> {
    read_checked_operation_input(home, project, scopes, path, None)
}

fn read_checked_operation_input(
    home: &Path,
    project: &Path,
    scopes: &[Value],
    path: &str,
    checked: Option<&std::fs::Metadata>,
) -> Result<String> {
    let protected = scoped_read::protected_paths(home, std::env::home_dir().as_deref(), home);
    let protected = protected.iter().map(|p| p.as_path()).collect::<Vec<_>>();
    let mut reader = ScopedReader::new(
        scopes,
        &[(RootKind::Project, project)],
        &protected,
        scoped_read::ReadPolicy {
            file_bytes: 4096,
            ..R0_READ_POLICY
        },
    )
    .map_err(|_| refused(ErrorCode::AuthorityRequired, "Psyche project read refused."))?;
    if let Some(metadata) = checked {
        reader
            .require_bound_root(RootKind::Project, project, metadata)
            .map_err(|_| {
                refused(
                    ErrorCode::AuthorityRequired,
                    "Disposable project changed before read.",
                )
            })?;
    }
    let input = reader
        .serve(&json!({"operation":"read_file","root":"project","path":path}))
        .map_err(|_| refused(ErrorCode::AuthorityRequired, "Psyche input read refused."))?;
    match input.body {
        Body::File { content } => Ok(content),
        _ => bail!("Psyche requires a complete authorized file"),
    }
}

fn definition_at_revision(
    conn: &Connection,
    id: &str,
    revision: u64,
) -> Result<(RoutineDefinition, String)> {
    let (raw, current, definition_digest): (String, i64, String) = conn
        .query_row(
            "SELECT definition_json,revision,definition_digest FROM automation_definitions
         WHERE id=?1 AND tombstoned_at IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| refused(ErrorCode::NotFound, "No such definition."))?;
    if Some(revision) != u64::try_from(current).ok() {
        return Err(refused(
            ErrorCode::RevisionConflict,
            "Psyche definition revision is stale.",
        ));
    }
    let definition: RoutineDefinition = serde_json::from_str(&raw)?;
    definition
        .validate_durable()
        .map_err(|_| refused(ErrorCode::ValidationFailed, "Invalid stored definition."))?;
    Ok((definition, definition_digest))
}

fn check_packet_profile(packet: &Value, profile: &str) -> Result<()> {
    if packet["invocation"]["profile"] != profile {
        return Err(refused(
            ErrorCode::AdoptionReplayMismatch,
            "Psyche invocation has a different retained profile.",
        ));
    }
    Ok(())
}

fn profile_request<'a>(
    definition: &'a RoutineDefinition,
    profile: &str,
) -> Result<&'a PsycheRequest> {
    let request = definition
        .authority
        .as_ref()
        .and_then(|a| a.psyche_request.as_ref());
    match request {
        Some(request) if request.dispatch_profile() == Some(profile) => Ok(request),
        _ => Err(refused(
            ErrorCode::CapabilityUnsupported,
            "Definition does not support the exact requested Psyche profile.",
        )),
    }
}

#[derive(Default)]
struct HostNegotiation {
    workers: Option<PairEnrollment>,
    retention_supported: bool,
    worker_admission: bool,
}

fn reserve(
    conn: &Connection,
    home: &Path,
    key: &str,
    id: &str,
    revision: u64,
    profile: &str,
    negotiated: &HostNegotiation,
) -> Result<Value> {
    // Repeat under the durable writer lock in case another command won after negotiation.
    check_unclaimed_key(conn, key)?;
    let (definition, definition_digest) = definition_at_revision(conn, id, revision)?;
    let request = profile_request(&definition, profile)?;
    let authority = definition
        .authority
        .as_ref()
        .context("no Psyche authority")?;
    if request.is_retention() && !negotiated.retention_supported {
        return Err(refused(
            ErrorCode::CapabilityUnsupported,
            "Host did not advertise retention-report.1.",
        ));
    }
    let now = UtcTime::now();
    let mission: Option<(String, String)> = conn
        .query_row(
            "SELECT occurrence_id,envelope_id FROM automation_missions WHERE automation_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let occurrence = match &mission {
        Some((occurrence, envelope)) => {
            ensure!(
                request.is_retention()
                    && envelope == Operation::RetentionReport.version()
                    && key == format!("psyche:{id}"),
                "mission binding differs"
            );
            let available: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM automation_occurrences o WHERE o.id=?1 AND o.automation_id=?2 AND o.state='claimed' AND NOT EXISTS(SELECT 1 FROM automation_runs r WHERE r.occurrence_id=o.id))",params![occurrence,id],|r|r.get(0))?;
            ensure!(available, "mission occurrence unavailable");
            occurrence.clone()
        }
        None => format!("occurrence-{}", Uuid::new_v4().simple()),
    };
    let run = format!("run-{}", Uuid::new_v4().simple());
    let attempt = format!("attempt-{run}-1");
    if mission.is_none()
        && !occurrences::insert_claimed_occurrence(conn, &occurrence, id, "psyche", 5, now)
            .map_err(|e| anyhow!(e))?
    {
        return Err(refused(
            ErrorCode::OverlapForbidden,
            "Psyche occurrence unavailable or already running.",
        ));
    }
    runs::record_run_start(
        conn,
        &run,
        runs::RunStart {
            automation_id: id,
            occurrence_id: Some(&occurrence),
            authority_profile: Some(AUTHORITY_PROFILE),
            session_id: None,
            familiar_id: definition.familiar_id.as_deref(),
            runtime: RUNTIME,
            timeout_at: now
                + jiff::SignedDuration::from_mins(i64::from(definition.timeout_minutes)),
        },
        now,
    )?;
    let fence: i64 = conn.query_row(
        "SELECT attempt FROM automation_occurrences WHERE id=?1 AND state='claimed'",
        [&occurrence],
        |r| r.get(0),
    )?;
    conn.execute(
        "INSERT INTO automation_attempts
         (id, run_id, occurrence_id, attempt_number, adoption_key, occurrence_fence_generation,
          state, retry_classification, not_before, opened_at)
         VALUES (?1,?2,?3,1,?4,?5,'adopted','initial',?6,?6)",
        params![attempt, run, occurrence, key, fence, now.millis_z()],
    )?;
    let adapter =
        TrustedAuthority::new(conn, home, now).with_psyche_workers(negotiated.workers.as_ref());
    let extensions = adapter
        .resolve(&AutomationAuthorityRequest {
            automation_id: id.to_owned(),
            automation_revision: revision,
            definition_digest,
            occurrence_id: occurrence.clone(),
            occurrence_key: format!("{id}@manual-{key}"),
            occurrence_fence_generation: u64::try_from(fence)?,
            run_id: run,
            attempt_id: attempt.clone(),
            attempt_number: 1,
            adoption_key: key.to_owned(),
            runtime_id: RUNTIME.to_owned(),
        })
        .map_err(|_| {
            refused(
                ErrorCode::AuthorityRequired,
                "Current Psyche dispatch authority refused.",
            )
        })?;
    let disposition = validate_authority_profile(
        &extensions,
        AuthorityConsumerClass::RuntimeAuthorityV1,
        &[BASE_PROFILE, AUTHORITY_PROFILE],
        &[RUNTIME_AUTHORITY_CAPABILITY],
        AuthorityValidationPhase::PreDispatch,
        Some(&adapter),
    )?;
    let AuthorityProfileDisposition::Validated(extension) = disposition else {
        bail!("unverified binding")
    };
    let binding = serde_json::to_value(&extension.execution_binding)?;
    let (request, sample) = report::read(home, &definition, request, negotiated.worker_admission)?;
    let invocation = adapter.psyche_invocation(&binding, &request)?;
    let packet = json!({"invocation":invocation,"executionBinding":binding,"request":request});
    let promoted=conn.execute(
        "UPDATE automation_attempts SET state='started',dispatch_generation=1,authority_extension_json=?2
         WHERE id=?1 AND state='adopted'",params![attempt,serde_json::to_string(extension.as_ref())?],
    )?;
    ensure!(promoted == 1, "attempt was not adopted");
    ensure!(
        occurrences::mark_occurrence_running(conn, &occurrence, now).map_err(|e| anyhow!(e))?,
        "occurrence not claimed"
    );
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO automation_psyche_invocations_v1(adoption_key,attempt_id,packet) VALUES(?1,?2,?3)",
        params![key,attempt,serde_json::to_string(&packet)?],
    )?;
    if let Some(pin) = &authority.psyche_finite_outcome {
        finite::reserve_check(conn, pin, &packet, &adapter, sample.as_ref()).map_err(|_| {
            refused(
                ErrorCode::AuthorityRequired,
                "No current finite check allowance for this definition.",
            )
        })?;
    }
    // Reopen the registration and any signed source evidence before the writer commits.
    checker::verify(conn, key, &packet)?;
    conn.execute(
        "INSERT INTO automation_psyche_admission_v2(adoption_key,stage) VALUES(?1,'prepared')",
        [key],
    )?;
    Ok(packet)
}

/// The step and reason of the terminal failure this packet's validated result is, if
/// any: the verifier's expectation mismatch or the reviewer's rejection.
fn settles_failed(packet: &Value) -> Result<Option<(&'static str, &'static str)>> {
    Ok(
        match serde_json::from_value::<PsycheRequest>(packet["request"].clone())? {
            PsycheRequest::Pair(pair) => pair.failure(),
            _ => None,
        },
    )
}

fn settle(
    conn: &Connection,
    home: &Path,
    packet: &Value,
    result: &Value,
    key: &str,
    protected_digest: Option<&Value>,
) -> Result<()> {
    let closure = protected::allow_settlement(conn, home, key, protected_digest)?;
    recovery::require_original_signer(conn, home, packet)?;
    let binding: AutomationExecutionBinding =
        serde_json::from_value(packet["executionBinding"].clone())?;
    let run = binding.base.run_id.as_str();
    let attempt = binding.base.attempt_id.as_str();
    let occurrence = binding.base.occurrence_id.as_str();
    let now = UtcTime::now();
    let familiar:String=conn.query_row("SELECT familiar_id FROM automation_runs WHERE id=?1 AND status='running' AND runtime='psyche'",[run],|r|r.get(0))?;
    // The caller validated the result against the signed packet, so the terminal state
    // follows from the signed request alone. A failed attempt is never retried: every
    // Psyche definition is limited to one attempt, and this settlement is terminal.
    let failure = settles_failed(packet)?;
    let failed = failure.is_some();
    let terminal = if failed { "failed" } else { "succeeded" };
    ensure!(conn.execute("UPDATE automation_attempts SET state=?4,settled_at=?2 WHERE id=?1 AND state='started' AND adoption_key=?3",params![attempt,now.millis_z(),key,terminal])?==1,"attempt not live");
    ensure!(
        occurrences::settle_occurrence(
            conn,
            occurrence,
            terminal,
            failed.then_some("authenticated worker outcome reports failure"),
            now
        )
        .map_err(|e| anyhow!(e))?,
        "occurrence not live"
    );
    ensure!(
        runs::record_run_finish(
            conn,
            run,
            runs::RunFinish {
                status: terminal,
                exit_code: None,
                session_id: None,
                log_json: None,
                output_commit: None
            },
            now
        )?,
        "run not live"
    );
    let id = format!("receipt-{}", Uuid::new_v4().simple());
    let receipt = receipts::build_psyche_receipt(&id, &binding, &familiar, now, result, failure)?;
    let adapter = TrustedAuthority::new(conn, home, now);
    let sidecar = adapter.produce_terminal_evidence(&AutomationTerminalAuthorityRequest {
        execution_binding: &binding,
        receipt: &receipt,
    })?;
    let head = super::contract::events::stream_head(conn, "run", run)?;
    let sequence = head
        .map(|v| v.checked_add(1).context("sequence overflow"))
        .transpose()?
        .unwrap_or(0);
    let event = receipts::build_receipt_recorded_event(
        &format!("evt{}", Uuid::new_v4().simple()),
        &receipt,
        sequence,
    )?;
    receipts::commit_authorized_receipt(conn, &receipt, &event, &sidecar, &adapter)?;
    let stored_result = if let Some(closure) = closure {
        let retained = receipts::read_authorized_receipt(conn, &id, &adapter)?
            .context("authorized receipt missing")?;
        let base = json!({"packet":packet,"result":result,"baseReceipt":retained.receipt,"receiptEvidence":retained.authority.receipt_evidence});
        protected::closure::attach(conn, home, key, &base, &closure, now)?;
        json!({"result":result,"protectedClosureDigest":digest(&closure)?})
    } else {
        result.clone()
    };
    conn.execute(
        "INSERT INTO automation_psyche_results_v1(adoption_key,receipt_id,result) VALUES(?1,?2,?3)",
        params![key, id, serde_json::to_string(&stored_result)?],
    )?;
    Ok(())
}

fn read_receipt(
    conn: &Connection,
    home: &Path,
    packet: &Value,
    key: &str,
) -> Result<Option<Value>> {
    let record: Option<(String, String)> = conn
        .query_row(
            "SELECT receipt_id,result FROM automation_psyche_results_v1 WHERE adoption_key=?1",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, result)) = record else {
        return Ok(None);
    };
    if packet["invocation"]["profile"] == OUTCOME_PAIR_PROFILE {
        recovery::check_observation(conn, packet)?;
    }
    let unavailable = || {
        refused(ErrorCode::AuthorityRequired, "Original receipt signer is untrusted. Preserve the retained receipt and inspect its historical pin.")
    };
    let record = recovery::named_record(
        conn,
        packet["invocation"]["authentication"]["keyId"]
            .as_str()
            .context("missing receipt signer")?,
    )
    .map_err(|_| unavailable())?;
    if record.revoked_at.is_some() {
        return Err(unavailable());
    }
    let retained = receipts::read_authorized_receipt(
        conn,
        &id,
        &TrustedAuthority::new(conn, home, UtcTime::now()),
    )?
    .context("authorized receipt missing")?;
    let produced = retained.receipt.produced_at.as_str().parse::<UtcTime>()?;
    if produced < record.valid_from || record.valid_until.is_some_and(|end| produced >= end) {
        return Err(unavailable());
    }
    let stored: Value = serde_json::from_str(&result)?;
    let commitment = stored.get("protectedClosureDigest");
    let result = if commitment.is_some() {
        ensure!(
            stored.as_object().is_some_and(|o| o.len() == 2),
            "invalid protected result"
        );
        &stored["result"]
    } else {
        &stored
    };
    validate_result(packet, result)?;
    let result_digest = super::contract::canonical_json::sha256_digest(result)?;
    ensure!(
        serde_json::to_value(&retained.authority.execution_binding)? == packet["executionBinding"]
            && retained
                .receipt
                .result_digest
                .as_ref()
                .is_some_and(|d| d.value.as_str() == result_digest),
        "receipt binding mismatch"
    );
    let mut base = json!({"packet":packet,"result":result,"baseReceipt":retained.receipt,"receiptEvidence":retained.authority.receipt_evidence});
    protected::closure::restore_receipt(conn, home, key, &mut base)?;
    ensure!(
        base.get("protectedClosure").map(|e| &e["closureDigest"]) == commitment,
        "incomplete protected terminal evidence"
    );
    Ok(Some(base))
}

#[cfg(test)]
mod tests;

//! The trusted Runtime Authority adapter (coven#857, slice 6).
//!
//! It composes slices 1–5 into the `AutomationDispatchAuthority` the runner
//! consults for a routine that declares authority, or for a mission. For one
//! attempt, inside the runner's launch transaction, it:
//!
//! 1. checks the owner grant, with a fresh nonce and validity window: the
//!    owner activation of the current revision (slice 2), or a mission's
//!    submit, its one-run grant, which also bounds the window by the
//!    mission's `validUntil`. A mission is an R0 `analysis.read` of the
//!    scopes its submit named, and runs only the familiar revision it named;
//! 2. picks the runtime envelope that enforces the declared grant, refusing a
//!    grant no envelope enforces;
//! 3. issues a familiar embodiment binding from the ledger (slice 3);
//! 4. decides the attempt's Threads request under a policy snapshot whose
//!    recurring grant is the owner activation, then verifies the dispatch
//!    bundle against a consumption snapshot and consumes the decision
//!    (slice 4);
//! 5. composes the `AutomationExecutionBinding`, pinning the envelope's
//!    descriptor digest for the terminal observer (slice 5), and signs it
//!    with the `dispatch-authority` key.
//!
//! The producers only load keys, because the key store needs transactions
//! of its own to create them: dispatch calls
//! [`authority_keys::ensure_role_keys`] before the launch transaction opens.
//! Only a `permit` dispatches. Approvals are slice 7.

use crate::timestamp::Rfc3339;
use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use coven_threads_core::automation_authority::{canonical_digest, verify_dispatch, Domain};
use rusqlite::Connection;
use serde_json::{json, Value};

use super::authority_keys::{self, AuthorityKeyRole, PRODUCER_COMPONENT, PRODUCER_INSTANCE_ID};
use super::contract::authority::{
    AuthorityEvidenceVerifier, AuthorityProfileError, AuthorityProfileErrorCode,
    AuthorityValidationPhase, AutomationAuthorityExtension, AUTHORITY_EXTENSION_KEY,
    AUTHORITY_PROFILE, BINDING_DOMAIN, RECEIPT_DOMAIN,
};
use super::contract::canonical_json::{canonicalize, sha256_hex};
use super::contract::types::ExtensionBag;
use super::definition::{RoutineAuthority, RoutineDefinition, RoutineRiskClass};
use super::ed25519_trust::authenticate_authority_extension;
use super::missions;
use super::owner_grants::{self, OwnerAuthorization, OwnerAuthorizationRefusal};
use super::runner::{
    AutomationAuthorityRequest, AutomationDispatchAuthority, AutomationTerminalAuthorityRequest,
};
use super::runtime_envelope::{self, RuntimeEnvelope};
use super::scoped_read::scope::{Grants, RootKind};
use super::threads_decisions::{self, Ed25519, ThreadsDecision};
use crate::familiar_issuer::{self, BindingPurpose, BindingRequest, IssueRefusal, TargetType};

/// How long an attempt's authorization stays valid.
const VALIDITY: TimeDelta = TimeDelta::minutes(5);
pub(crate) const PROJECT_RECOVERY: &str = "ProjectMismatch: enroll the intended checkout, then revise or reactivate the routine as its owner to issue a fresh grant for this enrollment";
pub(crate) const MISSION_PROJECT_RECOVERY: &str = "ProjectMismatch: enroll the intended checkout, then submit the mission again to issue a fresh grant for this enrollment";
/// `detail`, when it is one of the fixed recovery instructions. They name
/// no path, so they alone may be stored or returned with a refusal.
pub(crate) fn project_recovery(detail: &str) -> Option<&'static str> {
    [
        PROJECT_RECOVERY,
        MISSION_PROJECT_RECOVERY,
        LEGACY_PROJECT_RECOVERY,
    ]
    .into_iter()
    .find(|known| *known == detail)
}

pub(crate) const LEGACY_PROJECT_RECOVERY: &str = "ProjectMismatch: this legacy path-derived binding predates checkout enrollment; enroll the checkout and revise or reactivate the routine to issue a fresh grant";

const POLICY_ID: &str = "coven-runtime-authority-policy:v1";
const MANIFEST_ID: &str = "coven-protected-surfaces:v1";
const PROFILE_VERSION: &str = "1.0.0";

/// The policy the daemon decides under: the #857 defaults, as decided on
/// 2026-10-04. Its digest is what decisions and bindings name.
fn policy_descriptor() -> Value {
    json!({
        "profile": "coven.runtime-authority.policy.v1",
        "unattendedRiskClasses": ["R0", "R1"],
        "recurringGrant": "owner-activation-of-the-current-revision",
        "importedRoutines": "per-run-approval",
        "launches": "only-what-a-runtime-envelope-enforces",
    })
}

/// The protected surfaces a v1 envelope may write: none. Every v1 envelope is
/// read-only.
fn manifest_descriptor() -> Value {
    json!({ "profile": "coven.protected-surfaces.v1", "writableSurfaces": [] })
}

fn descriptor_digest(descriptor: &Value) -> String {
    sha256_hex(&canonicalize(descriptor).expect("a constant descriptor is I-JSON"))
}

/// The adapter for one dispatch, deciding at `now` with `conn`, the
/// connection whose launch transaction is open.
pub(crate) struct TrustedAuthority<'a> {
    conn: &'a Connection,
    coven_home: &'a Path,
    now: DateTime<Utc>,
    psyche_workers: Option<&'a super::contract::psyche::PairEnrollment>,
}

impl<'a> TrustedAuthority<'a> {
    pub(crate) fn new(conn: &'a Connection, coven_home: &'a Path, now: DateTime<Utc>) -> Self {
        let now = now
            .duration_trunc(TimeDelta::milliseconds(1))
            .unwrap_or(now);
        Self {
            conn,
            coven_home,
            now,
            psyche_workers: None,
        }
    }

    pub(super) fn with_psyche_workers(
        mut self,
        workers: Option<&'a super::contract::psyche::PairEnrollment>,
    ) -> Self {
        self.psyche_workers = workers;
        self
    }

    fn compose(
        &self,
        request: &AutomationAuthorityRequest,
    ) -> Result<std::result::Result<Value, AuthorityProfileError>> {
        let refuse = |code, message: String| Ok(Err(AuthorityProfileError::new(code, message)));
        threads_decisions::ensure_threads_decisions_schema(self.conn)?;
        let Some(definition) = current_definition(self.conn, &request.automation_id)? else {
            return refuse(
                AuthorityProfileErrorCode::DefinitionMismatch,
                format!("no routine `{}`", request.automation_id),
            );
        };
        // A mission's internal definition declares nothing: its submit is
        // the one-run owner grant, and its scopes come from the mission row
        // the submit's request digest binds, never from a stored definition.
        let mission = missions::dispatch_grant(self.conn, &request.automation_id)?;
        let mission_authority = mission.as_ref().map(missions::DispatchGrant::authority);
        let Some(authority) = mission_authority.as_ref().or(definition.authority.as_ref()) else {
            return refuse(
                AuthorityProfileErrorCode::DefinitionMismatch,
                format!("routine `{}` declares no authority", definition.id),
            );
        };
        let Some(familiar_id) = definition.familiar_id.as_deref() else {
            return refuse(
                AuthorityProfileErrorCode::FamiliarMismatch,
                format!("routine `{}` names no familiar", definition.id),
            );
        };
        let Some(cwd) = definition.cwd.as_deref() else {
            return refuse(
                AuthorityProfileErrorCode::DefinitionMismatch,
                format!("routine `{}` has no working directory", definition.id),
            );
        };

        // 1. The owner grant, fresh for this attempt. A mission's lasts only
        // until its `validUntil`, and only while its definition is the one the
        // submit recorded.
        let scheduled = match &mission {
            Some(mission) => {
                if missions::grant_stands_if_mission(
                    self.conn,
                    &request.automation_id,
                    request.automation_revision,
                )? != Some(true)
                {
                    return refuse(
                        AuthorityProfileErrorCode::DefinitionMismatch,
                        "the mission's definition is not the one its submit recorded".to_owned(),
                    );
                }
                match owner_grants::one_run_authorization(
                    mission.owner_grant(&request.automation_id, request.automation_revision),
                    missions::MISSION_DISPATCH_OPERATION,
                    self.now,
                    VALIDITY,
                    mission.valid_until,
                )? {
                    Some(owner) => Ok(owner),
                    None => {
                        return refuse(
                            AuthorityProfileErrorCode::Stale,
                            "the mission's validUntil has passed".to_owned(),
                        )
                    }
                }
            }
            None => owner_grants::authorize_scheduled_dispatch(
                self.conn,
                &request.automation_id,
                request.automation_revision,
                self.now,
                VALIDITY,
            )?,
        };
        let owner = match scheduled {
            Ok(owner) => owner,
            Err(OwnerAuthorizationRefusal::NoGrant { .. }) => {
                return refuse(
                    AuthorityProfileErrorCode::ApprovalRequired,
                    "no owner command activated this revision".to_owned(),
                )
            }
            Err(refusal) => {
                return refuse(
                    AuthorityProfileErrorCode::DefinitionMismatch,
                    format!("the revision is not current and active: {refusal:?}"),
                )
            }
        };

        // 2. The envelope that enforces the declared grant: the scoped read
        // envelope, whose only file tools are the daemon's scoped read
        // service, and only for scopes that service can enforce as written.
        let envelope =
            match AuthorityEnvelope::for_definition(&definition, authority, self.psyche_workers) {
                Ok(envelope) => envelope,
                Err(reason) => return refuse(AuthorityProfileErrorCode::RuntimeDowngrade, reason),
            };

        // An owner approval belongs to the checkout enrolled when the owner
        // activated this revision or submitted this mission. Registration or
        // relocation after that action cannot mint fresh authority from the
        // old approval.
        let Some(checkout) =
            owner_grants::granted_checkout(self.conn, &owner.grant, Path::new(cwd))?
        else {
            let recovery = if mission.is_some() {
                MISSION_PROJECT_RECOVERY
            } else {
                PROJECT_RECOVERY
            };
            return refuse(
                AuthorityProfileErrorCode::BindingMismatch,
                recovery.to_owned(),
            );
        };

        // 3. The familiar embodiment binding. The contract's opaque ids carry a
        // namespace, which Coven's attempt ids do not.
        let target_id = format!("coven-attempt:{}", request.attempt_id);
        let issued = match familiar_issuer::issue_in(
            self.conn,
            self.coven_home,
            &BindingRequest {
                familiar_id,
                purpose: BindingPurpose::Dispatch,
                target_type: TargetType::AutomationAttempt,
                target_id: &target_id,
                principal_id: &owner.principal_id,
            },
            self.now,
        )? {
            Ok(issued) => issued,
            Err(IssueRefusal::NotRegistered) => {
                return refuse(
                    AuthorityProfileErrorCode::FamiliarMismatch,
                    format!("familiar `{familiar_id}` is not registered"),
                )
            }
            Err(IssueRefusal::NotActive { .. }) => {
                return refuse(
                    AuthorityProfileErrorCode::FamiliarStatusInvalid,
                    format!("familiar `{familiar_id}` has no active revision"),
                )
            }
            Err(IssueRefusal::DeclarationsChanged { .. }) => {
                return refuse(
                    AuthorityProfileErrorCode::FamiliarStale,
                    format!("familiar `{familiar_id}` has unadopted declaration changes"),
                )
            }
        };
        // A mission runs the exact revision its submit named, never a
        // successor the ledger has since made current.
        if let Some(mission) = &mission {
            if issued.authority.familiar_root_id.as_str() != mission.familiar_root_id
                || issued.authority.identity_revision_id.as_str() != mission.familiar_revision_id
            {
                return refuse(
                    AuthorityProfileErrorCode::FamiliarStale,
                    "the mission's familiar revision is no longer the root's active head"
                        .to_owned(),
                );
            }
        }

        // 4. The Threads decision, its dispatch verification and consumption.
        let inputs = RequestInputs {
            request,
            authority,
            owner: &owner,
            envelope: &envelope,
            familiar_root_id: issued.authority.familiar_root_id.as_str(),
            embodiment_digest: &format!("sha256:{}", issued.binding_digest),
            definition_digest: &format!("sha256:{}", request.definition_digest),
            project_id: &checkout.project_id,
            workspace_id: &checkout.workspace_id,
            one_run: mission.is_some(),
        };
        let draft = inputs.request_draft(&self.timestamp(owner.issued_at));
        let policy = inputs.policy_snapshot(self.conn, &self.timestamp(self.now))?;
        let decided = match threads_decisions::decide_in(
            self.conn,
            self.coven_home,
            &draft,
            &policy,
            self.now,
        )? {
            Ok(decided) => decided,
            Err(threads_decisions::DecisionRefusal::Replayed) => {
                return refuse(
                    AuthorityProfileErrorCode::Replayed,
                    "the attempt's request was already decided".to_owned(),
                )
            }
            Err(refusal) => {
                return refuse(
                    AuthorityProfileErrorCode::PolicyStale,
                    format!("the automation-authority profile refused the request: {refusal:?}"),
                )
            }
        };
        let Some(decision) = decided.binding()? else {
            return refuse(
                AuthorityProfileErrorCode::CapabilityEscalation,
                format!("the decision is `{}`", decided.outcome),
            );
        };
        if decided.outcome != "permit" {
            return refuse(
                AuthorityProfileErrorCode::ApprovalRequired,
                "the decision requires approval, which slice 7 brings".to_owned(),
            );
        }
        let snapshot = threads_decisions::consumption_snapshot_in(
            self.conn,
            self.coven_home,
            &decided,
            self.now,
        )?;
        let bundle = json!({
            "request": decided.request,
            "decision": decided.decision,
            "approval": null,
            "approval_authorization_request": null,
            "approval_authorization_decision": null,
            "lifecycle_events": [],
            "consumption_snapshot": snapshot,
            "snapshot": inputs.dispatch_snapshot(&decided, &snapshot),
        });
        let keyring = threads_decisions::keyring_at(self.conn, &owner.principal_id, self.now)?;
        if let Err(error) = verify_dispatch(&bundle, &keyring, &Ed25519) {
            return refuse(
                AuthorityProfileErrorCode::DispatchConsumptionMismatch,
                format!("the dispatch bundle failed verification: {error}"),
            );
        }
        if threads_decisions::consume_in(self.conn, &decided, self.now)?.is_err() {
            return refuse(
                AuthorityProfileErrorCode::Replayed,
                "the decision was already consumed".to_owned(),
            );
        }

        // 5. The execution binding.
        let snapshot_digest = canonical_digest(&snapshot, Domain::ConsumptionSnapshot.as_str())
            .context("a consumption snapshot has a digest")?;
        let mut binding = json!({
            "profile": AUTHORITY_PROFILE,
            "kind": "AutomationExecutionBinding",
            "bindingId": format!("binding:{}", request.attempt_id),
            "base": {
                "automationId": request.automation_id,
                "automationRevision": request.automation_revision,
                "definitionDigest": digest_value(&request.definition_digest),
                "occurrenceId": request.occurrence_id,
                "occurrenceKey": request.occurrence_key,
                "occurrenceFenceGeneration": request.occurrence_fence_generation,
                "runId": request.run_id,
                "attemptId": request.attempt_id,
                "attemptNumber": request.attempt_number,
                "adoptionKey": request.adoption_key,
            },
            "principal": {
                "principalId": owner.principal_id,
                "authorizationProofRef": inputs.proof_ref(),
                "authenticationState": "authenticated",
            },
            "authorization": {
                "operation": owner.operation,
                "requestId": decided.request["request_id"],
                "requestDigest": digest_value(unprefixed(&decided.request_digest)?),
                "decisionId": decided.decision["decision_id"],
                "decisionDigest": digest_value(unprefixed(&decided.decision_digest)?),
                "nonce": owner.nonce,
                "issuedAt": self.timestamp(owner.issued_at),
                "validFrom": self.timestamp(owner.issued_at),
                "validUntil": self.timestamp(owner.valid_until),
                "replayState": "fresh",
                "consumptionSnapshotId": snapshot["snapshot_id"],
                "consumptionSnapshotDigest": digest_value(&snapshot_digest),
                "consumptionStoreRevision": snapshot["store_revision"],
                "outcome": "permit",
            },
            "familiar": issued.authority,
            "contextProjection": {
                "projectId": inputs.project_id,
                "workspaceId": inputs.workspace_id,
                "contextProjectionIds": [],
                "memoryProjectionIds": [],
            },
            "threads": decision.threads,
            "capabilities": decision.capabilities,
            "approval": {
                "requirement": "not_required",
                "evidence": null,
                "scopeDigest": null,
                "expiresAt": null,
                "use": null,
                "consumption": { "state": "not_required" },
            },
            "risk": {
                "riskClass": decision.risk_class,
                "sideEffectClass": envelope.side_effect,
            },
            "runtime": {
                "runtimeId": definition.runtime,
                "descriptorVersion": envelope.descriptor_version,
                "descriptorDigest": digest_value(&envelope.digest),
                "capabilities": envelope.capabilities,
                "selectionRationale": "exact_requirement_match",
            },
            "versions": {
                "baseProfile": "coven.automations.v1",
                "authorityProfile": AUTHORITY_PROFILE,
                "familiarProfile": "familiar.embodiment_binding.v1",
                "threadsProfile": "automation-authority/1.0.0",
                "policyVersion": POLICY_ID,
                "policyDigest": digest_value(&descriptor_digest(&policy_descriptor())),
            },
            "decisionTimestamp": self.timestamp(self.now),
            "producer": producer(),
            "privacy": {
                "classification": "operational",
                "retention": "authority_evidence_90d",
                "redactionStatus": "not_required",
                "sensitiveMaterialIncluded": false,
            },
        });
        self.seal(&mut binding, BINDING_DOMAIN)?;
        Ok(Ok(binding))
    }

    /// Prepare a separately scoped owner request. It produces no execution binding.
    pub(super) fn protected_decision(
        &self,
        definition: &RoutineDefinition,
        request: &AutomationAuthorityRequest,
        parent: Option<&Value>,
    ) -> Result<ThreadsDecision> {
        use super::contract::psyche::{marker_scope, PsycheRequest};
        let authority = definition
            .authority
            .as_ref()
            .context("missing marker authority")?;
        let Some(PsycheRequest::Protected(marker)) = authority.psyche_request.as_ref() else {
            anyhow::bail!("missing protected request");
        };
        let profile = marker.profile();
        let owner = owner_grants::authorize_scheduled_dispatch(
            self.conn,
            &definition.id,
            request.automation_revision,
            self.now,
            VALIDITY,
        )?
        .map_err(|_| anyhow::anyhow!("no current owner activation"))?;
        anyhow::ensure!(
            parent.is_none_or(|b| b["principal"]["principalId"] == owner.principal_id)
                && authority.scopes == [marker_scope(&owner.principal_id, &definition.id)],
            "marker scope differs from owner"
        );
        let familiar = definition
            .familiar_id
            .as_deref()
            .context("missing familiar")?;
        let (root_id, embodiment_digest) = if let Some(binding) = parent {
            let familiar = &binding["familiar"];
            (
                familiar["familiarRootId"]
                    .as_str()
                    .context("missing original familiar")?
                    .to_owned(),
                familiar["embodimentDigest"]["value"]
                    .as_str()
                    .context("missing original embodiment")?
                    .to_owned(),
            )
        } else {
            let evidence = familiar_issuer::issue_in(
                self.conn,
                self.coven_home,
                &BindingRequest {
                    familiar_id: familiar,
                    purpose: BindingPurpose::HistoricalVerification,
                    target_type: TargetType::AutomationAttempt,
                    target_id: &format!("proposal:{}", request.adoption_key),
                    principal_id: &owner.principal_id,
                },
                self.now,
            )?
            .map_err(|_| anyhow::anyhow!("no current historical identity"))?;
            (
                evidence.authority.familiar_root_id.as_str().to_owned(),
                evidence.binding_digest,
            )
        };
        let cwd = definition.cwd.as_deref().context("missing project")?;
        // A protected request is decided for the checkout its routine
        // activation was made for, as a dispatch is.
        let checkout = owner_grants::granted_checkout(self.conn, &owner.grant, Path::new(cwd))?
            .context(PROJECT_RECOVERY)?;
        let envelope = AuthorityEnvelope {
            descriptor_version: profile,
            digest: descriptor_digest(
                &json!({"profile":profile,"operation":"record-fixture-marker","capability":"state.mutate"}),
            ),
            capabilities: &["state.mutate"],
            side_effect: json!("fixture_evidence"),
        };
        let inputs = RequestInputs {
            // A protected request uses its registered routine activation. The
            // operator's marker consent is single-use independently of that grant.
            one_run: false,
            request,
            authority,
            owner: &owner,
            envelope: &envelope,
            familiar_root_id: &root_id,
            embodiment_digest: &format!("sha256:{embodiment_digest}"),
            definition_digest: &format!("sha256:{}", request.definition_digest),
            project_id: &checkout.project_id,
            workspace_id: &checkout.workspace_id,
        };
        let mut draft = inputs.request_draft(&self.timestamp(owner.issued_at));
        // Distinct requests may target the same original pair attempt.
        draft["request_id"] = json!(format!("protected-request:{}", request.adoption_key));
        let mut policy = inputs.policy_snapshot(self.conn, &self.timestamp(self.now))?;
        let manifest = descriptor_digest(
            &json!({"profile":profile,"writableSurfaces":["owner_fixture_evidence_marker"]}),
        );
        for object in [&mut draft["versions"], &mut policy] {
            object["manifest"] = json!(profile);
            object["manifest_digest"] = json!(format!("sha256:{manifest}"));
        }
        threads_decisions::decide_in(self.conn, self.coven_home, &draft, &policy, self.now)?
            .map_err(|err| anyhow::anyhow!("protected request refused: {err:?}"))
    }

    /// Only caller is the bridge after its transaction pins this binding and definition request.
    pub(super) fn psyche_invocation(
        &self,
        binding: &Value,
        request: &super::contract::psyche::PsycheRequest,
    ) -> Result<Value> {
        let base = &binding["base"];
        let profile = request
            .dispatch_profile()
            .context("protected steps require their own owner approval protocol")?;
        let mut invocation = json!({
            "profile": profile, "audience":"psyche.automation.v1",
            "producerInstance":binding["producer"]["instanceId"], "invocationKey":base["adoptionKey"],
            "bindingDigest":format!("sha256:{}", binding["integrity"]["value"].as_str().context("binding digest")?),
            "requestDigest":super::contract::psyche::digest(&serde_json::to_value(request)?)?,
        });
        if let Some(workers) = self.psyche_workers {
            invocation["workerEnrollment"] = workers.signed();
        }
        for field in [
            "automationId",
            "automationRevision",
            "definitionDigest",
            "occurrenceId",
            "occurrenceFenceGeneration",
            "runId",
            "attemptId",
            "attemptNumber",
        ] {
            invocation[field] = base[field].clone();
        }
        self.seal(&mut invocation, b"opencoven:coven-psyche-invocation:v1")?;
        Ok(invocation)
    }

    /// Response to a live challenge from the verified local Psyche process.
    pub(super) fn psyche_host_admission(&self, invocation: &Value, nonce: &str) -> Result<Value> {
        let mut permit = json!({
            "profile":super::contract::psyche::HOST_ADMISSION,
            "audience":"psyche.automation.v1",
            "producerInstance":invocation["producerInstance"],
            "invocationKey":invocation["invocationKey"],
            "attemptId":invocation["attemptId"],
            "requestDigest":invocation["requestDigest"],
            "bindingDigest":invocation["bindingDigest"],
            "invocationDigest":format!("sha256:{}",invocation["integrity"]["value"].as_str().context("invocation digest")?),
            "nonce":nonce,"issuedAt":self.timestamp(self.now),
        });
        self.seal(&mut permit, b"opencoven:coven-psyche-host-admission:v1")?;
        Ok(permit)
    }

    /// Response to a live challenge for one worker assignment of an admitted execution.
    /// It names the exact assignment and admits no other lane.
    pub(super) fn psyche_worker_admission(
        &self,
        invocation: &Value,
        nonce: &str,
        execution: &str,
        role: &str,
        assignment: &str,
        dependency: Option<&str>,
    ) -> Result<Value> {
        let mut permit = json!({
            "profile":super::contract::psyche::WORKER_ADMISSION,
            "audience":"psyche.automation.v1",
            "producerInstance":invocation["producerInstance"],
            "invocationKey":invocation["invocationKey"],
            "attemptId":invocation["attemptId"],
            "requestDigest":invocation["requestDigest"],
            "bindingDigest":invocation["bindingDigest"],
            "invocationDigest":format!("sha256:{}",invocation["integrity"]["value"].as_str().context("invocation digest")?),
            "executionId":execution,"role":role,"assignmentDigest":assignment,"dependency":dependency,
            "nonce":nonce,"issuedAt":self.timestamp(self.now),
        });
        self.seal(&mut permit, b"opencoven:coven-psyche-worker-admission:v1")?;
        Ok(permit)
    }

    /// Signs `value` in place with the `dispatch-authority` key under
    /// `domain`, as the contract's integrity rule reads it.
    pub(super) fn seal(&self, value: &mut Value, domain: &[u8]) -> Result<()> {
        let key = authority_keys::existing_signing_key(
            self.conn,
            self.coven_home,
            AuthorityKeyRole::DispatchAuthority,
        )?
        .context("there is no dispatch-authority key; dispatch provisions it first")?;
        let object = value
            .as_object_mut()
            .context("an authority value is an object")?;
        object.remove("integrity");
        object.remove("authentication");
        let mut preimage = domain.to_vec();
        preimage.push(0);
        preimage.extend_from_slice(&canonicalize(&*value).context("authority value is I-JSON")?);
        let digest = sha256_hex(&preimage);
        let mut bytes = [0_u8; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16)
                .context("a SHA-256 digest is hex")?;
        }
        value["integrity"] = digest_value(&digest);
        value["authentication"] = json!({
            "method": "ed25519",
            "keyId": key.record().key_id,
            "proofRef": key.record().proof_ref,
            "signedDigest": digest,
            "signature": key.sign_digest(&bytes),
        });
        Ok(())
    }

    fn timestamp(&self, value: DateTime<Utc>) -> String {
        value.millis_z()
    }

    fn extension_bag(binding: Value, receipt_evidence: Value) -> Result<ExtensionBag> {
        ExtensionBag::new(BTreeMap::from([(
            AUTHORITY_EXTENSION_KEY.to_owned(),
            json!({
                "profile": AUTHORITY_PROFILE,
                "kind": "AutomationAuthorityExtension",
                "executionBinding": binding,
                "receiptEvidence": receipt_evidence,
            }),
        )]))
        .map_err(|error| anyhow::anyhow!("authority extension is invalid: {error:?}"))
    }
}

impl AuthorityEvidenceVerifier for TrustedAuthority<'_> {
    /// The binding and any receipt evidence must be signed by a
    /// `dispatch-authority` key the daemon trusts at their decision time.
    fn verify(
        &self,
        extension: &AutomationAuthorityExtension,
        phase: AuthorityValidationPhase,
    ) -> std::result::Result<(), AuthorityProfileError> {
        let keys = authority_keys::trusted_keys(self.conn, AuthorityKeyRole::DispatchAuthority)
            .map_err(|error| {
                AuthorityProfileError::new(
                    AuthorityProfileErrorCode::TrustedStateUnavailable,
                    format!("the dispatch-authority keys are unreadable: {error:#}"),
                )
            })?;
        authenticate_authority_extension(&keys, extension, phase)
    }
}

impl AutomationDispatchAuthority for TrustedAuthority<'_> {
    fn resolve(
        &self,
        request: &AutomationAuthorityRequest,
    ) -> std::result::Result<ExtensionBag, AuthorityProfileError> {
        let binding = self.compose(request).map_err(unavailable)??;
        Self::extension_bag(binding, Value::Null).map_err(unavailable)
    }

    /// The receipt authority evidence for a terminal receipt: the binding's
    /// projection, correlated with the receipt and carrying the capabilities
    /// the receipt says were exercised.
    fn produce_terminal_evidence(
        &self,
        request: &AutomationTerminalAuthorityRequest<'_>,
    ) -> std::result::Result<ExtensionBag, AuthorityProfileError> {
        let binding = request.execution_binding;
        let receipt = request.receipt;
        // The receipt states what was exercised: what the terminal observer
        // saw for a launched run, and nothing for one that never launched.
        let exercised = receipt.exercised_capabilities.as_ref().ok_or_else(|| {
            AuthorityProfileError::new(
                AuthorityProfileErrorCode::ReceiptEvidenceRequired,
                "an authorized receipt states its exercised capabilities",
            )
        })?;
        let mut evidence = json!({
            "profile": AUTHORITY_PROFILE,
            "kind": "AutomationReceiptAuthorityEvidence",
            "receiptId": receipt.receipt_id,
            "automationId": binding.base.automation_id,
            "automationRevision": binding.base.automation_revision,
            "definitionDigest": binding.base.definition_digest,
            "occurrenceId": binding.base.occurrence_id,
            "occurrenceFenceGeneration": binding.base.occurrence_fence_generation,
            "runId": binding.base.run_id,
            "attemptId": binding.base.attempt_id,
            "attemptNumber": binding.base.attempt_number,
            // The receipt's digest, without the authentication it also carries.
            "baseReceiptDigest": {
                "algorithm": receipt.integrity.algorithm,
                "canonicalization": receipt.integrity.canonicalization,
                "value": receipt.integrity.value,
            },
            "bindingId": binding.binding_id,
            "bindingDigest": binding.integrity,
            "principalId": binding.principal.principal_id,
            "familiar": {
                "familiarRootId": binding.familiar.familiar_root_id,
                "identityRevisionId": binding.familiar.identity_revision_id,
                "declarationDigest": binding.familiar.declaration_digest,
                "statusAtDecision": binding.familiar.status_at_decision,
                "verifiedAt": binding.familiar.verified_at,
                "freshnessPolicyVersion": binding.familiar.freshness_policy_version,
                "freshnessBoundSeconds": binding.familiar.freshness_bound_seconds,
                "validTime": binding.familiar.valid_time,
                "revocation": binding.familiar.revocation,
                "retirement": binding.familiar.retirement,
            },
            "authorization": {
                "operation": binding.authorization.operation,
                "requestId": binding.authorization.request_id,
                "requestDigest": binding.authorization.request_digest,
                "decisionId": binding.authorization.decision_id,
                "decisionDigest": binding.authorization.decision_digest,
                "consumptionSnapshotDigest": binding.authorization.consumption_snapshot_digest,
                "outcome": binding.authorization.outcome,
            },
            "capabilities": {
                "requested": binding.capabilities.requested,
                "granted": binding.capabilities.granted,
                "denied": binding.capabilities.denied,
                "degraded": binding.capabilities.degraded,
                "exercised": exercised,
            },
            "approval": binding.approval,
            "risk": binding.risk,
            "runtime": {
                "runtimeId": binding.runtime.runtime_id,
                "descriptorVersion": binding.runtime.descriptor_version,
                "descriptorDigest": binding.runtime.descriptor_digest,
                "capabilities": binding.runtime.capabilities,
            },
            "decisionTimestamp": binding.decision_timestamp,
            "producer": binding.producer,
            "privacy": binding.privacy,
        });
        self.seal(&mut evidence, RECEIPT_DOMAIN)
            .map_err(unavailable)?;
        let binding = serde_json::to_value(binding).map_err(|error| unavailable(error.into()))?;
        Self::extension_bag(binding, evidence).map_err(unavailable)
    }
}

fn unavailable(error: anyhow::Error) -> AuthorityProfileError {
    AuthorityProfileError::new(
        AuthorityProfileErrorCode::TrustedStateUnavailable,
        format!("Runtime Authority could not be composed: {error:#}"),
    )
}

struct AuthorityEnvelope {
    descriptor_version: &'static str,
    digest: String,
    capabilities: &'static [&'static str],
    side_effect: Value,
}

impl AuthorityEnvelope {
    fn for_definition(
        definition: &RoutineDefinition,
        authority: &RoutineAuthority,
        workers: Option<&super::contract::psyche::PairEnrollment>,
    ) -> std::result::Result<Self, String> {
        if let Some(request) = definition
            .authority
            .as_ref()
            .and_then(|definition| definition.psyche_request.as_ref())
        {
            use super::contract::psyche::{self, PsycheRequest};

            psyche::validate_definition(definition)?;
            let (descriptor_version, digest) =
                match (request, workers) {
                    (PsycheRequest::Digest(digest), None) => (
                        digest.operation.version(),
                        digest.operation.descriptor_digest(),
                    ),
                    (PsycheRequest::Pair(pair), Some(workers)) if workers.fits(pair.profile()) => (
                        pair.descriptor_version(),
                        workers.descriptor_digest(pair.profile()),
                    ),
                    _ => return Err(
                        "Psyche pair execution requires a negotiated two-lane authority envelope"
                            .to_owned(),
                    ),
                };
            return Ok(Self {
                descriptor_version,
                digest,
                capabilities: psyche::PAIR_CAPABILITIES,
                side_effect: json!("local_read"),
            });
        }
        let capabilities: Vec<&str> = authority.capabilities.iter().map(String::as_str).collect();
        let envelope = runtime_envelope::for_scoped_grant(&definition.runtime, &capabilities)
            .ok_or_else(|| {
                format!(
                    "no runtime envelope enforces {capabilities:?} on {}",
                    definition.runtime
                )
            })?;
        enforceable_scopes(envelope, &authority.scopes)?;
        Ok(Self {
            descriptor_version: envelope.descriptor_version,
            digest: envelope.descriptor_digest(),
            capabilities: envelope.capabilities,
            side_effect: envelope_side_effect(envelope),
        })
    }
}

/// Everything one attempt's Threads request is built from.
struct RequestInputs<'a> {
    request: &'a AutomationAuthorityRequest,
    authority: &'a RoutineAuthority,
    owner: &'a OwnerAuthorization,
    envelope: &'a AuthorityEnvelope,
    familiar_root_id: &'a str,
    embodiment_digest: &'a str,
    definition_digest: &'a str,
    project_id: &'a str,
    workspace_id: &'a str,
    /// The grant authorizes one use in all, as a mission's submit does.
    one_run: bool,
}

impl RequestInputs<'_> {
    /// The owner grant that authorizes the request, as an opaque reference.
    fn proof_ref(&self) -> String {
        format!("owner-grant:{}", self.owner.grant.request_digest)
    }

    fn envelope_digest(&self) -> String {
        format!("sha256:{}", self.envelope.digest)
    }

    /// The unsigned request: the daemon stamps the owner principal and signs
    /// it when it decides.
    fn request_draft(&self, issued_at: &str) -> Value {
        let request = self.request;
        json!({
            "schema_version": "opencoven.automation-authorization-request/v1",
            "request_id": format!("request:{}", request.attempt_id),
            "principal": {
                "id": self.owner.principal_id,
                "authorization_proof_ref": self.proof_ref(),
            },
            "replay": {
                "nonce": self.owner.nonce,
                "adoption_key": request.adoption_key,
                "issued_at": issued_at,
                "expires_at": self.owner.valid_until.millis_z(),
            },
            "familiar": { "id": self.familiar_root_id, "embodiment_digest": self.embodiment_digest },
            "automation": {
                "id": request.automation_id,
                "definition_revision": request.automation_revision,
                "definition_digest": self.definition_digest,
            },
            "execution": {
                "occurrence_id": request.occurrence_id,
                "run_id": request.run_id,
                "attempt": request.attempt_number,
                "fence_generation": request.occurrence_fence_generation,
            },
            // The definition is the action: its digest covers the prompt.
            "action": {
                "type": self.authority.action_type,
                "digest": self.definition_digest,
                "risk_class": self.authority.risk_class,
                "proposal_safe": self.authority.proposal_safe,
            },
            "requested_capabilities": self.authority.capabilities,
            "scopes": self.authority.scopes,
            "context": {
                "project_id": self.project_id,
                "workspace_id": self.workspace_id,
                "runtime": {
                    "id": self.request.runtime_id,
                    "descriptor_digest": self.envelope_digest(),
                    "capabilities": self.envelope.capabilities,
                },
            },
            "versions": {
                "profile": PROFILE_VERSION,
                "policy": POLICY_ID,
                "policy_digest": format!("sha256:{}", descriptor_digest(&policy_descriptor())),
                "manifest": MANIFEST_ID,
                "manifest_digest": format!("sha256:{}", descriptor_digest(&manifest_descriptor())),
            },
            "previous_approval_digest": null,
            // Imported routines never declare authority, so none is imported.
            "conditions": [],
            "data": { "sensitivity": "internal", "retention": "authority_evidence_90d" },
        })
    }

    /// The policy snapshot. An R0 or R1 routine's recurring grant is the
    /// owner activation of this revision. It lasts as long as the revision is
    /// current, so for this attempt it expires with the attempt's window and
    /// covers exactly this use.
    fn policy_snapshot(&self, conn: &Connection, now: &str) -> Result<Value> {
        let mut grants = Vec::new();
        if matches!(
            self.authority.risk_class,
            RoutineRiskClass::R0 | RoutineRiskClass::R1
        ) {
            let uses: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM automation_threads_store_events AS event
                     JOIN automation_threads_decisions AS decision
                       ON decision.decision_id = event.decision_id
                     WHERE event.kind = 'consumption'
                       AND json_extract(decision.request_json, '$.automation.id') = ?1
                       AND json_extract(decision.request_json, '$.automation.definition_revision') = ?2",
                    rusqlite::params![
                        self.request.automation_id,
                        i64::try_from(self.request.automation_revision)
                            .context("revision exceeds SQLite range")?
                    ],
                    |row| row.get(0),
                )
                .context("failed to count the grant's uses")?;
            grants.push(json!({
                "grant_id": self.proof_ref(),
                "principal_id": self.owner.principal_id,
                "familiar_id": self.familiar_root_id,
                "familiar_embodiment_digest": self.embodiment_digest,
                "automation_id": self.request.automation_id,
                "definition_revision": self.request.automation_revision,
                "definition_digest": self.definition_digest,
                "action_type": self.authority.action_type,
                "action_digest": self.definition_digest,
                "project_id": self.project_id,
                "workspace_id": self.workspace_id,
                "runtime_id": self.request.runtime_id,
                "runtime_descriptor_digest": self.envelope_digest(),
                "runtime_capabilities": self.envelope.capabilities,
                "risk_classes": [self.authority.risk_class],
                "capabilities": self.authority.capabilities,
                "scopes": self.authority.scopes,
                "expires_at": self.owner.valid_until.millis_z(),
                "max_uses": if self.one_run { 1 } else { uses + 1 },
                "uses": uses,
            }));
        }
        Ok(json!({
            "now": now,
            "policy": POLICY_ID,
            "policy_digest": format!("sha256:{}", descriptor_digest(&policy_descriptor())),
            "manifest": MANIFEST_ID,
            "manifest_digest": format!("sha256:{}", descriptor_digest(&manifest_descriptor())),
            "recurring_grants": grants,
            "protected_owner_approval": false,
            "recurring_approval_allowed": false,
        }))
    }

    /// The trusted dispatch-time state the bundle is checked against.
    fn dispatch_snapshot(&self, decided: &ThreadsDecision, consumption: &Value) -> Value {
        let request = self.request;
        json!({
            "now": decided.policy["now"],
            "principal_id": self.owner.principal_id,
            "familiar_id": self.familiar_root_id,
            "familiar_embodiment_digest": self.embodiment_digest,
            "automation_id": request.automation_id,
            "definition_revision": request.automation_revision,
            "definition_digest": self.definition_digest,
            "occurrence_id": request.occurrence_id,
            "run_id": request.run_id,
            "attempt": request.attempt_number,
            "fence_generation": request.occurrence_fence_generation,
            "action_digest": self.definition_digest,
            "runtime_id": request.runtime_id,
            "runtime_descriptor_digest": self.envelope_digest(),
            "runtime_capabilities": self.envelope.capabilities,
            "project_id": self.project_id,
            "workspace_id": self.workspace_id,
            "policy": POLICY_ID,
            "policy_digest": decided.policy["policy_digest"],
            "manifest": MANIFEST_ID,
            "manifest_digest": decided.policy["manifest_digest"],
            "consumption_revision": consumption["store_revision"],
            "policy_snapshot": decided.policy,
            "approval_authorization_policy_snapshot": null,
        })
    }
}

fn current_definition(conn: &Connection, automation_id: &str) -> Result<Option<RoutineDefinition>> {
    use rusqlite::OptionalExtension;
    let json: Option<String> = conn
        .query_row(
            "SELECT definition_json FROM automation_definitions
             WHERE id = ?1 AND tombstoned_at IS NULL",
            [automation_id],
            |row| row.get(0),
        )
        .optional()
        .context("failed to read the routine")?;
    json.map(|json| serde_json::from_str(&json).context("a stored routine is valid"))
        .transpose()
}

/// Whether `envelope`'s scoped read service enforces `scopes` exactly as
/// declared. Each must be a read of a file or folder beneath the routine's
/// project folder, the only root a launch binds, in the spelling the service
/// interprets. A scope the envelope could not exercise, a write or another
/// root or kind, is refused rather than left silently unusable.
fn enforceable_scopes(
    envelope: &RuntimeEnvelope,
    scopes: &[Value],
) -> std::result::Result<(), String> {
    let service = envelope
        .service
        .as_ref()
        .ok_or("the envelope has no scoped read service")?;
    for scope in scopes {
        let field = |name: &str| scope.get(name).and_then(Value::as_str);
        if field("kind") != Some("filesystem") {
            return Err(format!("{scope} is not a filesystem scope"));
        }
        if field("root") != Some(RootKind::Project.name()) {
            return Err(format!("{scope} is not on the project root"));
        }
        if field("access") != Some("read") {
            return Err(format!("{scope} does not grant reading"));
        }
    }
    Grants::from_scopes(scopes, &service.policy)
        .map(|_| ())
        .map_err(|refusal| refusal.code().to_owned())
}

fn envelope_side_effect(envelope: &RuntimeEnvelope) -> Value {
    envelope
        .tools
        .iter()
        .map(|tool| json!(tool.side_effect))
        .max_by_key(|class| side_effect_rank(class.as_str().unwrap_or_default()))
        .unwrap_or_else(|| json!("none"))
}

fn side_effect_rank(class: &str) -> u8 {
    match class {
        "local_read" => 1,
        "local_write" => 2,
        "external_read" => 3,
        "external_mutation" => 4,
        "irreversible_external_mutation" => 5,
        _ => 0,
    }
}

fn producer() -> Value {
    json!({
        "component": PRODUCER_COMPONENT,
        "instanceId": PRODUCER_INSTANCE_ID,
        "implementationVersion": env!("CARGO_PKG_VERSION"),
    })
}

fn digest_value(hex: &str) -> Value {
    json!({ "algorithm": "sha256", "canonicalization": "jcs-rfc8785", "value": hex })
}

fn unprefixed(digest: &str) -> Result<&str> {
    digest
        .strip_prefix("sha256:")
        .context("a profile digest is sha256-prefixed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::NoopSessionRuntime;
    use crate::automations::contract::authority::{
        validate_authority_profile, AuthorityConsumerClass, AuthorityProfileDisposition,
        RUNTIME_AUTHORITY_CAPABILITY,
    };
    use crate::automations::owner_grants::CommandAuthority;
    use crate::control_plane::route_action_with_authority;
    use crate::familiar_ledger::tests::Home;

    fn r0() -> Value {
        json!({
            "actionType": "analysis.read", "riskClass": "R0",
            "capabilities": ["analysis.read"],
            "scopes": [{ "kind": "filesystem", "root": "project", "path": "notes/today.md",
                         "access": "read", "recursive": false }],
            "proposalSafe": true
        })
    }

    /// Creates routine `id` declaring `authority`, as the owner, with `status`.
    fn create(home: &Home, root: &Path, id: &str, authority: Value, status: &str) {
        let routine = json!({
            "schemaVersion": 1, "id": id, "name": id, "status": status,
            "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
            "overlap": "forbid", "timeoutMinutes": 30, "runtime": "claude",
            "familiarId": "sage", "cwd": root.display().to_string(),
            "prompt": "Summarise the notes.", "authority": authority
        });
        let (status, response) = route_action_with_authority(
            json!({ "action": "coven.automations.definition.create.v1",
                    "adoptionKey": format!("adopt:{id}:create"), "definition": routine }),
            &home.conn,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert!(
            status == 200 && response.accepted,
            "the definition was refused"
        );
    }

    /// A home with `sage` registered and an active R0 routine `notes` the
    /// owner created, so its creation is the grant.
    fn home() -> (Home, tempfile::TempDir) {
        let home = Home::new();
        let root = tempfile::tempdir().unwrap();
        crate::projects::create(&home.conn, "Authority project", root.path()).unwrap();
        home.register("adopt:ledger:register");
        create(&home, root.path(), "notes", r0(), "ACTIVE");
        authority_keys::ensure_role_keys(&home.conn, home.path(), Utc::now()).unwrap();
        (home, root)
    }

    fn request(home: &Home, attempt: &str) -> AutomationAuthorityRequest {
        request_for(home, "notes", attempt)
    }

    fn request_for(home: &Home, id: &str, attempt: &str) -> AutomationAuthorityRequest {
        let (digest, revision): (String, i64) = home
            .conn
            .query_row(
                "SELECT definition_digest, revision FROM automation_definitions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        AutomationAuthorityRequest {
            automation_id: id.to_owned(),
            automation_revision: u64::try_from(revision).unwrap(),
            definition_digest: digest,
            occurrence_id: format!("occurrence.notes-{attempt}"),
            occurrence_key: "notes@2026-10-04T09:00:00Z".to_owned(),
            occurrence_fence_generation: 1,
            run_id: format!("run.notes-{attempt}"),
            attempt_id: format!("attempt-run.notes-{attempt}-1"),
            attempt_number: 1,
            adoption_key: format!("automation:run.notes-{attempt}:1"),
            runtime_id: "claude".to_owned(),
        }
    }

    fn validated(
        adapter: &TrustedAuthority<'_>,
        extensions: &ExtensionBag,
    ) -> std::result::Result<Value, AuthorityProfileError> {
        let disposition = validate_authority_profile(
            extensions,
            AuthorityConsumerClass::RuntimeAuthorityV1,
            &["coven.automations.v1", AUTHORITY_PROFILE],
            &[RUNTIME_AUTHORITY_CAPABILITY],
            AuthorityValidationPhase::PreDispatch,
            Some(adapter),
        )?;
        let AuthorityProfileDisposition::Validated(extension) = disposition else {
            panic!("not validated");
        };
        Ok(serde_json::to_value(&extension.execution_binding).unwrap())
    }

    #[test]
    fn a_registered_pair_never_selects_the_legacy_digest_authority() {
        let project = tempfile::tempdir().unwrap();
        let mut definition = json!({
            "schemaVersion": 1, "id": "digest", "name": "digest", "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
            "overlap": "forbid", "timeoutMinutes": 5, "runtime": "psyche",
            "familiarId": "sage", "cwd": project.path(), "prompt": "Hash bounded input.",
            "authority": {
                "actionType": "analysis.read", "riskClass": "R0",
                "capabilities": ["analysis.read"], "proposalSafe": false,
                "scopes": [{"kind": "filesystem", "root": "project", "path": "psyche-input.txt",
                            "access": "read", "recursive": false}],
                "psycheRequest": {"operation": "sha256", "text": "public"}
            }
        });
        let legacy = RoutineDefinition::from_json(&definition).unwrap();
        let authority = legacy.authority.as_ref().unwrap();
        let envelope = AuthorityEnvelope::for_definition(&legacy, authority, None).unwrap();
        assert_eq!(envelope.descriptor_version, "sha256-text.1");
        assert_eq!(
            envelope.digest,
            super::super::contract::psyche::descriptor_digest()
        );

        definition["authority"]["psycheRequest"] = json!({
            "profile": "coven.psyche.two-lane-digest.v1",
            "operation": "sha256-then-verify",
            "text": "é".repeat(2048)
        });
        let pair = RoutineDefinition::from_json(&definition).unwrap();
        assert!(
            AuthorityEnvelope::for_definition(&pair, pair.authority.as_ref().unwrap(), None)
                .is_err()
        );
    }

    #[test]
    fn an_r0_routine_resolves_to_a_binding_the_contract_accepts() {
        let (home, _root) = home();
        let transaction = home.conn.unchecked_transaction().unwrap();
        let adapter = TrustedAuthority::new(&transaction, home.path(), Utc::now());
        let extensions = adapter.resolve(&request(&home, "a")).unwrap();
        let binding = validated(&adapter, &extensions).unwrap();
        assert_eq!(binding["authorization"]["outcome"], json!("permit"));
        assert_eq!(binding["capabilities"]["granted"], json!(["analysis.read"]));
        assert_eq!(
            binding["risk"],
            json!({ "riskClass": "R0", "sideEffectClass": "local_read" })
        );
        // The scoped read envelope, whose only file tools are the daemon's
        // scoped read service: never the native read tools of r0-read.1.
        assert_eq!(
            binding["runtime"]["descriptorDigest"]["value"],
            json!(runtime_envelope::CLAUDE_R0_SCOPED_READ.descriptor_digest())
        );
        assert_eq!(binding["runtime"]["descriptorVersion"], json!("r0-read.2"));
        assert_eq!(binding["approval"]["requirement"], json!("not_required"));
        transaction.commit().unwrap();
    }

    fn refusal(home: &Home, request: &AutomationAuthorityRequest) -> AuthorityProfileErrorCode {
        let transaction = home.conn.unchecked_transaction().unwrap();
        let adapter = TrustedAuthority::new(&transaction, home.path(), Utc::now());
        adapter.resolve(request).unwrap_err().code()
    }

    #[test]
    fn an_owner_activation_cannot_issue_for_a_later_enrollment() {
        let (home, root) = home();
        let conn = &home.conn;
        let original = crate::projects::resolve_root(conn, root.path())
            .unwrap()
            .unwrap();
        let current = crate::projects::relocate(
            conn,
            &original.project_id,
            &original.workspace_id,
            root.path(),
        )
        .unwrap();
        assert_ne!(current.roots[0].workspace_id, original.workspace_id);
        let denied = TrustedAuthority::new(conn, home.path(), Utc::now())
            .resolve(&request(&home, "stale"))
            .unwrap_err();
        assert_eq!(denied.code(), AuthorityProfileErrorCode::BindingMismatch);
        assert!(denied.to_string().contains("revise or reactivate"));
        assert_eq!(decisions(&home), 0);

        let mut document =
            serde_json::to_value(current_definition(conn, "notes").unwrap().unwrap()).unwrap();
        document["prompt"] = json!("Summarise the revised notes.");
        let (status, response) = route_action_with_authority(
            json!({"action": "coven.automations.definition.revise.v1", "adoptionKey": "adopt:notes:new-root", "expectedRevision": 1, "definition": document}),
            conn,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert!(status == 200 && response.accepted, "{response:?}");
        let adapter = TrustedAuthority::new(conn, home.path(), Utc::now());
        let binding = validated(
            &adapter,
            &adapter.resolve(&request(&home, "fresh")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            binding["contextProjection"]["projectId"],
            current.project_id
        );
        assert_eq!(
            binding["contextProjection"]["workspaceId"],
            current.roots[0].workspace_id
        );
    }

    #[test]
    fn enrollment_alone_does_not_upgrade_an_unmapped_owner_activation() {
        let (home, _root) = home();
        let other = tempfile::tempdir().unwrap();
        create(&home, other.path(), "unmapped", r0(), "ACTIVE");
        assert_eq!(
            refusal(&home, &request_for(&home, "unmapped", "before")),
            AuthorityProfileErrorCode::BindingMismatch
        );
        crate::projects::create(&home.conn, "Later enrollment", other.path()).unwrap();
        assert_eq!(
            refusal(&home, &request_for(&home, "unmapped", "after")),
            AuthorityProfileErrorCode::BindingMismatch
        );
        assert_eq!(decisions(&home), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_genuinely_signed_legacy_path_binding_requires_fresh_issuance() {
        use super::super::authority_projection::AutomationAuthorityConsumerProjection;
        use super::super::trusted_launch::{
            launch_scopes,
            test_support::{scope, Fixture},
            LaunchRefusal,
        };
        let fixture = Fixture::new();
        fixture.create(
            "notes",
            super::super::trusted_launch::test_support::r0(vec![scope("notes/today.md", false)]),
            "ACTIVE",
        );
        let (_, mut launch) = fixture.dispatch("notes");
        let conn = &fixture.home.conn;
        let pinned: String = conn
            .query_row(
                "SELECT authority_extension_json FROM automation_attempts WHERE id = ?1",
                [launch.projection.attempt_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let mut legacy: Value = serde_json::from_str(&pinned).unwrap();
        let digest = sha256_hex(launch.cwd.as_bytes());
        let original_id = launch.projection.attempt_id.as_str().to_owned();
        let legacy_id = format!("{original_id}-legacy");
        let binding = &mut legacy["executionBinding"];
        binding["base"]["attemptId"] = json!(legacy_id);
        binding["base"]["attemptNumber"] = json!(2);
        binding["base"]["adoptionKey"] = json!("automation:legacy-fixture:2");
        binding["bindingId"] = json!(format!("binding:{legacy_id}"));
        binding["contextProjection"]["projectId"] = json!(format!("project:{}", &digest[..32]));
        binding["contextProjection"]["workspaceId"] = json!(format!("workspace:{}", &digest[..32]));
        TrustedAuthority::new(conn, fixture.home.path(), Utc::now())
            .seal(binding, BINDING_DOMAIN)
            .unwrap();
        let extension: AutomationAuthorityExtension =
            serde_json::from_value(legacy.clone()).unwrap();
        launch.projection = AutomationAuthorityConsumerProjection::from_validated(&extension);
        conn.execute(
            "INSERT INTO automation_attempts(id, run_id, occurrence_id, attempt_number, adoption_key,
                occurrence_fence_generation, state, prior_attempt_number, prior_disposition,
                retry_classification, not_before, opened_at, authority_extension_json)
             SELECT ?2, run_id, occurrence_id, 2, 'automation:legacy-fixture:2',
                occurrence_fence_generation, 'adopted', 1, 'failed',
                'automatic_retry', not_before, opened_at, ?3
             FROM automation_attempts WHERE id = ?1",
            rusqlite::params![original_id, legacy_id, legacy.to_string()],
        )
        .unwrap();
        let error = launch_scopes(conn, &fixture.launch(&launch), Utc::now()).unwrap_err();
        assert!(
            matches!(error, LaunchRefusal::LegacyProjectBinding),
            "{error}"
        );
        assert!(error.to_string().contains("fresh grant"));
    }

    #[test]
    fn an_attempt_is_authorized_once() {
        let (home, _root) = home();
        let transaction = home.conn.unchecked_transaction().unwrap();
        let adapter = TrustedAuthority::new(&transaction, home.path(), Utc::now());
        adapter.resolve(&request(&home, "once")).unwrap();
        assert_eq!(
            adapter.resolve(&request(&home, "once")).unwrap_err().code(),
            AuthorityProfileErrorCode::Replayed
        );
    }

    #[test]
    fn only_a_grant_an_envelope_enforces_and_the_profile_permits_dispatches() {
        let (home, root) = home();
        // R1 writes: no v1 envelope enforces them.
        let mut writes = r0();
        writes["riskClass"] = json!("R1");
        writes["actionType"] = json!("artifact.create");
        writes["capabilities"] = json!(["artifact.write"]);
        writes["scopes"][0]["access"] = json!("write");
        create(&home, root.path(), "writes", writes, "ACTIVE");
        assert_eq!(
            refusal(&home, &request_for(&home, "writes", "w")),
            AuthorityProfileErrorCode::RuntimeDowngrade
        );
        // The envelope fits these reads, but the profile decides otherwise:
        // R2 needs safeguards a routine cannot yet declare; R3 needs a per-run
        // approval (slice 7); a proposal-safe R3 only degrades to a proposal.
        for (id, risk, proposal_safe, refused) in [
            ("r2", "R2", true, AuthorityProfileErrorCode::PolicyStale),
            (
                "r3",
                "R3",
                false,
                AuthorityProfileErrorCode::ApprovalRequired,
            ),
            (
                "r3-proposal",
                "R3",
                true,
                AuthorityProfileErrorCode::CapabilityEscalation,
            ),
        ] {
            let mut declared = r0();
            declared["riskClass"] = json!(risk);
            declared["proposalSafe"] = json!(proposal_safe);
            create(&home, root.path(), id, declared, "ACTIVE");
            assert_eq!(refusal(&home, &request_for(&home, id, id)), refused, "{id}");
        }
        // A paused routine has no current activation.
        create(&home, root.path(), "paused", r0(), "PAUSED");
        assert_eq!(
            refusal(&home, &request_for(&home, "paused", "p")),
            AuthorityProfileErrorCode::DefinitionMismatch
        );
    }

    #[test]
    fn a_familiar_with_unadopted_changes_does_not_dispatch() {
        let (home, _root) = home();
        home.write("sage", "SOUL.md", "# SOUL\nChanged out of band.\n");
        assert_eq!(
            refusal(&home, &request(&home, "stale")),
            AuthorityProfileErrorCode::FamiliarStale
        );
    }

    fn decisions(home: &Home) -> i64 {
        home.conn
            .query_row(
                "SELECT COUNT(*) FROM automation_threads_decisions",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0)
    }

    #[test]
    fn a_scope_the_scoped_reader_cannot_enforce_is_refused_before_deciding() {
        let (home, root) = home();
        let before = decisions(&home);
        let scope = |root: &str, path: &str, access: &str, recursive: bool| {
            json!({ "kind": "filesystem", "root": root, "path": path,
                    "access": access, "recursive": recursive })
        };
        for (id, scopes) in [
            // Only the routine's project folder is bound to a launch.
            (
                "workspace",
                json!([scope("workspace", "notes/today.md", "read", false)]),
            ),
            // A read envelope cannot exercise a write grant.
            (
                "write",
                json!([scope("project", "notes/today.md", "write", false)]),
            ),
            // Nothing in the envelope reaches the network.
            (
                "network",
                json!([{ "kind": "network", "root": "project", "path": "example.com",
                         "access": "read", "recursive": false }]),
            ),
            // Broader than the profile's breadth rule.
            ("broad", json!([scope("project", "notes", "read", true)])),
            (
                "traversal",
                json!([scope("project", "../notes/today.md", "read", false)]),
            ),
            (
                "absolute",
                json!([scope("project", "/etc/hosts", "read", false)]),
            ),
        ] {
            let mut declared = r0();
            declared["scopes"] = scopes;
            create(&home, root.path(), id, declared, "ACTIVE");
            assert_eq!(
                refusal(&home, &request_for(&home, id, id)),
                AuthorityProfileErrorCode::RuntimeDowngrade,
                "{id}"
            );
        }
        assert_eq!(decisions(&home), before, "nothing was decided or consumed");
    }

    #[test]
    fn runtime_authority_stays_unadvertised() {
        let missions = crate::automations::missions::advertised_envelopes();
        let advertised = [
            serde_json::to_string(&crate::api_health::health_response(None)).unwrap(),
            serde_json::to_string(crate::automations::capability_negotiation::capability_profile())
                .unwrap(),
            missions.to_string(),
        ];
        for text in advertised {
            assert!(!text.contains(RUNTIME_AUTHORITY_CAPABILITY), "{text}");
        }
        // Missions name the scoped read envelope and only it, which says
        // what a mission may launch and certifies no containment.
        let ids: Vec<&str> = missions
            .as_array()
            .unwrap()
            .iter()
            .map(|envelope| envelope["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [runtime_envelope::CLAUDE_R0_SCOPED_READ.descriptor_version]
        );
    }

    #[test]
    fn a_routine_may_declare_authority_on_create_and_revise() {
        // The daemon launches the scoped read envelope only through
        // trusted_launch under the store gate (#1603), so validation admits
        // an authority block: on create, and on a revise that adds one.
        let home = Home::new();
        home.register("adopt:ledger:register");
        let routine = |id: &str, authority: Option<Value>| {
            let mut routine = json!({
                "schemaVersion": 1, "id": id, "name": id, "status": "ACTIVE",
                "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
                "overlap": "forbid", "timeoutMinutes": 30, "runtime": "claude",
                "familiarId": "sage", "cwd": home.path().display().to_string(),
                "prompt": "Summarise the notes."
            });
            if let Some(authority) = authority {
                routine["authority"] = authority;
            }
            routine
        };
        let accepted = |command: Value| {
            let (status, response) = route_action_with_authority(
                command,
                &home.conn,
                &NoopSessionRuntime,
                CommandAuthority::OwnerLocal,
            );
            assert!(
                status == 200 && response.accepted,
                "the definition was refused"
            );
        };
        accepted(json!({ "action": "coven.automations.definition.create.v1",
                         "adoptionKey": "adopt:notes:create",
                         "definition": routine("notes", Some(r0())) }));
        accepted(json!({ "action": "coven.automations.definition.create.v1",
                         "adoptionKey": "adopt:plain:create",
                         "definition": routine("plain", None) }));
        accepted(json!({ "action": "coven.automations.definition.revise.v1",
                         "adoptionKey": "adopt:plain:revise", "expectedRevision": 1,
                         "definition": routine("plain", Some(r0())) }));
        for id in ["notes", "plain"] {
            let declared: Option<String> = home
                .conn
                .query_row(
                    "SELECT json_extract(definition_json, '$.authority')
                     FROM automation_definitions WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(declared.is_some(), "{id} declares authority");
        }
    }
}

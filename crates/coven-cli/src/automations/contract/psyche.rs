//! Versioned, opt-in bounded digest exchange with Psyche.
use super::canonical_json::{canonicalize, sha256_hex};
use crate::automations::definition::{RoutineDefinition, RoutineRiskClass};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const RUNTIME: &str = "psyche";
pub(crate) const PROFILE: &str = "coven.psyche.invocation.v1";
pub(crate) const HOST_ADMISSION: &str = "coven.psyche.host-admission.v1";
/// Capability of a host that asks for one admission per worker assignment.
pub(crate) const WORKER_ADMISSION: &str = "coven.psyche.worker-admission.v1";
pub(crate) const INPUT: &str = "psyche-input.txt";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Sha256,
    #[serde(rename = "retention-report")]
    RetentionReport,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DigestRequest {
    pub operation: Operation,
    pub text: String,
}

impl Operation {
    pub(crate) fn input_path(&self) -> &'static str {
        match self {
            Self::Sha256 => INPUT,
            Self::RetentionReport => "retention.txt",
        }
    }
    pub(crate) fn version(&self) -> &'static str {
        match self {
            Self::Sha256 => "sha256-text.1",
            Self::RetentionReport => "retention-report.1",
        }
    }
    pub(crate) fn descriptor_digest(&self) -> String {
        let mut descriptor = json!({"profile":PROFILE,"runtime":RUNTIME,"operation":self,"maxTextBytes":4096,"capabilities":["analysis.read"]});
        if matches!(self, Self::RetentionReport) {
            descriptor["inputPath"] = json!(self.input_path());
        }
        sha256_hex(&canonicalize(&descriptor).expect("constant descriptor is canonical"))
    }
}

pub(crate) fn retention_report(input: &str) -> Result<String> {
    let lines: Vec<_> = input.lines().collect();
    let [project, required, configured] = lines.as_slice() else {
        anyhow::bail!("invalid retention fields")
    };
    anyhow::ensure!(
        project
            .strip_prefix("Project: ")
            .is_some_and(|v| !v.trim().is_empty()),
        "missing project"
    );
    let parse = |line: &str, prefix: &str| -> Result<u32> {
        let value = line
            .strip_prefix(prefix)
            .and_then(|v| v.strip_suffix(" days"))
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| anyhow::anyhow!("invalid retention field"))?;
        Ok(value.parse()?)
    };
    let required = parse(required, "Required retention: ")?;
    let configured = parse(configured, "Configured retention: ")?;
    Ok(format!("Required retention: {required} days\nConfigured retention: {configured} days\nRetention shortfall: {} days\n", required.saturating_sub(configured)))
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum PsycheRequest {
    Digest(DigestRequest),
    Pair(PairRequest),
    Protected(ProtectedRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "PairRequestWire")]
pub struct PairRequest {
    profile: PairProfile,
    operation: PairOperation,
    text: String,
    /// Signed expectation of the outcome profile. Opaque to Coven: only the verifier
    /// worker compares it. It is absent from the original profile's signed bytes.
    #[serde(rename = "expectedDigest", skip_serializing_if = "Option::is_none")]
    expected_digest: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairRequestWire {
    profile: PairProfile,
    operation: PairOperation,
    text: String,
    #[serde(
        rename = "expectedDigest",
        default,
        deserialize_with = "super::types::deserialize_non_null_option"
    )]
    expected_digest: Option<String>,
}

impl TryFrom<PairRequestWire> for PairRequest {
    type Error = &'static str;

    fn try_from(wire: PairRequestWire) -> Result<Self, Self::Error> {
        // The expectation exists exactly under the outcome profile.
        let well_formed = match (&wire.profile, wire.expected_digest.as_deref()) {
            (PairProfile::TwoLaneDigestV1, None) => true,
            (PairProfile::TwoLaneDigestV2, Some(expected)) => known_digest(expected),
            _ => false,
        };
        if !well_formed {
            return Err("pair request expectation does not match its profile");
        }
        Ok(Self {
            profile: wire.profile,
            operation: wire.operation,
            text: wire.text,
            expected_digest: wire.expected_digest,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
enum PairProfile {
    #[serde(rename = "coven.psyche.two-lane-digest.v1")]
    TwoLaneDigestV1,
    #[serde(rename = "coven.psyche.two-lane-digest.v2")]
    TwoLaneDigestV2,
}

impl PairRequest {
    /// The exact profile this request was authored for.
    pub(crate) fn profile(&self) -> &'static str {
        match self.profile {
            PairProfile::TwoLaneDigestV1 => PAIR_PROFILE,
            PairProfile::TwoLaneDigestV2 => OUTCOME_PAIR_PROFILE,
        }
    }

    /// Authority descriptor version of this request's profile.
    pub(crate) fn descriptor_version(&self) -> &'static str {
        match self.profile {
            PairProfile::TwoLaneDigestV1 => PAIR_VERSION,
            PairProfile::TwoLaneDigestV2 => OUTCOME_PAIR_VERSION,
        }
    }

    /// Whether the signed request itself implies the verifier's terminal failure.
    /// Coven never refuses a mismatch up front. It only settles what Psyche retained.
    pub(crate) fn implies_failure(&self) -> bool {
        self.expected_digest
            .as_deref()
            .is_some_and(|expected| expected != text_digest(&self.text))
    }
}

fn text_digest(text: &str) -> String {
    format!("sha256:{}", sha256_hex(text.as_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum PairOperation {
    Sha256ThenVerify,
}

pub(crate) const PROTECTED_PROFILE: &str = "coven.psyche.protected-step.v1";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectedRequest {
    #[serde(
        rename = "parentAdoptionKey",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::types::deserialize_non_null_option"
    )]
    pub(crate) parent: Option<super::types::AdoptionKey>,
    profile: ProtectedProfile,
    operation: ProtectedOperation,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
enum ProtectedProfile {
    #[serde(rename = "coven.psyche.protected-step.v1")]
    ProtectedStep,
    #[serde(rename = "coven.psyche.protected-step.v2")]
    Recoverable,
}

impl ProtectedRequest {
    pub(crate) fn profile(&self) -> &'static str {
        match self.profile {
            ProtectedProfile::ProtectedStep => PROTECTED_PROFILE,
            ProtectedProfile::Recoverable => RECOVERABLE_PROFILE,
        }
    }
}
pub(crate) const RECOVERABLE_PROFILE: &str = "coven.psyche.protected-step.v2";
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
enum ProtectedOperation {
    #[serde(rename = "record-fixture-marker")]
    RecordFixtureMarker,
}

pub(crate) fn marker_scope(owner: &str, routine: &str) -> Value {
    json!({"kind":"evidence","principal_id":owner,"automation_id":routine,"retention_classes":["authority_evidence_90d"]})
}

impl PsycheRequest {
    pub(crate) fn input_path(&self) -> Option<&'static str> {
        match self {
            Self::Digest(request) => Some(request.operation.input_path()),
            Self::Pair(_) => Some(INPUT),
            Self::Protected(_) => None,
        }
    }

    pub(crate) fn is_retention(&self) -> bool {
        matches!(
            self,
            Self::Digest(DigestRequest {
                operation: Operation::RetentionReport,
                ..
            })
        )
    }

    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Digest(request) => Some(&request.text),
            Self::Pair(request) => Some(&request.text),
            Self::Protected(_) => None,
        }
    }

    /// The exact bridge profile this request is dispatched under.
    pub(crate) fn dispatch_profile(&self) -> Option<&'static str> {
        match self {
            Self::Digest(_) => Some(PROFILE),
            Self::Pair(request) => Some(request.profile()),
            Self::Protected(_) => None,
        }
    }
}

#[cfg(test)]
pub(crate) fn descriptor_digest() -> String {
    Operation::Sha256.descriptor_digest()
}
pub(crate) fn digest(value: &Value) -> Result<String> {
    Ok(format!("sha256:{}", sha256_hex(&canonicalize(value)?)))
}
pub(crate) fn validate_definition(def: &RoutineDefinition) -> Result<(), String> {
    let action = def
        .authority
        .as_ref()
        .and_then(|a| a.psyche_request.as_ref());
    let Some(action) = action else { return Ok(()) };
    let declared = def
        .authority
        .as_ref()
        .expect("request belongs to a declaration");
    let exact_grant = match action {
        PsycheRequest::Protected(request) => {
            let principal = declared
                .scopes
                .first()
                .and_then(|s| s["principal_id"].as_str());
            (request.parent.is_none() == declared.proposal_safe)
                && declared.risk_class == RoutineRiskClass::R3
                && declared.action_type == "state.migrate"
                && declared.capabilities == ["state.mutate"]
                && principal.is_some_and(|id| {
                    !id.is_empty() && declared.scopes == [marker_scope(id, &def.id)]
                })
        }
        PsycheRequest::Digest(_) | PsycheRequest::Pair(_) => {
            let scope = json!({"kind":"filesystem","root":"project","path":action.input_path(),"access":"read","recursive":false});
            action.text().is_some_and(|text| {
                text.len() <= 4096 && (!action.is_retention() || retention_report(text).is_ok())
            }) && declared.risk_class == RoutineRiskClass::R0
                && declared.action_type == "analysis.read"
                && declared.capabilities == ["analysis.read"]
                && declared.scopes == [scope]
        }
    };
    if def.runtime == RUNTIME
        && exact_grant
        && def.familiar_id.is_some()
        && def
            .cwd
            .as_deref()
            .is_some_and(|p| std::path::Path::new(p).is_absolute())
        && def.output_target.is_none()
        && def.postcondition.is_none()
        && def.retry.max_attempts == 1
        && def.model.is_none()
    {
        return Ok(());
    }
    Err("Psyche requires a bounded digest request, an explicit project and familiar, and its exact R0 analysis.read grant".to_owned())
}

pub(crate) const PAIR_PROFILE: &str = "coven.psyche.two-lane-digest.v1";
pub(crate) const PAIR_VERSION: &str = "sha256-then-verify.1";
/// Separately enrolled opt-in profile whose verifier can fail against a signed expectation.
pub(crate) const OUTCOME_PAIR_PROFILE: &str = "coven.psyche.two-lane-digest.v2";
pub(crate) const OUTCOME_PAIR_VERSION: &str = "sha256-then-verify.2";
const PAIR_RESULT: &str = "psyche.automation.two-lane-result.v1";
const OUTCOME_PAIR_RESULT: &str = "psyche.automation.two-lane-result.v2";
const WORKER_OUTCOME: &str = "psyche.automation.worker-outcome.v1";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Enrollment {
    id: String,
    executable_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Workers {
    digest: Enrollment,
    verifier: Enrollment,
}

fn known_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

impl Workers {
    pub(crate) fn parse(value: &Value) -> Result<Self> {
        let workers: Self = serde_json::from_value(value.clone())?;
        let known_id = |id: &str| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._:".contains(&byte))
        };
        anyhow::ensure!(
            known_id(&workers.digest.id)
                && known_id(&workers.verifier.id)
                && workers.digest.id != workers.verifier.id
                && workers.digest.executable_digest != workers.verifier.executable_digest
                && [&workers.digest, &workers.verifier]
                    .into_iter()
                    .all(|worker| known_digest(&worker.executable_digest)),
            "invalid Psyche worker enrollment"
        );
        Ok(workers)
    }

    /// Both pair profiles commit the same two grants. Neither widens a worker.
    pub(crate) fn descriptor(&self, profile: &str) -> Value {
        json!({
            "profile": profile,
            "runtime": RUNTIME,
            "operation": "sha256-then-verify",
            "maxTextBytes": 4096,
            "workers": [
                {
                    "role": "digest", "enrollment": self.digest,
                    "capabilities": ["analysis.read"],
                    "scopes": [{"kind":"filesystem","root":"project","path":INPUT,"access":"read","recursive":false}]
                },
                {
                    "role":"verifier", "enrollment": self.verifier,
                    "capabilities": [], "scopes": []
                }
            ]
        })
    }

    pub(crate) fn descriptor_digest(&self, profile: &str) -> String {
        sha256_hex(
            &canonicalize(&self.descriptor(profile))
                .expect("validated worker descriptor is canonical"),
        )
    }

    /// The assignment digest of one lane of `execution`, recomputed from the signed
    /// invocation and enrollment. A host presents this value to ask for that lane's admission.
    pub(crate) fn lane_assignment(
        &self,
        profile: &str,
        invocation: &Value,
        execution: &str,
        lane: usize,
        dependency: Option<&str>,
    ) -> Result<String> {
        let descriptor = self.descriptor(profile);
        anyhow::ensure!(lane < 2, "unknown worker lane");
        Self::assignment(
            profile,
            invocation,
            &json!({"executionId": execution}),
            &descriptor["workers"][lane],
            dependency,
        )
    }

    /// The worker's correlation: execution, original attempt, signed request and binding,
    /// its own enrolled grant, and the retained outcome it depends on.
    fn assignment(
        profile: &str,
        invocation: &Value,
        result: &Value,
        worker: &Value,
        dependency: Option<&str>,
    ) -> Result<String> {
        digest(&json!({
            "profile": profile,
            "executionId": result["executionId"],
            "producerInstance": invocation["producerInstance"],
            "attemptId": invocation["attemptId"],
            "invocationKey": invocation["invocationKey"],
            "requestDigest": invocation["requestDigest"],
            "bindingDigest": invocation["bindingDigest"],
            "invocationDigest": invocation["integrity"]["value"],
            "worker": worker,
            "dependency": dependency
        }))
    }

    /// Recomputes the outcome profile's aggregate from the signed invocation, request
    /// and enrollment. Only the two entry digests come from the presented result, so a
    /// worker's claim can never make an outcome the signed request does not imply.
    pub(crate) fn validates_outcome(
        &self,
        invocation: &Value,
        request: &PairRequest,
        result: &Value,
    ) -> Result<bool> {
        let Some(expectation) = request.expected_digest.as_deref() else {
            return Ok(false);
        };
        let Some(legs) = result["workers"]
            .as_array()
            .filter(|values| values.len() == 2)
        else {
            return Ok(false);
        };
        let entries: Vec<&str> = legs
            .iter()
            .map(|leg| leg["entryDigest"].as_str().unwrap_or_default())
            .collect();
        if !entries.iter().all(|entry| known_digest(entry)) {
            return Ok(false);
        }
        let descriptor = self.descriptor(OUTCOME_PAIR_PROFILE);
        let observed = text_digest(&request.text);
        let failed = request.implies_failure();
        let digest_lane = json!({
            "profile": WORKER_OUTCOME,
            "outcome": "succeeded",
            "role": "digest",
            "assignmentDigest": Self::assignment(
                OUTCOME_PAIR_PROFILE, invocation, result, &descriptor["workers"][0], None,
            )?,
            "outputDigest": observed,
            "entryDigest": entries[0]
        });
        let dependency = digest(&digest_lane)?;
        let lane = Self::assignment(
            OUTCOME_PAIR_PROFILE,
            invocation,
            result,
            &descriptor["workers"][1],
            Some(&dependency),
        )?;
        let mut verifier_lane = json!({
            "profile": WORKER_OUTCOME,
            "outcome": if failed { "failed" } else { "succeeded" },
            "role": "verifier",
            "assignmentDigest": lane,
            "predecessorDigest": observed,
            "entryDigest": entries[1]
        });
        let mut expected = json!({
            "profile": OUTCOME_PAIR_RESULT,
            "producerInstance": invocation["producerInstance"],
            "invocationKey": invocation["invocationKey"],
            "attemptId": invocation["attemptId"],
            "requestDigest": invocation["requestDigest"],
            "executionId": result["executionId"],
            "outputDigest": observed,
            "outcome": verifier_lane["outcome"]
        });
        if failed {
            verifier_lane["failure"] = json!({
                "code": "expectation_mismatch",
                "expectedDigest": expectation,
                "observedDigest": observed
            });
            expected["failedDependency"] = json!({"role": "verifier", "assignmentDigest": lane});
        } else {
            verifier_lane["outputDigest"] = json!(observed);
        }
        expected["workers"] = json!([digest_lane, verifier_lane]);
        Ok(&expected == result)
    }

    pub(crate) fn validates_result(
        &self,
        invocation: &Value,
        result: &Value,
        output_digest: &str,
    ) -> Result<bool> {
        if result["profile"] != PAIR_RESULT {
            return Ok(false);
        }
        let Some(legs) = result["workers"]
            .as_array()
            .filter(|values| values.len() == 2)
        else {
            return Ok(false);
        };
        let descriptor = self.descriptor(PAIR_PROFILE);
        let dependency = digest(&legs[0])?;
        for (index, evidence) in legs.iter().enumerate() {
            let entry = evidence["entryDigest"].as_str().unwrap_or_default();
            if !known_digest(entry) {
                return Ok(false);
            }
            let predecessor = (index == 1).then_some(dependency.as_str());
            let mut expected = json!({
                "role": descriptor["workers"][index]["role"],
                "assignmentDigest": Self::assignment(
                    PAIR_PROFILE, invocation, result, &descriptor["workers"][index], predecessor,
                )?,
                "outputDigest": output_digest,
                "entryDigest": entry
            });
            if index == 1 {
                expected["predecessorDigest"] = json!(output_digest);
            }
            if &expected != evidence {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

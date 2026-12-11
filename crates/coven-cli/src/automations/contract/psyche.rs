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
    /// Catalog pin of the role-catalog profile. It is absent from both two-lane
    /// profiles' signed bytes.
    #[serde(rename = "catalogDigest", skip_serializing_if = "Option::is_none")]
    catalog_digest: Option<String>,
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
    #[serde(
        rename = "catalogDigest",
        default,
        deserialize_with = "super::types::deserialize_non_null_option"
    )]
    catalog_digest: Option<String>,
}

impl TryFrom<PairRequestWire> for PairRequest {
    type Error = &'static str;

    fn try_from(wire: PairRequestWire) -> Result<Self, Self::Error> {
        // The expectation exists exactly under the outcome profile, and the catalog
        // pin exactly under the role-catalog profile, which Coven knows only at v1.
        let well_formed = match (
            &wire.profile,
            wire.expected_digest.as_deref(),
            wire.catalog_digest.as_deref(),
        ) {
            (PairProfile::TwoLaneDigestV1, None, None) => true,
            (PairProfile::TwoLaneDigestV2, Some(expected), None) => known_digest(expected),
            (PairProfile::RoleCatalogV1, None, Some(catalog)) => catalog == CATALOG_V1,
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
            catalog_digest: wire.catalog_digest,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
enum PairProfile {
    #[serde(rename = "coven.psyche.two-lane-digest.v1")]
    TwoLaneDigestV1,
    #[serde(rename = "coven.psyche.two-lane-digest.v2")]
    TwoLaneDigestV2,
    #[serde(rename = "coven.psyche.role-catalog.v1")]
    RoleCatalogV1,
}

impl PairRequest {
    /// The exact profile this request was authored for.
    pub(crate) fn profile(&self) -> &'static str {
        match self.profile {
            PairProfile::TwoLaneDigestV1 => PAIR_PROFILE,
            PairProfile::TwoLaneDigestV2 => OUTCOME_PAIR_PROFILE,
            PairProfile::RoleCatalogV1 => ROLE_CATALOG_PROFILE,
        }
    }

    /// Authority descriptor version of this request's profile.
    pub(crate) fn descriptor_version(&self) -> &'static str {
        match self.profile {
            PairProfile::TwoLaneDigestV1 => PAIR_VERSION,
            PairProfile::TwoLaneDigestV2 => OUTCOME_PAIR_VERSION,
            PairProfile::RoleCatalogV1 => ROLE_CATALOG_VERSION,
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
    let restrictions = def
        .authority
        .as_ref()
        .and_then(|a| a.psyche_familiar_restrictions.as_ref());
    let Some(action) = action else {
        return match restrictions {
            None => Ok(()),
            Some(_) => Err("familiar restrictions need a Psyche role-catalog request".to_owned()),
        };
    };
    if let Some(restrictions) = restrictions {
        let role_catalog =
            matches!(action, PsycheRequest::Pair(pair) if pair.profile() == ROLE_CATALOG_PROFILE);
        // A restriction is an opaque owner token: Coven bounds its shape and signs it,
        // and Psyche alone decides whether it admits the role.
        let token = |value: &str| {
            (1..=128).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
        };
        if !role_catalog
            || restrictions.is_empty()
            || !restrictions
                .iter()
                .all(|(role, value)| catalog_role(role) && token(value))
        {
            return Err(
                "familiar restrictions need a Psyche role-catalog request naming catalog v1 roles"
                    .to_owned(),
            );
        }
    }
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
/// The capabilities every pair binding grants its attempt. The descriptor narrows them
/// per worker, and the role-catalog admission intersects each role's ceiling with them.
pub(crate) const PAIR_CAPABILITIES: &[&str] = &["analysis.read"];

/// Separately enrolled opt-in profile that pins Psyche's orchestration role catalog
/// and runs its digest and verifier roles as the same two lanes (OpenCoven/coven#1964).
pub(crate) const ROLE_CATALOG_PROFILE: &str = "coven.psyche.role-catalog.v1";
pub(crate) const ROLE_CATALOG_VERSION: &str = "role-catalog.1";
const ROLE_CATALOG_RESULT: &str = "psyche.automation.role-catalog-result.v1";
/// Psyche's catalog v1: SHA-256 over the canonical bytes of its
/// `profiles/orchestration-roles/catalog.v1.json`. Coven knows no other catalog.
pub(crate) const CATALOG_V1: &str =
    "sha256:82a3236df417fa7dfa109838c7af48ceebe76aaa0528361a09f32b40e637e19e";
const ADMISSION_SCHEMA: &str = "psyche.experimental.role_assignment.v1";
/// The only familiar restriction Psyche admits for catalog v1.
const UNRESTRICTED: &str = "unrestricted";

/// One catalog v1 role: its key, pinned version and digest, and grant ceiling.
struct CatalogRole {
    key: &'static str,
    version: u32,
    digest: &'static str,
    capabilities: &'static [&'static str],
    scope: &'static str,
}

/// Catalog v1's roles, ascending by key, as Psyche pins them.
const CATALOG_V1_ROLES: [CatalogRole; 2] = [
    CatalogRole {
        key: "digest",
        version: 1,
        digest: "sha256:6028e104728f4943b004dc188c2aedee94fceb7172549c15b9c752cfcb4bf14a",
        capabilities: &["analysis.read"],
        scope: "signed_input_read",
    },
    CatalogRole {
        key: "verifier",
        version: 1,
        digest: "sha256:0bfd6d8eb3745125129d2ef983a9eae9b025c3327802e5207cf6433017ebab32",
        capabilities: &[],
        scope: "none",
    },
];

/// The role keys a definition may declare a familiar restriction for.
pub(crate) fn catalog_role(key: &str) -> bool {
    CATALOG_V1_ROLES.iter().any(|role| role.key == key)
}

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
            None,
        )
    }

    /// The worker's correlation: execution, original attempt, signed request and binding,
    /// its own enrolled grant, and the retained outcome it depends on. A profile that
    /// commits more, such as the role-catalog's catalog and admitted set, adds those
    /// keys. The two-lane profiles add none, so their preimage is unchanged.
    fn assignment(
        profile: &str,
        invocation: &Value,
        result: &Value,
        worker: &Value,
        dependency: Option<&str>,
        commitments: Option<&Value>,
    ) -> Result<String> {
        let mut preimage = json!({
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
        });
        if let Some(commitments) = commitments.and_then(Value::as_object) {
            for (key, value) in commitments {
                preimage[key] = value.clone();
            }
        }
        digest(&preimage)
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
                OUTCOME_PAIR_PROFILE, invocation, result, &descriptor["workers"][0], None, None,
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
            None,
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
        Self::legs_match(
            &self.descriptor(PAIR_PROFILE),
            PAIR_PROFILE,
            invocation,
            result,
            output_digest,
            None,
        )
    }

    /// Both lanes of an original-shape result: each leg's role, assignment, output and
    /// entry, with the verifier depending on the digest leg it follows.
    fn legs_match(
        descriptor: &Value,
        profile: &str,
        invocation: &Value,
        result: &Value,
        output_digest: &str,
        commitments: Option<&Value>,
    ) -> Result<bool> {
        let Some(legs) = result["workers"]
            .as_array()
            .filter(|values| values.len() == 2)
        else {
            return Ok(false);
        };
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
                    profile,
                    invocation,
                    result,
                    &descriptor["workers"][index],
                    predecessor,
                    commitments,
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogWorker {
    role: String,
    id: String,
    executable_digest: String,
    /// Accepted so the owner's advertised enrollment parses. Coven never signs the
    /// advertised value: it signs only what the definition declares.
    #[serde(default, rename = "familiarRestriction")]
    _familiar_restriction: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogEnrollment {
    catalog_digest: String,
    workers: Vec<CatalogWorker>,
}

/// A role-catalog enrollment: the two lanes it runs, and the exact enrollment Coven
/// signs. Psyche runs a packet only if that enrollment equals its owner's exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleCatalog {
    lanes: Workers,
    signed: Value,
}

impl RoleCatalog {
    /// Reads an enrollment of catalog v1 with exactly one digest and one verifier
    /// worker, the only shape Psyche's runtime runs. The worker identity rules are the
    /// two-lane pair's.
    pub(crate) fn parse(value: &Value) -> Result<Self> {
        let enrollment: CatalogEnrollment = serde_json::from_value(value.clone())?;
        anyhow::ensure!(
            enrollment.catalog_digest == CATALOG_V1 && enrollment.workers.len() == 2,
            "invalid Psyche role-catalog enrollment"
        );
        let lane = |key: &str| {
            let mut found = enrollment
                .workers
                .iter()
                .filter(|worker| worker.role == key);
            match (found.next(), found.next()) {
                (Some(worker), None) => Ok(json!({
                    "id": worker.id, "executableDigest": worker.executable_digest
                })),
                _ => Err(anyhow::anyhow!("invalid Psyche role-catalog enrollment")),
            }
        };
        let lanes =
            Workers::parse(&json!({"digest": lane("digest")?, "verifier": lane("verifier")?}))?;
        Ok(Self {
            lanes,
            signed: value.clone(),
        })
    }

    /// The enrollment Coven signs for this definition: the advertised workers in their
    /// advertised order, each with exactly the familiar restriction the definition
    /// declares for its role, and none where it declares none.
    pub(crate) fn declared(
        &self,
        restrictions: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Self {
        let mut signed = self.signed.clone();
        if let Some(workers) = signed["workers"].as_array_mut() {
            for worker in workers {
                let declared = worker["role"]
                    .as_str()
                    .and_then(|role| restrictions.and_then(|r| r.get(role)));
                let Some(entry) = worker.as_object_mut() else {
                    continue;
                };
                match declared {
                    Some(restriction) => {
                        entry.insert("familiarRestriction".into(), json!(restriction));
                    }
                    None => {
                        entry.remove("familiarRestriction");
                    }
                }
            }
        }
        Self {
            lanes: self.lanes.clone(),
            signed,
        }
    }

    pub(crate) fn signed(&self) -> &Value {
        &self.signed
    }

    /// The two-lane descriptor's grants, with this profile and the catalog pin.
    /// Psyche orders the workers by role and then enrollment, which is digest first.
    pub(crate) fn descriptor(&self) -> Value {
        let mut descriptor = self.lanes.descriptor(ROLE_CATALOG_PROFILE);
        descriptor["catalogDigest"] = json!(CATALOG_V1);
        descriptor
    }

    pub(crate) fn descriptor_digest(&self) -> String {
        sha256_hex(
            &canonicalize(&self.descriptor())
                .expect("validated role-catalog descriptor is canonical"),
        )
    }

    /// The admitted set Psyche must bind, recomputed from catalog v1, the signed
    /// enrollment and the capabilities the binding grants. Each effective grant is the
    /// role's ceiling intersected with that grant. There is none unless every worker
    /// carries the only restriction Psyche admits, so Coven never accepts a result for
    /// an enrollment Psyche had to deny.
    pub(crate) fn admitted(&self, granted: &[&str]) -> Option<Value> {
        let workers = self.signed["workers"].as_array()?;
        if !workers
            .iter()
            .all(|worker| worker["familiarRestriction"] == UNRESTRICTED)
        {
            return None;
        }
        let assignments: Vec<Value> = CATALOG_V1_ROLES
            .iter()
            .map(|role| {
                let id = match role.key {
                    "digest" => &self.lanes.digest.id,
                    _ => &self.lanes.verifier.id,
                };
                let capabilities: Vec<&str> = role
                    .capabilities
                    .iter()
                    .copied()
                    .filter(|capability| granted.contains(capability))
                    .collect();
                let scope = if capabilities.is_empty() {
                    "none"
                } else {
                    role.scope
                };
                json!({
                    "role": role.key,
                    "role_version": role.version,
                    "role_digest": role.digest,
                    "enrollment": id,
                    "effective_grant": {"capabilities": capabilities, "scope": scope}
                })
            })
            .collect();
        Some(json!({
            "schema_version": ADMISSION_SCHEMA,
            "catalog_digest": CATALOG_V1,
            "assignments": assignments
        }))
    }

    /// The assignment digest of one lane of `execution` under this catalog. It commits
    /// the catalog and the admitted set, as every assignment of a role-catalog result
    /// does. An enrollment Psyche has to deny admits no set, so it has no assignment.
    pub(crate) fn lane_assignment(
        &self,
        invocation: &Value,
        execution: &str,
        lane: usize,
        dependency: Option<&str>,
        granted: &[&str],
    ) -> Result<String> {
        anyhow::ensure!(lane < 2, "unknown worker lane");
        let admitted = self
            .admitted(granted)
            .ok_or_else(|| anyhow::anyhow!("role-catalog enrollment admits no worker"))?;
        Workers::assignment(
            ROLE_CATALOG_PROFILE,
            invocation,
            &json!({"executionId": execution}),
            &self.descriptor()["workers"][lane],
            dependency,
            Some(&json!({"catalogDigest": CATALOG_V1, "admittedDigest": digest(&admitted)?})),
        )
    }

    /// A role-catalog result: the original two-lane result under its own profile,
    /// committing the catalog and the admitted set Coven recomputed, which every
    /// assignment digest also commits.
    pub(crate) fn validates_result(
        &self,
        invocation: &Value,
        result: &Value,
        output_digest: &str,
        granted: &[&str],
    ) -> Result<bool> {
        let Some(admitted) = self.admitted(granted) else {
            return Ok(false);
        };
        let admitted = digest(&admitted)?;
        if result["profile"] != ROLE_CATALOG_RESULT
            || result["catalogDigest"] != CATALOG_V1
            || result["admittedDigest"] != admitted.as_str()
        {
            return Ok(false);
        }
        Workers::legs_match(
            &self.descriptor(),
            ROLE_CATALOG_PROFILE,
            invocation,
            result,
            output_digest,
            Some(&json!({"catalogDigest": CATALOG_V1, "admittedDigest": admitted})),
        )
    }
}

/// The enrollment one pair dispatch signs: the two-lane workers, or a role catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PairEnrollment {
    TwoLane(Workers),
    RoleCatalog(RoleCatalog),
}

impl PairEnrollment {
    /// Whether this enrollment is the kind `profile` signs.
    pub(crate) fn fits(&self, profile: &str) -> bool {
        matches!(self, Self::RoleCatalog(_)) == (profile == ROLE_CATALOG_PROFILE)
    }

    /// The invocation's signed `workerEnrollment`.
    pub(crate) fn signed(&self) -> Value {
        match self {
            Self::TwoLane(workers) => json!(workers),
            Self::RoleCatalog(catalog) => catalog.signed().clone(),
        }
    }

    pub(crate) fn descriptor_digest(&self, profile: &str) -> String {
        match self {
            Self::TwoLane(workers) => workers.descriptor_digest(profile),
            Self::RoleCatalog(catalog) => catalog.descriptor_digest(),
        }
    }
}

#[cfg(test)]
mod role_catalog_tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Psyche's admitted set for catalog v1 with ids `worker-digest` and
    /// `worker-verifier` and the binding granting `analysis.read`, as pinned by
    /// psyche `crates/psyche-coven/tests/role_catalog_profile.rs`.
    const ADMITTED: &str =
        "sha256:f4fda8c831174cee4b33da0d31c760977f93eb3df513bf28e17d9e6c3da98b04";
    /// Psyche's role-catalog descriptor for these workers, computed independently
    /// from psyche `crates/psyche-coven/src/automation/role_catalog.rs::descriptor`.
    const DESCRIPTOR: &str = "ba7a7cf23956f53511fe08cb2ef3024e1656c814a617fcfdfa8fa78be07927cc";

    fn worker(role: &str, id: &str, nibble: char) -> Value {
        json!({
            "role": role, "id": id,
            "executableDigest": format!("sha256:{}", nibble.to_string().repeat(64)),
            "familiarRestriction": "unrestricted"
        })
    }

    fn advertised() -> Value {
        json!({
            "catalogDigest": CATALOG_V1,
            "workers": [worker("digest", "worker-digest", 'a'), worker("verifier", "worker-verifier", 'b')]
        })
    }

    fn unrestricted() -> BTreeMap<String, String> {
        [("digest", UNRESTRICTED), ("verifier", UNRESTRICTED)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    #[test]
    fn coven_recomputes_psyches_admitted_set_and_descriptor() {
        let catalog = RoleCatalog::parse(&advertised())
            .unwrap()
            .declared(Some(&unrestricted()));
        let admitted = catalog.admitted(PAIR_CAPABILITIES).unwrap();
        assert_eq!(digest(&admitted).unwrap(), ADMITTED);
        assert_eq!(catalog.descriptor_digest(), DESCRIPTOR);
        assert_eq!(catalog.signed(), &advertised());
    }

    #[test]
    fn a_narrower_grant_narrows_the_admitted_set() {
        let catalog = RoleCatalog::parse(&advertised())
            .unwrap()
            .declared(Some(&unrestricted()));
        let narrowed = catalog.admitted(&[]).unwrap();
        assert_eq!(
            narrowed["assignments"][0]["effective_grant"],
            json!({"capabilities": [], "scope": "none"})
        );
        assert_ne!(digest(&narrowed).unwrap(), ADMITTED);
    }

    #[test]
    fn coven_signs_only_the_restrictions_the_definition_declares() {
        let catalog = RoleCatalog::parse(&advertised()).unwrap();
        let undeclared = catalog.declared(None);
        for worker in undeclared.signed()["workers"].as_array().unwrap() {
            assert!(worker.get("familiarRestriction").is_none(), "{worker}");
        }
        assert_eq!(undeclared.admitted(PAIR_CAPABILITIES), None);

        let mut partial = BTreeMap::new();
        partial.insert("digest".to_owned(), UNRESTRICTED.to_owned());
        let partial = catalog.declared(Some(&partial));
        let workers = partial.signed()["workers"].as_array().unwrap();
        assert_eq!(workers[0]["familiarRestriction"], UNRESTRICTED);
        assert!(workers[1].get("familiarRestriction").is_none());
        assert_eq!(partial.admitted(PAIR_CAPABILITIES), None);

        let mut other = unrestricted();
        other.insert("verifier".to_owned(), "read-only".to_owned());
        let other = catalog.declared(Some(&other));
        assert_eq!(
            other.signed()["workers"][1]["familiarRestriction"],
            "read-only"
        );
        assert_eq!(other.admitted(PAIR_CAPABILITIES), None);
    }

    #[test]
    fn the_advertised_order_is_signed_unchanged() {
        let mut reversed = advertised();
        reversed["workers"].as_array_mut().unwrap().reverse();
        let catalog = RoleCatalog::parse(&reversed)
            .unwrap()
            .declared(Some(&unrestricted()));
        assert_eq!(catalog.signed(), &reversed);
        assert_eq!(catalog.descriptor_digest(), DESCRIPTOR);
        assert_eq!(
            digest(&catalog.admitted(PAIR_CAPABILITIES).unwrap()).unwrap(),
            ADMITTED
        );
    }

    #[test]
    fn only_a_catalog_v1_digest_and_verifier_enrollment_parses() {
        let mut cases = Vec::new();
        let mut other_catalog = advertised();
        other_catalog["catalogDigest"] = json!(format!("sha256:{}", "c".repeat(64)));
        cases.push(other_catalog);
        let mut one = advertised();
        one["workers"].as_array_mut().unwrap().pop();
        cases.push(one);
        let mut three = advertised();
        three["workers"]
            .as_array_mut()
            .unwrap()
            .push(worker("digest", "worker-extra", 'c'));
        cases.push(three);
        let mut twice = advertised();
        twice["workers"][1] = worker("digest", "worker-verifier", 'b');
        cases.push(twice);
        let mut unknown_role = advertised();
        unknown_role["workers"][1]["role"] = json!("reviewer");
        cases.push(unknown_role);
        let mut same_id = advertised();
        same_id["workers"][1]["id"] = json!("worker-digest");
        cases.push(same_id);
        let mut same_executable = advertised();
        same_executable["workers"][1]["executableDigest"] =
            advertised()["workers"][0]["executableDigest"].clone();
        cases.push(same_executable);
        let mut unknown_field = advertised();
        unknown_field["workers"][0]["grant"] = json!(["analysis.write"]);
        cases.push(unknown_field);
        let mut unknown_top = advertised();
        unknown_top["roles"] = json!([]);
        cases.push(unknown_top);
        for case in cases {
            assert!(RoleCatalog::parse(&case).is_err(), "{case}");
        }
    }

    #[test]
    fn only_the_role_catalog_profile_carries_a_catalog_and_only_catalog_v1() {
        let request = |extra: Value| {
            let mut value = json!({"profile": ROLE_CATALOG_PROFILE, "operation": "sha256-then-verify", "text": "public input"});
            for (key, item) in extra.as_object().unwrap() {
                value[key] = item.clone();
            }
            serde_json::from_value::<PairRequest>(value)
        };
        let accepted = request(json!({"catalogDigest": CATALOG_V1})).unwrap();
        assert_eq!(accepted.profile(), ROLE_CATALOG_PROFILE);
        assert_eq!(accepted.descriptor_version(), ROLE_CATALOG_VERSION);
        assert!(!accepted.implies_failure());
        assert_eq!(
            serde_json::to_value(&accepted).unwrap(),
            json!({"profile": ROLE_CATALOG_PROFILE, "operation": "sha256-then-verify", "text": "public input", "catalogDigest": CATALOG_V1})
        );
        let digest = format!("sha256:{}", "c".repeat(64));
        assert!(request(json!({})).is_err());
        assert!(request(json!({"catalogDigest": digest})).is_err());
        assert!(request(json!({"catalogDigest": CATALOG_V1, "expectedDigest": digest})).is_err());
        for profile in [PAIR_PROFILE, OUTCOME_PAIR_PROFILE] {
            let mut value = json!({"profile": profile, "operation": "sha256-then-verify", "text": "t", "catalogDigest": CATALOG_V1});
            if profile == OUTCOME_PAIR_PROFILE {
                value["expectedDigest"] = json!(digest);
            }
            assert!(
                serde_json::from_value::<PairRequest>(value).is_err(),
                "{profile}"
            );
        }
    }

    #[test]
    fn the_two_lane_profiles_keep_their_enrollment_and_descriptor() {
        let workers = Workers::parse(&json!({
            "digest": {"id": "worker-digest", "executableDigest": format!("sha256:{}", "a".repeat(64))},
            "verifier": {"id": "worker-verifier", "executableDigest": format!("sha256:{}", "b".repeat(64))}
        }))
        .unwrap();
        let enrollment = PairEnrollment::TwoLane(workers.clone());
        assert!(enrollment.fits(PAIR_PROFILE) && enrollment.fits(OUTCOME_PAIR_PROFILE));
        assert!(!enrollment.fits(ROLE_CATALOG_PROFILE));
        assert_eq!(enrollment.signed(), json!(workers));
        assert_eq!(
            enrollment.descriptor_digest(PAIR_PROFILE),
            workers.descriptor_digest(PAIR_PROFILE)
        );
        let catalog = PairEnrollment::RoleCatalog(RoleCatalog::parse(&advertised()).unwrap());
        assert!(catalog.fits(ROLE_CATALOG_PROFILE) && !catalog.fits(PAIR_PROFILE));
    }
}

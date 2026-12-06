//! Versioned, opt-in bounded digest exchange with Psyche.
use super::canonical_json::{canonicalize, sha256_hex};
use crate::automations::definition::{RoutineDefinition, RoutineRiskClass};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const RUNTIME: &str = "psyche";
pub(crate) const PROFILE: &str = "coven.psyche.invocation.v1";
pub(crate) const HOST_ADMISSION: &str = "coven.psyche.host-admission.v1";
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
#[serde(deny_unknown_fields)]
pub struct PairRequest {
    profile: PairProfile,
    operation: PairOperation,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
enum PairProfile {
    #[serde(rename = "coven.psyche.two-lane-digest.v1")]
    TwoLaneDigestV1,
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

    pub(crate) fn descriptor(&self) -> Value {
        json!({
            "profile": PAIR_PROFILE,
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

    pub(crate) fn descriptor_digest(&self) -> String {
        sha256_hex(
            &canonicalize(&self.descriptor()).expect("validated worker descriptor is canonical"),
        )
    }

    pub(crate) fn validates_result(
        &self,
        invocation: &Value,
        result: &Value,
        output_digest: &str,
    ) -> Result<bool> {
        if result["profile"] != "psyche.automation.two-lane-result.v1" {
            return Ok(false);
        }
        let Some(legs) = result["workers"]
            .as_array()
            .filter(|values| values.len() == 2)
        else {
            return Ok(false);
        };
        let descriptor = self.descriptor();
        let dependency = digest(&legs[0])?;
        for (index, evidence) in legs.iter().enumerate() {
            let entry = evidence["entryDigest"].as_str().unwrap_or_default();
            if !known_digest(entry) {
                return Ok(false);
            }
            let predecessor = (index == 1).then_some(dependency.as_str());
            let assignment = json!({
                "profile": PAIR_PROFILE,
                "executionId": result["executionId"],
                "producerInstance": invocation["producerInstance"],
                "attemptId": invocation["attemptId"],
                "invocationKey": invocation["invocationKey"],
                "requestDigest": invocation["requestDigest"],
                "bindingDigest": invocation["bindingDigest"],
                "invocationDigest": invocation["integrity"]["value"],
                "worker": descriptor["workers"][index],
                "dependency": predecessor
            });
            let mut expected = json!({
                "role": descriptor["workers"][index]["role"],
                "assignmentDigest": digest(&assignment)?,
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

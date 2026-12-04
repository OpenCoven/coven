//! Versioned, opt-in bounded digest exchange with Psyche.
use super::canonical_json::{canonicalize, sha256_hex};
use crate::automations::definition::{RoutineDefinition, RoutineRiskClass};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const RUNTIME: &str = "psyche";
pub(crate) const PROFILE: &str = "coven.psyche.invocation.v1";
pub(crate) const HOST_ADMISSION: &str = "coven.psyche.host-admission.v1";
pub(crate) const DESCRIPTOR_VERSION: &str = "sha256-text.1";
pub(crate) const INPUT: &str = "psyche-input.txt";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Sha256,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DigestRequest {
    pub operation: Operation,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum PsycheRequest {
    Digest(DigestRequest),
    Pair(PairRequest),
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

impl PsycheRequest {
    fn text(&self) -> &str {
        match self {
            Self::Digest(request) => &request.text,
            Self::Pair(request) => &request.text,
        }
    }
}

pub(crate) fn descriptor_digest() -> String {
    sha256_hex(&canonicalize(&json!({"profile":PROFILE,"runtime":RUNTIME,"operation":"sha256","maxTextBytes":4096,"capabilities":["analysis.read"]})).expect("constant descriptor is canonical"))
}
pub(crate) fn digest(value: &Value) -> Result<String> {
    Ok(format!("sha256:{}", sha256_hex(&canonicalize(value)?)))
}
pub(crate) fn validate_definition(def: &RoutineDefinition) -> Result<(), String> {
    let action = def
        .authority
        .as_ref()
        .and_then(|a| a.psyche_request.as_ref());
    if action.is_none() {
        return Ok(());
    }
    let scope = json!({"kind":"filesystem","root":"project","path":INPUT,"access":"read","recursive":false});
    if def.runtime == RUNTIME
        && action.is_some_and(|r| r.text().len() <= 4096)
        && def.authority.as_ref().is_some_and(|a| {
            a.risk_class == RoutineRiskClass::R0
                && a.action_type == "analysis.read"
                && a.capabilities == ["analysis.read"]
                && a.scopes == [scope]
        })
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

//! Producer-owned O4 wire contract. Evidence recovery never admits execution.

use std::fmt;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, value::RawValue, Map, Value};
use uuid::Uuid;

use crate::execution_binding::{self, ExecutionBinding};
use crate::request_adoption::{self, RequestAdoption};
use crate::store::RequestAdoptionOperation;

pub const CONTRACT: &str = "psyche.adoption_resolution.v1";

/// Validated once at startup; health reads this snapshot without probing disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionHealth {
    pub authority_id: String,
    pub contract: &'static str,
    pub retention: &'static str,
}

impl ResolutionHealth {
    pub fn valid(&self) -> bool {
        self.contract == CONTRACT
            && self.retention == "indefinite"
            && canonical_uuid(&self.authority_id)
    }
}

pub(crate) mod api;
mod cursor;
pub(crate) mod store;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionRequest {
    pub expected_authority_id: String,
    pub operation: RequestAdoptionOperation,
    pub session_id: Option<String>,
    pub execution_binding: ExecutionBinding,
    pub request_adoption: RequestAdoption,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BindingSelector {
    pub principal_ref: String,
    pub project_digest: String,
    pub graph_id: String,
    pub parent_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryRequest {
    pub expected_authority_id: String,
    pub selector: BindingSelector,
    pub limit: u32,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Disposition {
    Adopted,
    ProvenNotAdopted,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdoptionEvidence {
    pub operation: &'static str,
    pub session_id: String,
    pub adopted_at: String,
    pub session_status: String,
    pub delivery: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FenceScope {
    RequestAndAttempt,
    Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FenceEvidence {
    pub id: String,
    pub committed_at: String,
    pub scope: FenceScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolutionData {
    pub contract: &'static str,
    pub authority_id: String,
    pub disposition: Disposition,
    pub adoption: Option<AdoptionEvidence>,
    pub fence: Option<FenceEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryItem {
    pub execution_binding: ExecutionBinding,
    pub request_adoption: Option<RequestAdoption>,
    pub disposition: Disposition,
    pub adoption: Option<AdoptionEvidence>,
    pub fence: Option<FenceEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryPage {
    pub contract: &'static str,
    pub authority_id: String,
    pub items: Vec<QueryItem>,
    pub next_cursor: Option<String>,
}

/// Only static paths and classes cross the error boundary, never source errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionError {
    Invalid(&'static str),
    Unsupported(&'static str),
    Forbidden,
    Conflict(&'static str),
    BindingMismatch(&'static str),
    Fenced,
    Unknown,
    AuthorityLost,
    Busy,
    Store,
}

impl ResolutionError {
    pub fn status(self) -> u16 {
        match self {
            Self::Invalid(_) | Self::Unsupported(_) => 400,
            Self::Forbidden => 403,
            Self::Conflict(_)
            | Self::BindingMismatch(_)
            | Self::Fenced
            | Self::Unknown
            | Self::AuthorityLost => 409,
            Self::Busy => 503,
            Self::Store => 500,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Invalid(_) => "adoption_resolution_invalid",
            Self::Unsupported(_) => "adoption_resolution_unsupported",
            Self::Forbidden => "forbidden",
            Self::Conflict(_) => "adoption_resolution_conflict",
            Self::BindingMismatch(_) => "execution_binding_mismatch",
            Self::Fenced => "request_adoption_fenced",
            Self::Unknown => "adoption_resolution_unknown",
            Self::AuthorityLost => "adoption_resolution_authority_lost",
            Self::Busy => "adoption_resolution_busy",
            Self::Store => "adoption_resolution_store_error",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Invalid(_) => "Adoption resolution request is invalid.",
            Self::Unsupported(_) => "Adoption resolution contract is unsupported.",
            Self::Forbidden => "Adoption resolution is not permitted.",
            Self::Conflict(_) => "Adoption resolution identity conflicts with retained evidence.",
            Self::BindingMismatch(_) => "Execution binding does not match the stored session.",
            Self::Fenced => "Request admission is durably fenced.",
            Self::Unknown => "Adoption resolution remains unresolved.",
            Self::AuthorityLost => "Adoption resolution authority continuity is unavailable.",
            Self::Busy => "Adoption resolution is temporarily unavailable.",
            Self::Store => "Adoption resolution evidence could not be read or committed.",
        }
    }

    pub fn details(self) -> Value {
        match self {
            Self::Invalid(path)
            | Self::Unsupported(path)
            | Self::Conflict(path)
            | Self::BindingMismatch(path) => {
                json!({"fields": [path]})
            }
            _ => Value::Null,
        }
    }
}

impl fmt::Display for ResolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for ResolutionError {}

/// Deserialize recursively before constructing Value; Value's ordinary parser
/// discards duplicate members and cannot enforce this wire contract afterward.
struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        parse_unique_fragment(raw.get(), 0)
            .map(UniqueValue)
            .map_err(de::Error::custom)
    }
}

// Parse numbers through serde_json itself, preserving arbitrary-precision
// semantics. Its private Number map representation must never be confused
// with a user-supplied JSON object bearing the same member name.
fn parse_unique_fragment(raw: &str, depth: usize) -> Result<Value, &'static str> {
    if depth > 128 {
        return Err("JSON nesting limit exceeded");
    }
    struct ContainerVisitor {
        depth: usize,
    }
    impl<'de> Visitor<'de> for ContainerVisitor {
        type Value = Value;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("JSON with unique object members")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
            let mut values = Vec::new();
            while let Some(raw) = seq.next_element::<Box<RawValue>>()? {
                values.push(
                    parse_unique_fragment(raw.get(), self.depth + 1).map_err(de::Error::custom)?,
                );
            }
            Ok(Value::Array(values))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            let mut values = Map::new();
            while let Some(key) = map.next_key::<String>()? {
                if values.contains_key(&key) {
                    return Err(de::Error::custom("duplicate JSON member"));
                }
                let raw = map.next_value::<Box<RawValue>>()?;
                let value =
                    parse_unique_fragment(raw.get(), self.depth + 1).map_err(de::Error::custom)?;
                values.insert(key, value);
            }
            Ok(Value::Object(values))
        }
    }
    match raw.trim_start().as_bytes().first() {
        Some(b'{' | b'[') => {
            let mut deserializer = serde_json::Deserializer::from_str(raw);
            let value = deserializer
                .deserialize_any(ContainerVisitor { depth })
                .map_err(|_| "invalid JSON container")?;
            deserializer.end().map_err(|_| "invalid JSON container")?;
            Ok(value)
        }
        _ => serde_json::from_str(raw).map_err(|_| "invalid JSON value"),
    }
}

pub fn parse_unique_value(body: &str) -> Result<Value, ResolutionError> {
    if body.len() > crate::daemon::MAX_SOCKET_BODY_BYTES {
        return Err(ResolutionError::Invalid("body"));
    }
    serde_json::from_str::<UniqueValue>(body)
        .map(|value| value.0)
        .map_err(|_| ResolutionError::Invalid("body"))
}

fn exact_fields(value: &Value, fields: &[&str], path: &'static str) -> Result<(), ResolutionError> {
    let object = value.as_object().ok_or(ResolutionError::Invalid(path))?;
    if object.len() != fields.len() || fields.iter().any(|field| !object.contains_key(*field)) {
        return Err(ResolutionError::Invalid(path));
    }
    Ok(())
}

fn string(
    value: &Value,
    field: &'static str,
    path: &'static str,
) -> Result<String, ResolutionError> {
    value[field]
        .as_str()
        .map(str::to_owned)
        .ok_or(ResolutionError::Invalid(path))
}

pub fn canonical_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| id.hyphenated().to_string() == value)
}

fn uuid_field(
    value: &Value,
    field: &'static str,
    path: &'static str,
) -> Result<String, ResolutionError> {
    let id = string(value, field, path)?;
    if !canonical_uuid(&id) {
        return Err(ResolutionError::Invalid(path));
    }
    Ok(id)
}

fn nullable_uuid(
    value: &Value,
    field: &'static str,
    path: &'static str,
) -> Result<Option<String>, ResolutionError> {
    if value[field].is_null() {
        Ok(None)
    } else {
        uuid_field(value, field, path).map(Some)
    }
}

fn contract(value: &Value) -> Result<(), ResolutionError> {
    let supplied = value["contract"]
        .as_str()
        .ok_or(ResolutionError::Invalid("contract"))?;
    if supplied != CONTRACT {
        return Err(ResolutionError::Unsupported("contract"));
    }
    Ok(())
}

pub fn parse_resolution_body(body: &str) -> Result<ResolutionRequest, ResolutionError> {
    let value = parse_unique_value(body)?;
    exact_fields(
        &value,
        &[
            "contract",
            "expectedAuthorityId",
            "operation",
            "sessionId",
            "executionBinding",
            "requestAdoption",
        ],
        "body",
    )?;
    contract(&value)?;
    let expected_authority_id = uuid_field(&value, "expectedAuthorityId", "expectedAuthorityId")?;
    let operation = match value["operation"].as_str() {
        Some("launch") => RequestAdoptionOperation::Launch,
        Some("input") => RequestAdoptionOperation::Input,
        _ => return Err(ResolutionError::Invalid("operation")),
    };
    let session_id = nullable_uuid(&value, "sessionId", "sessionId")?;
    if (operation == RequestAdoptionOperation::Launch) != session_id.is_none() {
        return Err(ResolutionError::Invalid("sessionId"));
    }
    let execution_binding =
        execution_binding::parse(&value["executionBinding"]).map_err(|error| match error {
            execution_binding::ValidationError::Unsupported { path } => {
                ResolutionError::Unsupported(path)
            }
            execution_binding::ValidationError::Invalid { path }
            | execution_binding::ValidationError::Missing { path }
            | execution_binding::ValidationError::Expired { path } => {
                ResolutionError::Invalid(path)
            }
        })?;
    let request_adoption =
        request_adoption::parse(&value["requestAdoption"]).map_err(|error| match error {
            request_adoption::ValidationError::Unsupported { path } => {
                ResolutionError::Unsupported(path)
            }
            request_adoption::ValidationError::Invalid { path }
            | request_adoption::ValidationError::Missing { path } => ResolutionError::Invalid(path),
        })?;
    if operation == RequestAdoptionOperation::Launch
        && request_adoption.request_digest != execution_binding.request_digest
    {
        return Err(ResolutionError::Invalid("requestAdoption.requestDigest"));
    }
    Ok(ResolutionRequest {
        expected_authority_id,
        operation,
        session_id,
        execution_binding,
        request_adoption,
    })
}

pub fn parse_query_body(body: &str) -> Result<QueryRequest, ResolutionError> {
    let value = parse_unique_value(body)?;
    exact_fields(
        &value,
        &[
            "contract",
            "expectedAuthorityId",
            "selector",
            "limit",
            "cursor",
        ],
        "body",
    )?;
    contract(&value)?;
    let expected_authority_id = uuid_field(&value, "expectedAuthorityId", "expectedAuthorityId")?;
    let selected = &value["selector"];
    exact_fields(
        selected,
        &[
            "principalRef",
            "projectDigest",
            "graphId",
            "parentSessionId",
        ],
        "selector",
    )?;
    let principal_ref = string(selected, "principalRef", "selector.principalRef")?;
    let project_digest = string(selected, "projectDigest", "selector.projectDigest")?;
    let graph_id = string(selected, "graphId", "selector.graphId")?;
    for (field, supplied) in [
        ("selector.principalRef", &principal_ref),
        ("selector.graphId", &graph_id),
    ] {
        if !execution_binding::valid_opaque(supplied) {
            return Err(ResolutionError::Invalid(field));
        }
    }
    if !execution_binding::valid_digest(&project_digest) {
        return Err(ResolutionError::Invalid("selector.projectDigest"));
    }
    let parent_session_id = nullable_uuid(selected, "parentSessionId", "selector.parentSessionId")?;
    let limit = value["limit"]
        .as_u64()
        .filter(|limit| (1..=100).contains(limit))
        .ok_or(ResolutionError::Invalid("limit"))? as u32;
    let cursor = if value["cursor"].is_null() {
        None
    } else {
        Some(string(&value, "cursor", "cursor")?)
    };
    Ok(QueryRequest {
        expected_authority_id,
        selector: BindingSelector {
            principal_ref,
            project_digest,
            graph_id,
            parent_session_id,
        },
        limit,
        cursor,
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! { static BEFORE_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None); }
#[cfg(test)]
pub(crate) fn set_before_admission_commit(hook: Option<Box<dyn FnOnce()>>) {
    BEFORE_ADMISSION.with(|value| *value.borrow_mut() = hook);
}
pub(crate) fn before_admission_commit() {
    #[cfg(test)]
    BEFORE_ADMISSION.with(|value| {
        let hook = value.borrow_mut().take();
        if let Some(hook) = hook {
            hook();
        }
    });
}

#[cfg(all(test, unix))]
pub(crate) mod faults;

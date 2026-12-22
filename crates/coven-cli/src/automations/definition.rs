//! Coven-native routine definitions.
//!
//! A routine is a durable, Coven-owned automation definition: a recurring
//! schedule plus a familiar-bound prompt that a runtime executes. Definitions
//! are the source of truth for identity and lifecycle; execution state lives
//! in the occurrence ledger, not here (coven#816).

use std::collections::BTreeSet;

use jiff::tz::{TimeZone, TimeZoneDatabase};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::contract::types::{BackoffPolicy, RetryableClass};
use super::postcondition::RoutinePostcondition;
use super::rrule::{parse_rrule, ParsedRrule};

pub const AUTOMATION_SCHEMA_VERSION: u32 = 1;

/// An automation identifier. Keep it stable across edits: the ledger and the
/// scheduler key occurrences by this id.
pub const AUTOMATION_ID_MAX_CHARS: usize = 96;

/// Accepted `status` values. New definitions default to PAUSED so nothing
/// runs until a human opts in (coven#816 acceptance: "default PAUSED").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum RoutineStatus {
    Active,
    Paused,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutineTimezone {
    /// Compatibility input only. Durable definitions must resolve this to an
    /// exact IANA zone before they are stored.
    Local,
    Utc,
    Iana(TimeZone),
}

impl RoutineTimezone {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "local" => Ok(Self::Local),
            "utc" => Ok(Self::Utc),
            // Jiff lookup ignores case. The wire contract requires exact names,
            // preserves aliases and excludes the tzdb placeholder Factory.
            value => {
                let zone = TimeZoneDatabase::bundled()
                    .get(value)
                    .ok()
                    .filter(|tz| value != "Factory" && tz.iana_name() == Some(value));
                zone.map(Self::Iana).ok_or_else(|| format!(
                    "timezone must be `utc`, compatibility input `local`, or a valid IANA timezone, got `{value}`"
                ))
            }
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Utc => "utc",
            Self::Iana(timezone) => timezone.iana_name().expect("validated IANA name"),
        }
    }

    pub(super) fn zone(&self) -> Result<TimeZone, String> {
        match self {
            Self::Utc => Ok(TimeZone::UTC),
            Self::Iana(zone) => Ok(zone.clone()),
            Self::Local => Err(
                "timezone `local` must be resolved to an exact IANA timezone before scheduling"
                    .to_string(),
            ),
        }
    }

    pub fn resolve_for_persistence(self) -> Result<Self, String> {
        if self != Self::Local {
            return Ok(self);
        }
        #[cfg(unix)]
        match std::env::var("TZ") {
            Ok(value) => {
                let timezone = Self::parse(&value).map_err(|_| {
                    format!("TZ override must be `utc` or an exact IANA timezone, got `{value}`")
                })?;
                if timezone == Self::Local {
                    return Err(
                        "TZ override must resolve to `utc` or an exact IANA timezone, not `local`"
                            .to_string(),
                    );
                }
                return Ok(timezone);
            }
            Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(
                    "TZ override must be valid UTF-8 naming `utc` or an exact IANA timezone"
                        .to_string(),
                );
            }
        }
        self.resolve_local_with(|| {
            iana_time_zone::get_timezone()
                .map_err(|error| format!("could not determine the system IANA timezone: {error}"))
        })
    }

    pub fn resolve_local_with(
        self,
        resolver: impl FnOnce() -> Result<String, String>,
    ) -> Result<Self, String> {
        if self != Self::Local {
            return Ok(self);
        }
        let resolved = resolver()?;
        let timezone = Self::parse(&resolved)?;
        if timezone == Self::Local {
            return Err(
                "system timezone resolver returned `local` instead of an exact IANA timezone"
                    .to_string(),
            );
        }
        Ok(timezone)
    }

    pub fn is_durable(&self) -> bool {
        *self != Self::Local
    }
}

impl Serialize for RoutineTimezone {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for RoutineTimezone {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoutineMisfire {
    /// On recovery, only the latest missed occurrence runs.
    Latest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoutineOverlap {
    /// A run is skipped when the previous occurrence has not settled.
    Forbid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutineRetryPolicy {
    pub max_attempts: u8,
    pub backoff_policy: BackoffPolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoff_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retryable_classes: BTreeSet<RetryableClass>,
}

impl Default for RoutineRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 1,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::new(),
        }
    }
}

impl RoutineRetryPolicy {
    fn is_disabled(&self) -> bool {
        self == &Self::default()
    }

    pub fn retries(&self, failure_class: RetryableClass) -> bool {
        self.retryable_classes.contains(&failure_class)
    }
}

/// A routine's declared Runtime Authority (coven#857): what its action is, the
/// risk class it runs at, and the capabilities and scopes it needs. The values
/// use the Threads automation-authority profile's vocabulary, and the profile
/// judges them when the daemon decides each dispatch. Only an owner's versioned
/// create or revise sets them, and the definition digest covers them. Prompt
/// text never declares any of this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutineAuthority {
    /// The profile's action type, e.g. `analysis.read`.
    pub action_type: String,
    pub risk_class: RoutineRiskClass,
    /// The profile capabilities the action needs, e.g. `analysis.read`.
    pub capabilities: Vec<String>,
    /// The profile's scope objects, e.g. a filesystem root, path and access.
    pub scopes: Vec<Value>,
    /// Whether the action may run as a proposal when it cannot run outright.
    pub proposal_safe: bool,
    /// An owner-pinned, read-only request for the negotiated Psyche exchange.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psyche_request: Option<super::contract::psyche::PsycheRequest>,
    /// A restriction only. Terms and counters never come from the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psyche_finite_outcome: Option<String>,
    /// A separate, versioned input policy. Absence means exact literal equality.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::contract::types::deserialize_non_null_option"
    )]
    pub psyche_input_projection: Option<super::contract::psyche::InputProjection>,
    /// The familiar restriction the owner declares for each role of a Psyche
    /// role-catalog request, keyed by role. Coven signs exactly these, and signs none
    /// for a role the owner leaves out. Only a role-catalog request may carry them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psyche_familiar_restrictions: Option<std::collections::BTreeMap<String, String>>,
}

/// The #857 risk classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutineRiskClass {
    R0,
    R1,
    R2,
    R3,
    R4,
}

const AUTHORITY_LIST_MAX: usize = 32;

impl RoutineAuthority {
    fn validate(&self) -> Result<(), String> {
        let vocabulary = |value: &str| {
            let bytes = value.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 96
                && bytes[0].is_ascii_lowercase()
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_lowercase() || matches!(byte, b'.' | b'_'))
        };
        if !vocabulary(&self.action_type) {
            return Err("authority.actionType must be a profile action type".to_string());
        }
        if self.capabilities.is_empty() || self.capabilities.len() > AUTHORITY_LIST_MAX {
            return Err(format!(
                "authority.capabilities must list 1..={AUTHORITY_LIST_MAX} capabilities"
            ));
        }
        let mut seen = BTreeSet::new();
        for capability in &self.capabilities {
            if !vocabulary(capability) || !seen.insert(capability.as_str()) {
                return Err(
                    "authority.capabilities must be unique profile capabilities".to_string()
                );
            }
        }
        if self.scopes.len() > AUTHORITY_LIST_MAX || !self.scopes.iter().all(Value::is_object) {
            return Err(format!(
                "authority.scopes must list at most {AUTHORITY_LIST_MAX} scope objects"
            ));
        }
        Ok(())
    }
}

/// One requirement of the atomic delivery bar (coven#1179). `outputTarget`
/// may name a target only after that target has a proving test for every
/// criterion, recorded in [`CERTIFIED_OUTPUT_TARGETS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryCriterion {
    Pinned,
    CommittedWithSettlement,
    ExactlyOnce,
    ExplicitFailure,
    Attributed,
    Observable,
}

impl DeliveryCriterion {
    pub const ALL: [Self; 6] = [
        Self::Pinned,
        Self::CommittedWithSettlement,
        Self::ExactlyOnce,
        Self::ExplicitFailure,
        Self::Attributed,
        Self::Observable,
    ];

    /// The requirement as written. This text is the certification bar: the
    /// certification test reads it and the API contract cites it, so only
    /// non-test builds see it unused.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn requirement(self) -> &'static str {
        match self {
            Self::Pinned => {
                "Delivery reads its target from the run's pinned definition revision, never the \
                 live definition, so revising or deleting a routine cannot redirect or drop a \
                 settled run's result."
            }
            Self::CommittedWithSettlement => {
                "The run's terminal status and its delivery obligation commit in one store \
                 transaction, on every terminal path, so no crash leaves a finished run that \
                 asked for delivery without a recorded obligation."
            }
            Self::ExactlyOnce => {
                "One store transaction writes the delivered artifact and records `delivered` with \
                 that artifact's id, without evicting any other undelivered artifact; a replay \
                 after a crash at any point converges on exactly one artifact."
            }
            Self::ExplicitFailure => {
                "A delivery that cannot be made records `failed` with a reason, instead of \
                 retrying forever or disappearing."
            }
            Self::Attributed => {
                "The artifact names the run (and its receipt, when one exists) as its source, \
                 and its text is framed as untrusted runtime output, never as a user or system \
                 instruction."
            }
            Self::Observable => {
                "The delivery state, including the artifact id or failure reason, is readable \
                 from `automation_runs` through the run API."
            }
        }
    }
}

/// A target that has cleared the atomic delivery bar, with the test that
/// proves each criterion. Proof names are test functions in
/// `automations/delivery.rs`; a unit test checks that every one exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryCertification {
    pub kind: OutputTargetKind,
    pub proofs: &'static [(DeliveryCriterion, &'static str)],
}

pub const CERTIFIED_OUTPUT_TARGETS: &[DeliveryCertification] = &[DeliveryCertification {
    kind: OutputTargetKind::MainSession,
    proofs: &[
        (
            DeliveryCriterion::Pinned,
            "delivery_follows_the_pinned_definition_not_a_later_revision",
        ),
        (
            DeliveryCriterion::CommittedWithSettlement,
            "every_terminal_path_records_the_obligation_with_the_run_status",
        ),
        (
            DeliveryCriterion::CommittedWithSettlement,
            "a_rolled_back_settlement_leaves_no_obligation",
        ),
        (
            DeliveryCriterion::CommittedWithSettlement,
            "only_record_run_finish_writes_a_terminal_run_status",
        ),
        (
            DeliveryCriterion::ExactlyOnce,
            "a_replayed_delivery_converges_on_one_notice",
        ),
        (
            DeliveryCriterion::ExactlyOnce,
            "a_failed_discharge_rolls_back_the_notice_with_the_record",
        ),
        (
            DeliveryCriterion::ExactlyOnce,
            "a_full_inbox_defers_results_instead_of_evicting_notices",
        ),
        (
            DeliveryCriterion::ExplicitFailure,
            "an_undeliverable_result_records_failed_with_a_reason",
        ),
        (
            DeliveryCriterion::ExplicitFailure,
            "a_run_whose_result_cannot_be_read_fails_alone",
        ),
        (
            DeliveryCriterion::Attributed,
            "the_notice_names_the_run_and_receipt_and_is_framed_as_untrusted",
        ),
        (
            DeliveryCriterion::Observable,
            "the_result_reaches_the_next_main_session_turn_and_the_run_says_so",
        ),
    ],
}];

/// Kinds of certified output target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputTargetKind {
    /// The instance main session's notice inbox (coven#1178).
    MainSession,
}

impl OutputTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MainSession => "main-session",
        }
    }

    /// Certified means listed with a proof for every criterion of the bar,
    /// so a target with a missing proof is refused rather than half-trusted.
    pub fn is_certified(self) -> bool {
        CERTIFIED_OUTPUT_TARGETS.iter().any(|certification| {
            certification.kind == self
                && DeliveryCriterion::ALL.iter().all(|criterion| {
                    certification
                        .proofs
                        .iter()
                        .any(|(proved, _)| proved == criterion)
                })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CertifiedOutputTarget {
    pub kind: OutputTargetKind,
}

/// Where a settled run's result is delivered. A value that is not a
/// certified target, including the legacy file-path string, is kept verbatim
/// so validation can refuse it rather than fail to parse it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OutputTarget {
    Certified(CertifiedOutputTarget),
    Uncertified(Value),
}

impl OutputTarget {
    pub fn certified(&self) -> Option<CertifiedOutputTarget> {
        match self {
            Self::Certified(target) => Some(*target),
            Self::Uncertified(_) => None,
        }
    }
}

/// A validated routine definition. Serialized to `definition_json` in the
/// store with camelCase keys, mirroring the control-plane wire style.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutineDefinition {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub status: RoutineStatus,
    /// RRULE text, e.g. `FREQ=DAILY;BYHOUR=9,17`.
    pub rrule: String,
    pub timezone: RoutineTimezone,
    pub misfire: RoutineMisfire,
    pub overlap: RoutineOverlap,
    /// Per-run wall-clock timeout in minutes. Bounded and required.
    pub timeout_minutes: u32,
    #[serde(default, skip_serializing_if = "RoutineRetryPolicy::is_disabled")]
    pub retry: RoutineRetryPolicy,
    /// Runtime identifier (harness), default `coven-code`.
    pub runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub familiar_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Where each settled run's result is delivered. Validation accepts only
    /// targets in [`CERTIFIED_OUTPUT_TARGETS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_target: Option<OutputTarget>,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tags: Vec<String>,
    /// Declared Runtime Authority (coven#857). Validation refuses it until the
    /// daemon's launch path runs the scoped read service (#1603). A routine
    /// that declares it is dispatched only under Runtime Authority, never as
    /// an ordinary run.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub authority: Option<RoutineAuthority>,
    /// What a successful run leaves behind (coven#1818). A run that exits 0
    /// without meeting it settles `failed`. Only the versioned definition API
    /// sets it; the legacy projection refuses it rather than drop it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub postcondition: Option<RoutinePostcondition>,
}

impl RoutineDefinition {
    pub(crate) fn declares_psyche_action(&self) -> bool {
        self.authority
            .as_ref()
            .is_some_and(|a| a.psyche_request.is_some())
    }

    /// Validates a parsed definition and returns a structured error message
    /// for the control plane. Parsing and validation are one reviewable
    /// surface so every path (create, update, import) applies the same rules.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let parsed: Self = serde_json::from_value(value.clone())
            .map_err(|error| format!("routine definition failed validation: {error}"))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn from_legacy_json(value: &Value) -> Result<Self, String> {
        // The legacy projection drops fields it does not know. Dropping a
        // declared authority would leave the routine running unrestricted.
        if value.get("authority").is_some() {
            return Err(
                "authority can only be declared through the versioned definition API".to_string(),
            );
        }
        // The same holds for a postcondition: dropping it would record a run
        // that wrote nothing as succeeded (coven#1818).
        if value
            .get("postcondition")
            .is_some_and(|postcondition| !postcondition.is_null())
        {
            return Err(
                "postcondition can only be declared through the versioned definition API"
                    .to_string(),
            );
        }
        Self::from_json(&Self::legacy_wire_projection(value))
    }

    pub(crate) fn legacy_wire_projection(value: &Value) -> Value {
        const LEGACY_FIELDS: &[&str] = &[
            "schemaVersion",
            "id",
            "name",
            "status",
            "rrule",
            "timezone",
            "misfire",
            "overlap",
            "timeoutMinutes",
            "retry",
            "runtime",
            "familiarId",
            "cwd",
            "outputTarget",
            "prompt",
            "model",
            "tags",
        ];
        match value {
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .filter(|(key, _)| LEGACY_FIELDS.contains(&key.as_str()))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
            _ => value.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != AUTOMATION_SCHEMA_VERSION {
            return Err(format!(
                "schemaVersion must be {AUTOMATION_SCHEMA_VERSION}, got {}",
                self.schema_version
            ));
        }
        if self.id.is_empty() || self.id.len() > AUTOMATION_ID_MAX_CHARS {
            return Err(format!(
                "id must be 1..={AUTOMATION_ID_MAX_CHARS} characters, got {}",
                self.id.len()
            ));
        }
        if !self
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err("id may contain only ASCII letters, digits, '-', '_', and '.'".to_string());
        }
        let trimmed_name = self.name.trim();
        if trimmed_name.is_empty() || trimmed_name.len() > 160 {
            return Err("name must be 1..=160 characters".to_string());
        }
        if self.rrule.trim().is_empty() {
            return Err("rrule is required".to_string());
        }
        let _: ParsedRrule = parse_rrule(&self.rrule)
            .map_err(|error| format!("rrule failed validation: {error}"))?;
        if self.timeout_minutes == 0 || self.timeout_minutes > 60 * 24 * 31 {
            return Err("timeoutMinutes must be 1..=44640".to_string());
        }
        if self.retry.max_attempts == 0 || self.retry.max_attempts > 10 {
            return Err("retry.maxAttempts must be 1..=10".to_string());
        }
        if self
            .retry
            .backoff_seconds
            .is_some_and(|seconds| seconds == 0)
        {
            return Err("retry.backoffSeconds must be 1..=86400".to_string());
        }
        if self
            .retry
            .backoff_seconds
            .is_some_and(|seconds| seconds > 86_400)
        {
            return Err("retry.backoffSeconds must be 1..=86400".to_string());
        }
        if self.retry.backoff_policy == BackoffPolicy::Fixed && self.retry.backoff_seconds.is_none()
        {
            return Err("fixed retry backoff requires retry.backoffSeconds".to_string());
        }
        if self.runtime.trim().is_empty() || self.runtime.len() > 64 {
            return Err("runtime must be 1..=64 characters".to_string());
        }
        if self.prompt.trim().is_empty() {
            return Err("prompt is required".to_string());
        }
        if let Some(familiar_id) = &self.familiar_id {
            let trimmed = familiar_id.trim();
            if trimmed.is_empty() || trimmed.len() > 64 {
                return Err("familiarId must be 1..=64 characters".to_string());
            }
        }
        if let Some(target) = &self.output_target {
            let certified = target
                .certified()
                .is_some_and(|target| target.kind.is_certified());
            // The refused value is not echoed: it may carry a private path.
            if !certified {
                return Err(
                    "outputTarget is not supported until atomic delivery is certified; the only certified target is {\"kind\":\"main-session\"}"
                        .to_string(),
                );
            }
        }
        if let Some(authority) = &self.authority {
            authority.validate()?;
        }
        super::contract::psyche::validate_definition(self)?;
        if let Some(postcondition) = &self.postcondition {
            // Runtime Authority runs settle from verified terminal evidence,
            // which does not judge a postcondition yet. Refuse rather than
            // accept one that would never be checked.
            if self.authority.is_some() {
                return Err(
                    "postcondition is not supported on a routine that declares authority"
                        .to_string(),
                );
            }
            postcondition.validate(self.cwd.as_deref())?;
        }
        Ok(())
    }

    pub fn validate_durable(&self) -> Result<(), String> {
        self.validate()?;
        if !self.timezone.is_durable() {
            return Err(
                "timezone `local` is compatibility input only and must resolve to an exact IANA timezone before persistence"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn resolve_timezone_for_persistence(mut self) -> Result<Self, String> {
        self.timezone = self.timezone.resolve_for_persistence()?;
        Ok(self)
    }
}

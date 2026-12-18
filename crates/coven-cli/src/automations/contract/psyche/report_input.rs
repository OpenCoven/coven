//! The only dynamic source allowed by a disposable-report definition.
//! This policy belongs to Coven. The worker still receives a normal v2 request.
use super::*;
use crate::automations::contract::canonical_json::MAX_SAFE_INTEGER;
use anyhow::{ensure, Context};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum InputProjection {
    #[serde(rename = "disposable-report.v1")]
    DisposableReportV1,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    pub dependencies: String,
    pub revision: u64,
    outcome: Value,
}

// The root object and each scalar leaf each count as one level.
fn bounded(value: &Value, levels: u8) -> bool {
    if levels == 0 {
        return false;
    }
    match value {
        Value::Number(n) => n
            .as_i64()
            .is_some_and(|v| v.unsigned_abs() <= MAX_SAFE_INTEGER),
        Value::Array(a) => a.iter().all(|v| bounded(v, levels - 1)),
        Value::Object(o) => o.values().all(|v| bounded(v, levels - 1)),
        _ => true,
    }
}

fn outcome(value: &Value) -> Result<String> {
    ensure!(
        value.as_object().is_some_and(|o| !o.is_empty()) && bounded(value, 16),
        "invalid disposable outcome"
    );
    Ok(String::from_utf8(canonicalize(value)?)?)
}

pub(super) fn validate_template(request: &PsycheRequest) -> Result<()> {
    let PsycheRequest::Pair(pair) = request else {
        anyhow::bail!("a report requires a digest pair")
    };
    let expected = serde_json::from_str(&pair.text)?;
    ensure!(
        pair.profile() == OUTCOME_PAIR_PROFILE
            && outcome(&expected)? == pair.text
            && pair.expected_digest.as_ref() == Some(&digest(&expected)?),
        "invalid report expectation"
    );
    // Even the expected state must fit in the smallest valid envelope.
    Report {
        dependencies: digest(&expected)?,
        revision: 1,
        outcome: expected,
    }
    .validate()
}

impl Report {
    fn validate(&self) -> Result<()> {
        outcome(&self.outcome)?;
        ensure!(
            (1..=MAX_SAFE_INTEGER).contains(&self.revision)
                && known_digest(&self.dependencies)
                && canonicalize(self)?.len() <= 4096,
            "invalid report"
        );
        Ok(())
    }

    pub(crate) fn parse(source: &str) -> Result<Self> {
        ensure!(source.len() <= 4096, "oversized report");
        let report: Self = serde_json::from_str(source)?;
        report.validate()?;
        ensure!(
            canonicalize(&report)? == source.as_bytes(),
            "noncanonical report"
        );
        Ok(report)
    }

    pub(crate) fn restore(request: &PsycheRequest, evidence: &Value) -> Result<Self> {
        let report = Self {
            revision: evidence["revision"]
                .as_u64()
                .context("missing report revision")?,
            dependencies: evidence["dependencies"]
                .as_str()
                .context("missing dependencies")?
                .to_owned(),
            outcome: serde_json::from_str(request.text().context("missing outcome")?)?,
        };
        report.validate()?;
        Ok(report)
    }

    pub(crate) fn request(&self, template: &PsycheRequest) -> Result<PsycheRequest> {
        let PsycheRequest::Pair(mut pair) = template.clone() else {
            anyhow::bail!("missing digest pair")
        };
        ensure!(
            pair.profile() == OUTCOME_PAIR_PROFILE,
            "unsupported report checker"
        );
        pair.text = outcome(&self.outcome)?;
        Ok(PsycheRequest::Pair(pair))
    }
}

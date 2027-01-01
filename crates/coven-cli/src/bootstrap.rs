//! Strictly read-only, non-migrating runtime bootstrap snapshot (`coven bootstrap --json`).
//!
//! Collapses startup discovery (`--version`, `config paths`, audit schema state,
//! `engine status`, `adapter list`, `familiars`) into a single read-only CLI
//! invocation without opening SQLite in read-write mode, creating sidecars,
//! initializing `COVEN_HOME`, or spawning more than one engine probe.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::{
    cockpit_sources::{self, FamiliarDto},
    config_paths::{self, PathsReport},
    engine,
    harness::{self, HarnessSummary},
    run_budget, runtime_compatibility, STORE_FILE_NAME,
};

pub const SCHEMA: &str = "coven.bootstrap";
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct BootstrapReport {
    pub schema: &'static str,
    pub version: u32,
    pub cli: BootstrapCli,
    pub paths: PathsReport,
    pub audit_schema: BootstrapAuditSchema,
    pub engine: BootstrapEngine,
    pub adapters: Vec<HarnessSummary>,
    pub familiars: Vec<FamiliarDto>,
}

#[derive(Debug, Serialize)]
pub struct BootstrapCli {
    pub version: String,
    pub pinned_engine: &'static str,
}

#[derive(Debug, Serialize)]
pub struct BootstrapAuditSchema {
    pub state: &'static str,
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct BootstrapEngine {
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    pub pin: &'static str,
}

fn normalized_cli_version(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.strip_prefix('v') {
        Some(rest) if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) => rest.to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// Collect a strictly read-only bootstrap snapshot against `coven_home`.
pub fn collect_at(coven_home: &Path) -> Result<BootstrapReport> {
    let paths = config_paths::report();
    let audit =
        runtime_compatibility::inspect_audit_schema_status(&coven_home.join(STORE_FILE_NAME));
    let engine = inspect_engine_read_only(coven_home);
    let adapters = harness::configured_harnesses()?;
    let familiars = cockpit_sources::read_familiars(coven_home)?;

    Ok(BootstrapReport {
        schema: SCHEMA,
        version: SCHEMA_VERSION,
        cli: BootstrapCli {
            version: normalized_cli_version(env!("COVEN_VERSION_DESC")),
            pinned_engine: engine::pinned_version(),
        },
        paths,
        audit_schema: BootstrapAuditSchema {
            state: audit.state,
            code: audit.code,
            version: audit.version,
        },
        engine,
        adapters,
        familiars,
    })
}

fn inspect_engine_read_only(coven_home: &Path) -> BootstrapEngine {
    let Some(resolved) = engine::resolve() else {
        return BootstrapEngine {
            installed: false,
            path: None,
            version: None,
            source: None,
            pin: engine::pinned_version(),
        };
    };

    let cached_version = resolved.path.canonicalize().ok().and_then(|canonical| {
        run_budget::cache::read_cached_engine_version(coven_home, &canonical, false)
    });
    let version = cached_version.unwrap_or_else(|| {
        engine::engine_version(&resolved.path)
            .map(|(a, b, c)| format!("{a}.{b}.{c}"))
            .unwrap_or_else(|_| "unknown".to_owned())
    });

    BootstrapEngine {
        installed: true,
        path: Some(resolved.path.display().to_string()),
        version: Some(version),
        source: Some(crate::engine_source_label(&resolved.source)),
        pin: engine::pinned_version(),
    }
}

/// Render a concise human-readable summary for `coven bootstrap` (without `--json`).
pub fn render_human(report: &BootstrapReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Coven bootstrap (cli {}, pinned engine {})\n",
        report.cli.version, report.cli.pinned_engine
    ));
    out.push_str(&format!(
        "  Audit schema: {} ({})\n",
        report.audit_schema.state, report.audit_schema.code
    ));
    if report.engine.installed {
        out.push_str(&format!(
            "  Engine:       {} ({}, {})\n",
            report.engine.version.as_deref().unwrap_or("unknown"),
            report.engine.source.unwrap_or("unknown"),
            report.engine.path.as_deref().unwrap_or("unknown")
        ));
    } else {
        out.push_str("  Engine:       not installed\n");
    }
    out.push_str(&format!("  Adapters:     {}\n", report.adapters.len()));
    out.push_str(&format!("  Familiars:    {}\n", report.familiars.len()));
    out
}

pub fn run(json: bool) -> Result<()> {
    let home = crate::coven_home_dir()?;
    let report = collect_at(&home)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_human(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_budget::cache::{
        capture_file_identity, write_atomic_record, CachedCapabilities, CapabilityCacheRecord,
    };

    #[test]
    fn normalized_cli_version_strips_leading_v_before_digits() {
        assert_eq!(normalized_cli_version("v0.5.5"), "0.5.5");
        assert_eq!(
            normalized_cli_version("v0.5.5-2-g510dcfe1"),
            "0.5.5-2-g510dcfe1"
        );
        assert_eq!(normalized_cli_version("0.5.4"), "0.5.4");
        assert_eq!(normalized_cli_version("version-dev"), "version-dev");
    }

    #[test]
    fn collect_at_nonexistent_home_creates_nothing_and_reports_absent_store() -> Result<()> {
        let root = tempfile::tempdir()?;
        let missing_home = root.path().join("never-created-home");
        let report = collect_at(&missing_home)?;

        assert_eq!(report.schema, SCHEMA);
        assert_eq!(report.version, SCHEMA_VERSION);
        assert_eq!(report.audit_schema.state, "absent");
        assert_eq!(report.audit_schema.code, "WARD_AUDIT_SCHEMA_STATE_ABSENT");
        assert!(report.familiars.is_empty());
        assert!(
            !missing_home.exists(),
            "bootstrap must never create COVEN_HOME"
        );
        let text = render_human(&report);
        assert!(text.contains("Coven bootstrap"));
        assert!(text.contains("Audit schema: absent"));
        Ok(())
    }

    #[test]
    fn collect_at_reads_familiars_manifest_without_opening_sqlite() -> Result<()> {
        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        std::fs::create_dir_all(&coven_home)?;
        std::fs::write(
            coven_home.join("familiars.toml"),
            "[[familiar]]\nid = \"finch\"\nname = \"Finch\"\n",
        )?;

        let report = collect_at(&coven_home)?;
        assert_eq!(report.familiars.len(), 1);
        assert_eq!(report.familiars[0].id, "finch");
        assert_eq!(report.familiars[0].name, "Finch");
        assert_eq!(
            std::fs::read_dir(&coven_home)?.count(),
            1,
            "bootstrap must not create sqlite or lock files beside familiars.toml"
        );
        Ok(())
    }

    #[test]
    fn warm_cache_supplies_engine_version_read_only() -> Result<()> {
        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        let fake_engine = root.path().join("coven-code");
        std::fs::write(&fake_engine, b"fake-binary")?;
        let canonical = fake_engine.canonicalize()?;
        let identity = capture_file_identity(&canonical)?;
        let caps = CachedCapabilities {
            engine_contract_version: 1,
            run_budget_version: 1,
            flag: "--max-turns".to_owned(),
            minimum: 1,
            maximum: u32::MAX,
            default: 10,
            exhausted_outcome: "turn_budget_exhausted".to_owned(),
            one_shot_exhausted_exit_code: 1,
            stream_eof_exit_code: 0,
        };
        write_atomic_record(
            &coven_home,
            &CapabilityCacheRecord::new(identity, caps, Some("0.9.4".to_owned())),
        )?;

        assert_eq!(
            run_budget::cache::read_cached_engine_version(&coven_home, &canonical, false)
                .as_deref(),
            Some("0.9.4")
        );
        Ok(())
    }
}

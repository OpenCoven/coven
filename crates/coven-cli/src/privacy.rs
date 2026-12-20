use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::SystemTime;

use anyhow::{Context, Result};
use regex::{Regex, RegexSet};
use serde::Deserialize;
use serde_json::{Map, Value};

const REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacyConfig {
    pub persist_raw_artifacts: bool,
    pub raw_artifact_retention_days: u64,
    pub log_retention_days: u64,
    pub extra_patterns: Vec<String>,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            persist_raw_artifacts: false,
            raw_artifact_retention_days: 7,
            log_retention_days: 30,
            extra_patterns: Vec::new(),
        }
    }
}

/// Snapshot of the privacy-related process env vars. Production takes the
/// snapshot once per load via [`PrivacyEnv::from_process`]; tests construct
/// values directly so they never mutate process env.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PrivacyEnv {
    persist_raw_artifacts: Option<String>,
    raw_artifact_retention_days: Option<String>,
    log_retention_days: Option<String>,
}

impl PrivacyEnv {
    fn from_process() -> Self {
        Self {
            persist_raw_artifacts: std::env::var_os("COVEN_PERSIST_RAW_ARTIFACTS")
                .map(|value| value.to_string_lossy().into_owned()),
            raw_artifact_retention_days: std::env::var("COVEN_RAW_ARTIFACT_RETENTION_DAYS").ok(),
            log_retention_days: std::env::var("COVEN_LOG_RETENTION_DAYS").ok(),
        }
    }
}

/// Env overrides beat file and settings values; callers apply this last.
fn apply_env_overrides(config: &mut PrivacyConfig, privacy_env: &PrivacyEnv) {
    if let Some(value) = &privacy_env.persist_raw_artifacts {
        config.persist_raw_artifacts = env_truthy(value);
    }
    if let Some(value) = privacy_env
        .raw_artifact_retention_days
        .as_deref()
        .and_then(parse_positive_u64)
    {
        config.raw_artifact_retention_days = value;
    }
    if let Some(value) = privacy_env
        .log_retention_days
        .as_deref()
        .and_then(parse_positive_u64)
    {
        config.log_retention_days = value;
    }
}

pub fn load_config(coven_home: &Path) -> Result<PrivacyConfig> {
    load_config_with_env(coven_home, &PrivacyEnv::from_process())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrivacyFileStamp {
    Missing,
    Present {
        len: u64,
        modified: Option<SystemTime>,
        #[cfg(unix)]
        dev: u64,
        #[cfg(unix)]
        ino: u64,
    },
}

fn privacy_file_stamp(path: &Path) -> Result<PrivacyFileStamp> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            #[cfg(unix)]
            let (dev, ino) = {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            };
            Ok(PrivacyFileStamp::Present {
                len: meta.len(),
                modified: meta.modified().ok(),
                #[cfg(unix)]
                dev,
                #[cfg(unix)]
                ino,
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PrivacyFileStamp::Missing),
        Err(error) => Err(error).with_context(|| format!("failed to stat {}", path.display())),
    }
}

/// Precompiled privacy configuration with fast `RegexSet` pre-checks for both
/// built-in and configured `extra_patterns`.
pub(crate) struct CompiledPrivacyConfig {
    pub(crate) config: PrivacyConfig,
    extra_set: Option<RegexSet>,
    extra_regexes: Vec<Regex>,
}

impl CompiledPrivacyConfig {
    pub(crate) fn from_config(config: PrivacyConfig) -> Self {
        let mut valid_sources = Vec::new();
        let mut extra_regexes = Vec::new();
        for pattern in &config.extra_patterns {
            if let Ok(regex) = Regex::new(pattern) {
                valid_sources.push(pattern.as_str());
                extra_regexes.push(regex);
            }
        }
        let extra_set = (!valid_sources.is_empty())
            .then(|| RegexSet::new(&valid_sources).ok())
            .flatten();
        Self {
            config,
            extra_set,
            extra_regexes,
        }
    }

    pub(crate) fn default_shared() -> Arc<Self> {
        static DEFAULT: OnceLock<Arc<CompiledPrivacyConfig>> = OnceLock::new();
        Arc::clone(DEFAULT.get_or_init(|| Arc::new(Self::from_config(PrivacyConfig::default()))))
    }

    pub(crate) fn redact_text_cow<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let matches_built_in = built_in_pattern_set().is_match(text);
        let mut out = Cow::Borrowed(text);
        if matches_built_in {
            for regex in built_in_patterns() {
                if let Cow::Owned(replaced) = regex.replace_all(out.as_ref(), REDACTED) {
                    out = Cow::Owned(replaced);
                }
            }
        }
        // Custom rules see the output of the built-ins. The set is only an
        // optimization: individually compiled rules still apply if it failed.
        if self
            .extra_set
            .as_ref()
            .is_none_or(|set| set.is_match(out.as_ref()))
        {
            for regex in &self.extra_regexes {
                if let Cow::Owned(replaced) = regex.replace_all(out.as_ref(), REDACTED) {
                    out = Cow::Owned(replaced);
                }
            }
        }
        out
    }

    pub(crate) fn redact_payload_json_cow<'a>(
        &self,
        payload_json: &'a str,
    ) -> (Cow<'a, str>, bool) {
        match serde_json::from_str::<Value>(payload_json) {
            Ok(mut value) => {
                if redact_value_in_place(&mut value, self) {
                    (Cow::Owned(value.to_string()), true)
                } else {
                    (Cow::Borrowed(payload_json), false)
                }
            }
            Err(_) => match self.redact_text_cow(payload_json) {
                Cow::Borrowed(_) => (Cow::Borrowed(payload_json), false),
                Cow::Owned(redacted) => {
                    let changed = redacted != payload_json;
                    (Cow::Owned(redacted), changed)
                }
            },
        }
    }
}

struct CachedCompiledPrivacy {
    stamp: PrivacyFileStamp,
    env: PrivacyEnv,
    compiled: Arc<CompiledPrivacyConfig>,
}

const MAX_PRIVACY_CACHE_ENTRIES: usize = 64;

fn privacy_config_cache() -> &'static RwLock<HashMap<PathBuf, CachedCompiledPrivacy>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, CachedCompiledPrivacy>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Load a compiled privacy config for `coven_home`, reusing a cached copy when
/// `privacy.toml`'s file stamp and privacy env vars are unchanged.
pub(crate) fn load_compiled_config(coven_home: &Path) -> Result<Arc<CompiledPrivacyConfig>> {
    let path = coven_home.join("privacy.toml");
    let stamp = privacy_file_stamp(&path)?;
    let env = PrivacyEnv::from_process();

    if let Ok(cache) = privacy_config_cache().read() {
        if let Some(entry) = cache.get(coven_home) {
            if entry.stamp == stamp && entry.env == env {
                return Ok(Arc::clone(&entry.compiled));
            }
        }
    }

    let config = load_config_with_env(coven_home, &env)?;
    let compiled = if config == PrivacyConfig::default() {
        CompiledPrivacyConfig::default_shared()
    } else {
        Arc::new(CompiledPrivacyConfig::from_config(config))
    };

    if let Ok(mut cache) = privacy_config_cache().write() {
        if cache.len() >= MAX_PRIVACY_CACHE_ENTRIES && !cache.contains_key(coven_home) {
            cache.clear();
        }
        cache.insert(
            coven_home.to_path_buf(),
            CachedCompiledPrivacy {
                stamp,
                env,
                compiled: Arc::clone(&compiled),
            },
        );
    }

    Ok(compiled)
}

fn load_config_with_env(coven_home: &Path, privacy_env: &PrivacyEnv) -> Result<PrivacyConfig> {
    let mut config = PrivacyConfig::default();
    let path = coven_home.join("privacy.toml");
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let file_config: PrivacyConfigFile = toml::from_str(&raw)
                .with_context(|| format!("failed to parse {}", path.display()))?;
            if let Some(value) = file_config.persist_raw_artifacts {
                config.persist_raw_artifacts = value;
            }
            if let Some(value) = file_config.raw_artifact_retention_days {
                config.raw_artifact_retention_days = value;
            }
            if let Some(value) = file_config.log_retention_days {
                config.log_retention_days = value;
            }
            if let Some(value) = file_config.extra_patterns {
                config.extra_patterns = value;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    }

    apply_env_overrides(&mut config, privacy_env);

    Ok(config)
}

pub fn load_with_settings(
    coven_home: &Path,
    settings: Option<&crate::settings::Settings>,
) -> Result<PrivacyConfig> {
    load_with_settings_env(coven_home, settings, &PrivacyEnv::from_process())
}

fn load_with_settings_env(
    coven_home: &Path,
    settings: Option<&crate::settings::Settings>,
    privacy_env: &PrivacyEnv,
) -> Result<PrivacyConfig> {
    let mut config = load_config_with_env(coven_home, privacy_env)?;
    if let Some(settings) = settings.and_then(|settings| settings.coven_cli.privacy.as_ref()) {
        if let Some(value) = settings.persist_raw_artifacts {
            config.persist_raw_artifacts = value;
        }
        if let Some(value) = settings.raw_artifact_retention_days {
            config.raw_artifact_retention_days = value;
        }
        if let Some(value) = settings.log_retention_days {
            config.log_retention_days = value;
        }
        if let Some(value) = &settings.extra_patterns {
            config.extra_patterns = value.clone();
        }
    }

    // Re-apply env last so it wins over both file and settings values,
    // matching the original load order: file → env → settings → env.
    apply_env_overrides(&mut config, privacy_env);

    Ok(config)
}

pub fn redact_text(text: &str) -> String {
    redact_text_with_config(text, &PrivacyConfig::default())
}

pub fn redact_text_with_config(text: &str, config: &PrivacyConfig) -> String {
    let matches_built_in = built_in_pattern_set().is_match(text);
    if !matches_built_in && config.extra_patterns.is_empty() {
        return text.to_string();
    }
    let mut out = Cow::Borrowed(text);
    if matches_built_in {
        for regex in built_in_patterns() {
            if let Cow::Owned(replaced) = regex.replace_all(out.as_ref(), REDACTED) {
                out = Cow::Owned(replaced);
            }
        }
    }
    for pattern in &config.extra_patterns {
        if let Ok(regex) = Regex::new(pattern) {
            if let Cow::Owned(replaced) = regex.replace_all(out.as_ref(), REDACTED) {
                out = Cow::Owned(replaced);
            }
        }
    }
    out.into_owned()
}

#[cfg(test)]
pub fn redact_value(value: &Value) -> Value {
    redact_value_with_config(value, &PrivacyConfig::default())
}

pub fn redact_payload_json(payload_json: &str) -> String {
    redact_payload_json_with_config(payload_json, &PrivacyConfig::default())
}

pub fn redact_payload_json_with_config(payload_json: &str, config: &PrivacyConfig) -> String {
    match serde_json::from_str::<Value>(payload_json) {
        Ok(value) => redact_value_with_config(&value, config).to_string(),
        Err(_) => redact_text_with_config(payload_json, config),
    }
}

pub fn payload_preview(payload: &Value, max_chars: usize) -> String {
    let text = payload
        .get("text")
        .or_else(|| payload.get("message"))
        .or_else(|| payload.get("data"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| payload.to_string());
    truncate_chars(&redact_text(&text), max_chars)
}

#[derive(Debug, Deserialize)]
struct PrivacyConfigFile {
    persist_raw_artifacts: Option<bool>,
    raw_artifact_retention_days: Option<u64>,
    log_retention_days: Option<u64>,
    extra_patterns: Option<Vec<String>>,
}

fn env_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn parse_positive_u64(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().filter(|value| *value > 0)
}

fn redact_value_in_place(value: &mut Value, compiled: &CompiledPrivacyConfig) -> bool {
    match value {
        Value::String(text) => match compiled.redact_text_cow(text) {
            Cow::Borrowed(_) => false,
            Cow::Owned(redacted) => {
                let changed = redacted != *text;
                *text = redacted;
                changed
            }
        },
        Value::Array(values) => {
            let mut changed = false;
            for item in values {
                if redact_value_in_place(item, compiled) {
                    changed = true;
                }
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for (key, item) in map.iter_mut() {
                if secretish_name(key) {
                    let already_redacted =
                        matches!(item, Value::String(existing) if existing == REDACTED);
                    if !already_redacted {
                        *item = Value::String(REDACTED.to_string());
                        changed = true;
                    }
                } else if redact_value_in_place(item, compiled) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

fn redact_value_with_config(value: &Value, config: &PrivacyConfig) -> Value {
    match value {
        Value::String(text) => Value::String(redact_text_with_config(text, config)),
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| redact_value_with_config(value, config))
                .collect(),
        ),
        Value::Object(map) => {
            let mut redacted = Map::new();
            for (key, value) in map {
                let value = if secretish_name(key) {
                    Value::String(REDACTED.to_string())
                } else {
                    redact_value_with_config(value, config)
                };
                redacted.insert(key.clone(), value);
            }
            Value::Object(redacted)
        }
        other => other.clone(),
    }
}

pub fn secretish_name(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase().replace('-', "_");
    normalized == "authorization"
        || normalized == "cookie"
        || normalized == "set_cookie"
        || normalized.contains("api_key")
        || normalized.contains("apikey")
        || normalized.contains("access_token")
        || normalized.contains("refresh_token")
        || normalized.contains("auth_token")
        || normalized.contains("github_token")
        || normalized.contains("openai_api_key")
        || normalized.contains("anthropic_api_key")
        || normalized.contains("private_key")
        || normalized.contains("password")
        || normalized.contains("secret")
        || normalized.ends_with("_token")
        || normalized == "token"
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str("...");
    truncated
}

const BUILT_IN_PATTERN_SOURCES: &[&str] = &[
    r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
    r"(?im)\bAuthorization\s*:\s*(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+",
    r"(?im)\b(?:Cookie|Set-Cookie)\s*:\s*[^\r\n]+",
    r#"(?i)\b(?:OPENAI_API_KEY|ANTHROPIC_API_KEY|GITHUB_TOKEN|GH_TOKEN|API[_-]?KEY|ACCESS[_-]?TOKEN|REFRESH[_-]?TOKEN|AUTH[_-]?TOKEN|SECRET|PASSWORD|PRIVATE[_-]?KEY)\s*=\s*["']?[^"'\s]+"#,
    r#"(?i)\b(?:api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|secret|password|private[_-]?key)\s*[:=]\s*["']?[^"',\s}]+"#,
    r"\bsk-ant-[A-Za-z0-9_-]{20,}\b",
    r"\bsk-[A-Za-z0-9]{20,}\b",
    r"\bgh[pousr]_[A-Za-z0-9_]{20,}\b",
    r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
    r#"(?i)(?:https?://)[^\s"']*(?:gateway|private|internal)[^\s"']*"#,
    r#"(?i)([?&](?:token|key|secret|api_key|access_token)=)[^&\s"']+"#,
];

fn built_in_pattern_set() -> &'static RegexSet {
    static PATTERN_SET: OnceLock<RegexSet> = OnceLock::new();
    PATTERN_SET.get_or_init(|| {
        RegexSet::new(BUILT_IN_PATTERN_SOURCES).expect("valid privacy redaction regex set")
    })
}

fn built_in_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS
        .get_or_init(|| {
            BUILT_IN_PATTERN_SOURCES
                .iter()
                .map(|pattern| Regex::new(pattern).expect("valid privacy redaction regex"))
                .collect()
        })
        .as_slice()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_text_removes_common_secret_shapes() {
        let fake_openai = fake_openai_key();
        let fake_github = fake_github_token();
        let fake_anthropic = fake_anthropic_key();
        let fake_gateway = fake_gateway_url();
        let fake_env = format!("OPENAI_API_KEY={fake_openai}");
        let fake_private_key_body = "fake".repeat(7);
        let fake_private_key = format!(
            "{}\n{}\n{}",
            private_key_marker("BEGIN"),
            fake_private_key_body,
            private_key_marker("END")
        );
        let input = format!(
            "Authorization: Bearer {fake_openai}\nAuthorization: Basic dXNlcjpwYXNz\nCookie: session={fake_github}\n{fake_env}\nANTHROPIC_API_KEY={fake_anthropic}\nkey={fake_github}\nurl={fake_gateway}\n{fake_private_key}"
        );

        let redacted = redact_text(&input);

        for secret in [
            &fake_openai,
            &fake_github,
            &fake_anthropic,
            "dXNlcjpwYXNz",
            "fakegatewaytoken123",
            &fake_private_key_body,
        ] {
            assert!(
                !redacted.contains(secret),
                "fake secret survived redaction: {secret}"
            );
        }
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn redact_value_removes_secretish_object_fields_and_string_contents() {
        let fake_openai = fake_openai_key();
        let fake_github = fake_github_token();
        let fake_anthropic = fake_anthropic_key();
        let value = serde_json::json!({
            "message": format!("call me with bearer {fake_openai}"),
            "headers": {
                "authorization": format!("Bearer {fake_github}"),
                "cookie": format!("session={fake_anthropic}")
            },
            "nested": [{ "OPENAI_API_KEY": fake_openai }]
        });

        let redacted = redact_value(&value);
        let body = redacted.to_string();

        for secret in [&fake_openai, &fake_github, &fake_anthropic] {
            assert!(
                !body.contains(secret),
                "fake secret survived JSON redaction"
            );
        }
        assert!(body.contains("[REDACTED]"));
    }

    #[test]
    fn payload_preview_redacts_and_bounds_text_fields() {
        let fake_openai = fake_openai_key();
        let payload = serde_json::json!({
            "data": format!("{} {}", "x".repeat(300), fake_openai),
        });

        let preview = payload_preview(&payload, 80);

        assert!(!preview.contains(&fake_openai));
        assert!(preview.chars().count() <= 83);
        assert!(preview.ends_with("..."));
    }

    #[test]
    fn load_config_reads_file_and_env_overrides() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("privacy.toml"),
            r#"
persist_raw_artifacts = false
raw_artifact_retention_days = 9
log_retention_days = 41
extra_patterns = ["custom-sensitive-[0-9]+"]
"#,
        )?;

        let config = load_config_with_env(
            temp.path(),
            &PrivacyEnv {
                persist_raw_artifacts: Some("1".to_string()),
                ..Default::default()
            },
        )?;

        assert!(config.persist_raw_artifacts);
        assert_eq!(config.raw_artifact_retention_days, 9);
        assert_eq!(config.log_retention_days, 41);
        assert_eq!(config.extra_patterns, vec!["custom-sensitive-[0-9]+"]);
        assert_eq!(
            redact_text_with_config("custom-sensitive-1234", &config),
            "[REDACTED]"
        );
        Ok(())
    }

    #[test]
    fn settings_override_toml_but_env_still_wins() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("privacy.toml"),
            r#"
persist_raw_artifacts = false
raw_artifact_retention_days = 9
log_retention_days = 41
extra_patterns = ["toml-secret"]
"#,
        )?;
        let settings = crate::settings::Settings {
            coven_cli: crate::settings::CovenCliSettings {
                privacy: Some(crate::settings::PrivacySettings {
                    persist_raw_artifacts: Some(false),
                    raw_artifact_retention_days: Some(3),
                    log_retention_days: Some(4),
                    extra_patterns: Some(vec!["jsonc-secret".to_string()]),
                }),
                ..Default::default()
            },
        };

        let loaded = load_with_settings_env(
            temp.path(),
            Some(&settings),
            &PrivacyEnv {
                persist_raw_artifacts: Some("1".to_string()),
                ..Default::default()
            },
        )?;

        assert!(loaded.persist_raw_artifacts);
        assert_eq!(loaded.raw_artifact_retention_days, 3);
        assert_eq!(loaded.log_retention_days, 4);
        assert_eq!(loaded.extra_patterns, vec!["jsonc-secret"]);
        Ok(())
    }

    #[test]
    fn env_retention_day_overrides_apply_only_when_positive_numbers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join("privacy.toml"),
            "raw_artifact_retention_days = 9\nlog_retention_days = 41\n",
        )?;

        let overridden = load_config_with_env(
            temp.path(),
            &PrivacyEnv {
                raw_artifact_retention_days: Some("2".to_string()),
                log_retention_days: Some(" 5 ".to_string()),
                ..Default::default()
            },
        )?;
        assert_eq!(overridden.raw_artifact_retention_days, 2);
        assert_eq!(overridden.log_retention_days, 5);

        // Zero and non-numeric values are ignored, keeping the file values.
        let ignored = load_config_with_env(
            temp.path(),
            &PrivacyEnv {
                raw_artifact_retention_days: Some("0".to_string()),
                log_retention_days: Some("not-a-number".to_string()),
                ..Default::default()
            },
        )?;
        assert_eq!(ignored.raw_artifact_retention_days, 9);
        assert_eq!(ignored.log_retention_days, 41);
        Ok(())
    }

    fn fake_openai_key() -> String {
        format!("sk-{}", "a".repeat(40))
    }

    fn fake_github_token() -> String {
        format!("ghp_{}", "b".repeat(40))
    }

    fn fake_anthropic_key() -> String {
        format!("sk-ant-{}", "c".repeat(40))
    }

    fn fake_gateway_url() -> String {
        "https://private-gateway.example.test/session?token=fakegatewaytoken123".to_string()
    }

    fn private_key_marker(boundary: &str) -> String {
        format!("-----{boundary} {}-----", "PRIVATE KEY")
    }

    #[test]
    fn compiled_privacy_runs_custom_rules_after_builtin_replacement() {
        let compiled = CompiledPrivacyConfig::from_config(PrivacyConfig {
            extra_patterns: vec![format!("prefix {}", regex::escape(REDACTED))],
            ..Default::default()
        });
        let input = format!("prefix {}", fake_openai_key());
        let expected = redact_text_with_config(&input, &compiled.config);
        assert_eq!(expected, REDACTED);
        assert_eq!(compiled.redact_text_cow(&input), expected);
    }

    #[test]
    fn compiled_privacy_keeps_individual_rules_without_a_combined_set() {
        let mut compiled = CompiledPrivacyConfig::from_config(PrivacyConfig {
            extra_patterns: vec!["fixture-marker".into()],
            ..Default::default()
        });
        // Model an aggregate compilation limit without allocating a large pattern set.
        compiled.extra_set = None;
        assert_eq!(compiled.redact_text_cow("fixture-marker"), REDACTED);
        assert!(matches!(
            compiled.redact_text_cow("clean"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn compiled_privacy_clean_text_is_zero_allocation_borrowed_and_matches_legacy() {
        let compiled = CompiledPrivacyConfig::from_config(PrivacyConfig {
            extra_patterns: vec!["CUSTOM_TOKEN_[0-9]+".to_string()],
            ..Default::default()
        });
        let clean = "normal compiler output line 42: all tests passed";
        assert!(matches!(compiled.redact_text_cow(clean), Cow::Borrowed(_)));

        let dirty = format!(
            "Authorization: Bearer {} and CUSTOM_TOKEN_9876",
            fake_openai_key()
        );
        let expected = redact_text_with_config(&dirty, &compiled.config);
        let actual = compiled.redact_text_cow(&dirty);
        assert!(matches!(actual, Cow::Owned(_)));
        assert_eq!(actual.as_ref(), expected);

        let clean_json = r#"{"data":"plain output"}"#;
        let (out_clean, sensitive_clean) = compiled.redact_payload_json_cow(clean_json);
        assert!(!sensitive_clean);
        assert!(matches!(out_clean, Cow::Borrowed(_)));

        let dirty_json = serde_json::json!({"data": dirty, "apiKey": "top-secret"}).to_string();
        let (out_dirty, sensitive_dirty) = compiled.redact_payload_json_cow(&dirty_json);
        assert!(sensitive_dirty);
        assert_eq!(
            out_dirty.as_ref(),
            redact_payload_json_with_config(&dirty_json, &compiled.config)
        );
    }

    #[test]
    fn compiled_privacy_cache_reloads_when_privacy_toml_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let initial = load_compiled_config(temp.path())?;
        assert!(!initial.config.persist_raw_artifacts);
        assert_eq!(
            initial.redact_text_cow("SENTINEL_1234").as_ref(),
            "SENTINEL_1234"
        );

        std::fs::write(
            temp.path().join("privacy.toml"),
            "persist_raw_artifacts = true\nextra_patterns = [\"SENTINEL_[0-9]+\"]\n",
        )?;
        let updated = load_compiled_config(temp.path())?;
        assert!(updated.config.persist_raw_artifacts);
        assert_eq!(updated.redact_text_cow("SENTINEL_1234").as_ref(), REDACTED);

        // Second load with unchanged file returns the cached Arc.
        let cached = load_compiled_config(temp.path())?;
        assert!(Arc::ptr_eq(&updated, &cached));

        // Removing privacy.toml invalidates the cache immediately.
        std::fs::remove_file(temp.path().join("privacy.toml"))?;
        let removed = load_compiled_config(temp.path())?;
        assert!(!removed.config.persist_raw_artifacts);
        assert_eq!(
            removed.redact_text_cow("SENTINEL_1234").as_ref(),
            "SENTINEL_1234"
        );
        Ok(())
    }
}

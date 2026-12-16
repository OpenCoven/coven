//! Asks a harness CLI which models the signed-in account can use.
//!
//! An adapter declares the listing as `models_command` (for example
//! `["models"]`). Coven runs the adapter's own executable with those
//! arguments and reads stdout: one model per line, the id first and an
//! optional label after a tab or two or more spaces. Nothing is cached, so the list
//! is whatever the harness reports at that moment.
//!
//! Coven never reads the harness's credentials. A harness that is not signed
//! in fails the listing itself, and its own message is shown.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;

/// How long a harness may take to print its model list.
pub(crate) const LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest harness message Coven repeats in an error.
const MAX_REASON_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ModelEntry {
    pub(crate) id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
}

/// Whether `id` can be passed on as a `--model` value: it starts with a
/// letter or digit and holds no whitespace or shell-significant character.
fn is_model_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':' | '/'))
}

/// Parse a harness's model listing. Lines that are not `<id>` or
/// `<id><two or more spaces><label>` are skipped, as are repeated ids.
pub(crate) fn parse_model_list(text: &str) -> Vec<ModelEntry> {
    let mut models: Vec<ModelEntry> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let (id, label) = match line.find(char::is_whitespace) {
            None => (line, None),
            Some(end) => {
                let rest = &line[end..];
                // A single space is a sentence ("Fetching models..."), not a
                // column gap.
                if !rest.starts_with("  ") && !rest.starts_with('\t') {
                    continue;
                }
                (
                    &line[..end],
                    Some(rest.trim()).filter(|label| !label.is_empty()),
                )
            }
        };
        if !is_model_id(id) || models.iter().any(|model| model.id == id) {
            continue;
        }
        models.push(ModelEntry {
            id: id.to_string(),
            label: label.map(str::to_string),
        });
    }
    models
}

/// The last non-empty line of a harness's stderr, shortened for an error.
fn harness_reason(stderr: &str) -> Option<String> {
    let line = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut reason: String = line.chars().take(MAX_REASON_CHARS).collect();
    if line.chars().count() > MAX_REASON_CHARS {
        reason.push('\u{2026}');
    }
    Some(reason)
}

fn read_all(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Run `program args` and return the models it lists.
///
/// Fails when the program cannot start, exits non-zero, runs past `timeout`,
/// or prints no model.
pub(crate) fn list_models(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<Vec<ModelEntry>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to start `{program}`"))?;
    let stdout = read_all(child.stdout.take().context("model listing has no stdout")?);
    let stderr = read_all(child.stderr.take().context("model listing has no stderr")?);

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("waiting for the model listing")? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(
                "`{program}` did not list its models within {} seconds",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();

    if !status.success() {
        match harness_reason(&stderr) {
            Some(reason) => anyhow::bail!("`{program}` could not list its models: {reason}"),
            None => anyhow::bail!("`{program}` could not list its models ({status})"),
        }
    }
    let models = parse_model_list(&stdout);
    anyhow::ensure!(
        !models.is_empty(),
        "`{program}` listed no models Coven could read"
    );
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, label: Option<&str>) -> ModelEntry {
        ModelEntry {
            id: id.to_string(),
            label: label.map(str::to_string),
        }
    }

    /// The opening and closing lines of the example in Google's headless
    /// documentation, including the `...` the documentation ends on.
    #[test]
    fn the_documented_agy_listing_parses_into_ids_and_labels() {
        let listing = "\
gemini-4-neon-xhigh           Gemini 4 Neon (XHigh)
gemini-pro-orchestrator-neon  Orchestrator (Neon)
gemini-3.8-flash-high         Gemini 3.8 Flash (High)
gemini-3.1-pro-high           Gemini 3.1 Pro (High)
...
";
        assert_eq!(
            parse_model_list(listing),
            [
                entry("gemini-4-neon-xhigh", Some("Gemini 4 Neon (XHigh)")),
                entry("gemini-pro-orchestrator-neon", Some("Orchestrator (Neon)")),
                entry("gemini-3.8-flash-high", Some("Gemini 3.8 Flash (High)")),
                entry("gemini-3.1-pro-high", Some("Gemini 3.1 Pro (High)")),
            ]
        );
    }

    /// The listing the real agy 1.5.27 printed for a signed-in account: one
    /// tab between id and label, and its progress line on stderr.
    #[test]
    fn the_captured_agy_listing_parses_every_model() {
        let models = parse_model_list(include_str!(
            "../tests/fixtures/agy/1.5.27/models.stdout.txt"
        ));
        assert_eq!(models.len(), 20);
        assert_eq!(
            models[0],
            entry("gemini-4-neon-high", Some("Gemini 4 Neon (High)"))
        );
        assert_eq!(
            models[13],
            entry(
                "gemini-pro-orchestrator-argon",
                Some("Orchestrator (Argon)")
            )
        );
    }

    #[test]
    fn a_bare_id_is_a_model_without_a_label() {
        assert_eq!(
            parse_model_list("gpt-5\n  provider/model:tag  \n"),
            [entry("gpt-5", None), entry("provider/model:tag", None)]
        );
    }

    #[test]
    fn prose_flags_and_repeats_are_not_models() {
        let listing = "\
Fetching available models...
--help  Show help
model-a  First
model-a  Again
bad;id  Label
";
        assert_eq!(parse_model_list(listing), [entry("model-a", Some("First"))]);
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Vec<String> {
        vec!["-c".to_string(), script.to_string()]
    }

    #[cfg(unix)]
    #[test]
    fn a_listing_command_returns_what_it_prints() -> Result<()> {
        let models = list_models(
            "/bin/sh",
            &sh("printf 'model-a  First\\nmodel-b\\n'; printf 'Fetching...\\n' >&2"),
            Duration::from_secs(30),
        )?;
        assert_eq!(
            models,
            [entry("model-a", Some("First")), entry("model-b", None)]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_listing_reports_the_harness_reason() {
        let Err(error) = list_models(
            "/bin/sh",
            &sh("printf 'Fetching available models...\\nError: Please sign in.\\n' >&2; exit 1"),
            Duration::from_secs(30),
        ) else {
            panic!("a non-zero exit must fail the listing");
        };
        assert!(
            format!("{error:#}").contains("Error: Please sign in."),
            "{error:#}"
        );
    }

    /// What agy 1.5.27 printed to stderr, exiting 1 at once, when signed out.
    #[cfg(unix)]
    #[test]
    fn the_captured_signed_out_listing_reports_the_sign_in_message() {
        let capture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/agy/1.5.27/models-signed-out.stderr.txt"
        );
        let mut args = sh("cat \"$0\" >&2; exit 1");
        args.push(capture.to_string());
        let Err(error) = list_models("/bin/sh", &args, LIST_TIMEOUT) else {
            panic!("a signed-out listing must fail");
        };
        assert!(
            format!("{error:#}").ends_with(
                "Error: Please sign in to view available models. Launch the CLI without arguments to sign in."
            ),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_listing_with_no_readable_model_is_an_error() {
        let Err(error) = list_models("/bin/sh", &sh("printf 'no models here\\n'"), LIST_TIMEOUT)
        else {
            panic!("an empty listing must fail");
        };
        assert!(
            format!("{error:#}").contains("listed no models"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_listing_that_does_not_finish_is_stopped() {
        let started = Instant::now();
        let Err(error) = list_models("/bin/sh", &sh("sleep 30"), Duration::from_millis(200)) else {
            panic!("a listing past its timeout must fail");
        };
        assert!(
            format!("{error:#}").contains("did not list its models"),
            "{error:#}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the command must be stopped, not waited for"
        );
    }
}

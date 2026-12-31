//! Narrow owner approval for Cave's v4 daily reflection. Never parse a prompt
//! into a command. Reconstruct the one permitted line from structured inputs.
use super::{contract::canonical_json::sha256_hex, definition::RoutineDefinition};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

// OpenCoven/coven-cave b0fa4d07, JOURNAL_CONTEXT_SCRIPT.content. A new
// script requires both review here and a new owner grant on the saved row.
const SCRIPT_SHA256: &str = "ba908f2e67508732a8de15768a38158902869192e1c3205d2e66e39ac8970d8b";
const STEP: &str =
    "Step 1. Gather the facts with this one command, exactly as written (it is read-only):";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Invocation {
    script: String,
    sha256: String,
    // familiar, journal root, optional workspace and optional board, in order.
    args: [String; 4],
}

fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./@:+,=-".contains(&b))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

impl Invocation {
    fn step(&self) -> String {
        let line = std::iter::once(&self.script)
            .chain(&self.args)
            .map(|s| shell_word(s))
            .collect::<Vec<_>>()
            .join(" ");
        format!("{STEP}\n```sh\n{line}\n```")
    }

    fn matches(&self, routine: &RoutineDefinition) -> Result<()> {
        let [fid, journal, workspace, board] = &self.args;
        ensure!(
            routine.id == format!("journal-reflection-{fid}")
                && routine.familiar_id.as_ref() == Some(fid)
                && routine.cwd.as_ref() == Some(journal)
                && routine.authority.is_none()
                && routine.tags.iter().any(|t| t == "journal"),
            "wrong journal routine or scope"
        );
        ensure!(
            self.sha256 == SCRIPT_SHA256
                && Path::new(&self.script).ends_with("routine-scripts/journal-context.sh")
                && !fid.is_empty()
                && fid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "unsupported journal command"
        );
        for (index, path) in [&self.script, journal, workspace, board]
            .into_iter()
            .enumerate()
        {
            if index >= 2 && path == "-" {
                continue;
            }
            ensure!(
                Path::new(path).is_absolute() && !path.chars().any(char::is_control),
                "invalid journal path"
            );
        }
        ensure!(
            routine.prompt.matches(STEP).count() == 1
                && routine.prompt.contains(&format!("\n{}\n", self.step())),
            "saved journal command differs"
        );
        Ok(())
    }

    fn verified_source(&self) -> Result<String> {
        use std::io::Read;
        let path = Path::new(&self.script);
        ensure!(
            path.symlink_metadata()?.is_file(),
            "expected a regular journal script"
        );
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path).context("open journal script")?;
        ensure!(file.metadata()?.is_file(), "invalid journal script");
        let mut bytes = Vec::new();
        file.take(65537).read_to_end(&mut bytes)?;
        ensure!(
            sha256_hex(&bytes) == SCRIPT_SHA256 && self.sha256 == SCRIPT_SHA256,
            "journal script changed"
        );
        Ok(String::from_utf8(bytes)?)
    }
}

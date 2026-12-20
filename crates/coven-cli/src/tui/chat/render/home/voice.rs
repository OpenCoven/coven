//! Explicitly invoked, local dictation. Output is an editable draft only.
//! Never run this helper in response to rendering, chat output or a paste.
use crate::pty_runner::{spawn_strict_child_process_tree, StrictChildProcessTree};
use crate::tui::cast::{intent::parse_chat_spell, CastIntent};
use std::{
    env,
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 4096;
const DEADLINE: Duration = Duration::from_secs(30);
const MISSING: &str =
    "Set COVEN_TUI_DICTATE to a trusted absolute executable, or use OS dictation.";
const FAILED: &str = "Dictation failed. Check your local model and microphone.";
const INVALID: &str = "No usable speech. Dictate one short message.";

pub(super) struct Voice {
    child: Child,
    tree: StrictChildProcessTree,
    deadline: Instant,
    output: Receiver<Result<String, String>>,
    text: Option<String>,
    exited: bool,
}

fn transcript(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() > MAX_BYTES {
        return Err(INVALID.into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| INVALID)?;
    let text = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if text.chars().any(|c| c.is_control()||matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')) {
        return Err(INVALID.into());
    }
    let text = text.trim();
    if text.is_empty()
        || text.starts_with(['/', ':', '!'])
        || !matches!(parse_chat_spell(text), Ok(CastIntent::NaturalSpell { .. }))
    {
        return Err(INVALID.into());
    }
    Ok(text.to_owned())
}

impl Voice {
    pub(super) fn start() -> Result<Self, String> {
        let path = env::var_os("COVEN_TUI_DICTATE")
            .map(PathBuf::from)
            .ok_or(MISSING)?;
        Self::launch(path)
    }

    fn launch(path: PathBuf) -> Result<Self, String> {
        if !path.is_absolute() || !path.is_file() {
            return Err(MISSING.into());
        }
        let executable = path.canonicalize().map_err(|_| MISSING)?;
        // Windows batch files can invoke a shell implicitly.
        #[cfg(windows)]
        if !executable
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(MISSING.into());
        }
        let mut cmd = Command::new(&executable);
        cmd.current_dir(executable.parent().ok_or(MISSING)?)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .env_clear();
        // No agent keys, chat text or project path passed to the helper.
        for key in [
            "COVEN_TUI_VOSK_MODEL",
            "HOME",
            "LANG",
            "XDG_RUNTIME_DIR",
            "PULSE_SERVER",
            "SYSTEMROOT",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
        ] {
            if let Some(value) = env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if let Some(path) = env::var_os("PATH") {
            let dirs = env::split_paths(&path).filter(|p| p.is_absolute());
            cmd.env("PATH", env::join_paths(dirs).map_err(|_| MISSING)?);
        }
        let (child, tree) = spawn_strict_child_process_tree(&mut cmd).map_err(|_| FAILED)?;
        let (tx, output) = mpsc::sync_channel(1);
        let mut voice = Self {
            child,
            tree,
            deadline: Instant::now() + DEADLINE,
            output,
            text: None,
            exited: false,
        };
        let pipe = voice.child.stdout.take().ok_or(FAILED)?;
        std::thread::Builder::new()
            .name("coven-dictation".into())
            .spawn(move || {
                let mut bytes = Vec::new();
                let result = pipe
                    .take((MAX_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|_| FAILED.to_owned())
                    .and_then(|_| transcript(&bytes));
                let _ = tx.send(result);
            })
            .map_err(|_| FAILED)?;
        Ok(voice)
    }

    /// The event loop polls while recording and drops the handle on any
    /// terminal result, context change or user cancellation.
    pub(super) fn poll(&mut self) -> Option<Result<String, String>> {
        if Instant::now() >= self.deadline {
            self.stop();
            return Some(Err("Dictation timed out.".into()));
        }
        if self.text.is_none() {
            match self.output.try_recv() {
                Ok(Ok(text)) => self.text = Some(text),
                Ok(Err(message)) => {
                    self.stop();
                    return Some(Err(message));
                }
                Err(TryRecvError::Disconnected) => {
                    self.stop();
                    return Some(Err(FAILED.into()));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if !self.exited {
            #[cfg(unix)]
            let done = crate::pty_runner::poll_child_exit_without_reaping(&self.child);
            #[cfg(not(unix))]
            let done = self.child.try_wait().map(|status| status.is_some());
            match done {
                Ok(false) => return None,
                Err(_) => {
                    self.stop();
                    return Some(Err(FAILED.into()));
                }
                Ok(true) => {
                    // End any remaining group members before releasing its ID.
                    let _ = self.tree.terminate_tree();
                    let status = self.child.wait();
                    self.exited = true;
                    if !status.is_ok_and(|s| s.success()) {
                        return Some(Err(FAILED.into()));
                    }
                }
            }
        }
        self.text.take().map(Ok)
    }

    fn stop(&mut self) {
        if !self.exited {
            self.tree.terminate(&mut self.child);
            let _ = self.child.wait();
            self.exited = true;
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_one_draft_but_no_commands_or_terminal_controls() {
        assert_eq!(
            transcript("  hello, 世界!\r\n".as_bytes()).unwrap(),
            "hello, 世界!"
        );
        for invalid in [
            "",
            "   ",
            " /kill",
            "!run",
            ":sage hello",
            "a\nb",
            "test\x1b[0m",
            "\u{202e}danger",
            "a\t",
        ] {
            assert!(transcript(invalid.as_bytes()).is_err());
        }
        assert!(transcript(&[255]).is_err());
        assert!(transcript(&[b'x'; MAX_BYTES + 1]).is_err());
    }
    #[test]
    fn rejects_relative_helper_paths() {
        assert!(Voice::launch(PathBuf::from("dictate")).is_err());
    }
}

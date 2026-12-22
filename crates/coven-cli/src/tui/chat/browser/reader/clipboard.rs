//! Copy actions and deliberate text hovers share this bounded writer. Repository text is data,
//! never an argument, shell command, keystroke or unencoded control sequence.
use base64::Engine;
use std::{
    io::{self, Write},
    sync::{
        mpsc::{self, Receiver},
        Arc,
    },
    thread,
};

pub(in crate::tui::chat) fn send(text: Arc<str>) -> Receiver<&'static str> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let message = if text.is_empty()
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            "Nothing safe to copy"
        } else if text.len() > 64 * 1024 {
            "Too large to copy · select text"
        } else if std::env::var_os("SSH_CONNECTION").is_none() && native(&text) {
            "Copied to clipboard"
        } else if terminal(&mut io::stdout().lock(), &text).is_ok() {
            "Copy sent · requires OSC 52"
        } else {
            "Clipboard unavailable"
        };
        let _ = tx.send(message);
    });
    rx
}

// Terminals do not acknowledge OSC 52 clipboard writes.
fn terminal(out: &mut impl Write, text: &str) -> io::Result<()> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    write!(out, "\x1b]52;c;{encoded}\x07")?;
    out.flush()
}

#[cfg(target_os = "macos")]
fn native(text: &str) -> bool {
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("/usr/bin/pbcopy")
        .env("LC_CTYPE", "en_US.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}

#[cfg(not(target_os = "macos"))]
fn native(_: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_encodes_data_and_refuses_large_or_unsafe_copies() {
        let mut out = vec![];
        terminal(&mut out, "$() \nλ").unwrap();
        assert_eq!(out, b"\x1b]52;c;JCgpIArOuw==\x07");
        assert_eq!(
            send("x".repeat(65537).into()).recv().unwrap(),
            "Too large to copy · select text"
        );
        assert_eq!(
            send("hi\x1b".into()).recv().unwrap(),
            "Nothing safe to copy"
        );
    }
}

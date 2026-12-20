//! Bounded, read-only projections of shell reports. No output string can
//! establish execution, change a permission, or select a different session.
use super::{edits, session::text, Kind, Row};
use crate::store::EventRecord;
use serde_json::Value;
use std::{collections::VecDeque, path::Path};

const MAX_RUNS: usize = 24;
const MAX_COMMAND: usize = 1024;
const MAX_OUTPUT: usize = 32 * 1024;

#[derive(Clone)]
pub(super) struct Anchor {
    pub event: String,
    pub seq: i64,
}

impl From<&EventRecord> for Anchor {
    fn from(e: &EventRecord) -> Self {
        Self {
            event: e.id.clone(),
            seq: e.seq,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Unknown,
    Success,
    Failed,
    Denied,
}

#[derive(Clone)]
pub(super) struct Run {
    pub start: Anchor,
    pub end: Option<Anchor>,
    pub location: Option<(String, usize)>,
    key: String,
    command: String,
    output: String,
    outcome: Outcome,
    code: Option<i32>,
    tests: Option<(bool, String)>,
}

pub(super) fn plain_path(p: &str) -> bool {
    p.chars().all(|c| c.is_alphanumeric() || "._-/".contains(c))
}

impl Run {
    pub fn id(&self) -> &str {
        &self.key
    }
    pub fn needs_attention(&self) -> bool {
        self.outcome != Outcome::Success || self.tests.as_ref().is_some_and(|(ok, _)| !*ok)
    }
    pub(super) fn command(&self) -> &str {
        &self.command
    }
    pub(super) fn failed(&self) -> bool {
        matches!(self.outcome, Outcome::Denied | Outcome::Failed)
            || self.tests.as_ref().is_some_and(|(ok, _)| !*ok)
    }
    pub(super) fn label(&self) -> &'static str {
        match (self.outcome, self.tests.as_ref()) {
            (Outcome::Denied, _) => "Permission denied",
            (_, Some((false, _))) => "Tests failed",
            (Outcome::Failed, _) => "Command failed",
            (Outcome::Success, Some((true, _))) => "Tests passed",
            (Outcome::Success, None) => "Command succeeded",
            (Outcome::Unknown, _) => "No result",
        }
    }
    fn next(&self) -> &'static str {
        match self.outcome {
            Outcome::Denied => "Review the permission decision before proposing another step.",
            Outcome::Unknown => "Inspect Activity for missing output. The outcome is unknown.",
            _ if self.needs_attention() => {
                "Inspect the failure and ask for a diagnosis before retrying."
            }
            _ => "Check the scope of the reported result against the requested work.",
        }
    }
    pub fn subject(&self, line: Option<usize>) -> String {
        let source = self
            .location
            .as_ref()
            .filter(|(p, _)| plain_path(p))
            .map(|(p, n)| format!(" at {p}:{}", line.unwrap_or(*n)))
            .unwrap_or_default();
        let n = self.end.as_ref().unwrap_or(&self.start).seq;
        format!(
            "the unverified harness report at event #{n}{source} ({})",
            self.label()
        )
    }
    pub fn task(&self) -> Row {
        // No command text or output is copied to the saved page.
        let seq = self.end.as_ref().unwrap_or(&self.start).seq;
        Row {
            id: String::new(),
            label: format!("Review #{} · {}", seq, self.label()),
            detail: format!(
                "Unverified harness report. {}\nA locates the original evidence.",
                self.next()
            ),
            kind: Kind::Task,
        }
    }
    pub fn row(&self) -> Row {
        let result = self.end.as_ref().map_or_else(
            || "No paired result".into(),
            |e| format!("Result #{} · {}", e.seq, e.event),
        );
        let exit = self
            .code
            .map_or_else(String::new, |n| format!(" · exit {n}"));
        let source = self
            .location
            .as_ref()
            .map_or_else(String::new, |(p, n)| format!("S  {p}:{n}\n"));
        let summary = self
            .tests
            .as_ref()
            .map_or_else(String::new, |(_, s)| format!("{s}\n"));
        Row {
            id: self.key.clone(),
            kind: Kind::Event,
            label: format!("{} · #{} · {}",self.label(),self.start.seq,text(&self.command,72).replace('\n'," ")),
            detail: format!("Harness report · unverified{exit}\n{summary}{source}{}\n\n{}\n\n{}\n\nCommand #{} · {}\n{result}",
                self.next(),self.command,self.output,self.start.seq,self.start.event),
        }
    }
    fn finish(
        &mut self,
        root: &str,
        e: &EventRecord,
        outcome: Outcome,
        code: Option<i32>,
        output: &str,
    ) {
        self.end = Some(e.into());
        self.outcome = outcome;
        self.code = code;
        self.output = text(output, 4096);
        if output.len() > MAX_OUTPUT {
            self.output.push_str("\n… partial result");
            return;
        }
        if outcome != Outcome::Denied {
            self.tests = summary(output);
            self.location = output.lines().find_map(|line| source(root, line.trim()));
        }
        if self.output.len() < output.len() {
            self.output.push_str("\n… excerpt");
        }
    }
}

fn seconds(value: &str) -> bool {
    let Some(number) = value.strip_suffix('s') else {
        return false;
    };
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    match number.split_once('.') {
        Some((whole, fraction)) => numeric(whole) && numeric(fraction),
        None => numeric(number),
    }
}

fn pytest(s: &str) -> Option<bool> {
    let (counts, duration) = s.split_once(" in ")?;
    if !seconds(duration) {
        return None;
    }
    let mut result = None;
    for field in counts.split(", ") {
        let (n, state) = field.split_once(' ')?;
        n.parse::<usize>().ok().filter(|n| *n > 0)?;
        match state {
            "error" | "errors" | "failed" => result = Some(false),
            "passed" => {
                result.get_or_insert(true);
            }
            "skipped" | "deselected" | "xfailed" | "xpassed" | "warning" | "warnings" => {}
            _ => return None,
        }
    }
    result
}

fn rust_tests(s: &str) -> Option<bool> {
    let (state, counts) = s.strip_prefix("test result: ")?.split_once(". ")?;
    let (passed, rest) = counts.split_once(" passed; ")?;
    let failed = rest.split_once(';')?.0.strip_suffix(" failed")?;
    match (
        state,
        passed.parse::<usize>().ok()?,
        failed.parse::<usize>().ok()?,
    ) {
        ("ok", n, 0) if n > 0 => Some(true),
        ("FAILED", _, n) if n > 0 => Some(false),
        _ => None,
    }
}

fn unittest_count(s: &str) -> Option<usize> {
    let (n, rest) = s.strip_prefix("Ran ")?.split_once(' ')?;
    let duration = rest
        .strip_prefix("test in ")
        .or_else(|| rest.strip_prefix("tests in "))?;
    if !seconds(duration) {
        return None;
    }
    n.parse().ok().filter(|n| *n > 0)
}

fn unittest_verdict(line: &str, total: usize) -> Option<bool> {
    if line == "OK" {
        return Some(true);
    }
    let (state, fields) = line.strip_suffix(')')?.split_once(" (")?;
    let mut failed = false;
    let mut ignored = 0usize;
    for field in fields.split(", ") {
        let (kind, count) = field.split_once('=')?;
        let n = count.parse::<usize>().ok().filter(|n| *n > 0)?;
        match kind {
            "failures" | "errors" | "unexpected successes" => failed = true,
            "skipped" | "expected failures" => ignored = ignored.checked_add(n)?,
            _ => return None,
        }
    }
    match state {
        "FAILED" if failed => Some(false),
        "OK" if !failed && total > ignored => Some(true),
        _ => None,
    }
}

// Only a paired tool result is eligible. Keep the original status line
// visible and never infer a test run from a command name or process exit.
fn summary(output: &str) -> Option<(bool, String)> {
    let mut found = None;
    let mut python = None;
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let s = line.trim_matches('=').trim();
        let verdict = python
            .take()
            .and_then(|n| unittest_verdict(line, n))
            .or_else(|| rust_tests(s))
            .or_else(|| pytest(s));
        python = unittest_count(line);
        if let Some(ok) = verdict {
            found = Some((ok, text(s, 160)));
            if !ok {
                break;
            }
        }
    }
    found
}

fn source(root: &str, line: &str) -> Option<(String, usize)> {
    let (path, n) = if let Some(file) = line.strip_prefix("File \"") {
        let (path, rest) = file.split_once("\", line ")?;
        (path, rest.split(',').next()?)
    } else {
        let s = line
            .strip_prefix("--> ")
            .or_else(|| line.split_once(" panicked at ").map(|v| v.1))
            .unwrap_or(line);
        let (path, rest) = s.split_once(':')?;
        (path, rest.split(':').next()?)
    };
    let n = n.parse::<usize>().ok().filter(|n| *n > 0)?;
    let path = Path::new(path)
        .strip_prefix(root)
        .ok()
        .map_or(path, |p| p.to_str().unwrap_or(""));
    let path = path.replace(std::path::MAIN_SEPARATOR, "/");
    let path = path.strip_prefix("./").unwrap_or(&path);
    (edits::relative(path) && path.contains('.')).then(|| (path.into(), n))
}

#[derive(Default)]
pub(super) struct Journal {
    pub entries: VecDeque<Run>,
    pub partial: bool,
    waiting: Vec<(String, String)>,
    pending: String,
    start: Option<Anchor>,
    last: Option<String>,
    within_event: usize,
}

impl Journal {
    fn add(&mut self, start: Anchor, command: &str) -> Option<String> {
        if command.trim().is_empty()
            || command.len() > MAX_COMMAND
            || command.contains(['\0', '\x1b', '\u{fffd}'])
        {
            self.partial = true;
            return None;
        }
        if self.entries.len() == MAX_RUNS {
            let old = self.entries.pop_front().unwrap();
            self.waiting.retain(|(_, key)| *key != old.key);
            self.partial = true;
        }
        // Live chat can join mid-session. Give each command the same key
        // when replaying the entire session, including batched tool calls.
        if self
            .entries
            .back()
            .is_some_and(|r| r.start.seq == start.seq)
        {
            self.within_event += 1;
        } else {
            self.within_event = 1;
        }
        let key = format!("run-{}-{}", start.seq, self.within_event);
        self.entries.push_back(Run {
            start,
            key: key.clone(),
            command: text(command, MAX_COMMAND),
            output: String::new(),
            location: None,
            outcome: Outcome::Unknown,
            code: None,
            tests: None,
            end: None,
        });
        Some(key)
    }

    pub fn reset(&mut self) {
        self.waiting.clear();
        self.start = None;
        self.last = None;
        self.pending.clear();
    }

    // Keep requests and results scoped to one harness stream. A result
    // with an unknown or ambiguous tool id never completes another call.
    pub fn copilot(&mut self, root: &str, e: &EventRecord, data: &str) {
        // --no-color can still emit SGR for bold labels. A final text
        // answer alone ("FAILED") is never evidence of a tool invocation.
        if data.len() > MAX_OUTPUT {
            return;
        }
        let plain = data.replace("\x1b[1m", "").replace("\x1b[22m", "");
        let mut lines = plain.lines();
        let Some(title) = lines.next().map(str::trim) else {
            return;
        };
        let Some(command) = lines.next().map(str::trim) else {
            return;
        };
        if !title.starts_with("✗ Shell ")
            || !title.contains("Permission denied")
            || lines.next().map(str::trim) != Some("Approval check")
            || !lines.next().is_some_and(|s| s.contains("✗ Denied,"))
        {
            return;
        }
        if self.add(e.into(), command).is_some() {
            self.entries
                .back_mut()
                .unwrap()
                .finish(root, e, Outcome::Denied, None, title);
        }
    }

    pub fn claude(&mut self, root: &str, e: &EventRecord, v: &Value) {
        if v["type"] == "result" {
            self.reset();
            return;
        }
        if v["type"] == "system" && v["subtype"] == "permission_denied" && v["tool_name"] == "Bash"
        {
            if let Some(i) = self
                .waiting
                .iter()
                .position(|(id, _)| v["tool_use_id"] == *id)
            {
                let (_, key) = self.waiting.remove(i);
                if let Some(run) = self.entries.iter_mut().find(|r| r.key == key) {
                    run.finish(
                        root,
                        e,
                        Outcome::Denied,
                        None,
                        v["message"].as_str().unwrap_or("Bash permission denied"),
                    );
                }
            }
            return;
        }
        let Some(parts) = v["message"]["content"].as_array() else {
            return;
        };
        for part in parts {
            if v["type"] == "assistant"
                && v["message"]["role"] == "assistant"
                && part["type"] == "tool_use"
                && part["name"] == "Bash"
            {
                let Some(id) = part["id"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 160)
                else {
                    continue;
                };
                if self.waiting.iter().any(|(other, _)| other == id) {
                    self.waiting.retain(|(other, _)| other != id);
                    self.partial = true;
                    continue;
                }
                if let Some(key) = part["input"]["command"]
                    .as_str()
                    .and_then(|s| self.add(e.into(), s))
                {
                    self.waiting.push((id.into(), key));
                }
            } else if v["type"] == "user" && part["type"] == "tool_result" {
                let Some(i) = self
                    .waiting
                    .iter()
                    .position(|(id, _)| part["tool_use_id"] == *id)
                else {
                    continue;
                };
                let (_, key) = self.waiting.remove(i);
                let Some(run) = self.entries.iter_mut().find(|r| r.key == key) else {
                    continue;
                };
                let Some(body) = part["content"].as_str() else {
                    continue;
                };
                let outcome = match part["is_error"].as_bool() {
                    Some(true)
                        if body.contains("permission to use Bash")
                            || body.contains("Permission to use Bash") =>
                    {
                        Outcome::Denied
                    }
                    Some(true) => Outcome::Failed,
                    Some(false) => Outcome::Success,
                    None => Outcome::Unknown,
                };
                run.finish(root, e, outcome, None, body);
            }
        }
    }

    // Codex prints a PTY header and a separate status line. Only match
    // reports starting on an event boundary and ending at this project.
    pub fn codex(&mut self, root: &str, e: &EventRecord, data: &str) {
        if data.starts_with("exec\n") || data.starts_with("shell\n") {
            self.reset();
            self.start = Some(e.into());
        }
        if let Some(start) = &self.start {
            if self.pending.len() + data.len() > MAX_COMMAND + root.len() + 64
                && !data.contains('\n')
            {
                self.partial = true;
                self.reset();
                return;
            }
            let (line, tail) = data
                .split_once('\n')
                .map_or((data, None), |(s, rest)| (s, Some(rest)));
            let body = if self.pending.is_empty() && (line == "exec" || line == "shell") {
                let Some(rest) = tail else { return };
                if rest.is_empty() {
                    return;
                }
                rest
            } else {
                data
            };
            let (chunk, rest) = body
                .split_once('\n')
                .map_or((body, None), |(s, rest)| (s, Some(rest)));
            if self.pending.len() + chunk.len() > MAX_COMMAND + root.len() + 16 {
                self.partial = true;
                self.reset();
                return;
            }
            self.pending.push_str(chunk);
            let Some(rest) = rest else { return };
            let start = start.clone();
            self.start = None;
            let header = std::mem::take(&mut self.pending);
            let Some(command) = header
                .strip_suffix(root)
                .and_then(|s| s.strip_suffix(" in "))
            else {
                return;
            };
            self.last = self.add(start, command);
            if !rest.is_empty() {
                self.status(root, e, rest);
            }
        } else {
            self.status(root, e, data);
        }
    }
    fn status(&mut self, root: &str, e: &EventRecord, data: &str) {
        if self.last.is_none() {
            return;
        }
        // A PTY read may divide a short status line. Never join across
        // an input, a different command header, or a non-status line.
        let (chunk, output) = data.split_once('\n').unwrap_or((data, ""));
        if self.pending.len() + chunk.len() > 64 {
            self.reset();
            return;
        }
        self.pending.push_str(chunk);
        if !data.contains('\n') && !chunk.ends_with(':') {
            return;
        }
        let line = std::mem::take(&mut self.pending);
        let Some(key) = self.last.take() else { return };
        let Some(run) = self.entries.back_mut().filter(|r| r.key == key) else {
            return;
        };
        let Some((status, duration)) = line
            .trim()
            .strip_suffix(':')
            .and_then(|s| s.split_once(" in "))
        else {
            return;
        };
        let millis = duration
            .strip_suffix("ms")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if !millis && !seconds(duration) {
            return;
        }
        let code = match status {
            "succeeded" => 0,
            other => match other
                .strip_prefix("exited ")
                .and_then(|c| c.parse::<i32>().ok())
            {
                Some(n) => n,
                None => return,
            },
        };
        run.finish(
            root,
            e,
            if code == 0 {
                Outcome::Success
            } else {
                Outcome::Failed
            },
            Some(code),
            output,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::chat::app::tests::output_event;
    use serde_json::json;

    fn event(n: i64) -> EventRecord {
        output_event(n, "demo", "")
    }

    #[test]
    fn command_keys_survive_late_attachment_and_distinguish_batched_calls() {
        let mut replay = Journal::default();
        let mut live = Journal::default();
        replay.add((&event(1)).into(), "earlier");
        for journal in [&mut replay, &mut live] {
            journal.add((&event(2)).into(), "first");
            journal.add((&event(2)).into(), "second");
        }
        assert_ne!(live.entries[0].id(), live.entries[1].id());
        assert_eq!(replay.entries[1].id(), live.entries[0].id());
        assert_eq!(replay.entries[2].id(), live.entries[1].id());
    }

    #[test]
    fn shell_reports_require_a_matching_header_and_adjacent_status() {
        let mut j = Journal::default();
        j.codex("/repo", &event(1), "exec\ncargo test in /other\n");
        j.codex("/repo", &event(2), " succeeded in 12ms:\n");
        assert!(j.entries.is_empty());
        j.codex("/repo", &event(3), "exec\n");
        j.codex("/repo", &event(4), "cargo te");
        j.codex("/repo", &event(5), "st in /repo\n");
        j.codex(
            "/repo",
            &event(6),
            " succeeded in 2.4s:\ntest result: ok. 23 passed; 0 failed; 1 ignored;\n",
        );
        let run = &j.entries[0];
        assert_eq!(run.start.seq, 3);
        assert_eq!(run.end.as_ref().unwrap().seq, 6);
        assert_eq!(run.label(), "Tests passed");
        j.codex("/repo", &event(7), "exec\ncargo test in /repo\n");
        j.codex("/repo", &event(8), "codex\nreported finish\n");
        j.codex("/repo", &event(9), " exited 1 in 2ms:\n");
        assert_eq!(j.entries[1].label(), "No result");
        j.codex(
            "/repo",
            &event(10),
            "exec\ncargo check in /repo\n exited 101 in 213ms:\n --> src/app.rs:39:1",
        );
        let failed = j.entries.back().unwrap();
        assert_eq!(failed.label(), "Command failed");
        assert_eq!(failed.location, Some(("src/app.rs".into(), 39)));
        assert!(!failed.task().detail.contains("cargo check"));
        assert!(!failed.subject(None).contains("cargo check"));
    }

    #[test]
    fn summaries_require_test_markers_and_keep_failures_visible() {
        for line in [
            "OK",
            "Tests passed",
            "test result: ok. 0 passed; 0 failed;",
            "cargo test",
            "Ran 0 tests in 0.00s\nOK",
            "FAILED",
            "1 failed to pass in 3s",
            "2 passed in many seconds",
            "Ran 2 tests in 1s\nunrelated output\nOK",
            "Ran 1 test in 1s\nOK (skipped=1)",
            "test result: ok. 1 passed; 0 failed attempts",
            "Ran 1 test in seconds\nOK",
        ] {
            assert_eq!(summary(line), None, "{line}");
        }
        for (line, ok) in [
            ("===== 3 passed in 0.4s =====",true),
            ("1 failed, 2 passed in 1.31s",false),
            ("Ran 3 tests in 0.02s\nOK",true),
            ("Ran 1 test in 0.02s\nFAILED (errors=1)",false),
            ("test result: FAILED. 3 passed; 1 failed; 0 ignored;\ntest result: ok. 2 passed; 0 failed;",false)
        ] {
            assert_eq!(summary(line).unwrap().0, ok);
        }
    }

    #[test]
    fn partial_and_ambiguous_statuses_do_not_invent_a_result() {
        let mut j = Journal::default();
        j.codex("/repo", &event(1), "exec\ncargo test in /repo\n exi");
        j.codex("/repo", &event(2), "ted 1 in 2ms:\n1 failed in 2.13s");
        assert_eq!(j.entries[0].label(), "Tests failed");
        assert_eq!(j.entries[0].end.as_ref().unwrap().seq, 2);
        j.codex("/repo", &event(3), "exec\ncargo test in /repo\n");
        j.codex("/repo", &event(4), " succeeded in 12 tries:\n");
        assert_eq!(j.entries[1].label(), "No result");
        j.codex("/repo", &event(5), "exec\ncargo test in /repo\n exited ");
        j.reset();
        j.codex("/repo", &event(6), "1 in 2s:\n");
        assert_eq!(j.entries[2].label(), "No result");
    }

    #[test]
    fn only_project_locations_can_be_offered_as_source() {
        for line in [
            "--> ../src/a.rs:2:3",
            "/repository/foo.py:4",
            "File \"/outside/mod.py\", line 1",
            "src/test.rs:0:9",
            ".env:9:1",
            "tests/../file.rs:1:3",
            "src/a.rs:-1:2",
        ] {
            assert_eq!(source("/repo", line), None);
        }
        assert_eq!(
            source("/repo", "thread 'sum' panicked at src/lib.rs:9:7:"),
            Some(("src/lib.rs".into(), 9))
        );
        assert_eq!(
            source("/repo", "File \"/repo/tests/check.py\", line 23, in test"),
            Some(("tests/check.py".into(), 23))
        );
    }

    #[test]
    fn claude_denial_and_interleaved_results_require_matching_ids() {
        let call = |id: &str| json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":"cargo test"}}]}});
        let result = |id: &str| json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":false,"content":"test result: ok. 1 passed; 0 failed;"}]}});
        let denied = json!({"type":"system","subtype":"permission_denied","tool_name":"Bash","tool_use_id":"b"});
        let mut r = edits::Reports::default();
        let lines = format!(
            "{}\n{}\n{}\n{}\n",
            call("a"),
            call("b"),
            denied,
            result("unknown")
        );
        r.observe("claude", "/repo", &event(1), &lines[..35]);
        r.observe("claude", "/repo", &event(2), &lines[35..]);
        r.observe(
            "claude",
            "/repo",
            &event(3),
            &format!("{}\n{}\n", result("b"), result("a")),
        );
        assert_eq!(r.commands.entries[0].label(), "Tests passed");
        assert_eq!(r.commands.entries[1].label(), "Permission denied");
        assert_eq!(r.commands.entries[1].end.as_ref().unwrap().seq, 2);
        r.observe(
            "claude",
            "/repo",
            &event(4),
            &format!("{}\n{}\n{}\n", call("dup"), call("dup"), result("dup")),
        );
        assert!(r.commands.partial);
        assert_eq!(r.commands.entries[2].label(), "No result");
    }

    #[test]
    fn copilot_denials_are_reports_never_test_results() {
        let mut j = Journal::default();
        j.copilot("/repo", &event(1), "FAILED\n");
        assert!(j.entries.is_empty());
        j.copilot("/repo", &event(2), " ✗ \x1b[1mShell \x1b[22m Permission denied because no interactive user response was available.\r\n   python3 test.py\r\n   \x1b[1mApproval check\x1b[22m\r\n     └ ✗ Denied, no one to approve shell command (python3)\r\n");
        assert_eq!(j.entries.len(), 1);
        assert_eq!(j.entries[0].label(), "Permission denied");
        assert!(j.entries[0].tests.is_none());
        assert!(!j.entries[0].row().detail.contains('\x1b'));
    }
}

//! Read-only projections of harness reports. The event and session identify
//! who reported a patch. Even a matching checkout is not a write receipt.
use super::{Kind, Row};
use crate::store::EventRecord;
use std::path::Path;

const MAX_FRAME: usize = 128 * 1024;
const MAX_FILES: usize = 24;
const MAX_PATCH: usize = 32 * 1024;

#[derive(Clone, Debug)]
pub(super) struct Edit {
    pub path: String,
    pub event: String,
    pub seq: i64,
    pub patch: String,
    pub after: Option<String>,
}

impl Edit {
    pub fn key(&self) -> String {
        format!("report/{}/diff/{}", self.seq, self.path)
    }

    pub fn row(&self) -> Row {
        Row {
            id: self.key(),
            kind: Kind::Diff,
            label: format!("{} · Reported", self.path),
            detail: format!(
                "Harness report · event #{} · unverified\n{}\n{}\n\n{}",
                self.seq,
                self.event,
                "S compare local source · A activity",
                super::session::text(&self.patch.replace('\t', "    "), MAX_PATCH * 4)
            ),
        }
    }
}

pub(super) fn hunk_line(line: &str) -> Option<usize> {
    line.strip_prefix("@@ -")?
        .split_once(" +")?
        .1
        .split([',', ' '])
        .next()?
        .parse()
        .ok()
}

#[derive(Default)]
pub(super) struct Reports {
    pub files: Vec<Edit>,
    pub files_changed: bool,
    pub commands: super::runs::Journal,
    // A display excerpt and the event completing it, never a verified target.
    pub reported_reply: Option<(String, String)>,
    pub last_denial: Option<(String, &'static str)>,
    pub partial: bool,
    awaiting_patch: bool,
    pending: String,
    calls: Vec<Call>,
    skip_line: bool,
    event: Option<(String, i64)>,
}

pub(super) fn relative(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.split('/').all(|name| {
            !name.is_empty()
                && !name.starts_with('.')
                && !name.ends_with([' ', '.'])
                && !name.starts_with(' ')
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_. ()@+".contains(c))
        })
}

impl Reports {
    pub fn observe(&mut self, harness: &str, root: &str, e: &EventRecord, data: &str) {
        self.observe_frames(harness, root, e, data, |_| {});
    }
    pub fn observe_frames(
        &mut self,
        harness: &str,
        root: &str,
        e: &EventRecord,
        data: &str,
        frame: impl FnMut(&serde_json::Value),
    ) {
        self.files_changed = false;
        if e.kind == "input" {
            self.reported_reply = None;
            self.last_denial = None;
        }
        if e.kind != "output" {
            self.commands.reset();
            self.calls.clear();
            self.skip_line = false;
            self.awaiting_patch = false;
            if !self.pending.is_empty() {
                self.discard();
            }
            return;
        }
        if matches!(harness, "claude" | "agy") {
            self.stream_frames(root, e, data, harness == "claude", frame);
            return;
        }
        if harness == "copilot" {
            self.commands.copilot(root, e, data);
        }
        if harness != "codex" {
            return;
        }
        // Only accept a harness-shaped block starting on an event boundary.
        // Never scrape a diff quoted inside an assistant message or a prompt.
        self.commands.codex(root, e, data);
        let marker = "apply patch\n";
        let expected = std::mem::take(&mut self.awaiting_patch);
        if data == marker {
            self.awaiting_patch = true;
            return;
        }
        let (data, announced) = data
            .strip_prefix(marker)
            .map_or((data, expected), |rest| (rest, true));
        if announced && data.starts_with("patch: completed\n") {
            if !self.pending.is_empty() {
                self.discard();
            }
            self.event = Some((e.id.clone(), e.seq));
        }
        if self.event.is_none() {
            return;
        }
        if data.len() > MAX_FRAME - self.pending.len()
            || data.contains(['\r', '\0', '\x1b', '\u{fffd}'])
        {
            self.discard();
            return;
        }
        self.pending.push_str(data);
        if let Some((block, _)) = self.pending.split_once("\n\n") {
            let (id, seq) = self.event.take().unwrap();
            if let Some(files) = codex(block, root, &id, seq) {
                for f in files {
                    self.add(f);
                }
            } else {
                self.partial = true;
            }
            self.pending = String::new();
        }
    }

    fn discard(&mut self) {
        self.partial = true;
        self.event = None;
        self.pending = String::new();
    }

    fn add(&mut self, edit: Edit) {
        self.files_changed = true;
        if let Some(index) = self.files.iter().position(|f| f.path == edit.path) {
            self.files[index] = edit;
        } else {
            if self.files.len() == MAX_FILES {
                self.files.remove(0);
                self.partial = true;
            }
            self.files.push(edit);
        }
    }
}

fn codex(block: &str, root: &str, event: &str, seq: i64) -> Option<Vec<Edit>> {
    let mut parts = block
        .strip_prefix("patch: completed\n")?
        .split("\ndiff --git ");
    let names = parts
        .next()?
        .lines()
        .map(|p| {
            let name = Path::new(p)
                .strip_prefix(root)
                .ok()?
                .to_str()?
                .replace(std::path::MAIN_SEPARATOR, "/");
            relative(&name).then_some(name)
        })
        .collect::<Option<Vec<_>>>()?;
    if names.is_empty() || names.len() > MAX_FILES {
        return None;
    }
    let mut edits = Vec::new();
    for chunk in parts {
        let (header, patch) = chunk.split_once('\n')?;
        let path = names.iter().find(|n| header == format!("a/{n} b/{n}"))?;
        if patch.len() > MAX_PATCH || edits.iter().any(|f: &Edit| &f.path == path) {
            return None;
        }
        let mut lines = patch.lines();
        let mut index = lines.next()?;
        if index.starts_with("new file mode ") || index.starts_with("deleted file mode ") {
            index = lines.next()?;
        }
        let (old, new) = index
            .strip_prefix("index ")?
            .split_whitespace()
            .next()?
            .split_once("..")?;
        if ![old, new]
            .iter()
            .all(|v| v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return None;
        }
        let removed = new.bytes().all(|c| c == b'0');
        let added = old.bytes().all(|c| c == b'0');
        let a = if added {
            "/dev/null".into()
        } else {
            format!("a/{path}")
        };
        let b = if removed {
            "/dev/null".into()
        } else {
            format!("b/{path}")
        };
        if lines.next()? != format!("--- {a}") || lines.next()? != format!("+++ {b}") {
            return None;
        }
        validate_hunks(lines)?;
        edits.push(Edit {
            path: path.clone(),
            event: event.into(),
            seq,
            after: (!removed).then(|| new.to_owned()),
            patch: patch.into(),
        });
    }
    (edits.len() == names.len()).then_some(edits)
}

fn range(s: &str) -> Option<usize> {
    let (line, count) = s.split_once(',').unwrap_or((s, "1"));
    line.parse::<u32>().ok()?;
    count.parse::<usize>().ok()
}

fn validate_hunks<'a>(lines: impl Iterator<Item = &'a str>) -> Option<()> {
    let (mut old, mut new) = (0_usize, 0_usize);
    let mut edited = false;
    for line in lines {
        match line.as_bytes().first()? {
            b'@' if old == 0 && new == 0 => {
                let (a, b) = line
                    .strip_prefix("@@ -")?
                    .split_once(" @@")?
                    .0
                    .split_once(" +")?;
                old = range(a)?;
                new = range(b)?;
            }
            b'-' => {
                old = old.checked_sub(1)?;
                edited = true;
            }
            b'+' => {
                new = new.checked_sub(1)?;
                edited = true;
            }
            b' ' => {
                old = old.checked_sub(1)?;
                new = new.checked_sub(1)?;
            }
            b'\\' if line == r"\ No newline at end of file" => {}
            _ => return None,
        }
    }
    (edited && old == 0 && new == 0).then_some(())
}

// Git blob IDs are compatibility identifiers, never authorization or proof
// that this particular process performed a write.
pub(super) fn blob(text: &str) -> String {
    use sha1::{Digest, Sha1};
    use std::fmt::Write;
    let bytes = Sha1::new()
        .chain_update(format!("blob {}\0", text.len()))
        .chain_update(text.as_bytes())
        .finalize();
    let mut hash = String::with_capacity(40);
    for byte in bytes {
        write!(hash, "{byte:02x}").unwrap();
    }
    hash
}

struct Call {
    id: String,
    name: String,
    path: String,
    input: serde_json::Value,
}

impl Reports {
    fn stream_frames(
        &mut self,
        root: &str,
        e: &EventRecord,
        data: &str,
        claude_tools: bool,
        mut frame: impl FnMut(&serde_json::Value),
    ) {
        // Stream JSON is newline delimited, independent of daemon chunks.
        for piece in data.split_inclusive('\n') {
            if self.pending.len() + piece.len() > MAX_FRAME {
                self.partial = true;
                self.skip_line = true;
                self.commands.reset();
                self.pending.clear();
            }
            if self.skip_line {
                self.skip_line = !piece.ends_with('\n');
                continue;
            }
            self.pending.push_str(piece);
            if !piece.ends_with('\n') {
                continue;
            }
            let value = serde_json::from_str::<serde_json::Value>(&self.pending);
            self.pending.clear();
            let Ok(v) = value else {
                continue;
            };
            frame(&v);
            if claude_tools {
                self.commands.claude(root, e, &v);
            } else if let Some(notice) = crate::agy_stream::denial_notice(&v) {
                self.last_denial = Some((e.id.clone(), notice));
            }
            if v["type"] == "result" {
                if v["parent_tool_use_id"].is_null() {
                    self.reported_reply = v["result"]
                        .as_str()
                        .filter(|t| {
                            !t.trim().is_empty()
                                && v["subtype"] == "success"
                                && v["is_error"] == false
                        })
                        .map(|t| (e.id.clone(), super::session::text(t, 4000)));
                }
                self.calls.clear();
                continue;
            }
            // Translated agy results carry text, but its tool reports are
            // not Claude edit or command receipts.
            if !claude_tools {
                continue;
            }
            let Some(parts) = v["message"]["content"].as_array() else {
                continue;
            };
            for part in parts {
                if v["type"] == "assistant"
                    && v["message"]["role"] == "assistant"
                    && part["type"] == "tool_use"
                {
                    let Some(name @ ("Write" | "Edit")) = part["name"].as_str() else {
                        continue;
                    };
                    let Some(id) = part["id"]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 160)
                    else {
                        continue;
                    };
                    let Some(path) = part["input"]["file_path"].as_str() else {
                        continue;
                    };
                    if self.calls.len() >= 16 || self.calls.iter().any(|c| c.id == id) {
                        self.calls.retain(|c| c.id != id);
                        self.partial = true;
                        continue;
                    }
                    self.calls.push(Call {
                        id: id.into(),
                        path: path.into(),
                        name: name.into(),
                        input: part["input"].clone(),
                    });
                } else if v["type"] == "user" && part["type"] == "tool_result" {
                    let Some(at) = self.calls.iter().position(|c| part["tool_use_id"] == c.id)
                    else {
                        continue;
                    };
                    let call = self.calls.remove(at);
                    if part.get("is_error").is_some_and(|x| x != false) {
                        continue;
                    }
                    if let Some(edit) = call.result(root, e, &v["tool_use_result"]) {
                        self.add(edit);
                    } else {
                        self.partial = true;
                    }
                }
            }
        }
    }
}

impl Call {
    fn result(&self, root: &str, e: &EventRecord, result: &serde_json::Value) -> Option<Edit> {
        if result["filePath"] != self.path || result["userModified"] != false {
            return None;
        }
        let path = Path::new(&self.path)
            .strip_prefix(root)
            .ok()?
            .to_str()?
            .replace(std::path::MAIN_SEPARATOR, "/");
        if !relative(&path) {
            return None;
        }
        let before = match result.get("originalFile")? {
            serde_json::Value::Null if result["type"] == "create" && self.name == "Write" => "",
            other => other.as_str()?,
        };
        let after = if self.name == "Write" {
            let content = self.input["content"].as_str()?;
            if result["content"] != content {
                return None;
            }
            content.to_owned()
        } else {
            let old = self.input["old_string"].as_str()?;
            let new = self.input["new_string"].as_str()?;
            let all = self.input["replace_all"].as_bool().unwrap_or(false);
            if result["oldString"] != old
                || result["newString"] != new
                || result["replaceAll"] != all
                || old.is_empty()
            {
                return None;
            }
            let count = before.matches(old).count();
            if count == 0 || (!all && count != 1) || count.saturating_mul(new.len()) > MAX_FRAME {
                return None;
            }
            before.replace(old, new)
        };
        if before == after
            || before.len() + after.len() > MAX_FRAME
            || before.contains('\0')
            || after.contains('\0')
        {
            return None;
        }
        // Bound worst-case diff cost even for a fabricated tool response.
        let diff = similar::TextDiff::configure()
            .timeout(std::time::Duration::from_millis(80))
            .diff_lines(before, after.as_str());
        let patch = diff
            .unified_diff()
            .header(&format!("a/{path}"), &format!("b/{path}"))
            .to_string();
        if patch.len() > MAX_PATCH {
            return None;
        }
        Some(Edit {
            event: e.id.clone(),
            seq: e.seq,
            path,
            after: Some(blob(&after)),
            patch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn event(seq: i64) -> EventRecord {
        EventRecord {
            seq,
            id: format!("e{seq}"),
            session_id: "s".into(),
            kind: "output".into(),
            payload_json: String::new(),
            created_at: "t".into(),
        }
    }
    fn block() -> String {
        format!("patch: completed\n/repo/sample.py\ndiff --git a/sample.py b/sample.py\nindex {}..{} 100644\n--- a/sample.py\n+++ b/sample.py\n@@ -1 +1 @@\n-old\n+new\n\n",blob("old\n"),blob("new\n"))
    }

    #[test]
    fn codex_split_event_retains_exact_source_and_rejects_quoted_or_malformed_patches() {
        let mut reports = Reports::default();
        let changes = block();
        for bad in [
            format!("codex\n{changes}"),
            changes.replace("/repo/", "/other/"),
            changes.replace("sample.py", "../escaped"),
            changes.replace("+++ b/sample.py", "+++ b/different"),
            changes.replace("+new\n", ""),
            changes.replace("@@ -1", "@@ -1,2"),
            changes.replace("old\n", "\x1bold\n"),
        ] {
            reports.observe("codex", "/repo", &event(1), "apply patch\n");
            reports.observe("codex", "/repo", &event(1), &bad);
            assert!(reports.files.is_empty());
        }
        reports.observe("codex", "/repo", &event(1), &changes);
        assert!(
            reports.files.is_empty(),
            "a standalone diff is insufficient"
        );
        reports.observe("codex", "/repo", &event(1), "apply patch\n");
        reports.observe("codex", "/repo", &event(2), &changes[..47]);
        assert!(reports.files.is_empty());
        reports.observe("codex", "/repo", &event(3), &changes[47..]);
        let e = &reports.files[0];
        assert_eq!(e.after, Some(blob("new\n")));
        assert_eq!(e.seq, 2);
        assert_eq!(e.event, "e2");
        assert_eq!(e.path, "sample.py");
        reports.observe(
            "codex",
            "/repo",
            &event(4),
            &format!("apply patch\n{changes}"),
        );
        assert_eq!(reports.files.len(), 1);
        assert_eq!(reports.files[0].event, "e4");
        assert_eq!(blob(""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }

    #[test]
    fn claude_needs_matching_successful_call_and_result_in_this_turn() {
        let call = json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"tool1","name":"Edit","input":{"file_path":"/repo/file","old_string":"one","new_string":"two"}}]}});
        let result = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool1","is_error":false}]},
            "tool_use_result":{"filePath":"/repo/file","userModified":false,"originalFile":"line one\n","oldString":"one","newString":"two","replaceAll":false}});
        for (path, value) in [
            ("/message/content/0/is_error", json!(true)),
            ("/message/content/0/tool_use_id", json!("tool2")),
            ("/tool_use_result/userModified", json!(true)),
            ("/tool_use_result/filePath", json!("/repo/different")),
            ("/tool_use_result/oldString", json!("line")),
            ("/tool_use_result/originalFile", json!("one one")),
        ] {
            let mut bad = result.clone();
            *bad.pointer_mut(path).unwrap() = value;
            let mut r = Reports::default();
            r.observe("claude", "/repo", &event(1), &format!("{call}\n{bad}\n"));
            assert!(r.files.is_empty(), "{path}");
        }
        let mut r = Reports::default();
        r.observe(
            "claude",
            "/repo",
            &event(2),
            &format!("{call}\n{{\"type\":\"result\"}}\n{result}\n"),
        );
        assert!(r.files.is_empty());
        let line = format!("{result}\n");
        r.observe(
            "claude",
            "/repo",
            &event(3),
            &format!("{call}\n{}", &line[..20]),
        );
        r.observe("claude", "/repo", &event(4), &line[20..]);
        let f = &r.files[0];
        assert_eq!(f.event, "e4");
        assert!(f.patch.contains("+line two"));
        assert_eq!(f.after, Some(blob("line two\n")));
    }
}

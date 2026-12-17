//! Translation between the Antigravity CLI's `stream-json` protocol and the
//! Claude-shaped stream frames every Coven stream consumer already reads.
//!
//! `agy --output-format stream-json` prints one JSON object per line whose
//! `event` key names it: one `init`, any number of `step_update`, and one
//! `result` per turn. Coven's chat, daemon, and `coven run --stream-json`
//! consumers read `type`-keyed frames (`system`, `assistant`, `tool_result`,
//! `result`). This module maps one to the other, and maps the stdin user
//! envelope the other way, so an adapter that declares
//! `stream_protocol: "agy-stream-json"` needs no consumer changes.
//!
//! The mapping follows Google's published headless documentation
//! (<https://antigravity.google/docs/cli/headless>) and was corrected
//! against captures of the real `agy` 1.5.27 binary, which the tests replay
//! from `tests/fixtures/agy/1.5.27/`. What the captures showed:
//!
//! - A step ends in `DONE` or `ERROR`. A tool that failed or was denied
//!   ends in `ERROR` with `tool_info.error.{type, message}`.
//! - A cancel (SIGINT or SIGTERM) ends the turn with `status: ERROR`,
//!   `error: interrupted` and `finished_reason: interrupted`. A
//!   `--print-timeout` ends it with `finished_reason: print_timeout` and an
//!   all-zero `usage`, although the turn ran.
//! - A permission a headless run cannot ask for is reported on a
//!   `SUCCESS` result as `denied_actions`.
//! - `result.usage` and `num_turns` count the whole conversation, across a
//!   multi-turn session and a `--conversation` resume. Step usage is per
//!   step, and a turn's steps add up to that turn's share.
//! - `system_message` and `finish` steps carry no content.
//!
//! Unknown events, step types, and fields are dropped, never guessed at.
//!
//! `agy` does not put reasoning text in the stream. The only reasoning
//! signal is `usage.thinking_tokens`, which is carried through on assistant
//! and result frames.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

/// A line longer than this is not buffered for translation. Tool output is
/// carried inside one JSON line, so the bound is generous.
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Per-process translation state for `agy` stdout.
#[derive(Debug, Default)]
pub(crate) struct OutputTranslator {
    // Only native chat opts in. CLI JSON consumers still get one completed
    // assistant message per step and no provisional content.
    stream_text: bool,
    conversation_id: Option<String>,
    /// Response text accumulated per step until the step reports `DONE`.
    pending_text: BTreeMap<u64, String>,
    /// Tool steps whose `tool_use` frame has already been emitted.
    announced_tools: BTreeSet<u64>,
    /// Usage reported by the finished steps of the current turn.
    turn_usage: Option<Map<String, Value>>,
    /// The conversation-wide usage of the last `result` this process saw.
    conversation_usage: Option<Map<String, Value>>,
}

impl OutputTranslator {
    /// Translate one stdout line into zero or more Claude-shaped frames.
    ///
    /// A blank line yields nothing. A line that is not a JSON object is an
    /// error; an object that is not a recognized `agy` event yields nothing.
    pub(crate) fn translate_line(&mut self, line: &str) -> Result<Vec<Value>> {
        if line.trim().is_empty() {
            return Ok(Vec::new());
        }
        let value: Value =
            serde_json::from_str(line).context("invalid JSON from agy stream-json output")?;
        let object = value
            .as_object()
            .context("agy stream-json output line is not a JSON object")?;
        let frames = match object.get("event").and_then(Value::as_str) {
            Some("init") => self.init(object),
            Some("step_update") => object
                .get("step_update")
                .and_then(Value::as_object)
                .map(|step| self.step_update(step))
                .unwrap_or_default(),
            Some("result") => object
                .get("result")
                .and_then(Value::as_object)
                .map(|result| self.result(result))
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        Ok(frames)
    }

    /// Tag a frame with the conversation it belongs to, once `agy` has
    /// named one. A failure before that carries an empty id, which is not a
    /// session id and is left off.
    fn tagged(&self, mut frame: Value) -> Value {
        if let (Some(id), Some(object)) = (self.conversation_id.as_ref(), frame.as_object_mut()) {
            object.insert("session_id".into(), id.clone().into());
        }
        frame
    }

    fn remember_conversation(&mut self, id: Option<&Value>) {
        if let Some(id) = id.and_then(Value::as_str).filter(|id| !id.is_empty()) {
            self.conversation_id = Some(id.to_string());
        }
    }

    fn init(&mut self, event: &Map<String, Value>) -> Vec<Value> {
        self.remember_conversation(event.get("conversation_id"));
        let init = event.get("init").and_then(Value::as_object);
        let field = |name: &str| init.and_then(|init| init.get(name)).cloned();
        let mut frame = Map::new();
        frame.insert("type".into(), "system".into());
        frame.insert("subtype".into(), "init".into());
        frame.insert("cwd".into(), field("cwd").unwrap_or_else(|| "".into()));
        frame.insert("tools".into(), field("tools").unwrap_or_else(|| json!([])));
        if let Some(mode) = field("permission_mode") {
            frame.insert("permissionMode".into(), mode);
        }
        for optional in ["model", "agent"] {
            if let Some(value) = field(optional) {
                frame.insert(optional.into(), value);
            }
        }
        vec![self.tagged(Value::Object(frame))]
    }

    fn step_update(&mut self, step: &Map<String, Value>) -> Vec<Value> {
        self.remember_conversation(step.get("conversation_id"));
        let Some(index) = step.get("step_index").and_then(Value::as_u64) else {
            return Vec::new();
        };
        let state = step.get("state").and_then(Value::as_str);
        let done = matches!(state, Some("DONE" | "ERROR"));
        if done {
            if let Some(usage) = step.get("usage").and_then(usage_counters) {
                let turn = self.turn_usage.get_or_insert_with(Map::new);
                for (name, count) in usage {
                    let sum = turn.get(&name).and_then(Value::as_u64).unwrap_or(0)
                        + count.as_u64().unwrap_or(0);
                    turn.insert(name, sum.into());
                }
            }
        }
        let failed = state == Some("ERROR");
        match step.get("step_type").and_then(Value::as_str) {
            Some("agent_response") => self.agent_response(index, done, step),
            Some("tool") => self.tool(index, done, failed, step),
            // `user_input` echoes what Coven sent; `checkpoint`,
            // `system_message` and `finish` carry no content; any other step
            // type is undocumented.
            _ => Vec::new(),
        }
    }

    fn agent_response(&mut self, index: u64, done: bool, step: &Map<String, Value>) -> Vec<Value> {
        if let Some(delta) = step.get("text_delta").and_then(Value::as_str) {
            self.pending_text.entry(index).or_default().push_str(delta);
            if self.stream_text && !done && !delta.is_empty() {
                return vec![self.tagged(json!({"type":"text_delta","text":delta}))];
            }
        }
        if !done {
            return Vec::new();
        }
        let text = self.pending_text.remove(&index).unwrap_or_default();
        self.assistant_text(text, step.get("usage"))
            .into_iter()
            .collect()
    }

    fn assistant_text(&self, text: String, usage: Option<&Value>) -> Option<Value> {
        if text.is_empty() {
            return None;
        }
        let mut message = Map::new();
        message.insert("role".into(), "assistant".into());
        message.insert("content".into(), json!([{"type": "text", "text": text}]));
        if let Some(usage) = usage.and_then(translate_usage) {
            message.insert("usage".into(), usage);
        }
        Some(self.tagged(json!({
            "type": "assistant",
            "message": Value::Object(message),
        })))
    }

    fn tool(
        &mut self,
        index: u64,
        done: bool,
        failed: bool,
        step: &Map<String, Value>,
    ) -> Vec<Value> {
        let info = step.get("tool_info").and_then(Value::as_object);
        let subagents = step.get("subagent_info").and_then(Value::as_object);
        let name = step
            .get("tool_name")
            .and_then(Value::as_str)
            .or_else(|| {
                info.and_then(|info| info.get("name"))
                    .and_then(Value::as_str)
            })
            .filter(|name| !name.is_empty())
            .unwrap_or(if subagents.is_some() {
                "subagent"
            } else {
                "tool"
            });
        let input = match (info.and_then(|info| info.get("parameters")), subagents) {
            (Some(parameters), _) => parameters.clone(),
            (None, Some(subagents)) => subagent_summary(subagents),
            (None, None) => json!({}),
        };
        let id = format!("agy-step-{index}");
        let mut frames = Vec::new();
        if self.announced_tools.insert(index) {
            frames.push(self.tagged(json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "tool_use", "id": id, "name": name, "input": input}],
                },
            })));
        }
        if done {
            let error = info
                .and_then(|info| info.get("error"))
                .filter(|error| !error.is_null());
            let output = info
                .and_then(|info| info.get("output"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let text = match error {
                Some(error) => tool_error_text(error, output),
                None if failed => tool_error_text(&Value::Null, output),
                None => output.to_string(),
            };
            frames.push(self.tagged(json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": [{"type": "text", "text": text}],
                "is_error": failed || error.is_some(),
            })));
        }
        frames
    }

    fn result(&mut self, result: &Map<String, Value>) -> Vec<Value> {
        self.remember_conversation(result.get("conversation_id"));
        // A step that never reported `DONE` still produced text the user
        // should see before the turn's terminal frame.
        let unfinished = std::mem::take(&mut self.pending_text);
        let mut frames: Vec<Value> = unfinished
            .into_values()
            .filter_map(|text| self.assistant_text(text, None))
            .collect();
        self.announced_tools.clear();

        let status = result
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("INVALID");
        let success = status == "SUCCESS";
        let response = result
            .get("response")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut frame = Map::new();
        frame.insert("type".into(), "result".into());
        frame.insert(
            "subtype".into(),
            if success { "success" } else { "error" }.into(),
        );
        frame.insert("is_error".into(), Value::Bool(!success));
        frame.insert("status".into(), status.into());
        frame.insert("result".into(), response.into());
        if !success {
            let error = result
                .get("error")
                .and_then(Value::as_str)
                .filter(|error| !error.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("agy ended the turn with status {status}"));
            frame.insert("error".into(), error.into());
        }
        if let Some(seconds) = result.get("duration_seconds").and_then(Value::as_f64) {
            if seconds.is_finite() && seconds >= 0.0 {
                frame.insert(
                    "duration_ms".into(),
                    json!((seconds * 1000.0).round() as u64),
                );
            }
        }
        if let Some(turns) = result.get("num_turns").and_then(Value::as_u64) {
            frame.insert("num_turns".into(), turns.into());
        }
        if let Some(reason) = result
            .get("finished_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
        {
            frame.insert("finished_reason".into(), reason.into());
        }
        if let Some(usage) = self.turn_usage_for(result) {
            frame.insert("usage".into(), usage);
        }
        if let Some(denials) = permission_denials(result.get("denied_actions")) {
            frame.insert("permission_denials".into(), denials);
        }
        if let Some(structured) = result.get("structured_output") {
            frame.insert("structured_output".into(), structured.clone());
        }
        frames.push(self.tagged(Value::Object(frame)));
        frames
    }
}

impl OutputTranslator {
    /// The usage of the turn a `result` ends, in Claude-shaped names.
    ///
    /// `agy` reports conversation totals on `result`, so the turn's share is
    /// the sum of its finished steps. A turn cut short before any step
    /// finished falls back to the change since this process's previous
    /// result, or to the result itself on a conversation's first turn. A
    /// resumed conversation's earlier turns cannot be told apart from this
    /// one, so no usage is reported then. All-zero usage is not reported:
    /// `agy` prints it for a timed-out turn that did run.
    fn turn_usage_for(&mut self, result: &Map<String, Value>) -> Option<Value> {
        let conversation = result.get("usage").and_then(usage_counters);
        let steps = self.turn_usage.take();
        let previous = std::mem::replace(&mut self.conversation_usage, conversation.clone());
        let turn = match (steps, previous, conversation) {
            (Some(steps), _, _) => steps,
            (None, Some(previous), Some(conversation)) => conversation
                .into_iter()
                .map(|(name, count)| {
                    let before = previous.get(&name).and_then(Value::as_u64).unwrap_or(0);
                    let now = count.as_u64().unwrap_or(0);
                    (name, now.saturating_sub(before).into())
                })
                .collect(),
            (None, None, Some(conversation))
                if result.get("num_turns").and_then(Value::as_u64).unwrap_or(0) <= 1 =>
            {
                conversation
            }
            _ => return None,
        };
        if turn.values().all(|count| count.as_u64() == Some(0)) {
            return None;
        }
        translate_usage(&Value::Object(turn))
    }
}

/// The numeric counters of an `agy` usage object, under `agy`'s names.
fn usage_counters(usage: &Value) -> Option<Map<String, Value>> {
    let counters: Map<String, Value> = usage
        .as_object()?
        .iter()
        .filter(|(_, count)| count.as_u64().is_some())
        .map(|(name, count)| (name.clone(), count.clone()))
        .collect();
    (!counters.is_empty()).then_some(counters)
}

/// `agy`'s `denied_actions` as Claude-shaped `permission_denials`: the
/// permission `agy` names (`write_file`, `command`) and its display name.
/// `agy` does not say which tool step a denial belongs to.
fn permission_denials(denied: Option<&Value>) -> Option<Value> {
    let denials: Vec<Value> = denied?
        .as_array()?
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|denial| {
            let action = denial.get("action").and_then(Value::as_str)?;
            let mut entry = Map::new();
            entry.insert("tool_name".into(), action.into());
            if let Some(name) = denial.get("display_name").and_then(Value::as_str) {
                entry.insert("display_name".into(), name.into());
            }
            Some(Value::Object(entry))
        })
        .collect();
    (!denials.is_empty()).then_some(Value::Array(denials))
}

/// `agy` usage counters under the names Claude-shaped consumers read, with
/// the thinking-token count kept as `thinking_tokens`.
fn translate_usage(usage: &Value) -> Option<Value> {
    let usage = usage.as_object()?;
    let mut translated = Map::new();
    for (from, to) in [
        ("input_tokens", "input_tokens"),
        ("output_tokens", "output_tokens"),
        ("cache_read_tokens", "cache_read_input_tokens"),
        ("thinking_tokens", "thinking_tokens"),
        ("total_tokens", "total_tokens"),
    ] {
        if let Some(count) = usage.get(from).and_then(Value::as_u64) {
            translated.insert(to.into(), count.into());
        }
    }
    (!translated.is_empty()).then_some(Value::Object(translated))
}

fn tool_error_text(error: &Value, output: &str) -> String {
    let part = |name: &str| {
        error
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let mut text = match (part("type"), part("message")) {
        (Some(kind), Some(message)) => format!("{kind}: {message}"),
        (Some(only), None) | (None, Some(only)) => only.to_string(),
        (None, None) => "the tool reported an error".to_string(),
    };
    if !output.trim().is_empty() {
        text.push('\n');
        text.push_str(output);
    }
    text
}

/// The subagent roster as tool input: type and role only. `agy` also reports
/// log and workspace locations, which are local paths Coven has no use for.
fn subagent_summary(info: &Map<String, Value>) -> Value {
    let subagents: Vec<Value> = info
        .get("subagents")
        .and_then(Value::as_array)
        .map(|subagents| {
            subagents
                .iter()
                .filter_map(Value::as_object)
                .map(|subagent| {
                    let mut entry = Map::new();
                    for name in ["type_name", "role"] {
                        if let Some(value) = subagent.get(name).and_then(Value::as_str) {
                            entry.insert(name.into(), value.into());
                        }
                    }
                    Value::Object(entry)
                })
                .collect()
        })
        .unwrap_or_default();
    json!({ "subagents": subagents })
}

/// A restriction can be reported solely on a failed tool step even when
/// the turn ends successfully. This is a display hint, never a policy decision.
pub(crate) fn denial_notice(frame: &Value) -> Option<&'static str> {
    if frame["type"] == "result"
        && frame["permission_denials"]
            .as_array()
            .is_some_and(|d| !d.is_empty())
    {
        return Some("Antigravity reported a denied action");
    }
    if frame["type"] != "tool_result" || frame["is_error"] != true {
        return None;
    }
    let text = frame["content"][0]["text"].as_str()?;
    let reason = text.strip_prefix("TOOL_ERROR: permission check failed for ")?;
    Some(if reason.starts_with("write_file ") {
        "Antigravity blocked a file write"
    } else if reason.starts_with("command ") {
        "Antigravity blocked a shell command"
    } else {
        "Antigravity reported a denied action"
    })
}

/// One `agy` stdin line carrying a user turn, newline included.
pub(crate) fn user_message_line(text: &str) -> String {
    let mut line = json!({"event": "user", "message": {"content": text}}).to_string();
    line.push('\n');
    line
}

/// The prompt text of one Claude-shaped stream-json user line.
fn claude_user_text(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    match value.get("message")?.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let mut texts = Vec::with_capacity(blocks.len());
            for block in blocks {
                // `agy` accepts text only; forwarding part of a message would
                // answer a prompt the user did not send.
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    return None;
                }
                texts.push(block.get("text")?.as_str()?);
            }
            Some(texts.join("\n"))
        }
        _ => None,
    }
}

/// Splits `agy` stdout bytes into lines and translates each one.
///
/// Used where the caller wants bytes back (the daemon records stream output
/// as raw chunks). A line that cannot be translated is forwarded unchanged,
/// so nothing the harness printed is hidden from the event log.
#[derive(Debug, Default)]
pub(crate) struct StdoutChunkTranslator {
    line: Vec<u8>,
    translator: OutputTranslator,
}

impl StdoutChunkTranslator {
    pub(crate) fn new(stream_text: bool) -> Self {
        Self {
            translator: OutputTranslator {
                stream_text,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Feed one stdout chunk; returns the translated bytes for every line the
    /// chunk completed, each newline-terminated. Empty when no line ended or
    /// the completed lines carried nothing to show.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &byte in chunk {
            if byte != b'\n' {
                self.line.push(byte);
                if self.line.len() > MAX_LINE_BYTES {
                    out.append(&mut self.line);
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let text = String::from_utf8_lossy(&line);
            match self.translator.translate_line(&text) {
                Ok(frames) => {
                    for frame in frames {
                        out.extend_from_slice(frame.to_string().as_bytes());
                        out.push(b'\n');
                    }
                }
                Err(_) => {
                    out.extend_from_slice(&line);
                    out.push(b'\n');
                }
            }
        }
        out
    }
}

/// Rewrites Claude-shaped stream-json user lines written by Coven into
/// `agy` user lines before they reach the harness's stdin.
pub(crate) struct StdinTranslator<W: Write> {
    inner: W,
    line: Vec<u8>,
}

impl<W: Write> StdinTranslator<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self {
            inner,
            line: Vec::new(),
        }
    }
}

impl<W: Write> Write for StdinTranslator<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes {
            if byte != b'\n' {
                if self.line.len() >= MAX_LINE_BYTES {
                    self.line.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "stream-json user message is too large to forward to agy",
                    ));
                }
                self.line.push(byte);
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let text = String::from_utf8_lossy(&line);
            if text.trim().is_empty() {
                continue;
            }
            let prompt = claude_user_text(&text).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "only text user messages can be forwarded to agy",
                )
            })?;
            self.inner
                .write_all(user_message_line(&prompt).as_bytes())?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The fixtures below are the examples published in Google's
    // headless-mode documentation. Three things differ: the `tools` arrays
    // the documentation itself abbreviates, a shortened response text, and
    // the working directory, which is not a home path here.
    const DOC_INIT: &str = r#"{"event":"init","conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","init":{"cwd":"/workspace/project","tools":["ask_permission","run_command","write_to_file"],"permission_mode":"request-review"}}"#;
    const DOC_USER_INPUT: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","step_index":0,"state":"DONE","step_type":"user_input"}}"#;
    const DOC_RESPONSE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"Git rebase rewrites history.\n","duration_seconds":6.28,"usage":{"input_tokens":10302,"output_tokens":582,"thinking_tokens":551,"cache_read_tokens":8113,"total_tokens":10884}}}"#;
    const DOC_CHECKPOINT: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","step_index":4,"state":"DONE","step_type":"checkpoint","duration_seconds":0.53,"usage":{"input_tokens":116,"output_tokens":7,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":123}}}"#;
    const DOC_RESULT: &str = r#"{"event":"result","result":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","status":"SUCCESS","response":"Git rebase rewrites history.\n","duration_seconds":6.88,"num_turns":1,"usage":{"input_tokens":10418,"output_tokens":589,"thinking_tokens":551,"cache_read_tokens":8113,"total_tokens":11007}}}"#;
    const DOC_TOOL: &str = r#"{"event":"step_update","step_update":{"conversation_id":"edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3","step_index":4,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.07,"tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hello_headless_demo"},"output":"hello_headless_demo\r\n"}}}"#;
    /// Printed by the real `agy` 1.5.25 binary for an unauthenticated run.
    const REAL_AUTH_FAILURE: &str = r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"authentication failed or timed out","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"finished_reason":"error"}}"#;

    fn translate(translator: &mut OutputTranslator, line: &str) -> Vec<Value> {
        translator
            .translate_line(line)
            .expect("the fixture is a JSON object")
    }

    #[test]
    fn init_becomes_a_system_init_frame_carrying_the_conversation_id() {
        let frames = translate(&mut OutputTranslator::default(), DOC_INIT);
        assert_eq!(
            frames,
            vec![json!({
                "type": "system",
                "subtype": "init",
                "session_id": "c3b66b04-872b-4fbe-a3a4-058a026ef20a",
                "cwd": "/workspace/project",
                "tools": ["ask_permission", "run_command", "write_to_file"],
                "permissionMode": "request-review",
            })]
        );
    }

    #[test]
    fn init_reports_the_model_only_when_agy_does() {
        let line = r#"{"event":"init","conversation_id":"c1","init":{"cwd":"/p","tools":[],"permission_mode":"always-proceed","model":"gemini-4-neon-high"}}"#;
        let frames = translate(&mut OutputTranslator::default(), line);
        assert_eq!(frames[0]["model"], "gemini-4-neon-high");
        assert_eq!(frames[0]["permissionMode"], "always-proceed");
        let plain = translate(&mut OutputTranslator::default(), DOC_INIT);
        assert!(plain[0].get("model").is_none());
    }

    #[test]
    fn a_finished_response_step_becomes_one_assistant_text_frame_with_usage() {
        let mut translator = OutputTranslator::default();
        translate(&mut translator, DOC_INIT);
        let frames = translate(&mut translator, DOC_RESPONSE);
        assert_eq!(
            frames,
            vec![json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Git rebase rewrites history.\n"}],
                    "usage": {
                        "input_tokens": 10302,
                        "output_tokens": 582,
                        "cache_read_input_tokens": 8113,
                        "thinking_tokens": 551,
                        "total_tokens": 10884,
                    },
                },
                "session_id": "c3b66b04-872b-4fbe-a3a4-058a026ef20a",
            })]
        );
    }

    #[test]
    fn streamed_deltas_are_joined_and_emitted_once_when_the_step_is_done() {
        let mut translator = OutputTranslator::default();
        let active = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"apple"}}"#;
        let done = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":2,"state":"DONE","step_type":"agent_response","text_delta":"\n"}}"#;
        assert!(translate(&mut translator, active).is_empty());
        let frames = translate(&mut translator, done);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["message"]["content"][0]["text"], "apple\n");
    }

    #[test]
    fn agy_chat_deltas_are_opt_in_and_complete_once() {
        let mut normal = StdoutChunkTranslator::default();
        let mut chat = StdoutChunkTranslator::new(true);
        let mut step = json!({"event":"step_update","step_update":{"step_type":"agent_response","step_index":1,"state":"ACTIVE","text_delta":"Hi ☀"}});
        let line = format!("{step}\n");
        assert!(normal.push(line.as_bytes()).is_empty());
        for byte in line.as_bytes().split_last().unwrap().1 {
            assert!(chat.push(&[*byte]).is_empty());
        }
        let delta = chat.push(b"\n");
        assert_eq!(
            serde_json::from_slice::<Value>(&delta).unwrap(),
            json!({"type":"text_delta","text":"Hi ☀"})
        );
        step["step_update"]["state"] = json!("DONE");
        step["step_update"]["text_delta"] = json!("!");
        let line = format!("{step}\n");
        let full = chat.push(line.as_bytes());
        assert_eq!(full, normal.push(line.as_bytes()));
        assert_eq!(
            serde_json::from_slice::<Value>(&full).unwrap()["message"]["content"][0]["text"],
            "Hi ☀!"
        );
    }

    #[test]
    fn user_input_and_checkpoint_steps_produce_no_frames() {
        let mut translator = OutputTranslator::default();
        assert!(translate(&mut translator, DOC_USER_INPUT).is_empty());
        assert!(translate(&mut translator, DOC_CHECKPOINT).is_empty());
    }

    #[test]
    fn a_tool_step_becomes_a_tool_use_frame_then_its_result() {
        let frames = translate(&mut OutputTranslator::default(), DOC_TOOL);
        assert_eq!(
            frames,
            vec![
                json!({
                    "type": "assistant",
                    "message": {
                        "role": "assistant",
                        "content": [{
                            "type": "tool_use",
                            "id": "agy-step-4",
                            "name": "run_command",
                            "input": {"CommandLine": "echo hello_headless_demo"},
                        }],
                    },
                    "session_id": "edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3",
                }),
                json!({
                    "type": "tool_result",
                    "tool_use_id": "agy-step-4",
                    "content": [{"type": "text", "text": "hello_headless_demo\r\n"}],
                    "is_error": false,
                    "session_id": "edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3",
                }),
            ]
        );
    }

    #[test]
    fn a_failed_tool_step_reports_an_error_result_with_the_reason() {
        let line = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":7,"state":"DONE","step_type":"tool","tool_name":"write_to_file","tool_info":{"name":"write_to_file","parameters":{"TargetFile":"/etc/hosts"},"output":"","error":{"type":"permission_denied","message":"write was denied"}}}}"#;
        let frames = translate(&mut OutputTranslator::default(), line);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1]["is_error"], true);
        assert_eq!(
            frames[1]["content"][0]["text"],
            "permission_denied: write was denied"
        );
    }

    #[test]
    fn a_tool_step_seen_running_is_announced_once_and_resolved_when_done() {
        let mut translator = OutputTranslator::default();
        let active = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":5,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"sleep 1"}}}}"#;
        let done = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":5,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"sleep 1"},"output":""}}}"#;
        let started = translate(&mut translator, active);
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["message"]["content"][0]["type"], "tool_use");
        let again = translate(&mut translator, active);
        assert!(
            again.is_empty(),
            "a repeated update must not repeat the call"
        );
        let finished = translate(&mut translator, done);
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0]["type"], "tool_result");
        assert_eq!(finished[0]["tool_use_id"], "agy-step-5");
    }

    #[test]
    fn a_subagent_step_lists_type_and_role_without_local_paths() {
        let line = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":9,"state":"DONE","step_type":"tool","subagent_info":{"subagents":[{"type_name":"reviewer","role":"review","conversation_id":"c2","log_uri":"file:///workspace/logs/agy.log","workspace_uris":["file:///workspace/project"]}]}}}"#;
        let frames = translate(&mut OutputTranslator::default(), line);
        assert_eq!(frames[0]["message"]["content"][0]["name"], "subagent");
        assert_eq!(
            frames[0]["message"]["content"][0]["input"],
            json!({"subagents": [{"type_name": "reviewer", "role": "review"}]})
        );
        assert!(!frames[0].to_string().contains("file://"));
    }

    #[test]
    fn a_successful_result_becomes_a_result_frame_with_usage_and_duration() {
        let frames = translate(&mut OutputTranslator::default(), DOC_RESULT);
        assert_eq!(
            frames,
            vec![json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "status": "SUCCESS",
                "result": "Git rebase rewrites history.\n",
                "session_id": "c3b66b04-872b-4fbe-a3a4-058a026ef20a",
                "duration_ms": 6880,
                "num_turns": 1,
                "usage": {
                    "input_tokens": 10418,
                    "output_tokens": 589,
                    "cache_read_input_tokens": 8113,
                    "thinking_tokens": 551,
                    "total_tokens": 11007,
                },
            })]
        );
    }

    #[test]
    fn the_real_authentication_failure_becomes_an_error_result() {
        let frames = translate(&mut OutputTranslator::default(), REAL_AUTH_FAILURE);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "result");
        assert_eq!(frames[0]["is_error"], true);
        assert_eq!(frames[0]["subtype"], "error");
        assert_eq!(frames[0]["error"], "authentication failed or timed out");
        assert!(
            frames[0].get("session_id").is_none(),
            "an empty conversation id is not a session id"
        );
    }

    #[test]
    fn a_non_success_status_without_an_error_string_still_says_why() {
        let line = r#"{"event":"result","result":{"conversation_id":"c1","status":"INTERRUPTED","response":""}}"#;
        let frames = translate(&mut OutputTranslator::default(), line);
        assert_eq!(frames[0]["is_error"], true);
        assert_eq!(
            frames[0]["error"],
            "agy ended the turn with status INTERRUPTED"
        );
    }

    #[test]
    fn text_from_a_step_that_never_finished_is_shown_before_the_result() {
        let mut translator = OutputTranslator::default();
        let active = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"partial"}}"#;
        let result = r#"{"event":"result","result":{"conversation_id":"c1","status":"INTERRUPTED","response":"","error":"interrupted"}}"#;
        translate(&mut translator, active);
        let frames = translate(&mut translator, result);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["message"]["content"][0]["text"], "partial");
        assert_eq!(frames[1]["type"], "result");
    }

    #[test]
    fn unknown_events_and_step_types_are_dropped() {
        let mut translator = OutputTranslator::default();
        assert!(translate(
            &mut translator,
            r#"{"event":"future_thing","future_thing":{}}"#
        )
        .is_empty());
        assert!(translate(
            &mut translator,
            r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":1,"state":"DONE","step_type":"future_step","text_delta":"x"}}"#
        )
        .is_empty());
        assert!(translate(&mut translator, "   ").is_empty());
    }

    #[test]
    fn a_line_that_is_not_a_json_object_is_an_error() {
        let mut translator = OutputTranslator::default();
        assert!(translator.translate_line("not json").is_err());
        assert!(translator.translate_line("[1,2]").is_err());
    }

    #[test]
    fn the_stdin_user_line_matches_the_documented_envelope() {
        assert_eq!(
            user_message_line("Reply with exactly: banana"),
            "{\"event\":\"user\",\"message\":{\"content\":\"Reply with exactly: banana\"}}\n"
        );
    }

    #[test]
    fn chunked_stdout_is_translated_line_by_line_across_chunk_boundaries() {
        let mut chunks = StdoutChunkTranslator::default();
        let stream = format!("{DOC_INIT}\n{DOC_USER_INPUT}\n{DOC_RESPONSE}\n{DOC_RESULT}\n");
        let (first, second) = stream.as_bytes().split_at(DOC_INIT.len() / 2);
        let mut out = chunks.push(first);
        assert!(out.is_empty(), "no line has ended yet");
        out.extend(chunks.push(second));
        let types: Vec<String> = String::from_utf8(out)
            .expect("translated output is UTF-8")
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).expect("each line is JSON")["type"]
                    .as_str()
                    .expect("each frame has a type")
                    .to_string()
            })
            .collect();
        assert_eq!(types, ["system", "assistant", "result"]);
    }

    #[test]
    fn chunked_stdout_forwards_an_untranslatable_line_unchanged() {
        let mut chunks = StdoutChunkTranslator::default();
        assert_eq!(chunks.push(b"plain text\n"), b"plain text\n");
    }

    #[test]
    fn stdin_user_lines_are_rewritten_to_agy_user_lines() {
        let mut sink = Vec::new();
        {
            let mut stdin = StdinTranslator::new(&mut sink);
            let claude = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hello \\\"there\\\"\"}]}}\n";
            let (first, second) = claude.as_bytes().split_at(20);
            stdin.write_all(first).expect("buffering cannot fail");
            stdin
                .write_all(second)
                .expect("a text message is forwarded");
            stdin.flush().expect("flushing a Vec cannot fail");
        }
        assert_eq!(
            String::from_utf8(sink).expect("the forwarded line is UTF-8"),
            "{\"event\":\"user\",\"message\":{\"content\":\"hello \\\"there\\\"\"}}\n"
        );
    }

    #[test]
    fn stdin_refuses_a_message_agy_cannot_take_and_writes_nothing() {
        for line in [
            "{\"type\":\"control_request\"}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"image\",\"source\":{}}]}}\n",
            "not json\n",
        ] {
            let mut sink = Vec::new();
            let outcome = StdinTranslator::new(&mut sink).write_all(line.as_bytes());
            assert_eq!(
                outcome.expect_err("the line must be refused").kind(),
                io::ErrorKind::InvalidInput
            );
            assert!(sink.is_empty(), "nothing may reach agy for {line:?}");
        }
    }

    // Captures of the real `agy` 1.5.27 binary (2026-12-10, signed in),
    // scrubbed of ids, paths and account details. Their provenance and the
    // exact command lines are recorded with the originals in OpenCoven
    // coven-cave `src/lib/fixtures/agy/README.md`.
    macro_rules! capture {
        ($name:literal) => {
            include_str!(concat!(
                "../tests/fixtures/agy/1.5.27/",
                $name,
                ".stream.jsonl"
            ))
        };
    }

    const CAPTURES: &[(&str, &str)] = &[
        ("turn-tools", capture!("turn-tools")),
        ("turn-resume", capture!("turn-resume")),
        ("multi-turn", capture!("multi-turn")),
        ("json-schema", capture!("json-schema")),
        ("write-outside-denied", capture!("write-outside-denied")),
        ("parallel-tools-denied", capture!("parallel-tools-denied")),
        (
            "accept-edits-command-denied",
            capture!("accept-edits-command-denied"),
        ),
        ("deny-rule-write", capture!("deny-rule-write")),
        ("deny-rule-command", capture!("deny-rule-command")),
        ("sigint", capture!("sigint")),
        ("sigterm", capture!("sigterm")),
        ("print-timeout", capture!("print-timeout")),
        ("signed-out", capture!("signed-out")),
        ("bad-model", capture!("bad-model")),
    ];

    fn replay(capture: &str) -> Vec<Value> {
        let mut translator = OutputTranslator::default();
        capture
            .lines()
            .flat_map(|line| translate(&mut translator, line))
            .collect()
    }

    fn capture_results(capture: &str) -> Vec<Map<String, Value>> {
        capture
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|event| event.get("result").and_then(Value::as_object).cloned())
            .collect()
    }

    fn result_frames(frames: &[Value]) -> Vec<&Value> {
        frames
            .iter()
            .filter(|frame| frame["type"] == "result")
            .collect()
    }

    fn texts_per_turn(frames: &[Value]) -> Vec<String> {
        let mut turns = vec![String::new()];
        for frame in frames {
            if frame["type"] == "result" {
                turns.push(String::new());
                continue;
            }
            for block in frame["message"]["content"].as_array().into_iter().flatten() {
                if block["type"] == "text" {
                    turns
                        .last_mut()
                        .expect("one turn is open")
                        .push_str(block["text"].as_str().expect("a text block carries text"));
                }
            }
        }
        turns.pop();
        turns
    }

    #[test]
    fn every_capture_replays_into_one_result_per_turn_and_a_result_for_every_call() {
        for (name, capture) in CAPTURES {
            let frames = replay(capture);
            assert_eq!(
                result_frames(&frames).len(),
                capture_results(capture).len(),
                "{name}: one result frame per agy result"
            );
            assert_eq!(
                frames.last().map(|frame| frame["type"].clone()),
                Some(json!("result")),
                "{name}: the turn ends with its result"
            );
            let calls: Vec<&Value> = frames
                .iter()
                .flat_map(|frame| frame["message"]["content"].as_array().into_iter().flatten())
                .filter(|block| block["type"] == "tool_use")
                .map(|block| &block["id"])
                .collect();
            for id in calls {
                let answers = frames
                    .iter()
                    .filter(|frame| frame["type"] == "tool_result" && &frame["tool_use_id"] == id)
                    .count();
                assert_eq!(answers, 1, "{name}: call {id} needs exactly one result");
            }
        }
    }

    #[test]
    fn the_streamed_text_of_every_captured_turn_is_its_response() {
        for (name, capture) in CAPTURES {
            let frames = replay(capture);
            let responses: Vec<String> = capture_results(capture)
                .iter()
                .map(|result| result["response"].as_str().unwrap_or_default().to_string())
                .collect();
            let texts = texts_per_turn(&frames);
            for (turn, (text, response)) in texts.iter().zip(&responses).enumerate() {
                // A failure before the model answered (sign-in, an unknown
                // model) puts agy's own message in `response`; nothing streamed.
                if text.is_empty() && frames.iter().all(|frame| frame["type"] != "assistant") {
                    continue;
                }
                assert_eq!(text, response, "{name}: turn {turn}");
            }
        }
    }

    #[test]
    fn a_tool_step_that_ends_in_error_reports_an_error_result() {
        let frames = replay(capture!("write-outside-denied"));
        let result = frames
            .iter()
            .find(|frame| frame["type"] == "tool_result")
            .expect("the denied write is answered");
        assert_eq!(result["is_error"], true);
        let text = result["content"][0]["text"].as_str().expect("error text");
        assert!(
            text.starts_with("TOOL_ERROR: permission check failed for write_file"),
            "{text}"
        );
    }

    #[test]
    fn denied_actions_are_reported_as_permission_denials() {
        let frames = replay(capture!("write-outside-denied"));
        let result = result_frames(&frames)[0];
        assert_eq!(result["is_error"], false);
        assert_eq!(
            result["permission_denials"],
            json!([{"tool_name": "write_file", "display_name": "Edit"}])
        );
        let frames = replay(capture!("turn-tools"));
        assert!(result_frames(&frames)[0]
            .get("permission_denials")
            .is_none());
    }

    #[test]
    fn an_interrupted_turn_is_an_error_with_its_finished_reason_and_its_text() {
        for capture in [capture!("sigint"), capture!("sigterm")] {
            let frames = replay(capture);
            let result = result_frames(&frames)[0];
            assert_eq!(result["is_error"], true);
            assert_eq!(result["error"], "interrupted");
            assert_eq!(result["finished_reason"], "interrupted");
            // The first turn of a conversation: its usage is the turn's own.
            assert!(result["usage"]["input_tokens"].as_u64() > Some(0));
            assert_eq!(frames[frames.len() - 2]["type"], "assistant");
        }
    }

    #[test]
    fn a_print_timeout_reports_its_reason_and_no_usage_it_did_not_count() {
        let frames = replay(capture!("print-timeout"));
        let result = result_frames(&frames)[0];
        assert_eq!(result["is_error"], true);
        assert_eq!(result["finished_reason"], "print_timeout");
        assert!(
            result.get("usage").is_none(),
            "agy reports zero usage for a turn that ran: {result}"
        );
    }

    /// agy's `result.usage` and `num_turns` count the whole conversation.
    /// Coven's consumers add result usage up per turn, so the frame carries
    /// the turn's own usage.
    #[test]
    fn result_usage_is_the_turns_own_on_a_multi_turn_session() {
        let frames = replay(capture!("multi-turn"));
        let results = result_frames(&frames);
        assert_eq!(results[0]["usage"]["input_tokens"], 2138);
        assert_eq!(results[1]["usage"]["input_tokens"], 2156);
        assert_eq!(results[1]["usage"]["output_tokens"], 22);
        assert_eq!(results[1]["usage"]["cache_read_input_tokens"], 7877);
    }

    #[test]
    fn result_usage_is_the_turns_own_on_a_resumed_conversation() {
        let frames = replay(capture!("turn-resume"));
        let result = result_frames(&frames)[0];
        assert_eq!(result["usage"]["input_tokens"], 2444);
        assert_eq!(result["usage"]["output_tokens"], 58);
        assert_eq!(result["usage"]["thinking_tokens"], 54);
    }

    #[test]
    fn system_message_and_finish_steps_produce_no_frames() {
        let mut translator = OutputTranslator::default();
        for step_type in ["system_message", "finish"] {
            let line = format!(
                r#"{{"event":"step_update","step_update":{{"conversation_id":"c1","step_index":7,"state":"DONE","step_type":"{step_type}","duration_seconds":0.000286}}}}"#
            );
            assert!(translate(&mut translator, &line).is_empty(), "{step_type}");
        }
    }
}

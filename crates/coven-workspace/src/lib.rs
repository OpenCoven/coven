//! Read-only familiar workspace. A transcript is an index into the daemon,
//! never a source of quoted text, authority or proof of execution.
pub mod board;
pub mod page;
pub mod reader;
pub mod review;
pub mod view;
use coven_client::{
    present_reply, DaemonClient, DaemonEndpoint, PresentationLabel, REPLY_ATTRIBUTION_CONTRACT,
};
use review::Snapshot;
use serde_json::{json, Value};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub session: String,
    pub conversation: Option<String>,
    pub harness: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub scope: Scope,
    pub event: String,
    pub seq: i64,
    pub receipt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Execution {
    NoClaim,
    Completed(String),
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub speaker: String,
    pub source: String,
    pub label: PresentationLabel,
    pub text: String,
    pub at: String,
    pub execution: Execution,
    pub can_continue: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    LegacyDaemon,
    Historical,
    Denied,
    Unavailable,
    Stale,
    Unverified,
    Disconnected,
    Unmarked,
}

impl Problem {
    pub fn description(&self) -> &'static str {
        match self {
            Self::LegacyDaemon => "Unverified · older daemon without reply attribution",
            Self::Historical => "Unverified · historical text without attribution",
            Self::Denied => "Denied · daemon refused access to this reply",
            Self::Unavailable => "Unavailable · reply could not be resolved",
            Self::Stale => "Stale · reply no longer matches this view",
            Self::Unverified => "Unverified · reply evidence did not match",
            Self::Disconnected => "Disconnected · refresh to reconnect",
            Self::Unmarked => "Unverified · no marked assistant text in this event",
        }
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| {
            *c == '\n'
                || (!c.is_control()
                    && !matches!(*c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        })
        .collect()
}

// Accept a self-contained marked segment only. Never search a prompt echo
// for a marker or carry a speaker across event boundaries.
fn marked(harness: &str, data: &str) -> Option<String> {
    let text = match harness {
        "codex" => {
            let mut lines = data.lines();
            if !matches!(lines.next()?, "codex" | "assistant") {
                return None;
            }
            lines
                .take_while(|s| {
                    !matches!(
                        s.trim(),
                        "user"
                            | "tool"
                            | "exec"
                            | "shell"
                            | "bash"
                            | "system"
                            | "tokens used"
                            | "Completed"
                            | "codex"
                            | "assistant"
                    ) && !s.starts_with("hook:")
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "claude" => {
            let envelope: Value = serde_json::from_str(data).ok()?;
            let message = &envelope["message"];
            if envelope["type"] != "assistant" || message["role"] != "assistant" {
                return None;
            }
            message["content"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => return None,
    };
    let text = clean(&text);
    (!text.trim().is_empty()).then_some(text)
}

#[derive(Default)]
pub struct Timeline {
    scope: Option<Scope>,
    replies: Vec<Target>,
    cursor: Option<i64>,
    turn: usize,
    selected: Option<usize>,
}

impl Timeline {
    pub fn bind(&mut self, scope: Scope) {
        *self = Self {
            scope: Some(scope),
            ..Self::default()
        };
    }
    pub fn session(&self) -> Option<&str> {
        self.scope.as_ref().map(|s| s.session.as_str())
    }
    /// Resolve the same reply after replay. A later exit may have supplied
    /// a receipt, but the identity of the reply must not change.
    pub fn reply(&self, wanted: &Target) -> Option<&Target> {
        self.replies.iter().find(|t| {
            t.scope == wanted.scope
                && t.event == wanted.event
                && t.seq == wanted.seq
                && (wanted.receipt.is_none() || wanted.receipt == t.receipt)
        })
    }
    pub fn selected(&self) -> Option<&Target> {
        self.selected
            .map_or_else(|| self.replies.last(), |i| self.replies.get(i))
    }
    pub fn step(&mut self, delta: isize) {
        let last = self.replies.len().saturating_sub(1);
        let i = self
            .selected
            .unwrap_or(last)
            .saturating_add_signed(delta)
            .min(last);
        self.selected = (i < last).then_some(i);
    }
    pub fn observe(&mut self, session: &str, id: &str, seq: i64, kind: &str, data: Option<&str>) {
        let Some(scope) = self.scope.as_ref().filter(|s| s.session == session) else {
            return;
        };
        // A catch-up page can overlap the tail we already observed. Never
        // associate an earlier receipt with a later reply on replay.
        if self.cursor.is_some_and(|last| seq <= last) {
            return;
        }
        self.cursor = Some(seq);
        match kind {
            "input" => self.turn = self.replies.len(),
            "output" if data.and_then(|d| marked(&scope.harness, d)).is_some() => {
                if self.replies.len() == 256 {
                    self.replies.remove(0);
                    self.turn = self.turn.saturating_sub(1);
                    self.selected = self.selected.map(|i| i.saturating_sub(1));
                }
                self.replies.push(Target {
                    scope: scope.clone(),
                    event: id.into(),
                    seq,
                    receipt: None,
                });
            }
            "exit" | "kill" => {
                for reply in &mut self.replies[self.turn..] {
                    reply.receipt.get_or_insert_with(|| id.into());
                }
            }
            _ => {}
        }
    }
}

impl Target {
    pub fn inspect(&self, home: &Path) -> Result<Reply, Problem> {
        self.snapshot(home, false, None)
            .map(|snapshot| snapshot.reply)
    }

    pub fn snapshot(
        &self,
        home: &Path,
        expanded: bool,
        proposal: Option<&str>,
    ) -> Result<Snapshot, Problem> {
        let deadline = Instant::now() + Duration::from_secs(6);
        let endpoint =
            DaemonEndpoint::discover_until(home, deadline).map_err(|_| Problem::Disconnected)?;
        let mut client = DaemonClient::new(endpoint);
        let health = client.health().map_err(|_| Problem::Disconnected)?;
        if !health
            .capabilities
            .reply_attribution_contracts
            .iter()
            .any(|c| c == REPLY_ATTRIBUTION_CONTRACT)
        {
            return Err(Problem::LegacyDaemon);
        }
        if self.event.is_empty()
            || !self
                .event
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Problem::Unverified);
        }
        let mut request = |method, path: &str, body: Option<&Value>| -> Result<Value, Problem> {
            let res = client
                .request_json_until(method, path, body, deadline)
                .map_err(|_| Problem::Disconnected)?;
            if matches!(res.status, 401 | 403) {
                return Err(Problem::Denied);
            }
            if res.status != 200 {
                return Err(Problem::Unavailable);
            }
            serde_json::from_slice(&res.body).map_err(|_| Problem::Unverified)
        };
        let mint = request(
            "GET",
            &format!("/api/v1/attribution/replies/{}", self.event),
            None,
        )?;
        self.check_reply(&mint)?;
        let reference = &mint["reference"];
        if reference["profile"] != REPLY_ATTRIBUTION_CONTRACT
            || reference["sessionId"] != self.scope.session
            || reference["replyEventId"] != self.event
            || reference["conversationId"] != mint["conversationId"]
            || reference["author"] != mint["author"]
        {
            return Err(Problem::Stale);
        }
        let mut body = json!({"reference":reference});
        if let Some(id) = &self.receipt {
            body["action"] = json!({"receiptEventId":id});
        }
        let answer = request("POST", "/api/v1/attribution/resolve", Some(&body))?;
        if answer["author"] != mint["author"] && answer["state"] == "verified" {
            return Err(Problem::Stale);
        }
        let reply = self.read(&answer)?;
        if !expanded {
            return Ok(Snapshot {
                target: self.clone(),
                reply,
                records: vec![],
            });
        }
        Ok(Snapshot::load(
            self,
            reply,
            &health.capabilities,
            &answer["author"],
            proposal,
            &mut |path| request("GET", path, None),
        ))
    }

    fn check_reply(&self, value: &Value) -> Result<(), Problem> {
        if value["contract"] != REPLY_ATTRIBUTION_CONTRACT {
            return Err(Problem::Unverified);
        }
        match value["state"].as_str() {
            Some("denied") => return Err(Problem::Denied),
            Some("legacy") => return Err(Problem::Historical),
            Some("unavailable") => return Err(Problem::Unavailable),
            Some("verified") => {}
            _ => return Err(Problem::Unverified),
        }
        let reply = &value["reply"];
        if value["sessionId"] != self.scope.session
            || reply["eventId"] != self.event
            || reply["seq"] != self.seq
            || reply["kind"] != "output"
            || value["author"]["harness"] != self.scope.harness
            || value.get("conversationId") != Some(&json!(self.scope.conversation))
        {
            return Err(Problem::Stale);
        }
        Ok(())
    }

    fn read(&self, value: &Value) -> Result<Reply, Problem> {
        self.check_reply(value)?;
        let shown = present_reply(value);
        if !shown.verified
            || !matches!(
                (shown.label, self.scope.conversation.is_some()),
                (PresentationLabel::DirectQuotation, true)
                    | (PresentationLabel::IsolatedSessionOutput, false)
            )
        {
            return Err(Problem::Unverified);
        }
        let reply = &value["reply"];
        let text = marked(
            &self.scope.harness,
            reply["payload"]["data"].as_str().ok_or(Problem::Unmarked)?,
        )
        .ok_or(Problem::Unmarked)?;
        let action = &value["action"];
        let execution = match self.receipt.as_ref() {
            None if value.get("action").is_none() => Execution::NoClaim,
            Some(id)
                if shown.action_verified == Some(true)
                    && action["receipt"]["eventId"] == *id
                    && action["receipt"]["kind"] == "exit"
                    && action["observedResult"]["status"] == "completed"
                    && action["executor"] == value["author"] =>
            {
                Execution::Completed(id.clone())
            }
            _ => Execution::Unknown(
                match action["reasons"][0].as_str() {
                    Some("receipt_required") => "Missing receipt",
                    Some("receipt_not_found" | "receipt_unavailable") => "Receipt unavailable",
                    Some("execution_not_successful") => "Stopped or failed",
                    Some("not_an_execution_record") => "Not an execution record",
                    Some("receipt_session_mismatch") => "Different session",
                    Some("receipt_content_changed") => "Stale receipt",
                    _ => "Unverified receipt",
                }
                .into(),
            ),
        };
        Ok(Reply {
            speaker: clean(&shown.speaker.ok_or(Problem::Unverified)?),
            source: clean(&self.scope.harness),
            label: shown.label,
            text,
            at: clean(reply["createdAt"].as_str().ok_or(Problem::Unverified)?),
            execution,
            can_continue: shown.can_continue,
        })
    }
}

#[cfg(test)]
mod tests;

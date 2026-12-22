//! A review never attaches, resumes, or redirects the chat's active harness.
//! The disposable request channel owns its result. A cancelled read can never
//! replace another session's data.
mod stream;
use super::*;
use crate::{
    store::{EventRecord, SessionRecord},
    tui::chat::client::{
        validated_event_page_cursor, ChatClient, ChatEventQuery, DaemonChatClient,
    },
};
use coven_workspace::{
    review::{Section, Snapshot},
    Scope, Target, Timeline,
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, &'static str>;
const UNAVAILABLE: &str = "Session unavailable · R retry · 7 Sessions";
const CHANGED: &str = "Session changed · refresh to review again";

#[derive(Clone)]
pub(super) struct Selection {
    expected: Option<SessionRecord>,
    pub id: String,
    pub reply: Option<Target>,
    pub proposal: Option<String>,
}

pub(super) struct Review {
    pub title: String,
    pub summary: String,
    pub session: SessionRecord,
    pub edits: Vec<edits::Edit>,
    pub runs: Vec<runs::Run>,
    pub links: std::collections::HashMap<String, String>,
    pub pages: [Vec<Row>; 4],
    pub target: Option<Target>,
    pub completed: Option<String>,
}

pub(super) enum Answer {
    Sessions(Box<collections::Snapshot>),
    Review(Box<Update>),
}

// The reader hands ownership of the continuation to a single background
// request. Changing sessions drops its receiver, including its cursor.
pub(super) struct Update {
    review: Option<Review>,
    feed: Option<Feed>,
}

struct Feed {
    session: SessionRecord,
    events: Events,
}

#[derive(Default)]
pub(super) struct Live {
    feed: Option<Feed>,
    next: Option<Instant>,
    background: bool,
    failures: u8,
}

#[derive(Default)]
pub(super) struct Panel {
    pub home: Option<PathBuf>,
    pub(super) jump: Option<checklist::Jump>,
    pub(super) inspect: Option<activity::Record>,
    pub(super) binding: Option<checklist::Binding>,
    pub(super) grant: Option<SessionRecord>,
    pub root: Option<PathBuf>,
    pub selection: Option<Selection>,
    pub data: Option<Review>,
    pub error: Option<&'static str>,
    pub newer: bool,
    pub(super) live: Live,
    pub(super) pending: Option<Receiver<Result<Answer>>>,
}

pub(in crate::tui::chat) fn text(s: &str, limit: usize) -> String {
    s.chars()
        .take(limit)
        .filter(|c| {
            *c == '\n'
                || (!c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        })
        .collect()
}
fn single(s: &str) -> String {
    text(s, 128).replace('\n', " ")
}
fn item(id: &str, kind: Kind, label: &str, detail: &str) -> Row {
    Row {
        id: id.to_owned(),
        kind,
        label: single(label),
        detail: text(detail, 8400),
    }
}

// Reported tool events are display hints. They do not establish a write or
// a successful action. Never inspect a command by executing it.
fn tool_name(data: &str, obj: &Value) -> Option<String> {
    if data.starts_with("patch: completed\n") || data.starts_with("apply patch\n") {
        return Some("apply patch".into());
    }
    if data.starts_with("exec\n") || data.starts_with("shell\n") {
        return Some("shell".into());
    }
    let name = match obj["type"].as_str()? {
        "assistant" => obj["message"]["content"]
            .as_array()?
            .iter()
            .find(|v| v["type"] == "tool_use")?["name"]
            .as_str()?,
        "item.started" | "item.completed" => match obj["item"]["type"].as_str()? {
            "command_execution" => "shell",
            "mcp_tool_call" => obj["item"]["tool"].as_str()?,
            "file_change" => "file change",
            _ => return None,
        },
        _ => return None,
    };
    Some(single(name))
}

#[derive(Default)]
struct Events {
    timeline: Timeline,
    rows: VecDeque<Row>,
    burst: Option<stream::Burst>,
    evicted: bool,
    pinned: Vec<Row>,
    requested: Option<Target>,
    input: Option<String>,
    request: Option<String>,
    tools: Vec<String>,
    count: usize,
    partial: bool,
    cursor: Option<i64>,
    terminal: Option<(i64, String, String)>,
    reports: edits::Reports,
}

impl Events {
    fn observe(&mut self, e: &EventRecord, harness: &str, root: &str) {
        let payload: Value = serde_json::from_str(&e.payload_json).unwrap_or_default();
        let data = payload["data"].as_str().unwrap_or("");
        let mut excerpt = stream::Excerpt::default();
        self.reports
            .observe_frames(harness, root, e, data, |v| excerpt.frame(v));
        self.timeline
            .observe(&e.session_id, &e.id, e.seq, &e.kind, Some(data));
        self.count += 1;
        self.cursor = Some(e.seq);
        if matches!(e.kind.as_str(), "exit" | "kill") {
            self.terminal = Some((e.seq, e.kind.clone(), e.id.clone()));
        }
        if e.kind == "input" && !data.trim().is_empty() {
            self.input = Some(e.id.clone());
            self.request = Some(text(data, 1600));
        }
        let label = if e.kind == "output" {
            let frame: Value = serde_json::from_str(data).unwrap_or_default();
            if matches!(harness, "claude" | "agy") && !data.contains('\n') && !frame.is_null() {
                excerpt.frame(&frame);
            }
            if let Some(name) = tool_name(data, &frame) {
                if self.tools.len() < 16 && !self.tools.contains(&name) {
                    self.tools.push(name.clone());
                }
                format!("Reported tool · {name}")
            } else if self
                .reports
                .reported_reply
                .as_ref()
                .is_some_and(|(id, _)| id == &e.id)
            {
                "Reported reply".into()
            } else if matches!(harness, "claude" | "agy") && frame["type"] == "text_delta" {
                "Streaming text".into()
            } else if self.timeline.selected().is_some_and(|t| t.event == e.id) {
                "Reply".into()
            } else {
                "Output".into()
            }
        } else {
            single(&e.kind)
        };
        let (label, detail) = if excerpt.fragments > 0
            && !excerpt.mixed
            && self.timeline.selected().is_none_or(|t| t.event != e.id)
            && self.requested.as_ref().is_none_or(|t| t.event != e.id)
        {
            let (merge, label, detail) = stream::Burst::push(&mut self.burst, e, &excerpt);
            if merge {
                self.rows.pop_back();
            }
            (label, detail)
        } else {
            self.burst = None;
            let body = if let Some((_, reply)) = self
                .reports
                .reported_reply
                .as_ref()
                .filter(|(id, _)| id == &e.id)
            {
                reply.clone()
            } else if !excerpt.body.is_empty() {
                excerpt.body
            } else if matches!(e.kind.as_str(), "output" | "input") {
                let mut raw = text(data, 1024);
                if data.chars().nth(1024).is_some() {
                    raw.push_str("\n… excerpt");
                }
                raw
            } else {
                String::new()
            };
            let source = format!("{}\nEvent #{} · {}", e.created_at, e.seq, e.id);
            (
                label,
                if body.is_empty() {
                    source
                } else {
                    format!("{body}\n\n{source}")
                },
            )
        };
        if self.rows.len() == 128 {
            self.evicted = true;
            let old = self.rows.pop_front().unwrap();
            // Keep a bounded excerpt for referenced events even when they
            // leave the activity window. Release superseded references.
            let retained = |row: &Row| {
                self.input.as_ref() == Some(&row.id)
                    || self
                        .reports
                        .reported_reply
                        .as_ref()
                        .is_some_and(|(id, _)| id == &row.id)
                    || self
                        .reports
                        .last_denial
                        .as_ref()
                        .is_some_and(|(id, _)| id == &row.id)
                    || self.terminal.as_ref().is_some_and(|t| t.2 == row.id)
                    || self.timeline.selected().is_some_and(|t| t.event == row.id)
                    || self.requested.as_ref().is_some_and(|t| {
                        t.event == row.id
                            || self.timeline.reply(t).and_then(|s| s.receipt.as_ref())
                                == Some(&row.id)
                    })
                    || self.reports.files.iter().any(|f| f.event == row.id)
                    || self.reports.commands.entries.iter().any(|r| {
                        r.start.event == row.id || r.end.as_ref().is_some_and(|a| a.event == row.id)
                    })
            };
            if retained(&old) {
                self.pinned.retain(retained);
                self.pinned.push(old);
            }
        }
        self.rows.push_back(item(
            &e.id,
            Kind::Event,
            &format!("{}  {label}", e.seq),
            &detail,
        ));
    }
}

pub(in crate::tui::chat) fn same_session(a: &SessionRecord, b: &SessionRecord) -> bool {
    a.id == b.id
        && a.external == b.external
        && a.execution_binding == b.execution_binding
        && a.created_at == b.created_at
        && a.conversation_id == b.conversation_id
        && a.harness == b.harness
        && a.project_root == b.project_root
        && a.familiar_id == b.familiar_id
        && b.archived_at.is_none()
}

fn load(
    home: &Path,
    client: &mut dyn ChatClient,
    selected: &Selection,
    previous: Option<Feed>,
) -> Result<Update> {
    let id = &selected.id;
    let session = client.get_session(id).map_err(|_| UNAVAILABLE)?;
    if session.id != *id || session.archived_at.is_some() {
        return Err(CHANGED);
    }
    if selected
        .expected
        .as_ref()
        .is_some_and(|s| !same_session(s, &session))
    {
        return Err(CHANGED);
    }
    let scope = Scope {
        session: id.clone(),
        conversation: session.conversation_id.clone(),
        harness: session.harness.clone(),
    };
    if selected
        .reply
        .as_ref()
        .is_some_and(|reply| reply.scope != scope)
    {
        return Err(CHANGED);
    }
    let (mut events, changed) = match previous {
        Some(feed) if same_session(&feed.session, &session) => {
            (feed.events, feed.session != session)
        }
        Some(_) => return Err(CHANGED),
        None => {
            let mut events = Events {
                requested: selected.reply.clone(),
                ..Default::default()
            };
            events.timeline.bind(scope);
            (events, true)
        }
    };
    let before = events.cursor;
    let mut cursor = before;
    for _ in 0..8 {
        let page = client
            .list_event_page(ChatEventQuery {
                session_id: id,
                after_seq: cursor,
                limit: Some(256),
            })
            .map_err(|_| UNAVAILABLE)?;
        cursor = validated_event_page_cursor(cursor, &page).map_err(|_| CHANGED)?;
        for e in page.events {
            if e.session_id != *id {
                return Err(CHANGED);
            }
            events.observe(&e, &session.harness, &session.project_root);
        }
        events.partial = page.has_more;
        if !page.has_more {
            break;
        }
    }
    // A quiet running session needs no reply re-resolution, page allocation
    // or repaint. An empty final page has no next cursor of its own.
    if !changed && before == events.cursor && !events.partial {
        return Ok(Update {
            review: None,
            feed: Some(Feed { session, events }),
        });
    }
    let target = match &selected.reply {
        Some(wanted) if events.partial && events.cursor.is_some_and(|c| c < wanted.seq) => None,
        Some(wanted) => Some(events.timeline.reply(wanted).ok_or(CHANGED)?.clone()),
        None if !events.partial => events.timeline.selected().cloned(),
        None => None,
    };
    let snapshot = target
        .as_ref()
        .map(|t| t.snapshot(home, true, selected.proposal.as_deref()));
    let again = client.get_session(id).map_err(|_| UNAVAILABLE)?;
    if !same_session(&session, &again) {
        return Err(CHANGED);
    }
    // Status may change between the session and event requests. Keep
    // following until we have read the tail for that final state as well.
    let follow = events.partial
        || again != session
        || (events.terminal.is_none()
            && matches!(again.status.as_str(), "created" | "running" | "idle"));
    let review = Some(assemble(&session, &events, snapshot));
    Ok(Update {
        review,
        feed: follow.then_some(Feed { session, events }),
    })
}

fn assemble(
    session: &SessionRecord,
    events: &Events,
    snapshot: Option<std::result::Result<Snapshot, coven_workspace::Problem>>,
) -> Review {
    let mut summary = format!(
        "{}  ·  {}",
        single(&session.harness),
        single(&session.status)
    );
    if let Some(name) = session.familiar_id.as_deref() {
        summary = format!("{}  ·  {summary}", single(name));
    }
    let title = single(&session.title);
    let request_label = if events.request.is_some() {
        "Latest input"
    } else {
        "Original request · title"
    };
    let mut overview = vec![item(
        "request",
        Kind::Card,
        request_label,
        events.request.as_deref().unwrap_or(&title),
    )];
    let context = item(
        "context",
        Kind::Source,
        "Session details",
        &format!(
            "{summary}\n{}\nSession {}\nConversation {}\nCaptured from daemon · {}",
            session.project_root,
            session.id,
            session.conversation_id.as_deref().unwrap_or("None"),
            session.updated_at
        ),
    );
    let mut links = std::collections::HashMap::new();
    if let Some(event) = &events.input {
        links.insert("request".into(), event.clone());
    }
    let mut changes = vec![];
    let mut evidence = vec![];
    let mut files = vec![];
    let mut unresolved = vec![];
    let mut target = None;
    let mut completed = None;
    let missing = match snapshot {
        Some(Ok(snap)) => {
            if snap.target.receipt.is_some()
                && matches!(session.status.as_str(), "completed" | "idle")
            {
                completed = Some(snap.reply.text.clone());
            }
            links.insert("reply".into(), snap.target.event.clone());
            if let Some(id) = &snap.target.receipt {
                links.insert("execution".into(), id.clone());
            }
            target = Some(snap.target.clone());
            overview.push(item(
                "reply",
                Kind::Source,
                &format!("Reply · {}", snap.reply.speaker),
                &snap.reply.text,
            ));
            for r in snap.records {
                let path = r.key.split_once("/diff/").map(|(_, p)| p);
                let label = format!("{} · {}", path.unwrap_or(r.title), r.status.label());
                if r.status.unresolved() {
                    unresolved.push(label.clone());
                }
                if let Some(path) = path {
                    files.push(path.to_owned());
                }
                let kind = if path.is_some() {
                    Kind::Diff
                } else {
                    Kind::Card
                };
                let row = item(&r.key, kind, &label, &r.detail);
                if r.key.starts_with("ward/") {
                    overview.push(row.clone());
                }
                if r.section == Section::Change {
                    changes.push(row)
                } else {
                    evidence.push(row)
                }
            }
            None
        }
        Some(Err(problem)) => Some(problem.description()),
        None => Some("No verifiable marked reply in this window. Reply attribution unavailable."),
    };
    if let Some((id, notice)) = &events.reports.last_denial {
        links.insert("reported-denial".into(), id.clone());
        overview.push(item(
            "reported-denial",
            Kind::Card,
            "Blocked action · reported",
            notice,
        ));
    }
    if let Some(reason) = missing {
        if let Some((id, reply)) = &events.reports.reported_reply {
            links.insert("reported-reply".into(), id.clone());
            overview.push(item(
                "reported-reply",
                Kind::Source,
                "Reply · unverified",
                reply,
            ));
        }
        let row = item("missing", Kind::Card, "Evidence unavailable", reason);
        changes.push(item("missing",Kind::Card,"No verified file changes", &format!("{reason}\n\nReported edits, if present, are listed separately. Check Activity for file operations.")));
        evidence.push(row);
        unresolved.push(reason.to_owned());
    }
    if let Some((seq, kind, id)) = &events.terminal {
        links.insert("terminal".into(), id.clone());
        let code = session
            .exit_code
            .map_or_else(|| "unavailable".to_owned(), |c| c.to_string());
        let label = if kind == "kill" {
            "Daemon · kill recorded".into()
        } else {
            format!("Daemon · exit {code}")
        };
        let receipt = item(
            "terminal", Kind::Event, &label,
            &format!("Process {} · exit code {code}\n\nProcess evidence only. Individual commands and file edits require separate evidence.\n\nSession {}\nEvent #{seq} · {id}",session.status, session.id),
        );
        if kind == "kill" || session.exit_code != Some(0) {
            overview.push(receipt.clone());
        }
        evidence.insert(0, receipt);
    }
    let reports = &events.reports;
    if !reports.files.is_empty() {
        let summary = format!(
            "{} reported file edits · compare with S",
            reports.files.len()
        );
        unresolved.push(summary.clone());
        evidence.insert(0, item(
            "reports", Kind::Card, &summary,
            "The harness reported these edits. Select a file under Changes and press S to compare this checkout. Matching bytes do not identify the writer. Only AgentFS can supply a bound write receipt."));
        let mut reported = Vec::new();
        for edit in &reports.files {
            let path = format!("/{}", edit.path);
            if !files.contains(&path) {
                files.push(path);
            }
            links.insert(edit.key(), edit.event.clone());
            reported.push(edit.row());
        }
        reported.sort_by(|a, b| a.label.cmp(&b.label));
        reported.append(&mut changes);
        changes = reported;
    }
    if reports.partial {
        unresolved.push("Partial edit reports".into());
        changes.push(item(
            "partial-edits", Kind::Card, "Partial edit reports",
            "Some reports were incomplete, oversized or unsupported. Inspect Activity for the recorded output."));
    }
    files.sort();
    files.dedup();
    if changes.is_empty() {
        changes.push(item("no-changes",Kind::Card,"No changes recorded","No file changes in this review window. This does not establish that the checkout is unchanged."));
    }
    if !files.is_empty()
        || reports.partial
        || changes
            .iter()
            .any(|row| !matches!(row.id.as_str(), "missing" | "no-changes"))
    {
        overview.push(item(
            "changes",
            Kind::Tree,
            &format!("Changes · {} files", files.len()),
            &if files.is_empty() {
                "Review incomplete change records".into()
            } else {
                files.join("\n")
            },
        ));
    }
    let journal = &reports.commands;
    let mut runs: Vec<_> = journal.entries.iter().rev().cloned().collect();
    runs.sort_by_key(|run| !run.needs_attention());
    if !runs.is_empty() {
        let attention = runs.iter().filter(|r| r.needs_attention()).count();
        let title = format!("Commands · {} · {} to review", runs.len(), attention);
        let mut rows = Vec::new();
        for run in &runs {
            let row = run.row();
            let event = run.end.as_ref().unwrap_or(&run.start);
            links.insert(row.id.clone(), event.event.clone());
            if run.needs_attention() {
                unresolved.push(row.label.clone());
            }
            rows.push(row);
        }
        let mut action = rows[0].clone();
        action.detail = format!("{}\n\n{}", title, action.detail);
        if attention > 0 {
            overview.insert(0, action);
        } else {
            overview.push(action);
        }
        overview.push(item(
            "commands",
            Kind::Event,
            &title,
            &rows
                .iter()
                .map(|r| r.label.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        ));
        rows.append(&mut evidence);
        evidence = rows;
    }
    if journal.partial {
        let partial = item(
            "partial-runs",
            Kind::Card,
            "Partial command history",
            "Some command reports were oversized, ambiguous or outside the last 24. Review Activity.",
        );
        overview.push(partial.clone());
        evidence.push(partial);
        unresolved.push("Partial command history".into());
    }
    let tools = if events.tools.is_empty() {
        "No recognized tool reports".to_string()
    } else {
        events.tools.join(" · ")
    };
    overview.push(item(
        "activity",
        Kind::Event,
        &format!("Activity · {} events", events.count),
        &format!(
            "{} events · {} timeline entries{}\n{} commands · {} files\n\nHarness reports · unverified\n{tools}",
            events.count,
            events.rows.len()+events.pinned.len(),
            if events.partial || events.evicted {" · partial"}else{""},
            runs.len(),
            files.len()
        ),
    ));
    evidence.push(context);
    overview.push(item(
        "evidence",
        Kind::Card,
        &if unresolved.is_empty() {
            format!("Evidence · {} records", evidence.len())
        } else {
            format!("Evidence · {} to review", unresolved.len())
        },
        &if unresolved.is_empty() {
            "Inspect session records".into()
        } else {
            format!(
                "Unverified or missing records\n\n• {}",
                unresolved.join("\n• ")
            )
        },
    ));
    let mut activity: Vec<_> = events.rows.iter().rev().cloned().collect();
    activity.extend(events.pinned.iter().rev().cloned());
    if let Some((seq, kind, id)) = &events.terminal {
        if let Some(row) = activity.iter_mut().find(|row| row.id == *id) {
            let outcome = match (kind.as_str(), session.exit_code) {
                ("kill", _) => "Process stopped".into(),
                (_, Some(code)) => format!("Process exited · code {code}"),
                _ => "Process exited · code unavailable".into(),
            };
            row.label = format!("{seq}  {outcome}");
            row.detail=format!("Daemon recorded a process {}.\nCommand and file outcomes are listed separately in Evidence and Changes.\n\n{}",if kind=="kill" {"stop"}else{"exit"},row.detail);
        }
    }
    if events.partial || events.evicted {
        activity.push(item(
            "window",
            Kind::Card,
            "Partial event history",
            "Showing up to 128 recent entries and retained references. Long excerpts may be shortened.",
        ));
    }
    if activity.is_empty() {
        activity.push(item(
            "empty",
            Kind::Card,
            "No events",
            "R refreshes the snapshot.",
        ));
    }
    Review {
        session: session.clone(),
        edits: reports.files.clone(),
        runs,
        links,
        title,
        summary,
        pages: [overview, changes, activity, evidence],
        completed,
        target,
    }
}

// Cancellation drops the receiver. Keep the concurrency limit in force
// until the outstanding IPC or filesystem operation actually returns.
static READERS: AtomicUsize = AtomicUsize::new(0);
pub(in crate::tui::chat) struct ReadSlot;
impl ReadSlot {
    pub(in crate::tui::chat) fn reserve() -> Result<Self> {
        READERS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 3).then_some(n + 1)
            })
            .map(|_| Self)
            .map_err(|_| "Earlier requests finishing · retry soon")
    }
}
impl Drop for ReadSlot {
    fn drop(&mut self) {
        READERS.fetch_sub(1, Ordering::Relaxed);
    }
}
impl Panel {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some() && !self.live.background
    }
    pub(super) fn following(&self) -> bool {
        self.live.background || self.live.next.is_some()
    }
    pub(super) fn cancel(&mut self) -> bool {
        if !self.busy() {
            return false;
        }
        self.pending = None;
        self.jump = None;
        self.inspect = None;
        true
    }
    fn stop(&mut self) {
        self.jump = None;
        self.inspect = None;
        self.pending = None;
        self.live = Live::default();
        self.binding = None;
    }

    fn request(&mut self, select: Option<Selection>, background: bool) -> Result<()> {
        if !background {
            self.stop();
        }
        let home = self.home.clone().ok_or(UNAVAILABLE)?;
        let slot = ReadSlot::reserve()?;
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending = Some(rx);
        let root = self.root.clone();
        let feed = self.live.feed.take();
        self.live.background = background;
        self.live.next = None;
        std::thread::spawn(move || {
            let mut client = DaemonChatClient::with_coven_home(home.clone());
            let answer = match select {
                Some(selection) => load(&home, &mut client, &selection, feed)
                    .map(|data| Answer::Review(Box::new(data))),
                None => Ok(Answer::Sessions(Box::new(collections::snapshot(
                    &home,
                    client.session_snapshot().ok(),
                    root.as_deref(),
                )))),
            };
            drop(slot);
            let _ = tx.send(answer);
        });
        Ok(())
    }
}

impl Browser {
    pub(in crate::tui::chat) fn reset_review(&mut self) {
        self.activity = None;
        self.checkout = Default::default();
        self.component_layout.clear();
        self.patch_map.clear();
        self.panel.stop();
        self.panel.grant = None;
        self.panel.selection = None;
        self.panel.data = None;
        self.panel.error = None;
        self.panel.newer = false;
        self.collections = Default::default();
        if self.live_tab() || self.tab() == Tab::Sessions {
            self.go(Tab::GitHub);
        }
        self.refresh = false;
    }
    pub(in crate::tui::chat) fn needs_session(&self) -> bool {
        self.open && self.live_tab() && self.panel.selection.is_none() && !self.busy()
    }
    pub(in crate::tui::chat) fn reviewed_session(&self) -> Option<&SessionRecord> {
        self.panel
            .data
            .as_ref()
            .filter(|_| self.live_tab() && !self.panel.newer)
            .map(|r| &r.session)
    }

    pub(super) fn live_tab(&self) -> bool {
        !self.state.pos.sample
            && matches!(
                self.tab(),
                Tab::Overview | Tab::Changes | Tab::Activity | Tab::Evidence
            )
    }

    pub(super) fn session_rows(&self) -> &[Row] {
        if !self.live_tab() {
            return &[];
        }
        self.panel
            .data
            .as_ref()
            .map_or(&[], |data| &data.pages[self.tab().index() - 1])
    }

    pub(in crate::tui::chat) fn open_session(
        &mut self,
        session: Option<&str>,
        reply: Option<Target>,
    ) {
        self.open_selection(session, reply, None);
    }
    pub(in crate::tui::chat) fn open_project_session(&mut self, s: &SessionRecord) {
        self.open_selection(Some(&s.id), None, Some(s.clone()));
    }
    fn open_selection(
        &mut self,
        session: Option<&str>,
        reply: Option<Target>,
        expected: Option<SessionRecord>,
    ) {
        if self.busy()
            || self.checkout.source.is_some()
            || self.mode.is_some()
            || self.review.is_some()
        {
            return;
        }
        let tab = if self.needs_session() {
            self.tab()
        } else {
            Tab::Overview
        };
        self.palette = None;
        self.open = true;
        let Some(id) = session
            .map(str::to_owned)
            .or_else(|| reply.as_ref().map(|t| t.scope.session.clone()))
        else {
            self.go(Tab::Sessions);
            self.refresh_sessions();
            return;
        };
        self.panel.selection = Some(Selection {
            expected,
            id,
            reply,
            proposal: None,
        });
        self.visit(Location {
            tab,
            ..Location::default()
        });
        self.reload_session();
    }

    pub(in crate::tui::chat) fn refresh_sessions(&mut self) {
        self.refresh = false;
        self.collections.begin();
        self.notice.clear();
        if self.panel.request(None, false).is_err() {
            self.load_sessions(None);
        }
    }
    fn reload_session(&mut self) {
        self.panel.data = None;
        self.panel.newer = false;
        self.panel.error = None;
        self.hunk = 0;
        self.scroll = 0;
        self.notice.clear();
        if let Some(selection) = self.panel.selection.clone() {
            self.panel.error = self.panel.request(Some(selection), false).err();
        } else {
            self.go(Tab::Sessions);
            self.refresh_sessions();
        }
    }

    pub(in crate::tui::chat) fn following(&self) -> bool {
        self.open
            && self.checkout.source.is_none()
            && self.checkout.pending.is_none()
            && self.live_tab()
            && self.panel.following()
    }

    fn install_update(&mut self, update: Update) -> bool {
        let was_retrying = self.panel.live.failures != 0;
        let delay = if update.feed.as_ref().is_some_and(|f| f.events.partial) {
            Duration::ZERO
        } else if update
            .feed
            .as_ref()
            .is_some_and(|f| f.session.status == "idle")
        {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(600)
        };
        self.panel.live.next = update.feed.as_ref().map(|_| Instant::now() + delay);
        self.panel.live.feed = update.feed;
        self.panel.live.failures = 0;
        self.panel.error = None;
        let Some(review) = update.review else {
            self.panel.newer = false;
            return was_retrying;
        };
        if self
            .panel
            .binding
            .as_ref()
            .is_some_and(|binding| *binding != checklist::Binding::new(&review.session))
        {
            self.panel.stop();
            self.panel.data = None;
            self.panel.error = Some(CHANGED);
            self.notice = CHANGED.into();
            return true;
        }
        // Follow the newest activity while parked at the top. Keep an older
        // event, hunk or expanded detail under the reader's cursor.
        let live = self.live_tab();
        let index = self.state.pos.index;
        let mut anchor = self
            .session_rows()
            .get(index)
            .filter(|row| {
                if self.focus_detail || self.scroll != 0 {
                    return true;
                }
                match self.tab() {
                    Tab::Activity | Tab::Overview => index != 0,
                    Tab::Changes => row.kind == Kind::Diff || index != 0,
                    _ => true,
                }
            })
            .map(|row| row.id.clone());
        let mut review = review;
        if self
            .panel
            .grant
            .iter()
            .any(|s| same_session(s, &review.session))
        {
            let policy = if review.session.harness == "agy" {
                "Antigravity file edits"
            } else {
                "Codex workspace-write"
            };
            let approval = item(
                "work-grant",
                Kind::Card,
                "Approved here · one work turn",
                &format!("Local confirmation · {policy}\nSession {}\n{}\n{}\n\nThis terminal accepted one turn. The daemon session identifies the launch. The local decision is not an execution receipt and expires with this client.",review.session.id, review.session.project_root, review.session.created_at),
            );
            review.pages[0].push(approval.clone());
            review.pages[3].push(approval);
        }
        if !self
            .panel
            .live
            .feed
            .as_ref()
            .is_some_and(|feed| feed.events.partial)
        {
            if let Some(record) = self.panel.inspect.take() {
                anchor = None;
                if let Some(position) = record.locate(&review) {
                    self.state.pos = position;
                } else {
                    self.notice = "Record changed or unavailable · review current records".into();
                }
            }
            if let Some(jump) = self.panel.jump.take() {
                if let Some(position) = review.locate(jump) {
                    anchor = None;
                    self.state.pos = position;
                } else {
                    self.notice = "Evidence changed or unavailable · review current records".into();
                }
            }
        }
        self.panel.data = Some(review);
        self.panel.newer = false;
        if live {
            if let Some(id) = anchor {
                if let Some(pos) = self.session_rows().iter().position(|row| row.id == id) {
                    self.state.pos.index = pos;
                } else {
                    self.state.pos.index = 0;
                    self.hunk = 0;
                    self.focus_detail = false;
                    self.scroll = 0;
                }
            }
            self.clamp();
        }
        true
    }

    pub(super) fn poll_panel(&mut self) -> bool {
        if self.checkout.pending.is_some() || self.checkout.source.is_some() {
            return false;
        }
        if self.following()
            && self.panel.live.next.is_some_and(|t| t <= Instant::now())
            && self.mode.is_none()
            && self.palette.is_none()
            && self.shelf.cursor.is_none()
        {
            if let Some(selection) = self.panel.selection.clone() {
                if self.panel.request(Some(selection), true).is_err() {
                    self.panel.live.next = Some(Instant::now() + Duration::from_secs(1));
                }
            }
            return false;
        }
        let Some(rx) = &self.panel.pending else {
            return false;
        };
        let answer = match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(UNAVAILABLE),
            Ok(v) => v,
        };
        self.panel.pending = None;
        let background = std::mem::take(&mut self.panel.live.background);
        match answer {
            Ok(Answer::Sessions(list)) => self.load_sessions(Some(*list)),
            Err(_) if self.tab() == Tab::Sessions => self.load_sessions(None),
            Ok(Answer::Review(update)) => return self.install_update(*update),
            Err(e) => {
                self.panel.data = None;
                self.panel.error = Some(e);
                if background && e == UNAVAILABLE && self.panel.live.failures < 3 {
                    self.panel.live.failures += 1;
                    self.panel.live.next =
                        Some(Instant::now() + Duration::from_secs(1 << self.panel.live.failures));
                } else {
                    self.panel.stop();
                    self.notice = e.into();
                }
            }
        }
        true
    }

    pub(in crate::tui::chat) fn observe_session(&mut self, session: &str, kind: &str) {
        if self
            .panel
            .selection
            .as_ref()
            .is_some_and(|s| s.id == session)
        {
            self.panel.newer = true;
            if !self.panel.busy()
                && !self.panel.live.background
                && (self.panel.live.feed.is_some() || self.panel.data.is_some())
            {
                let urgent = matches!(kind, "exit" | "kill");
                if urgent || self.panel.live.next.is_none() {
                    self.panel.live.next = Some(Instant::now());
                }
            }
        }
    }
    pub(super) fn choose_decision(&mut self, proposal: &str) {
        if proposal.len() > 128
            || !proposal
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            self.notice = "Use a Ward proposal ID".into();
            return;
        }
        if let Some(selection) = &mut self.panel.selection {
            selection.proposal = Some(proposal.into());
            self.go(Tab::Changes);
            self.reload_session();
        }
    }

    pub(in crate::tui::chat) fn approved_work(&mut self, launch: SessionRecord) {
        if let Some(activity) = &mut self.activity {
            activity.approve(&launch);
        }
        self.panel.grant = Some(launch);
    }
    pub(super) fn current_run(&self) -> Option<&runs::Run> {
        if !matches!(self.tab(), Tab::Overview | Tab::Evidence) {
            return None;
        }
        let row = self.session_rows().get(self.state.pos.index)?;
        self.panel
            .data
            .as_ref()?
            .runs
            .iter()
            .find(|r| r.id() == row.id)
    }
    pub(super) fn write_receipt(&self) -> Option<usize> {
        if self.tab() != Tab::Changes {
            return None;
        }
        let rows = self.session_rows();
        let (delta, _) = rows.get(self.state.pos.index)?.id.split_once("/diff/")?;
        if !delta.starts_with("afs/") {
            return None;
        }
        let id = format!("{delta}/receipt");
        rows.iter().position(|row| row.id == id)
    }

    fn jump_event(&mut self, command: bool) {
        if let Some(index) = self.write_receipt() {
            self.visit(Location {
                tab: Tab::Changes,
                index,
                ..Location::default()
            });
            return;
        }
        let event = if command {
            self.current_run().map(|r| &r.start.event)
        } else {
            self.session_rows()
                .get(self.state.pos.index)
                .and_then(|row| self.panel.data.as_ref()?.links.get(&row.id))
        };
        let index = event.and_then(|event| {
            self.panel.data.as_ref()?.pages[2]
                .iter()
                .position(|r| &r.id == event)
        });
        if let Some(index) = index {
            self.visit(Location {
                tab: Tab::Activity,
                index,
                ..Default::default()
            });
        } else {
            self.notice = "No matching event in this review".into();
        }
    }

    pub(super) fn open_record(&mut self) {
        let Some(row) = self.session_rows().get(self.state.pos.index) else {
            return;
        };
        let mut index = 0;
        let tab = match (self.tab(), row.id.as_str()) {
            (Tab::Overview, key) if key.starts_with("ward/") => {
                let Some(at) = self
                    .panel
                    .data
                    .as_ref()
                    .and_then(|r| r.pages[1].iter().position(|x| x.id == key))
                else {
                    return;
                };
                index = at;
                Tab::Changes
            }
            (Tab::Overview, key) if self.current_run().is_some() || key == "work-grant" => {
                let Some(at) = self
                    .panel
                    .data
                    .as_ref()
                    .and_then(|r| r.pages[3].iter().position(|x| x.id == key))
                else {
                    return;
                };
                index = at;
                Tab::Evidence
            }
            (Tab::Overview, "changes" | "reports") | (Tab::Evidence, "reports") => Tab::Changes,
            (Tab::Overview, "commands") => Tab::Evidence,
            (Tab::Overview, "reported-reply" | "reported-denial") => {
                self.jump_event(false);
                return;
            }
            (Tab::Overview, "request")
                if self
                    .panel
                    .data
                    .as_ref()
                    .is_some_and(|r| r.links.contains_key("request")) =>
            {
                self.jump_event(false);
                return;
            }
            (Tab::Overview, "activity") => Tab::Activity,
            (Tab::Overview, key @ ("execution" | "terminal")) => {
                index = self
                    .panel
                    .data
                    .as_ref()
                    .and_then(|r| r.pages[3].iter().position(|x| x.id == key))
                    .unwrap_or(0);
                Tab::Evidence
            }
            (Tab::Overview, "evidence") => Tab::Evidence,
            (Tab::Overview, "reply") => {
                let data = self.panel.data.as_ref().unwrap();
                if let Some(at) = data.pages[2]
                    .iter()
                    .position(|r| data.target.as_ref().is_some_and(|t| t.event == r.id))
                {
                    index = at;
                    Tab::Activity
                } else {
                    self.focus_detail = !self.focus_detail;
                    return;
                }
            }
            _ => {
                self.focus_detail = !self.focus_detail;
                return;
            }
        };
        self.visit(Location {
            tab,
            index,
            ..Location::default()
        });
    }

    pub(super) fn hunk_key(&mut self, key: K) -> bool {
        if !matches!(key, K::Char('[' | ']')) {
            return false;
        }
        let row = if self.tab() == Tab::Page {
            self.state
                .generated
                .as_ref()
                .and_then(|d| d.page.rows.get(self.state.pos.index))
        } else {
            self.session_rows().get(self.state.pos.index)
        };
        let Some(row) = row.filter(|r| r.kind == Kind::Diff) else {
            return false;
        };
        let n = row.detail.lines().filter(|l| l.starts_with("@@")).count();
        if n == 0 {
            self.notice = "No text hunks in this excerpt".into();
            return true;
        }
        self.hunk = if key == K::Char(']') {
            (self.hunk + 1) % (n + 1)
        } else if self.hunk == 0 {
            n
        } else {
            self.hunk - 1
        };
        self.scroll = 0;
        true
    }
    fn follow_up(&mut self, import: bool) {
        let Some(data) = self.panel.data.as_ref().filter(|_| !self.panel.newer) else {
            self.notice = "R refresh before creating a page".into();
            return;
        };
        let origin = data.target.clone();
        if origin.is_none() && (import || data.runs.is_empty()) {
            self.notice = "No verified reply to reference".into();
            return;
        }
        let page = if import {
            let Some(text) = data.completed.as_deref() else {
                self.notice = "No completed reply · wait for exit or refresh".into();
                return;
            };
            match coven_workspace::page::from_reply(text) {
                Ok(page) => page,
                Err(e) => {
                    self.notice = e.into();
                    return;
                }
            }
        } else {
            let mut rows = data.checklist();
            for (id, label, detail) in [
                ("checks","Check the results","Review Activity and Evidence. Confirm which checks ran and which still need attention."),
                ("scope","Verify the write scope","Look for a bound write receipt in Changes. A session exit alone cannot establish a file write."),
                ("next","Plan the next turn","Return to chat to resolve remaining questions. Checking this item does not start work.")
            ] {
                rows.push(item(id, Kind::Task, label, detail));
            }
            Page {
                title: format!("Review · {}", data.title)
                    .chars()
                    .take(72)
                    .collect(),
                rows,
            }
        };
        self.accept(
            Document {
                origin,
                checklist: (!import).then(|| checklist::Binding::new(&data.session)),
                imported: true,
                ..Document::new(page)
            },
            false,
            "Local checklist · S review · P save",
        );
    }
    fn draft_subject(&self) -> String {
        let line = self.checkout.source.as_ref().map(|s| s.cursor + 1);
        if let Some(run) = self.current_run() {
            return run.subject(line);
        }
        if let Some(row) = self
            .session_rows()
            .get(self.state.pos.index)
            .filter(|r| r.kind == Kind::Diff)
        {
            if let Some((_, file)) = row.id.split_once("/diff/") {
                let path = file.strip_prefix('/').unwrap_or(file);
                if edits::relative(path) && runs::plain_path(path) {
                    let at = line.or_else(|| {
                        self.hunk
                            .checked_sub(1)
                            .and_then(|i| row.detail.lines().filter_map(edits::hunk_line).nth(i))
                    });
                    return at.map_or_else(|| path.to_owned(), |n| format!("{path} near line {n}"));
                }
            }
        }
        if let Some(row) = self.session_rows().get(self.state.pos.index) {
            if self.tab() == Tab::Activity {
                if let Some(n) = row
                    .label
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    return format!("event #{n} from our previous turn");
                }
            }
            if row.id == "work-grant" {
                return "the one-turn approval and what ran under it".into();
            }
            if row.id == "terminal" {
                return "the daemon process outcome for our last turn".into();
            }
        }
        "the changes from our previous turn".into()
    }
    pub(super) fn live_key(&mut self, key: K) -> bool {
        match key {
            K::Char('f') => {
                if let Some(data) = self.panel.data.as_ref().filter(|_| !self.panel.newer) {
                    let subject = self.draft_subject();
                    self.checkout.source = None;
                    self.draft = Some((data.session.clone(), subject));
                } else {
                    self.notice = "Refresh the session first".into();
                }
            }
            K::Char('s') if self.tab() == Tab::Changes || self.current_run().is_some() => {
                self.open_checkout()
            }
            K::Char('a') if self.tab() != Tab::Activity => self.jump_event(false),
            K::Char('c') if self.current_run().is_some() => self.jump_event(true),
            K::Char('i' | 't') => self.follow_up(key == K::Char('i')),
            K::Char('r') => self.reload_session(),
            K::Char('d') if self.panel.selection.is_some() => self.start(Mode::Decision),
            K::Char('7') => self.go(Tab::Sessions),
            K::Char('n' | 'p') if self.tab() == Tab::Changes => {
                let files: Vec<_> = self
                    .session_rows()
                    .iter()
                    .enumerate()
                    .filter_map(|(i, r)| (r.kind == Kind::Diff).then_some(i))
                    .collect();
                if let (Some(first), Some(last)) = (files.first(), files.last()) {
                    let i = self.state.pos.index;
                    self.state.pos.index = if key == K::Char('n') {
                        *files.iter().find(|&&j| j > i).unwrap_or(first)
                    } else {
                        *files.iter().rev().find(|&&j| j < i).unwrap_or(last)
                    };
                }
            }
            K::Home => self.state.pos.index = 0,
            K::End => self.state.pos.index = self.session_rows().len().saturating_sub(1),
            K::Char('a' | 'c' | 'h' | '/') => {
                self.notice = "R refresh · 7 sessions · 9 sample".into()
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incremental_review_continues_past_first_window_and_quiets_after_exit() {
        use crate::tui::chat::app::tests::{output_event, test_session, RecordingChatClient};
        let home = tempfile::tempdir().unwrap();
        let mut client =
            RecordingChatClient::with_session(test_session("s", "codex", "active", "running"));
        let select = Selection {
            expected: None,
            id: "s".into(),
            reply: None,
            proposal: None,
        };
        client
            .events
            .borrow_mut()
            .extend((1..=2050).map(|n| output_event(n, "s", "line")));
        let first = load(home.path(), &mut client, &select, None).unwrap();
        assert_eq!(first.feed.as_ref().unwrap().events.cursor, Some(2048));
        let mut b = Browser {
            open: true,
            ..Default::default()
        };
        b.go(Tab::Activity);
        b.install_update(first);
        b.state.pos.index = 3;
        let anchor = b.session_rows()[3].id.clone();
        let next = load(home.path(), &mut client, &select, b.panel.live.feed.take()).unwrap();
        assert_eq!(next.feed.as_ref().unwrap().events.cursor, Some(2050));
        assert!(client.calls.borrow().iter().any(|c| c == "events:s:2048"));
        b.install_update(next);
        assert_eq!(b.session_rows()[b.state.pos.index].id, anchor);
        let quiet = load(home.path(), &mut client, &select, b.panel.live.feed.take()).unwrap();
        assert!(quiet.review.is_none());
        assert!(!b.install_update(quiet));
        let mut exit = output_event(2051, "s", "");
        exit.kind = "exit".into();
        client.events.borrow_mut().push(exit);
        {
            let mut rows = client.sessions.borrow_mut();
            rows[0].status = "idle".into();
            rows[0].exit_code = Some(0);
        }
        let final_page = load(home.path(), &mut client, &select, b.panel.live.feed.take()).unwrap();
        assert!(final_page.feed.is_none());
        let page = final_page.review.unwrap();
        assert!(page.target.is_none());
        assert!(page.pages[3]
            .iter()
            .any(|r| r.id == "terminal" && r.detail.contains("event-2051")));
    }

    #[test]
    fn session_identity_change_or_archive_invalidates_the_feed() {
        use crate::tui::chat::app::tests::{test_session, RecordingChatClient};
        let home = tempfile::tempdir().unwrap();
        let mut client =
            RecordingChatClient::with_session(test_session("s", "codex", "active", "running"));
        let select = Selection {
            expected: None,
            id: "s".into(),
            reply: None,
            proposal: None,
        };
        let first = load(home.path(), &mut client, &select, None).unwrap();
        let pinned = Selection {
            expected: Some(client.sessions.borrow()[0].clone()),
            ..select.clone()
        };
        client.sessions.borrow_mut()[0].project_root = "/elsewhere".into();
        assert!(matches!(
            load(home.path(), &mut client, &pinned, None),
            Err(CHANGED)
        ));
        assert!(matches!(
            load(home.path(), &mut client, &select, first.feed),
            Err(CHANGED)
        ));
        client.sessions.borrow_mut()[0].archived_at = Some("now".into());
        assert!(matches!(
            load(home.path(), &mut client, &select, None),
            Err(CHANGED)
        ));
    }

    #[test]
    fn reports_stay_untrusted_and_the_window_is_bounded() {
        let mut events = Events::default();
        let data = serde_json::json!({"type":"item.started","item":{"type":"command_execution"}});
        for seq in 1..=130 {
            events.observe(
                &EventRecord {
                    seq,
                    id: seq.to_string(),
                    session_id: "s".into(),
                    kind: "output".into(),
                    payload_json: serde_json::json!({"data":data.to_string()}).to_string(),
                    created_at: "t".into(),
                },
                "codex",
                "/p",
            );
        }
        assert_eq!(events.rows.len(), 128);
        assert_eq!(events.rows.front().unwrap().id, "3");
        assert_eq!(events.tools, ["shell"]);
        assert!(events.timeline.selected().is_none());
        assert_eq!(single("a\u{202e}b\x1b\nc"), "ab c");
    }
    #[test]
    fn closing_a_read_discards_late_results_and_scope() {
        let mut b = Browser::default();
        let (tx, rx) = std::sync::mpsc::channel();
        b.panel.pending = Some(rx);
        assert!(b.cancel());
        assert!(tx.send(Ok(Answer::Sessions(Box::default()))).is_err());
        b.panel.selection = Some(Selection {
            expected: None,
            id: "prior".into(),
            reply: None,
            proposal: Some("old".into()),
        });
        b.go(Tab::Changes);
        b.observe_session("other", "output");
        assert!(!b.panel.newer);
        b.observe_session("prior", "output");
        assert!(b.panel.newer);
        b.reset_review();
        assert!(b.panel.selection.is_none());
        assert_eq!(b.tab(), Tab::GitHub);
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;
    use crate::tui::chat::app::tests::{output_event, test_session};

    fn trial(harness: &str, lines: &[&str]) -> Browser {
        let mut events = Events::default();
        let mut session = test_session("s", harness, "Live review", "completed");
        session.project_root = "/work".into();
        session.exit_code = Some(0);
        for (n, line) in lines.iter().enumerate() {
            events.observe(&output_event(n as i64 + 1, "s", line), harness, "/work");
        }
        let mut end = output_event(lines.len() as i64 + 1, "s", "");
        end.kind = "exit".into();
        events.observe(&end, harness, "/work");
        let mut b = Browser::default();
        b.panel.data = Some(assemble(&session, &events, None));
        b.go(Tab::Overview);
        b
    }

    #[test]
    fn review_tabs_share_the_catalog_and_focus_has_only_small_gutters() {
        use super::super::Hit;
        use crate::theme::{self, collections as colors};
        use ratatui::{backend::TestBackend, Terminal};
        let mut b = trial("codex", &["hello"]);
        for (w, h) in [
            (32, 9),
            (40, 12),
            (60, 18),
            (80, 24),
            (100, 30),
            (120, 40),
            (132, 42),
            (160, 48),
            (200, 60),
            (256, 80),
        ] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            for tab in [Tab::Overview, Tab::Changes, Tab::Activity, Tab::Evidence] {
                assert_eq!(b.tab(), tab);
                t.draw(|f| b.render(f, false, false)).unwrap();
                let buf = t.backend().buffer();
                let text: String = buf.content.iter().map(|c| c.symbol()).collect();
                assert!(text.contains(tab.name()) && !text.contains("Session record"));
                assert!(b
                    .hits
                    .iter()
                    .all(|(r, _)| r.right() <= w && r.bottom() <= h));
                assert!(b
                    .hits
                    .iter()
                    .any(|(_, a)| matches!(a, Hit::Key(K::Char('.')))));
                if h >= 24 {
                    assert_eq!(
                        buf[(w - 1, 0)].bg,
                        colors::resolve(colors::BG, theme::mode(), theme::appearance())
                    );
                    assert!(text.contains(tab.review_heading()) && text.contains("╭"));
                }
                if !b.session_rows().is_empty() {
                    b.key(K::F(8));
                    assert!(b.focus_detail);
                    t.draw(|f| b.render(f, false, false)).unwrap();
                    let detail = b.detail_area.unwrap();
                    let pad = if w < 64 { 1 } else { 2 };
                    assert_eq!((detail.x, detail.right()), (pad, w - pad));
                    b.key(K::Esc);
                    assert!(!b.focus_detail);
                }
                b.key(K::Tab);
            }
        }
        b.key(K::BackTab);
        assert_eq!(b.tab(), Tab::Evidence);
        assert!(b.draft.is_none());
    }

    #[test]
    fn timeline_joins_deltas_and_keeps_tool_and_result_anchors() {
        let first = "{\"type\":\"text_delta\",\"text\":\"Hello \"}\n";
        let next = "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"世界\\n\"}}}\n";
        let tool = "{\"type\":\"tool_result\",\"is_error\":true,\"content\":\"denied\"}\n";
        let result = "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Final reply\"}\n";
        for harness in ["agy", "claude"] {
            let mut b = trial(
                harness,
                &[first, next, tool, &format!("{first}{next}{result}")],
            );
            let review = b.panel.data.as_ref().unwrap();
            let rows = &review.pages[2];
            assert_eq!(rows.len(), 4);
            assert!(rows[3].detail.starts_with("Hello 世界\n"));
            assert!(rows[3].detail.contains("Events #1–2"));
            assert!(rows[2].detail.starts_with("Tool error\n\ndenied"));
            assert!(rows[1].detail.starts_with("Final reply"));
            assert!(!rows.iter().any(|r| r.detail.contains("text_delta")));
            assert!(review.completed.is_none() && review.target.is_none());
            b.state.pos.index = b
                .session_rows()
                .iter()
                .position(|r| r.id == "reported-reply")
                .unwrap();
            b.key(K::Enter);
            assert_eq!(b.tab(), Tab::Activity);
            assert_eq!(b.session_rows()[b.state.pos.index].id, "event-4");
        }
    }

    #[test]
    fn grouped_output_is_bounded_and_does_not_hide_discontinuities() {
        let mut events = Events::default();
        for n in (1..=130).chain([132]) {
            events.observe(
                &output_event(n, "s", "{\"type\":\"text_delta\",\"text\":\"•\"}\n"),
                "agy",
                "/work",
            );
        }
        assert_eq!(events.rows.len(), 4);
        assert!(!events.evicted);
        assert_eq!(events.rows.back().unwrap().id, "event-132");
        assert_eq!(events.rows[0].detail.matches('•').count(), 64);
        assert!(events.reports.reported_reply.is_none());
    }

    #[test]
    fn changes_sort_by_path_and_keep_the_matching_activity_link() {
        let mut events = Events::default();
        let session = test_session("s", "codex", "Review", "completed");
        for (seq, path) in [(1, "z/lib.rs"), (2, "a/lib.rs")] {
            events.reports.files.push(edits::Edit {
                path: path.into(),
                event: format!("event-{seq}"),
                seq,
                patch: "@@ -1 +1 @@\n-old\n+new".into(),
                after: None,
            });
            events.observe(&output_event(seq, "s", "sample"), "codex", "/work");
        }
        let mut b = Browser::default();
        b.panel.data = Some(assemble(&session, &events, None));
        b.go(Tab::Changes);
        assert_eq!(b.current_edit().unwrap().path, "a/lib.rs");
        b.key(K::Char('a'));
        assert_eq!(b.tab(), Tab::Activity);
        assert_eq!(b.session_rows()[b.state.pos.index].id, "event-2");
    }

    #[test]
    fn older_failed_command_precedes_newer_success_without_reordering_events() {
        let b = trial(
            "codex",
            &[
                "exec\ncargo test in /work\n exited 1 in 3ms:\nfail\n",
                "exec\nls in /work\n succeeded in 2ms:\n",
            ],
        );
        let review = b.panel.data.as_ref().unwrap();
        assert_eq!(review.runs.len(), 2);
        assert!(review.runs[0].needs_attention() && !review.runs[1].needs_attention());
        assert_eq!(review.pages[0][0].id, review.pages[3][0].id);
        assert_eq!(review.pages[2][0].id, "event-3");
    }

    #[test]
    fn agy_denial_survives_success_and_links_to_the_failed_step() {
        let mut b = trial("agy",&[
            "{\"type\":\"tool_result\",\"is_error\":true,\"content\":[{\"text\":\"TOOL_ERROR: permission check failed for write_file path\"}]}\n",
            "{\"type\":\"result\",\"is_error\":false,\"subtype\":\"success\",\"result\":\"Done\"}\n"]);
        let review = b.panel.data.as_ref().unwrap();
        assert!(review.target.is_none() && review.completed.is_none());
        assert!(review.edits.is_empty() && review.runs.is_empty());
        assert!(b.session_rows().iter().any(|r| r.id == "reported-reply"));
        b.state.pos.index = b
            .session_rows()
            .iter()
            .position(|r| r.detail == "Antigravity blocked a file write")
            .unwrap();
        b.key(K::Enter);
        assert_eq!(b.tab(), Tab::Activity);
        assert_eq!(
            b.session_rows()[b.state.pos.index].id,
            output_event(1, "s", "").id
        );
    }

    #[test]
    fn stream_review_links_only_complete_reported_replies_to_their_event() {
        let delta = r#"{"type":"text_delta","text":"partial"}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"Ready"}"#;
        let combined = format!("{delta}\n{result}\n");
        let mut b = trial(
            "claude",
            &[
                &combined[..combined.len() - 4],
                &combined[combined.len() - 4..],
            ],
        );
        let review = b.panel.data.as_ref().unwrap();
        assert!(review.target.is_none() && review.completed.is_none());
        let index = b
            .session_rows()
            .iter()
            .position(|r| r.label == "Reply · unverified")
            .unwrap();
        assert_eq!(b.session_rows()[index].detail, "Ready");
        b.state.pos.index = index;
        b.key(K::Enter);
        assert_eq!(b.tab(), Tab::Activity);
        assert_eq!(
            b.session_rows()[b.state.pos.index].id,
            output_event(2, "s", "").id
        );
        for other in [trial("claude", &[delta]), trial("codex", &[result])] {
            assert!(!other
                .session_rows()
                .iter()
                .any(|row| row.id == "reported-reply"));
        }
        let mut events = Events::default();
        events.observe(&output_event(1, "s", &combined), "claude", "/work");
        assert!(events.reports.reported_reply.is_some());
        let mut follow = output_event(2, "s", "next");
        follow.kind = "input".into();
        events.observe(&follow, "claude", "/work");
        assert!(events.reports.reported_reply.is_none());
    }

    #[test]
    fn command_failure_and_exit_are_independent_and_link_to_distinct_events() {
        let mut b = trial("codex", &[
            "exec\n/bin/zsh -lc 'python3 -m unittest' in /work\n",
            " exited 1 in 125ms:\n  File \"/work/test_sum.py\", line 5, in test_sum\nAssertionError: wrong\nRan 1 test in 0.01s\nFAILED (failures=1)\n",
            "codex\nAll fine\n"]);
        let rows = b.session_rows();
        assert!(!rows.iter().any(|r| r.label.contains("Daemon · exit 0")));
        assert!(b.panel.data.as_ref().unwrap().pages[3]
            .iter()
            .any(|r| r.label.contains("Daemon · exit 0")));
        b.state.pos.index = rows
            .iter()
            .position(|r| r.label.contains("Tests failed"))
            .unwrap();
        b.key(K::Enter);
        assert_eq!(b.tab(), Tab::Evidence);
        let detail = &b.session_rows()[b.state.pos.index].detail;
        assert!(
            detail.contains("unverified")
                && detail.contains("test_sum.py:5")
                && detail.contains("AssertionError")
        );
        b.key(K::Char('a'));
        assert_eq!(b.tab(), Tab::Activity);
        assert_eq!(
            b.session_rows()[b.state.pos.index].id,
            output_event(2, "s", "").id
        );
    }

    #[test]
    fn plain_replies_and_a_command_without_a_result_cannot_pass_a_check() {
        let b = trial("codex", &["codex\nexec\ncargo test in /work\n succeeded in 2ms:\ntest result: ok. 1 passed; 0 failed;\n","exec\ncargo test in /work\n"]);
        assert!(!b
            .session_rows()
            .iter()
            .any(|r| r.label.contains("Tests passed")));
        assert!(b
            .session_rows()
            .iter()
            .any(|r| r.label.contains("No result")));
    }

    #[test]
    fn referenced_output_survives_the_activity_window_and_never_crosses_turns() {
        let mut events = Events::default();
        let mut session = test_session("s", "codex", "Task", "completed");
        session.project_root = "/repo".into();
        for n in 1..=260 {
            let data = match n {
                1 => "exec\ncargo test in /repo\n",
                2 => " exited 101 in 2s:\ntest result: FAILED. 2 passed; 1 failed;",
                _ => "unrelated\n",
            };
            events.observe(&output_event(n, "s", data), "codex", "/repo");
        }
        let data = assemble(&session, &events, None);
        assert!(data.pages[2].iter().any(|r| r.id == "event-1"));
        assert!(data.pages[2].iter().any(|r| r.id == "event-2"));
        for n in 261..=410 {
            events.observe(
                &output_event(n, "s", "exec\nls in /repo\n succeeded in 2ms:\n"),
                "codex",
                "/repo",
            );
        }
        let data = assemble(&session, &events, None);
        assert_eq!(data.runs.len(), 24);
        assert!(data.pages[0].iter().any(|r| r.id == "partial-runs"));
        assert!(events.pinned.len() <= 2);
        assert!(!data.pages[0]
            .iter()
            .any(|r| r.label.contains("Tests failed")));
    }

    #[test]
    fn local_confirmation_is_bound_to_the_original_launch_and_reset() {
        let mut b = trial("codex", &["codex\nApproved here · one work turn\n"]);
        let session = b.panel.data.as_ref().unwrap().session.clone();
        let install = |b: &mut Browser| {
            let review = assemble(&session, &Events::default(), None);
            b.install_update(Update {
                review: Some(review),
                feed: None,
            });
        };
        let granted = |b: &Browser| b.session_rows().iter().any(|r| r.id == "work-grant");
        assert!(!granted(&b));
        let mut foreign = session.clone();
        foreign.created_at.push('x');
        b.approved_work(foreign);
        install(&mut b);
        assert!(!granted(&b));
        b.approved_work(session.clone());
        install(&mut b);
        assert!(granted(&b));
        b.reset_review();
        b.go(Tab::Overview);
        install(&mut b);
        assert!(!granted(&b));
    }

    #[test]
    fn changed_records_and_session_identity_invalidate_saved_tasks() {
        let mut b = trial(
            "codex",
            &["exec\ncargo test in /work\n exited 1 in 3ms:\nfail\n"],
        );
        let review = b.panel.data.as_mut().unwrap();
        let task = review.checklist()[0].clone();
        let binding = checklist::Binding::new(&review.session);
        let jump = || checklist::Jump {
            binding: binding.clone(),
            row: task.clone(),
        };
        let at = review.locate(jump()).unwrap();
        assert_eq!((at.tab, at.index), (Tab::Evidence, 0));
        review.session.project_root = "/different".into();
        assert!(review.locate(jump()).is_none());
        review.session.project_root = "/work".into();
        review.pages[3][0].detail.push_str("changed output");
        assert!(review.locate(jump()).is_none());
    }

    #[test]
    fn bound_diffs_link_only_to_their_own_write_receipt() {
        let mut b = trial("codex", &[]);
        b.panel.data.as_mut().unwrap().pages[1] = vec![
            item("afs/afs-1/diff//a.rs", Kind::Diff, "a.rs", "@@ -1 +9 @@"),
            item(
                "afs/afs-2/receipt",
                Kind::Card,
                "Write receipt",
                "unrelated",
            ),
            item("afs/afs-1/receipt", Kind::Card, "Write receipt", "commit"),
        ];
        b.go(Tab::Changes);
        b.key(K::Char(']'));
        assert_eq!(b.draft_subject(), "a.rs near line 9");
        b.key(K::Char('a'));
        assert_eq!(b.state.pos.index, 2);
        assert_eq!(b.tab(), Tab::Changes);
    }

    #[test]
    fn local_tasks_have_no_commands_and_cannot_redirect_the_follow_up() {
        let mut b = trial(
            "codex",
            &["exec\ncargo test in /work\n exited 1 in 3ms:\nprivate diagnostic\n"],
        );
        b.key(K::Char('t'));
        assert_eq!(b.tab(), Tab::Page);
        let doc = b.state.generated.as_ref().unwrap();
        assert!(doc.origin.is_none());
        let encoded = serde_json::to_string(doc).unwrap();
        assert!(!encoded.contains("cargo test") && !encoded.contains("private diagnostic"));
        let mut copy = doc.clone();
        copy.checklist = None;
        b.state.generated = Some(copy);
        b.key(K::Char('a'));
        b.key(K::Char('f'));
        assert_eq!(b.tab(), Tab::Page);
        assert!(b.panel.pending.is_none() && b.draft.is_none());
    }
}

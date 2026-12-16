//! A review never attaches, resumes, or redirects the chat's active harness.
//! The disposable request channel owns its result. A cancelled read can never
//! replace another session's data.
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
};

type Result<T> = std::result::Result<T, &'static str>;
const UNAVAILABLE: &str = "Session unavailable · R retry · 7 Sessions";
const CHANGED: &str = "Session changed · refresh to review again";

#[derive(Clone)]
pub(super) struct Selection {
    pub id: String,
    pub reply: Option<Target>,
    pub proposal: Option<String>,
}

pub(super) struct Review {
    pub title: String,
    pub summary: String,
    pub pages: [Vec<Row>; 4],
    pub target: Option<Target>,
    pub completed: Option<String>,
}

pub(super) enum Answer {
    Sessions(Vec<SessionRecord>),
    Review(Box<Review>),
}

#[derive(Default)]
pub(super) struct Panel {
    pub home: Option<PathBuf>,
    pub selection: Option<Selection>,
    pub data: Option<Review>,
    pub error: Option<&'static str>,
    pub newer: bool,
    pub(super) pending: Option<Receiver<Result<Answer>>>,
}

fn text(s: &str, limit: usize) -> String {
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
fn tool_name(data: &str) -> Option<String> {
    if data.starts_with("exec\n") || data.starts_with("shell\n") {
        return Some("shell".into());
    }
    let obj: Value = serde_json::from_str(data).ok()?;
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
    request: Option<String>,
    tools: Vec<String>,
    count: usize,
    partial: bool,
}

impl Events {
    fn observe(&mut self, e: &EventRecord) {
        let payload: Value = serde_json::from_str(&e.payload_json).unwrap_or_default();
        let data = payload["data"].as_str().unwrap_or("");
        self.timeline
            .observe(&e.session_id, &e.id, e.seq, &e.kind, Some(data));
        self.count += 1;
        if e.kind == "input" && !data.trim().is_empty() {
            self.request = Some(text(data, 1600));
        }
        let label = if e.kind == "output" {
            if let Some(name) = tool_name(data) {
                if self.tools.len() < 16 && !self.tools.contains(&name) {
                    self.tools.push(name.clone());
                }
                format!("Reported tool · {name}")
            } else if self.timeline.selected().is_some_and(|t| t.event == e.id) {
                "Reply".into()
            } else {
                "Output".into()
            }
        } else {
            single(&e.kind)
        };
        let excerpt = if matches!(e.kind.as_str(), "output" | "input") {
            text(data, 1024)
        } else {
            String::new()
        };
        if self.rows.len() == 128 {
            self.rows.pop_front();
        }
        self.rows.push_back(item(
            &e.id,
            Kind::Event,
            &format!("{}  {label}", e.seq),
            &format!("{}\nEvent {}\n\n{}", e.created_at, e.id, excerpt),
        ));
    }
}

fn load(home: &Path, client: &mut dyn ChatClient, selected: &Selection) -> Result<Review> {
    let id = &selected.id;
    let session = client.get_session(id).map_err(|_| UNAVAILABLE)?;
    if session.id != *id || session.archived_at.is_some() {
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
    let mut events = Events::default();
    events.timeline.bind(scope);
    let mut cursor = None;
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
            events.observe(&e);
        }
        events.partial = page.has_more;
        if !page.has_more {
            break;
        }
    }
    let target = match &selected.reply {
        Some(wanted) => Some(events.timeline.reply(wanted).ok_or(CHANGED)?.clone()),
        None if !events.partial => events.timeline.selected().cloned(),
        None => None,
    };
    let snapshot = target
        .as_ref()
        .map(|t| t.snapshot(home, true, selected.proposal.as_deref()));
    let again = client.get_session(id).map_err(|_| UNAVAILABLE)?;
    if again.id != *id
        || again.archived_at.is_some()
        || again.conversation_id != session.conversation_id
        || again.harness != session.harness
        || again.project_root != session.project_root
        || again.familiar_id != session.familiar_id
    {
        return Err(CHANGED);
    }
    Ok(assemble(&session, events, snapshot))
}

fn assemble(
    session: &SessionRecord,
    events: Events,
    snapshot: Option<std::result::Result<Snapshot, coven_workspace::Problem>>,
) -> Review {
    let name = session.familiar_id.as_deref().unwrap_or("Unbound");
    let summary = format!(
        "{}  ·  {}  ·  {}",
        single(name),
        single(&session.harness),
        single(&session.status)
    );
    let title = single(&session.title);
    let request_label = if events.request.is_some() {
        "Latest input"
    } else {
        "Request · session title"
    };
    let mut overview = vec![
        item(
            "request",
            Kind::Card,
            request_label,
            events.request.as_deref().unwrap_or(&title),
        ),
        item(
            "context",
            Kind::Source,
            "Session context",
            &format!(
                "{summary}\n{}\nSession {}\nConversation {}\nCaptured from daemon · {}",
                session.project_root,
                session.id,
                session.conversation_id.as_deref().unwrap_or("None"),
                session.updated_at
            ),
        ),
    ];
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
            target = Some(snap.target.clone());
            overview.push(item(
                "reply",
                Kind::Source,
                &format!("Reply · {}", snap.reply.speaker),
                &format!(
                    "{}\n{}\n\n{}",
                    snap.reply.at, snap.target.event, snap.reply.text
                ),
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
                if r.key == "execution" {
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
        None => Some("No verifiable marked reply in this window. Execution unknown."),
    };
    if let Some(reason) = missing {
        let row = item("missing", Kind::Card, "Evidence unavailable", reason);
        overview.push(row.clone());
        changes.push(row.clone());
        evidence.push(row);
        unresolved.push(reason.to_owned());
    }
    overview.push(item(
        "changes",
        Kind::Tree,
        &format!("Changes · {} files", files.len()),
        &if files.is_empty() {
            "No bound files shown".into()
        } else {
            files.join("\n")
        },
    ));
    let tools = if events.tools.is_empty() {
        "No recognized tool reports".to_string()
    } else {
        events.tools.join(" · ")
    };
    overview.push(item(
        "activity",
        Kind::Event,
        &format!("Activity · {} events", events.count),
        &format!("Harness reports · unverified\n{tools}"),
    ));
    overview.push(item(
        "evidence",
        Kind::Card,
        &format!("Needs review · {}", unresolved.len()),
        &unresolved.join("\n"),
    ));
    let mut activity: Vec<_> = events.rows.into_iter().rev().collect();
    if events.partial || events.count > 128 {
        activity.insert(0,item("window",Kind::Card,"Partial event history","Up to 128 recent entries from the first 2,048 events. Output excerpts are limited to 1,024 characters."));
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
        title,
        summary,
        pages: [overview, changes, activity, evidence],
        completed,
        target,
    }
}

impl Panel {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    fn request(&mut self, select: Option<Selection>) -> Result<()> {
        let home = self.home.clone().ok_or(UNAVAILABLE)?;
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        ACTIVE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 3).then_some(n + 1)
            })
            .map_err(|_| "Earlier requests finishing · retry soon")?;
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let mut client = DaemonChatClient::with_coven_home(home.clone());
            let answer = match select {
                Some(selection) => {
                    load(&home, &mut client, &selection).map(|data| Answer::Review(Box::new(data)))
                }
                None => client
                    .list_sessions()
                    .map(Answer::Sessions)
                    .map_err(|_| UNAVAILABLE),
            };
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
            let _ = tx.send(answer);
        });
        Ok(())
    }
}

impl Browser {
    pub(in crate::tui::chat) fn reset_review(&mut self) {
        self.panel.cancel();
        self.panel.selection = None;
        self.panel.data = None;
        self.panel.error = None;
        self.panel.newer = false;
        self.sessions.clear();
        if self.live_tab() || self.tab() == Tab::Sessions {
            self.go(Tab::GitHub);
        }
        self.refresh = false;
    }
    pub(in crate::tui::chat) fn needs_session(&self) -> bool {
        self.open && self.live_tab() && self.panel.selection.is_none() && !self.busy()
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
        if self.busy() || self.mode.is_some() || self.review.is_some() {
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
        self.sessions.clear();
        self.notice = self.panel.request(None).err().unwrap_or_default().into();
    }
    fn reload_session(&mut self) {
        self.panel.data = None;
        self.panel.newer = false;
        self.panel.error = None;
        self.hunk = 0;
        self.scroll = 0;
        self.notice.clear();
        if let Some(selection) = self.panel.selection.clone() {
            self.panel.error = self.panel.request(Some(selection)).err();
        } else {
            self.go(Tab::Sessions);
            self.refresh_sessions();
        }
    }

    pub(super) fn poll_panel(&mut self) -> bool {
        let Some(rx) = &self.panel.pending else {
            return false;
        };
        let answer = match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(UNAVAILABLE),
            Ok(v) => v,
        };
        self.panel.pending = None;
        match answer {
            Ok(Answer::Sessions(list)) => self.load_sessions(Some(list)),
            Ok(Answer::Review(review)) => {
                self.panel.data = Some(*review);
                self.clamp();
            }
            Err(e) => {
                self.panel.error = Some(e);
                self.notice = e.into();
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
            if self.open
                && self.live_tab()
                && matches!(kind, "kill" | "exit")
                && !self.busy()
                && self.mode.is_none()
            {
                self.reload_session();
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

    pub(super) fn open_record(&mut self) {
        let Some(row) = self.session_rows().get(self.state.pos.index) else {
            return;
        };
        let mut index = 0;
        let tab = match (self.tab(), row.id.as_str()) {
            (Tab::Overview, "changes") => Tab::Changes,
            (Tab::Overview, "activity") => Tab::Activity,
            (Tab::Overview, "execution") => {
                index = self
                    .panel
                    .data
                    .as_ref()
                    .and_then(|r| r.pages[3].iter().position(|x| x.id == "execution"))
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
        let Some(origin) = data.target.clone() else {
            self.notice = "No verified reply to reference".into();
            return;
        };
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
            let mut rows = vec![];
            for (n, file) in data.pages[1]
                .iter()
                .filter(|r| r.kind == Kind::Diff)
                .take(48)
                .enumerate()
            {
                let path = file.id.split_once("/diff/").map_or("file", |(_, p)| p);
                rows.push(Row {
                    id: format!("file-{n}"),
                    kind: Kind::Task,
                    label: format!("Review {path}").chars().take(78).collect(),
                    detail: format!("S returns to the session. Press 2 to review {path}."),
                });
            }
            for (id,label,detail) in [
                ("checks","Check the results","Review Activity and Evidence. Confirm which checks ran and which still need attention."),
                ("scope","Verify the write scope","Look for a bound write receipt in Changes. A session exit alone cannot establish a file write."),
                ("next","Plan the next turn","Return to chat to resolve remaining questions. Checking this item does not start work.")
            ]{rows.push(item(id,Kind::Task,label,detail));}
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
                origin: Some(origin),
                imported: true,
                ..Document::new(page)
            },
            false,
            "Local checklist · S review · P save",
        );
    }
    pub(super) fn live_key(&mut self, key: K) -> bool {
        match key {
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
            K::Char('f' | 'a' | 'c' | 'h' | '/') => {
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
    fn reports_stay_untrusted_and_the_window_is_bounded() {
        let mut events = Events::default();
        let data = serde_json::json!({"type":"item.started","item":{"type":"command_execution"}});
        for seq in 1..=130 {
            events.observe(&EventRecord {
                seq,
                id: seq.to_string(),
                session_id: "s".into(),
                kind: "output".into(),
                payload_json: serde_json::json!({"data":data.to_string()}).to_string(),
                created_at: "t".into(),
            });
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
        assert!(tx.send(Ok(Answer::Sessions(vec![]))).is_err());
        b.panel.selection = Some(Selection {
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

use super::super::{
    human_facing_pty_output, validated_event_page_cursor, ChatClient, ChatEventQuery,
    DaemonChatClient,
};
use crate::{
    store::SessionRecord,
    tui::chat::{
        browser::{safe_text, same_session, ReadSlot},
        render::Transcript,
    },
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
};

#[derive(Default)]
pub(in crate::tui::chat) struct Messages {
    pub turns: Vec<(String, String)>,
    pub partial: bool,
}
pub(in crate::tui::chat) struct History {
    pub session: SessionRecord,
    pub from_chats: bool,
    pub messages: Option<Messages>,
    pub offset: usize,
    pub bottom: usize,
    pub layout: Transcript,
    pending: Option<Receiver<Option<Messages>>>,
    stop: Arc<AtomicBool>,
}
impl Drop for History {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
impl History {
    pub(super) fn start(home: PathBuf, session: SessionRecord, count: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let selected = session.clone();
        if let Ok(slot) = ReadSlot::reserve() {
            std::thread::spawn(move || {
                let _slot = slot;
                let mut client = DaemonChatClient::with_coven_home(home);
                let _ = tx.send(conversation(&mut client, &selected, count, &flag));
            });
        }
        Self {
            session,
            from_chats: false,
            messages: None,
            offset: 0,
            bottom: 0,
            layout: Default::default(),
            pending: Some(rx),
            stop,
        }
    }
    pub fn loading(&self) -> bool {
        self.pending.is_some()
    }
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        self.messages = match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => None,
            Ok(m) => m,
        };
        self.pending = None;
        true
    }
    pub fn scroll(&mut self, delta: isize) {
        self.offset = self.offset.saturating_add_signed(delta).min(self.bottom);
    }
}

fn reply(harness: &str, output: &str) -> String {
    if matches!(harness, "claude" | "agy") {
        let mut answer = String::new();
        for line in output.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if !v["parent_tool_use_id"].is_null() {
                continue;
            }
            if v["type"] == "result" && v["subtype"] == "success" && v["is_error"] == false {
                if let Some(text) = v["result"].as_str().filter(|s| !s.is_empty()) {
                    return safe_text(text, 16384);
                }
            }
            if v["type"] == "assistant" && v["message"]["role"] == "assistant" {
                if let Some(blocks) = v["message"]["content"].as_array() {
                    for block in blocks.iter().filter(|b| b["type"] == "text") {
                        if let Some(text) = block["text"].as_str() {
                            answer.push_str(text);
                            answer.push('\n');
                        }
                    }
                }
            }
        }
        return safe_text(answer.trim(), 16384);
    }
    let visible = human_facing_pty_output(
        output,
        &mut Default::default(),
        harness == "codex",
        harness == "copilot",
        &mut Default::default(),
    )
    .unwrap_or_default();
    safe_text(visible.trim(), 16384)
}

// The daemon may record one session per turn. Fetch only recent members of the
// exact project, harness and conversation, then render them chronologically.
fn conversation(
    client: &mut dyn ChatClient,
    s: &SessionRecord,
    count: usize,
    stop: &AtomicBool,
) -> Option<Messages> {
    if count <= 1 || s.conversation_id.as_ref().is_none_or(String::is_empty) {
        return load(client, s, stop);
    }
    let mut group = client.list_sessions().ok()?;
    group.retain(|other| {
        !other.external
            && other.archived_at.is_none()
            && other.harness == s.harness
            && other.project_root == s.project_root
            && other.conversation_id == s.conversation_id
    });
    group.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    if !same_session(s, group.first()?) {
        return None;
    }
    let mut all = Messages {
        partial: group.len() != count || group.len() > 8,
        ..Default::default()
    };
    let mut size = 0;
    for record in group.iter().take(8) {
        let mut page = load(client, record, stop)?;
        size += page
            .turns
            .iter()
            .map(|(q, a)| q.len() + a.len())
            .sum::<usize>();
        if !all.turns.is_empty() && (size > 512 * 1024 || page.turns.len() + all.turns.len() > 128)
        {
            all.partial = true;
            break;
        }
        all.partial |= page.partial;
        page.turns.append(&mut all.turns);
        all.turns = page.turns;
    }
    Some(all)
}

// Revalidate session identity on both sides of the bounded read. Snapshot text
// is presentation only and has no path to a tool, a resume ID or the composer.
fn load(client: &mut dyn ChatClient, s: &SessionRecord, stop: &AtomicBool) -> Option<Messages> {
    if stop.load(Ordering::Relaxed) || !same_session(s, &client.get_session(&s.id).ok()?) {
        return None;
    }
    let mut snapshot = Messages::default();
    let mut prompt = safe_text(&s.title, 4096);
    let mut output = String::new();
    let mut cursor = None;
    let mut remaining = 512 * 1024usize;
    'pages: for i in 0..8 {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let page = client
            .list_event_page(ChatEventQuery {
                session_id: &s.id,
                after_seq: cursor,
                limit: Some(256),
            })
            .ok()?;
        cursor = validated_event_page_cursor(cursor, &page).ok()?;
        for event in page.events {
            if event.session_id != s.id {
                return None;
            }
            if event.payload_json.len() > remaining || snapshot.turns.len() >= 127 {
                snapshot.partial = true;
                break 'pages;
            }
            remaining -= event.payload_json.len();
            let Ok(data) = serde_json::from_str::<serde_json::Value>(&event.payload_json) else {
                continue;
            };
            let Some(value) = data["data"].as_str() else {
                continue;
            };
            match event.kind.as_str() {
                "input" if !value.trim().is_empty() => {
                    if !output.is_empty() {
                        let answer = reply(&s.harness, &output);
                        if !answer.is_empty() {
                            snapshot.turns.push((prompt, answer));
                        }
                        output.clear();
                    }
                    prompt = safe_text(value.trim(), 4096);
                }
                "output" => output.push_str(value),
                _ => {}
            }
        }
        if !page.has_more {
            break;
        }
        if i == 7 {
            snapshot.partial = true;
        }
    }
    snapshot.turns.push((prompt, reply(&s.harness, &output)));
    if stop.load(Ordering::Relaxed) || !same_session(s, &client.get_session(&s.id).ok()?) {
        return None;
    }
    snapshot.partial |= snapshot
        .turns
        .iter()
        .any(|(q, a)| q.chars().count() >= 4096 || a.chars().count() >= 16384);
    Some(snapshot)
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::{output_event, test_session, RecordingChatClient};
    use super::*;
    #[test]
    fn grouped_history_excludes_sibling_directories() {
        let mut s = test_session("s", "codex", "New", "completed");
        s.conversation_id = Some("thread".into());
        let prior = SessionRecord {
            id: "prior".into(),
            title: "Prior".into(),
            updated_at: "2026-01-01".into(),
            ..s.clone()
        };
        let foreign = SessionRecord {
            id: "foreign".into(),
            project_root: "/else".into(),
            ..s.clone()
        };
        let mut client = RecordingChatClient::with_session(s.clone());
        client.sessions.borrow_mut().extend([prior, foreign]);
        client.events.borrow_mut().extend([
            output_event(1, "s", "codex\nanswer"),
            output_event(1, "prior", "codex\nfirst"),
        ]);
        let view = conversation(&mut client, &s, 2, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            view.turns,
            [
                ("Prior".to_string(), "first".into()),
                ("New".into(), "answer".into())
            ]
        );
        assert!(!view.partial);
        assert!(!client.calls.borrow().iter().any(|s| s.contains("foreign")));
    }
    #[test]
    fn replay_is_read_only_and_checks_identity() {
        let s = test_session("s", "claude", "Hello", "completed");
        let mut client = RecordingChatClient::with_session(s.clone());
        let mut input = output_event(3, "s", "Next");
        input.kind = "input".into();
        client.events.borrow_mut().extend([output_event(1,"s","{\"type\":\"res"),output_event(2,"s","ult\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"First\"}\n"),input,output_event(4,"s",r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Second"},{"type":"tool_use","name":"No"}]}}"#)]);
        let flag = AtomicBool::new(false);
        let snapshot = load(&mut client, &s, &flag).unwrap();
        assert_eq!(
            snapshot.turns,
            [
                ("Hello".to_string(), "First".into()),
                ("Next".into(), "Second".into())
            ]
        );
        assert!(client
            .calls
            .borrow()
            .iter()
            .all(|c| c.starts_with("get:") || c.starts_with("events:")));
        client.sessions.borrow_mut()[0].project_root = "/other".into();
        assert!(load(&mut client, &s, &flag).is_none());
    }
}

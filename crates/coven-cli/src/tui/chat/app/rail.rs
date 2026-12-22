//! Directory-scoped chat navigation. Replay uses a separate read-only view and
//! never feeds historical events into the live chat dispatch path.
mod history;
use super::{App, DaemonChatClient};
use crate::store::SessionRecord;
use crossterm::event::KeyCode as K;
pub(in crate::tui::chat) use history::History;
use ratatui::layout::Rect;
use std::{
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
};

type Snapshot = (Listing, Vec<SessionRecord>);
type Listing = Vec<(SessionRecord, usize)>;
#[derive(Default)]
pub(in crate::tui::chat) struct Rail {
    pub rows: Listing,
    pub history: Option<History>,
    pub focused: bool,
    pub collapsed: bool,
    pub selected: usize,
    pub area: Rect,
    pub page: usize,
    pub unavailable: bool,
    pending: Option<Receiver<Option<Snapshot>>>,
    reload: bool,
    pub(super) drafts: std::collections::HashMap<Option<String>, (String, usize)>,
    pub(super) bound: Option<SessionRecord>,
}

pub(in crate::tui::chat) fn scoped(mut sessions: Vec<SessionRecord>, root: &Path) -> Listing {
    sessions
        .retain(|s| !s.external && s.archived_at.is_none() && Path::new(&s.project_root) == root);
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let entries = super::collapse_session_overlay_indices(&sessions);
    entries
        .into_iter()
        .map(|(i, count)| (sessions[i].clone(), count))
        .collect()
}
impl Rail {
    pub fn loading(&self) -> bool {
        self.pending.is_some() || self.history.as_ref().is_some_and(History::loading)
    }
    pub fn step(&mut self, by: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(by)
            .min(self.rows.len().saturating_sub(1));
    }
    fn install(&mut self, rows: Option<Listing>) {
        self.unavailable = rows.is_none();
        let rows = rows.unwrap_or_default();
        let current = self.rows.get(self.selected).map(|(s, _)| &s.id);
        self.selected = rows
            .iter()
            .position(|(s, _)| Some(&s.id) == current)
            .unwrap_or(0);
        self.rows = rows;
    }
}

impl App {
    pub(in crate::tui::chat) fn refresh_rail(&mut self) {
        if !self.native_chat {
            return;
        }
        let (Some(root), Some(home)) = (self.project_root.clone(), self.coven_home.clone()) else {
            return;
        };
        if self.rail.pending.is_some() {
            self.rail.reload = true;
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.rail.pending = Some(rx);
        std::thread::spawn(move || {
            let list = DaemonChatClient::with_coven_home(home)
                .session_snapshot()
                .ok()
                .map(|mut sessions| {
                    sessions.retain(|s| !s.external && s.archived_at.is_none());
                    let current = sessions
                        .iter()
                        .filter(|s| Path::new(&s.project_root) == root)
                        .cloned()
                        .collect();
                    (scoped(current, &root), sessions)
                });
            let _ = tx.send(list);
        });
    }
    pub(super) fn poll_rail(&mut self) -> bool {
        let Some(rx) = &self.rail.pending else {
            return false;
        };
        let rows = match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => None,
            Ok(rows) => rows,
        };
        self.rail.pending = None;
        if std::mem::take(&mut self.rail.reload) {
            self.refresh_rail();
            return false;
        }
        let rows = rows.map(|(rows, sessions)| {
            if self.home.enabled && !self.show_session_overlay {
                self.sessions = sessions;
                self.rebuild_session_overlay_entries();
            }
            rows
        });
        if let Some(view) = &self.rail.history {
            if !rows.as_ref().is_some_and(|list| {
                list.iter()
                    .any(|(s, _)| crate::tui::chat::browser::same_session(&view.session, s))
            }) {
                self.rail.history = None;
            }
        }
        self.rail.install(rows);
        true
    }
    pub(super) fn read_project_chat(&mut self, s: SessionRecord, count: usize) {
        let Some(home) = self.coven_home.clone() else {
            return;
        };
        if !self.native_chat
            || self.project_root.as_deref() != Some(Path::new(&s.project_root))
            || s.external
            || s.archived_at.is_some()
        {
            return;
        }
        self.browser.open = false;
        self.browser.blur_activity();
        self.rail.focused = false;
        if let Some(i) = self.rail.rows.iter().position(|(row, _)| row.id == s.id) {
            self.rail.selected = i;
        }
        let mut history = History::start(home, s, count, Vec::new());
        history.from_chats = true;
        self.rail.history = Some(history);
    }

    // Codex supplies its UUID after the first launch. Keep the original
    // daemon record unchanged for identity checks and group for display only.
    pub(super) fn first_turns(&self, s: &SessionRecord) -> Vec<String> {
        let Some(thread) = s.conversation_id.as_ref() else {
            return Vec::new();
        };
        if s.harness != "codex"
            || self.project_root.as_deref() != Some(Path::new(&s.project_root))
            || self.harness_conversation_ids.get("codex") != Some(thread)
        {
            return Vec::new();
        }
        self.origins
            .iter()
            .filter(|o| o.harness == "codex" && o.thread == *thread && o.session != s.id)
            .map(|o| o.session.clone())
            .collect()
    }

    pub(in crate::tui::chat) fn select_rail_chat(&mut self, index: usize) {
        if index >= self.rail.rows.len() {
            return;
        }
        self.open_rail_row(index);
        if let Some(view) = self.rail.history.as_mut() {
            view.attach = view.session.id == self.rail.rows[index].0.id;
        }
    }

    pub(super) fn poll_chat_history(&mut self) -> bool {
        let Some(view) = self.rail.history.as_mut() else {
            return false;
        };
        if !view.poll() {
            return false;
        }
        if view.attach {
            self.connect_history();
        }
        true
    }

    // Replay is display data only. Bind using the daemon record verified by
    // the background reader, never an ID or instruction in transcript text.
    fn connect_history(&mut self) {
        let Some(view) = self.rail.history.as_ref() else {
            return;
        };
        let Some(snapshot) = view.messages.as_ref() else {
            return;
        };
        let Some(s) = snapshot.verified.as_ref() else {
            return;
        };
        if !crate::tui::chat::browser::same_session(&view.session, s)
            || s.external
            || s.execution_binding.is_some()
            || self.project_root.as_deref() != Some(Path::new(&s.project_root))
            || self.is_responding
            || self.work_pending()
            || self.has_pending_cast_confirmation()
            || self.drafting_follow_up()
            || self.browser.open
            || self.workspace.open
        {
            return;
        }
        let live = s.status == "running" && s.exit_code.is_none();
        let owned = self.harness_stream_session_ids.get(&s.harness) == Some(&s.id);
        if live {
            if snapshot.partial
                || self
                    .harness_stream_session_ids
                    .get(&s.harness)
                    .is_some_and(|id| id != &s.id)
            {
                return;
            }
        } else if !self.current_origin(s) {
            return;
        }
        let session = s.clone();
        let mut view = self.rail.history.take().unwrap();
        let snapshot = view.messages.take().unwrap();
        let previous = self
            .active_session_id()
            .or_else(|| self.workspace.timeline.session())
            .map(str::to_owned);
        if !self.input.is_empty() {
            self.rail
                .drafts
                .insert(previous, (std::mem::take(&mut self.input), self.cursor_pos));
        }
        (self.input, self.cursor_pos) = self
            .rail
            .drafts
            .remove(&Some(session.id.clone()))
            .unwrap_or_default();
        self.history_index = None;
        self.reset_slash_popup_state_on_edit();
        self.messages.clear();
        self.home.authors.clear();
        self.transcript = Default::default();
        self.partial_reply.clear();
        self.pending_agent_buffer = None;
        self.codex_header = super::CodexHeader::Closed;
        self.agent_output_mode = super::AgentOutputMode::Unknown;
        self.pty_line_buffers.remove(&session.id);
        self.last_chat_prompt = None;
        self.auto_retry_consumed = true;
        self.reset_event_poll_failures();
        self.event_poll_paused_for_api_mismatch = false;
        self.active_session_id = live.then(|| session.id.clone());
        self.active_session_harness = live.then(|| session.harness.clone());
        self.chat_owns_active_session = live && owned;
        self.last_event_seq = snapshot.through;
        self.select_chat_agent(&session.harness);
        self.browser.reset_review();
        self.bind_chat_session(&session);
        if owned {
            if let Some(seq) = snapshot.through {
                self.stream_cursors.insert(session.id.clone(), seq);
            }
        }
        self.rail.bound = Some(session.clone());
        if snapshot.partial {
            self.push_system_message("Showing recent messages only");
        }
        for (question, answer) in snapshot.turns {
            self.push_user_message(&question);
            if !answer.is_empty() {
                self.push_agent_message(&session.harness, &answer);
                self.home.authors.remove(&(self.messages.len() - 1));
            }
        }
        self.scroll_to_bottom();
    }

    pub(in crate::tui::chat) fn open_rail_row(&mut self, index: usize) {
        let Some((s, count)) = self.rail.rows.get(index) else {
            return;
        };
        if self.project_root.as_deref() != Some(Path::new(&s.project_root))
            || s.external
            || s.archived_at.is_some()
        {
            return;
        }
        self.rail.selected = index;
        self.rail.focused = false;
        if self
            .active_session_id()
            .or_else(|| self.workspace.timeline.session())
            != Some(s.id.as_str())
            || self.messages.is_empty()
        {
            if let Some(home) = self.coven_home.clone() {
                self.browser.blur_activity();
                let prior = self.first_turns(s);
                self.rail.history = Some(History::start(home, s.clone(), *count, prior));
            }
        } else {
            self.rail.history = None;
        }
    }
    pub(in crate::tui::chat) fn rail_key(&mut self, key: K) -> bool {
        if !self.native_chat {
            return false;
        }
        if key == K::F(6) {
            if self.rail.focused {
                self.rail.collapsed = true;
                self.rail.focused = false;
            } else {
                self.focus_chat = false;
                self.browser.blur_activity();
                self.rail.collapsed = false;
                self.rail.focused = true;
                self.refresh_rail();
            }
            return true;
        }
        if !self.rail.focused {
            if let Some(view) = &mut self.rail.history {
                match key {
                    K::Esc => {
                        let return_to_chats = view.from_chats;
                        self.rail.history = None;
                        if return_to_chats {
                            self.browser
                                .open_collections(crate::tui::chat::browser::CHATS);
                        }
                    }
                    K::F(5) => self.browser.open_project_session(&view.session),
                    K::Up | K::Char('k') => view.scroll(-1),
                    K::Down | K::Char('j') => view.scroll(1),
                    K::PageUp => view.scroll(-(self.chat_page as isize)),
                    K::PageDown => view.scroll(self.chat_page as isize),
                    K::Home => view.offset = 0,
                    K::End => view.offset = view.bottom,
                    _ => {}
                }
                return true;
            }
            return false;
        }
        match key {
            K::Char('k') | K::Up => self.rail.step(-1),
            K::Char('j') | K::Down => self.rail.step(1),
            K::Home => self.rail.selected = 0,
            K::End => self.rail.selected = self.rail.rows.len().saturating_sub(1),
            K::PageUp => self.rail.step(-(self.rail.page as isize)),
            K::PageDown => self.rail.step(self.rail.page as isize),
            K::Char('r' | 'R') => self.refresh_rail(),
            K::Enter => self.open_rail_row(self.rail.selected),
            K::Left => {
                self.rail.focused = false;
                self.rail.collapsed = true;
            }
            K::Right | K::Esc | K::Tab => self.rail.focused = false,
            _ => {
                self.rail.focused = false;
                return self.rail.history.is_some();
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_session;
    use super::*;
    #[test]
    fn exact_directory_before_grouping_and_rejects_foreign_records() {
        let mut s = test_session("first", "codex", "same", "completed");
        s.conversation_id = Some("same-id".into());
        let mut sessions = vec![s.clone()];
        for path in [
            "/tmp",
            "/tmp/project/sub",
            "/tmp/project-copy",
            "/another/project",
        ] {
            sessions.push(SessionRecord {
                project_root: path.into(),
                ..s.clone()
            });
        }
        sessions.push(SessionRecord {
            archived_at: Some("yesterday".into()),
            ..s.clone()
        });
        sessions.push(SessionRecord {
            external: true,
            ..s.clone()
        });
        sessions.push(SessionRecord {
            id: "new".into(),
            updated_at: "2026-06-01".into(),
            ..s.clone()
        });
        sessions.push(SessionRecord {
            id: "other".into(),
            harness: "claude".into(),
            ..s
        });
        let list = scoped(sessions, Path::new("/tmp/project"));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].0.id, "new");
        assert_eq!(list[0].1, 2);
        assert_eq!(list[1].0.id, "other");
    }
}

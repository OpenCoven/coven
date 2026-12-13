//! Synthetic-only reader for one native view connection. This crate has no
//! installed transport, permission discovery, or live Messages source.
#![forbid(unsafe_code)]

mod protocol;
mod source;

pub use protocol::{Choice, ErrorCode, Reply, Request, Row};
pub use source::{ConversationKey, MessageKey, SyntheticSource};

use source::Source;
use std::collections::HashMap;
use std::sync::Mutex;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

const LIMIT: usize = 25;

/// Create a fresh instance for each accepted connection. Call invalidate on
/// disconnect. An invalidated reader cannot be reopened.
pub struct Reader {
    state: Mutex<State<SyntheticSource>>,
}

/// Completed work, deliberately opaque until the serialized enqueue decision.
#[must_use]
pub struct Pending<'a> {
    reader: &'a Reader,
    generation: Uuid,
    reply: Reply,
}

struct State<S> {
    source: S,
    generation: Uuid,
    view: Option<View>,
    retired: bool,
}

struct View {
    handle: Uuid,
    choices: HashMap<Uuid, ConversationKey>,
    selection: Option<Selection>,
}

struct Selection {
    handle: Uuid,
    conversation: ConversationKey,
    issued: HashMap<Uuid, MessageKey>,
}

impl Reader {
    pub fn new(source: SyntheticSource) -> Self {
        Self {
            state: Mutex::new(State {
                source,
                generation: Uuid::new_v4(),
                view: None,
                retired: false,
            }),
        }
    }

    pub fn prepare_json(&self, bytes: &[u8]) -> Pending<'_> {
        self.prepare_inner(serde_json::from_slice(bytes).map_err(|_| ErrorCode::InvalidRequest))
    }

    pub fn prepare(&self, request: Request) -> Pending<'_> {
        self.prepare_inner(Ok(request))
    }

    fn prepare_inner(&self, request: Result<Request, ErrorCode>) -> Pending<'_> {
        let (generation, result) = match self.state.lock() {
            Ok(mut state) => {
                let result = request.and_then(|request| state.dispatch(request));
                (state.generation, result)
            }
            Err(_) => (Uuid::nil(), Err(ErrorCode::Unavailable)),
        };
        Pending {
            reader: self,
            generation,
            reply: result.unwrap_or_else(|code| Reply::Error { code }),
        }
    }

    /// Fixture control only. Even an edit restoring the previous text must
    /// retire old revisions. The closure must not reenter this reader.
    pub fn change_fixture(&self, change: impl FnOnce(&mut SyntheticSource)) {
        if let Ok(mut state) = self.state.lock() {
            state.generation = Uuid::new_v4();
            if let Some(selection) = state.view.as_mut().and_then(|v| v.selection.as_mut()) {
                selection.issued.clear();
            }
            change(&mut state.source);
        }
    }

    pub fn revoke_access(&self) {
        self.invalidate();
    }

    pub fn invalidate(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.retired = true;
            state.view = None;
        }
    }
}

impl Pending<'_> {
    /// Synchronously enqueue once under the same lock as selection changes,
    /// close and revocation. The callback must enqueue now, without reentering
    /// the reader or deferring the decision to another task.
    pub fn enqueue(self, queue: impl FnOnce(Reply)) {
        let Ok(state) = self.reader.state.lock() else {
            return queue(Reply::Error {
                code: ErrorCode::Unavailable,
            });
        };
        if state.retired {
            queue(Reply::Error {
                code: ErrorCode::AccessRevoked,
            });
        } else if self.generation != state.generation {
            queue(Reply::Error {
                code: ErrorCode::StaleRead,
            });
        } else {
            queue(self.reply);
        }
    }
}

impl<S: Source> State<S> {
    fn dispatch(&mut self, request: Request) -> Result<Reply, ErrorCode> {
        if self.retired {
            return Err(ErrorCode::AccessRevoked);
        }
        match request {
            Request::Open {} => {
                self.generation = Uuid::new_v4();
                let view = Uuid::new_v4();
                self.view = Some(View {
                    handle: view,
                    choices: HashMap::new(),
                    selection: None,
                });
                Ok(Reply::Opened { view })
            }
            Request::Close { view } => {
                active_view(&mut self.view, view)?;
                self.generation = Uuid::new_v4();
                self.view = None;
                Ok(Reply::Closed)
            }
            Request::ListConversations { view } => {
                let active = active_view(&mut self.view, view)?;
                let list = self.source.list()?;
                self.generation = Uuid::new_v4();
                active.choices.clear();
                let conversations = list
                    .into_iter()
                    .map(|(key, label)| {
                        let conversation = Uuid::new_v4();
                        active.choices.insert(conversation, key);
                        Choice {
                            conversation,
                            label,
                        }
                    })
                    .collect();
                Ok(Reply::Conversations { conversations })
            }
            Request::Select { view, conversation } => {
                let active = active_view(&mut self.view, view)?;
                let key = *active
                    .choices
                    .get(&conversation)
                    .ok_or(ErrorCode::InvalidConversation)?;
                self.generation = Uuid::new_v4();
                let selection = Uuid::new_v4();
                active.selection = Some(Selection {
                    handle: selection,
                    conversation: key,
                    issued: HashMap::new(),
                });
                Ok(Reply::Selected { selection })
            }
            Request::Search {
                view,
                selection,
                query,
            } => {
                let active = selected(&mut self.view, view, selection)?;
                self.generation = Uuid::new_v4();
                active.search(&self.source, &query)
            }
            Request::Revalidate {
                view,
                selection,
                revision,
            } => {
                let active = selected(&mut self.view, view, selection)?;
                active.revalidate(&self.source, revision)
            }
        }
    }
}

fn active_view(current: &mut Option<View>, view: Uuid) -> Result<&mut View, ErrorCode> {
    current
        .as_mut()
        .filter(|v| v.handle == view)
        .ok_or(ErrorCode::InvalidView)
}

impl Selection {
    fn search(&mut self, source: &impl Source, query: &str) -> Result<Reply, ErrorCode> {
        self.issued.clear();
        if query.trim().is_empty() {
            return Err(ErrorCode::BlankQuery);
        }
        let literal: String = query.nfc().collect();
        let mut matches: Vec<(MessageKey, Row)> = Vec::new();
        source.visit(self.conversation, |message| {
            let Some(text) = &message.text else { return };
            if text.nfc().collect::<String>().contains(&literal) {
                // Insert after ties, preserving stable source order.
                let position =
                    matches.partition_point(|(_, row)| row.sent_at_ms >= message.sent_at_ms);
                if position < LIMIT {
                    matches.insert(
                        position,
                        (
                            message.key,
                            Row {
                                revision: Uuid::new_v4(),
                                sent_at_ms: message.sent_at_ms,
                                text: text.clone(),
                            },
                        ),
                    );
                    matches.truncate(LIMIT);
                }
            }
        })?;
        let rows = matches
            .into_iter()
            .map(|(key, row)| {
                self.issued.insert(row.revision, key);
                row
            })
            .collect();
        Ok(Reply::Results { rows })
    }

    fn revalidate(&self, source: &impl Source, revision: Uuid) -> Result<Reply, ErrorCode> {
        let key = self
            .issued
            .get(&revision)
            .ok_or(ErrorCode::InvalidRevision)?;
        let mut current = None;
        source.visit(self.conversation, |message| {
            if message.key == *key {
                current = message.text.as_ref().map(|text| Row {
                    revision,
                    sent_at_ms: message.sent_at_ms,
                    text: text.clone(),
                });
            }
        })?;
        Ok(Reply::Current {
            row: current.ok_or(ErrorCode::InvalidRevision)?,
        })
    }
}

fn selected(
    current: &mut Option<View>,
    view: Uuid,
    selection: Uuid,
) -> Result<&mut Selection, ErrorCode> {
    active_view(current, view)?
        .selection
        .as_mut()
        .filter(|s| s.handle == selection)
        .ok_or(ErrorCode::InvalidSelection)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoReads;

    impl Source for NoReads {
        fn list(&self) -> Result<Vec<(ConversationKey, String)>, ErrorCode> {
            panic!("rejected request reached the conversation list")
        }

        fn visit(
            &self,
            _: ConversationKey,
            _: impl FnMut(&source::Message),
        ) -> Result<(), ErrorCode> {
            panic!("rejected request reached the selected rows")
        }
    }

    #[test]
    fn invalid_requests_fail_before_source_access() {
        let mut fixture = SyntheticSource::default();
        let key = fixture.conversation("test");
        let view = Uuid::new_v4();
        let selection = Uuid::new_v4();
        let mut state = State {
            source: NoReads,
            generation: Uuid::new_v4(),
            view: Some(View {
                handle: view,
                choices: HashMap::new(),
                selection: Some(Selection {
                    handle: selection,
                    conversation: key,
                    issued: HashMap::new(),
                }),
            }),
            retired: false,
        };
        let fake = Uuid::nil();
        for request in [
            Request::ListConversations { view: fake },
            Request::Select {
                view,
                conversation: fake,
            },
            Request::Search {
                view: fake,
                selection,
                query: "text".into(),
            },
            Request::Search {
                view,
                selection: fake,
                query: "text".into(),
            },
            Request::Search {
                view,
                selection,
                query: " ".into(),
            },
            Request::Revalidate {
                view,
                selection,
                revision: fake,
            },
        ] {
            assert!(state.dispatch(request).is_err());
        }
        state.retired = true;
        assert!(matches!(
            state.dispatch(Request::ListConversations { view }),
            Err(ErrorCode::AccessRevoked)
        ));
    }
}

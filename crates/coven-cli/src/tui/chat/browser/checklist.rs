//! A checklist stores captions and fingerprints only. Rebuild all destinations
//! from the daemon review, including after a restart. Model pages and imported
//! layouts do not participate in navigation.
use super::{session::Review, Browser, Kind, Location, Row, Tab, K};
use crate::store::SessionRecord;
use serde::{Deserialize, Serialize};

/// A review can have a recorded command and no marked assistant reply.
/// Never create a reply target from such a command. Bind the page to the
/// original session and recheck it before displaying any returned evidence.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub session: String,
    digest: String,
}

impl Binding {
    pub fn new(s: &SessionRecord) -> Self {
        let identity = serde_json::to_vec(&(
            &s.id,
            &s.project_root,
            &s.harness,
            &s.created_at,
            &s.conversation_id,
            &s.familiar_id,
            s.external,
            &s.execution_binding,
        ))
        .expect("serializable session identity");
        Self {
            session: s.id.clone(),
            digest: blake3::hash(&identity).to_hex().to_string(),
        }
    }
    pub fn valid(&self) -> bool {
        !self.session.is_empty()
            && self.session.len() <= 128
            && self
                .session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && self.digest.len() == 64
            && self.digest.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

pub(super) struct Jump {
    pub binding: Binding,
    pub row: Row,
}

fn fingerprint(row: &Row) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in [&row.id, &row.label, &row.detail] {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
}

impl Review {
    fn tasks(&self) -> Vec<(Row, Location)> {
        let mut out = vec![];
        let mut add = |source: &Row, tab, index, mut task: Row| {
            task.id = fingerprint(source);
            out.push((
                task,
                Location {
                    tab,
                    index,
                    ..Default::default()
                },
            ));
        };
        for (i, file) in self.pages[1]
            .iter()
            .enumerate()
            .filter(|(_, r)| r.kind == Kind::Diff)
            .take(36)
        {
            let path = file.id.split_once("/diff/").map_or("file", |(_, p)| p);
            add(file, Tab::Changes, i, Row {
                id: String::new(),
                kind: Kind::Task,
                label: format!("Review {path}").chars().take(78).collect(),
                detail: "A opens the matching diff. Compare the current checkout with S from Changes.".into(),
            });
        }
        for (i, r) in self.pages[3].iter().enumerate() {
            if let Some(run) = self.runs.iter().find(|run| run.id() == r.id) {
                add(r, Tab::Evidence, i, run.task());
            } else if r.id == "terminal" {
                add(
                    r,
                    Tab::Evidence,
                    i,
                    Row {
                        id: String::new(),
                        kind: Kind::Task,
                        label: format!("Review {}", r.label),
                        detail: "A opens the process record. Check individual commands separately."
                            .into(),
                    },
                );
            }
        }
        out
    }
    pub fn checklist(&self) -> Vec<Row> {
        self.tasks().into_iter().map(|(task, _)| task).collect()
    }
    pub fn locate(&self, jump: Jump) -> Option<Location> {
        if Binding::new(&self.session) != jump.binding {
            return None;
        }
        self.tasks()
            .into_iter()
            .find(|(r, _)| *r == jump.row)
            .map(|(_, pos)| pos)
    }
}

impl Browser {
    pub(super) fn checklist_key(&mut self, key: K) -> bool {
        if self.tab() != Tab::Page || !matches!(key, K::Char('a' | 's')) {
            return false;
        }
        let Some(d) = self
            .state
            .generated
            .as_ref()
            .filter(|d| d.checklist.is_some())
        else {
            return false;
        };
        let binding = d.checklist.clone().unwrap();
        let origin = d.origin.clone();
        let Some(row) = d.page.rows.get(self.state.pos.index).cloned() else {
            return false;
        };
        if key == K::Char('a') && row.id.len() != 64 {
            self.notice = "General reminder · S opens the session".into();
            return true;
        }
        self.open_session(Some(&binding.session), origin);
        if self.panel.busy() {
            self.panel.binding = Some(binding.clone());
            if key == K::Char('a') {
                self.panel.jump = Some(Jump { binding, row });
            }
        }
        true
    }
}

//! Read-only projections for the background session reader. IDs stay exact for
//! navigation. Only the separately prepared display fields reach the terminal.
use std::{cmp::Reverse, collections::HashMap, path::Path, time::Duration};

use crate::{
    cockpit_sources::read_familiars,
    familiar_ledger,
    harness::{self, HarnessSummary},
    setup::ProviderId,
    store::{self, SessionRecord},
    timestamp::parse_rfc3339,
    tui::chat::client::MAX_LISTED_SESSIONS,
};

pub(super) const LIMIT: usize = 100;
const SESSIONS: usize = 0;
pub(in crate::tui::chat) const CONNECTIONS: usize = 1;
pub(in crate::tui::chat) const FAMILIARS: usize = 2;
pub(in crate::tui::chat) const CHATS: usize = 3;

#[derive(Default)]
pub struct Snapshot {
    pub chats: HashMap<String, (SessionRecord, usize)>,
    pub tabs: [Vec<Record>; super::TABS.len()],
    pub errors: [Option<&'static str>; super::TABS.len()],
}

#[derive(Default)]
pub struct Record {
    pub id: String,
    pub search_text: std::cell::OnceCell<String>,
    pub title: String,
    pub subtitle: String,
    pub status: String,
    pub time: String,
    pub mark: String,
    pub byline: String,
    pub meta: Vec<(&'static str, String)>,
    pub quote: (&'static str, String),
    pub body: Vec<(&'static str, String)>,
    pub link: Option<(usize, String)>,
}

pub(super) fn display(raw: &str) -> String {
    let value: String = raw.chars().take(256).filter(|&c| {
        !c.is_control() && !matches!(c,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
    }).collect();
    if value.trim().is_empty() {
        "—".into()
    } else {
        value
    }
}

fn mark(name: &str) -> String {
    name.chars()
        .next()
        .filter(char::is_ascii_alphanumeric)
        .unwrap_or('•')
        .to_ascii_uppercase()
        .to_string()
}

fn status(raw: &str) -> String {
    let mut text = display(raw).replace('_', " ");
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text
}

fn updated(raw: &str) -> (String, String) {
    let Some(timestamp) = parse_rfc3339(raw)
        .ok()
        .and_then(|t| jiff::Timestamp::from_second(t.timestamp()).ok())
    else {
        return (String::new(), display(raw));
    };
    let local = timestamp.to_zoned_datetime(jiff::tz::TimeZone::system());
    (
        local.strftime("%-I:%M %p").to_string(),
        display(&local.strftime("%b %-d, %Y · %-I:%M %p %Z").to_string()),
    )
}

pub(super) fn snapshot(
    home: &Path,
    root: Option<&Path>,
    sessions: Option<Vec<SessionRecord>>,
) -> Snapshot {
    let mut result = Snapshot::default();
    let mut sessions = sessions.unwrap_or_else(|| {
        result.errors[SESSIONS] = Some("Daemon unavailable");
        Vec::new()
    });
    sessions.truncate(MAX_LISTED_SESSIONS);
    sessions.retain(|s| s.archived_at.is_none());
    sessions.sort_by_cached_key(|s| Reverse(parse_rfc3339(&s.updated_at).ok()));
    result.inventory(harness::configured_harnesses(), &sessions);
    result.roster(home, &sessions);
    result.tabs[SESSIONS] = sessions
        .iter()
        .take(LIMIT)
        .map(|s| result.session(s))
        .collect();
    if let Some(root) = root {
        result.errors[CHATS] = result.errors[SESSIONS];
        for (s, count) in crate::tui::chat::app::project_chats(sessions, root)
            .into_iter()
            .take(LIMIT)
        {
            let mut row = result.session(&s);
            let summary = format!("{count} session{}", if count == 1 { "" } else { "s" });
            row.subtitle = format!("{} · {summary}", result.harness_label(&s.harness));
            row.quote = (
                "Recorded chat",
                format!("{summary} in this directory. Enter reads the conversation."),
            );
            row.meta.insert(0, ("Sessions", count.to_string()));
            if let Some(id) = &s.conversation_id {
                row.body.push(("Conversation", display(id)));
            }
            if result.lookup(SESSIONS, &s.id).is_some() {
                row.link = Some((SESSIONS, s.id.clone()));
            }
            result.chats.insert(row.id.clone(), (s, count));
            result.tabs[CHATS].push(row);
        }
    } else {
        result.errors[CHATS] = Some("Project unavailable");
    }
    result
}

impl Snapshot {
    fn lookup(&self, tab: usize, id: &str) -> Option<&Record> {
        self.tabs[tab].iter().find(|r| r.id == id)
    }

    fn harness_label(&self, id: &str) -> String {
        self.lookup(CONNECTIONS, id)
            .map_or_else(|| display(id), |h| h.title.clone())
    }

    fn session(&self, s: &SessionRecord) -> Record {
        let harness = self.harness_label(&s.harness);
        let alias = s.familiar_id.as_deref();
        let familiar = alias.map_or_else(|| "Unbound".into(), display);
        let link = alias
            .and_then(|id| self.lookup(FAMILIARS, id))
            .map(|f| (FAMILIARS, f.id.clone()))
            .or_else(|| {
                self.lookup(CONNECTIONS, &s.harness)
                    .map(|h| (CONNECTIONS, h.id.clone()))
            });
        let (time, date) = updated(&s.updated_at);
        let state = status(&s.status);
        let mut body = vec![
            ("Created", display(&s.created_at)),
            ("Last update", display(&s.updated_at)),
        ];
        if let Some(code) = s.exit_code {
            body.push(("Exit code", code.to_string()));
        }
        Record {
            id: s.id.clone(),
            title: display(&s.title),
            subtitle: format!("{familiar} · {harness}"),
            mark: mark(&harness),
            byline: harness.clone(),
            time,
            quote: ("Session summary", format!("{state} · {date}")),
            status: state,
            meta: vec![
                ("Harness", harness),
                ("Familiar", familiar),
                ("Project", display(&s.project_root)),
                ("Updated", date),
                ("Session ID", display(&s.id)),
            ],
            body,
            link,
            ..Default::default()
        }
    }

    // The session list only identifies a roster alias. Aggregate recent work
    // by that exact alias and never give historical sessions the current head.
    fn roster(&mut self, home: &Path, sessions: &[SessionRecord]) {
        let Ok(entries) = read_familiars(home) else {
            self.errors[FAMILIARS] = Some("Roster unavailable");
            return;
        };
        let mut counts = HashMap::new();
        for entry in &entries {
            *counts.entry(entry.id.as_str()).or_insert(0_usize) += 1;
        }
        let mut roster: Vec<_> = entries
            .iter()
            .filter(|f| counts[f.id.as_str()] == 1)
            .collect();
        if roster.len() != entries.len() {
            self.errors[FAMILIARS] = Some("Duplicate roster IDs omitted");
        }
        if roster.is_empty() {
            return;
        }
        let mut activity: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, s) in sessions.iter().enumerate() {
            if let Some(id) = s.familiar_id.as_deref() {
                activity.entry(id).or_default().push(index);
            }
        }
        roster.sort_by_key(|f| activity.get(f.id.as_str()).map_or(usize::MAX, |a| a[0]));
        // A busy ledger should not consume a reader slot for five seconds per alias.
        let store = store::open_existing_store_read_only(&crate::api::store_path(home))
            .ok()
            .flatten()
            .filter(|db| db.busy_timeout(Duration::ZERO).is_ok());
        let offline = self.errors[SESSIONS].is_some();
        for f in roster.into_iter().take(LIMIT) {
            let title = display(&f.display_name);
            let indices = activity.get(f.id.as_str()).map_or(&[][..], Vec::as_slice);
            let last = indices.first().map(|&i| &sessions[i]);
            let fallback = if offline {
                "Unavailable"
            } else {
                "No sessions"
            };
            let harness = last.map_or_else(|| fallback.into(), |s| self.harness_label(&s.harness));
            let work = last.map_or_else(|| fallback.into(), |s| display(&s.title));
            let mut body = vec![
                ("Roster ID", display(&f.id)),
                (
                    "Roster Order",
                    f.order
                        .as_deref()
                        .map(display)
                        .unwrap_or_else(|| "Unassigned · F10 in chat".into()),
                ),
            ];
            let (root, revision) = match store
                .as_ref()
                .and_then(|c| familiar_ledger::display_head(c, &f.id).ok())
            {
                Some(Some(head)) => {
                    body.push(("Revision ID", display(&head.revision_id)));
                    body.push(("Ledger status", status(&head.status)));
                    (display(&head.root_id), head.position.to_string())
                }
                Some(None) => ("No live root".into(), "—".into()),
                None => ("Unavailable".into(), "Unavailable".into()),
            };
            let count = match (offline, indices.len()) {
                (true, _) => "Daemon offline".into(),
                (_, 1) => "1 session".into(),
                (_, n) => format!("{n} sessions"),
            };
            let state = if offline {
                "Unknown"
            } else if indices.iter().any(|&i| sessions[i].status == "running") {
                "Active"
            } else {
                "Idle"
            };
            let summary = last.map_or_else(
                || {
                    if offline {
                        "Session history is unavailable. Press R to retry.".into()
                    } else {
                        "No sessions recorded for this familiar.".into()
                    }
                },
                |s| format!("{} · {}", display(&s.title), updated(&s.updated_at).1),
            );
            let subtitle = match revision.as_str() {
                "Unavailable" => format!("Ledger unavailable · {count}"),
                "—" => format!("No live root · {count}"),
                _ => format!("Revision {revision} · {count}"),
            };
            body.push((
                "Continuity",
                "Recent work is grouped by roster ID. The ledger shows the current revision only."
                    .into(),
            ));
            self.tabs[FAMILIARS].push(Record {
                id: f.id.clone(),
                mark: mark(&title),
                title,
                byline: "Familiar".into(),
                status: state.into(),
                subtitle,
                meta: vec![
                    ("Root", root),
                    ("Revision", revision),
                    ("Last harness", harness),
                    ("Latest work", work),
                ],
                quote: ("Recent work", summary),
                body,
                link: indices
                    .first()
                    .filter(|&&i| i < LIMIT)
                    .map(|&i| (SESSIONS, sessions[i].id.clone())),
                ..Default::default()
            });
        }
    }

    // Installation only reports local executable discovery. Never infer the
    // signed-in account, active model or remote availability from it.
    fn inventory(
        &mut self,
        configured: anyhow::Result<Vec<HarnessSummary>>,
        sessions: &[SessionRecord],
    ) {
        let mut inventory = configured.unwrap_or_else(|_| {
            self.errors[CONNECTIONS] = Some("Adapters unavailable · showing built-ins");
            harness::built_in_harnesses()
        });
        // Put installed tools first, preserving the picker order within each group.
        inventory.sort_by_key(|h| !h.available);
        for h in inventory.into_iter().take(LIMIT) {
            let (provider, setup) = match h.id.as_str() {
                "claude" => ("Anthropic", Some(ProviderId::Claude)),
                "codex" => ("OpenAI", Some(ProviderId::Codex)),
                "copilot" => ("GitHub", Some(ProviderId::Copilot)),
                "agy" => ("Google", None),
                "coven-code" => ("Multiple providers", None),
                _ => ("Harness managed", None),
            };
            let label = display(&h.label);
            let local = if h.available {
                "Installed"
            } else {
                "Not found"
            };
            let source = match h.source.as_str() {
                "bundled" => "Built-in",
                _ if h.id == "agy" => "Experimental",
                _ => "Adapter",
            };
            let quote = if h.available {
                (
                    "Account",
                    format!("Use {label} to check which account is signed in."),
                )
            } else {
                (
                    "Local setup",
                    "Install the CLI or check your PATH, then press R to refresh.".into(),
                )
            };
            let mut meta = vec![
                ("Provider", provider.into()),
                ("Account", "Not verified".into()),
                ("Command", display(&h.executable)),
                ("Source", display(&h.source)),
            ];
            let mut body = vec![(
                "Account",
                format!("{label} manages sign-in. This view only checks for the local executable."),
            )];
            // Never present commands from third-party manifests as setup instructions.
            if !h.available && h.source == "bundled" {
                body.push(("Installation", display(&h.install_hint)));
            }
            if let Some(id) = setup {
                meta.push(("Sign in", format!("coven setup {}", id.as_str())));
            } else if h.id == "agy" {
                body.push((
                    "Antigravity",
                    "Sign in through the interactive Antigravity CLI.".into(),
                ));
            }
            let link = sessions
                .iter()
                .take(LIMIT)
                .find(|s| s.harness == h.id)
                .map(|s| (SESSIONS, s.id.clone()));
            self.tabs[CONNECTIONS].push(Record {
                id: h.id,
                subtitle: provider.into(),
                status: local.into(),
                mark: mark(&label),
                byline: source.into(),
                meta,
                quote,
                title: label,
                body,
                link,
                ..Default::default()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{familiar_ledger::tests::Home, tui::chat::app::tests::test_session};

    #[test]
    fn current_ledger_head_is_separate_from_historical_activity() {
        let home = Home::new();
        home.roster(&[("nova", "Nova", ""), ("sage", "Sage", "")]);
        home.register("adopt:ledger:collections");
        let head = home.head();
        let events = home.count("familiar_ledger_events");
        let mut older = test_session("first", "claude", "Previous task", "running");
        older.familiar_id = Some("sage".into());
        let mut newer = test_session("last", "codex", "Recent task", "completed");
        newer.familiar_id = Some("sage".into());
        newer.updated_at = "2026-05-18T23:00:00-02:00".into();
        let result = snapshot(home.path(), None, Some(vec![older, newer]));
        let familiar = &result.tabs[FAMILIARS][0];
        assert_eq!(familiar.title, "Sage");
        assert_eq!(familiar.status, "Active");
        assert_eq!(familiar.meta[0], ("Root", head.root.root_id));
        assert_eq!(
            familiar.meta[1],
            ("Revision", head.head.lineage_position.to_string())
        );
        assert_eq!(familiar.meta[2].1, "Codex");
        assert_eq!(familiar.meta[3].1, "Recent task");
        assert!(familiar
            .body
            .contains(&("Revision ID", head.head.revision_id)));
        assert_eq!(familiar.link, Some((SESSIONS, "last".into())));
        let session = &result.tabs[SESSIONS][0];
        assert_eq!(session.id, "last");
        assert_eq!(session.meta[1], ("Familiar", "sage".into()));
        assert_eq!(session.link, Some((FAMILIARS, "sage".into())));
        assert_eq!(home.count("familiar_ledger_events"), events);
    }

    #[test]
    fn unavailable_daemon_keeps_local_views_without_creating_a_store() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("familiars.toml"),
            "[[familiar]]\nid = 'sage'\n",
        )
        .unwrap();
        let result = snapshot(home.path(), Some(home.path()), None);
        assert_eq!(result.errors[CHATS], Some("Daemon unavailable"));
        assert!(result.tabs[CHATS].is_empty());
        assert_eq!(result.errors[SESSIONS], Some("Daemon unavailable"));
        assert!(result.tabs[SESSIONS].is_empty());
        assert_eq!(result.tabs[FAMILIARS][0].status, "Unknown");
        assert!(result.tabs[FAMILIARS][0]
            .body
            .contains(&("Roster Order", "Unassigned · F10 in chat".into())));
        assert_eq!(result.tabs[FAMILIARS][0].meta[2].1, "Unavailable");
        assert!(result.lookup(CONNECTIONS, "codex").is_some());
        assert!(!crate::api::store_path(home.path()).exists());
    }

    #[test]
    fn adapter_failure_exposes_only_builtins_and_a_generic_notice() {
        let mut result = Snapshot::default();
        result.inventory(Err(anyhow::anyhow!("private path")), &[]);
        assert_eq!(
            result.errors[CONNECTIONS],
            Some("Adapters unavailable · showing built-ins")
        );
        assert_eq!(
            result.tabs[CONNECTIONS].len(),
            harness::built_in_harnesses().len()
        );
        let claude = result.lookup(CONNECTIONS, "claude").unwrap();
        assert_eq!(claude.subtitle, "Anthropic");
        assert!(claude.meta.contains(&("Account", "Not verified".into())));
        assert!(claude
            .meta
            .contains(&("Sign in", "coven setup claude".into())));
        assert!(result
            .lookup(CONNECTIONS, "coven-code")
            .unwrap()
            .meta
            .iter()
            .all(|(k, _)| *k != "Sign in"));
    }

    #[test]
    fn connections_group_provider_and_account_without_inventing_credentials_or_setup() {
        let mut result = Snapshot::default();
        let mut tools = harness::built_in_harnesses();
        for h in &mut tools {
            h.available = h.id == "claude";
        }
        let mut adapter = tools[0].clone();
        adapter.id = "agy".into();
        adapter.label = "Antigravity".into();
        adapter.source = "manifest".into();
        adapter.executable = "agy".into();
        adapter.install_hint = "untrusted setup".into();
        tools.push(adapter);
        let recent = test_session("current", "claude", "Latest", "completed");
        let old = test_session("older", "claude", "Old", "completed");
        result.inventory(Ok(tools), &[recent, old]);
        let rows = &result.tabs[CONNECTIONS];
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].id, "claude");
        assert_eq!(rows[0].link, Some((SESSIONS, "current".into())));
        assert!(rows[0].matches("anthropic installed claude"));
        let agy = result.lookup(CONNECTIONS, "agy").unwrap();
        assert_eq!(agy.byline, "Experimental");
        assert!(agy.matches("google agy"));
        assert!(!agy.matches("untrusted"));
        assert!(!agy.matches("coven setup"));
        assert!(agy.link.is_none());
    }

    #[test]
    fn ambiguous_roster_aliases_never_become_links() {
        let home = Home::new();
        home.roster(&[
            ("sage", "Sage", ""),
            ("sage", "Another", ""),
            ("nova", "Nova", ""),
        ]);
        let mut session = test_session("session", "claude", "Review", "running");
        session.familiar_id = Some("sage".into());
        let result = snapshot(home.path(), None, Some(vec![session]));
        assert_eq!(
            result.errors[FAMILIARS],
            Some("Duplicate roster IDs omitted")
        );
        assert_eq!(result.tabs[FAMILIARS].len(), 1);
        assert_eq!(result.tabs[FAMILIARS][0].title, "Nova");
        assert_eq!(
            result.tabs[SESSIONS][0].link,
            Some((CONNECTIONS, "claude".into()))
        );
    }

    #[test]
    fn exact_review_ids_are_distinct_from_bounded_display_text() {
        let home = tempfile::tempdir().unwrap();
        let id = "a\u{202e}b\x1b";
        let mut recent = test_session(id, "codex", "title\r\n\u{2066}\u{061c}", "running");
        recent.updated_at = "2026-06-01T00:00:00Z".into();
        let mut sessions = vec![test_session("old", "codex", "old", "killed"); LIMIT];
        sessions.push(recent);
        let result = snapshot(home.path(), None, Some(sessions));
        assert_eq!(result.tabs[SESSIONS].len(), LIMIT);
        let row = &result.tabs[SESSIONS][0];
        assert_eq!(row.id, id);
        assert_eq!(row.meta[4].1, "ab");
        assert_eq!(row.title, "title");
        assert_eq!(row.status, "Running");
        assert!(row.time.contains(':'));
        assert_eq!(row.meta[1].1, "Unbound");
        assert_eq!(row.link, Some((CONNECTIONS, "codex".into())));
    }
}

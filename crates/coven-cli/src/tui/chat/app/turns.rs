//! Explicit one-turn launch and review-to-composer handoff. A report can
//! suggest a subject. It cannot choose a destination, grant access or send.
use super::*;

pub(super) struct Work {
    plan: CastPlan,
    root: PathBuf,
    conversation: Option<String>,
}

impl App {
    pub(in crate::tui::chat) fn drafting_follow_up(&self) -> bool {
        self.follow_up.is_some()
    }
    pub(in crate::tui::chat) fn work_pending(&self) -> bool {
        self.work.is_some()
    }

    pub(super) fn request_work(&mut self, prompt: &str) {
        if prompt.is_empty() {
            self.push_system_message(
                "Use /work <task> for one edit turn with Antigravity or Codex. Confirmation required.",
            );
            return;
        }
        if !self.can_pick_agent() {
            self.push_system_message(
                "Finish the current turn or confirmation before starting work.",
            );
            return;
        }
        let Some(root) = self
            .project_root
            .as_ref()
            .and_then(|p| project::canonical_project_root(p).ok())
            .filter(|p| p.parent().is_some() && std::env::current_dir().ok().as_ref() == Some(p))
        else {
            self.push_system_message(
                "Project directory unavailable or changed. Reopen chat in the project.",
            );
            return;
        };
        let harness = if self.active_agent_harness() == "agy" {
            CastHarness::Antigravity
        } else {
            CastHarness::Codex
        };
        let intent = CastIntent::HarnessSpell {
            harness,
            prompt: prompt.into(),
        };
        let plan = match build_plan(intent, || Some(harness)) {
            Ok(p) => p,
            Err(e) => {
                self.push_system_message(&e.to_string());
                return;
            }
        };
        if let SafetyDecision::Reject { alternative, .. } = &plan.decision {
            self.push_system_message(&format!("Cast rejected this task. {alternative}"));
            return;
        }
        self.push_user_message(&format!("/work {prompt}"));
        self.work = Some(Work {
            plan,
            root,
            conversation: self.harness_conversation_ids.get(harness.id()).cloned(),
        });
        self.work_notice();
    }

    fn work_notice(&mut self) {
        let Some(work) = &self.work else {
            return;
        };
        if let SafetyDecision::Confirm { reason, suggestion } = &work.plan.decision {
            self.push_system_message(&format!("Cast confirmation required. {reason}. {suggestion} Type accept to review write access or reject to cancel."));
        } else if matches!(
            work.plan.intent,
            CastIntent::HarnessSpell {
                harness: CastHarness::Antigravity,
                ..
            }
        ) {
            self.push_system_message(&format!("Antigravity · one edit turn in {}. Separate thread. File edits allowed without further prompts. Shell commands denied. Type work to allow this turn or Esc to cancel.",work.root.display()));
        } else {
            let dest = if work.conversation.is_some() {
                "resume"
            } else {
                "new thread"
            };
            self.push_system_message(&format!("Codex · {dest} · one workspace-write turn in {}. May run commands and edit files without further prompts. Temporary folders and network access may be available. No escalation. Type work to allow this turn or Esc to cancel.", work.root.display()));
        }
    }

    pub(super) fn resolve_work(&mut self, raw: &str) {
        let Some(mut work) = self.work.take() else {
            return;
        };
        if matches!(
            raw,
            "cancel" | "reject" | "no" | "n" | "/clear" | "/cls" | "/new"
        ) {
            if matches!(raw, "/clear" | "/cls" | "/new") {
                self.handle_slash_command(raw);
            } else {
                self.push_system_message("Work cancelled.");
            }
            return;
        }
        if matches!(work.plan.decision, SafetyDecision::Confirm { .. }) || raw != "work" {
            if raw == "accept" && matches!(work.plan.decision, SafetyDecision::Confirm { .. }) {
                work.plan.decision = SafetyDecision::Proceed;
            }
            self.work = Some(work);
            self.work_notice();
            return;
        }
        let CastIntent::HarnessSpell { harness, prompt } = work.plan.intent else {
            return;
        };
        if !self.can_pick_agent()
            || (harness == CastHarness::Antigravity && self.active_agent_harness() != "agy")
            || self.harness_conversation_ids.get(harness.id()) != work.conversation.as_ref()
            || std::env::current_dir().ok().as_ref() != Some(&work.root)
        {
            self.push_system_message("Work cancelled because the project or conversation changed.");
            return;
        }
        self.auto_retry_consumed = true;
        if let Some(launch) = self.run_turn(harness.id(), &prompt, Some(&work.root)) {
            self.browser.approved_work(launch);
        }
    }

    pub(super) fn remember_origin(&mut self, harness: &str, session: &str) {
        let Some(thread) = self.harness_conversation_ids.get(harness) else {
            return;
        };
        if !matches!(harness, "codex" | "claude" | "copilot") || Uuid::parse_str(thread).is_err() {
            return;
        }
        self.origins
            .retain(|o| o.session != session && (o.harness != harness || o.thread == *thread));
        if self.origins.len() >= 32 {
            self.origins.remove(0);
        }
        self.origins.push(persistence::Origin {
            session: session.into(),
            harness: harness.into(),
            thread: thread.clone(),
        });
    }

    pub(in crate::tui::chat) fn current_origin(&self, s: &store::SessionRecord) -> bool {
        !self.is_responding
            && self.follow_up.is_none()
            && !self.has_pending_cast_confirmation()
            && self.work.is_none()
            && self
                .active_session_id
                .as_deref()
                .is_none_or(|id| self.chat_owns_active_session && id == s.id)
            && (matches!(s.status.as_str(), "completed" | "idle")
                || (self.harness_stream_session_ids.get(&s.harness) == Some(&s.id)
                    && s.status == "running"))
            && s.archived_at.is_none()
            && std::env::current_dir().ok().as_ref() == self.project_root.as_ref()
            && !s.external
            && self.project_root.as_deref() == Some(std::path::Path::new(&s.project_root))
            && self
                .harness_stream_session_ids
                .get(&s.harness)
                .is_none_or(|id| id == &s.id)
            && self.can_continue_conversation(s)
    }

    fn can_continue_conversation(&self, s: &store::SessionRecord) -> bool {
        // The adapter cannot resume a saved thread. Only the exact live
        // process started here can accept a review follow-up.
        if s.harness == "agy" {
            return self.chat_owns_active_session
                && self.active_session_id.as_ref() == Some(&s.id)
                && self.active_session_harness.as_deref() == Some("agy")
                && self.harness_stream_session_ids.get("agy") == Some(&s.id)
                && matches!(s.status.as_str(), "running" | "idle")
                && s.exit_code.is_none()
                && self
                    .agents
                    .iter()
                    .any(|a| a.available && a.harness == "agy");
        }
        self.origins.iter().any(|o| {
            Uuid::parse_str(&o.thread).is_ok()
                && o.session == s.id
                && o.harness == s.harness
                && self.harness_conversation_ids.get(&s.harness) == Some(&o.thread)
                && s.conversation_id
                    .as_ref()
                    .is_none_or(|thread| thread == &o.thread)
        }) && self
            .agents
            .iter()
            .any(|a| a.harness == s.harness && a.supports_chat_resume && a.available)
    }

    pub(super) fn stage_follow_up(&mut self, session: store::SessionRecord, subject: String) {
        if !self.input.is_empty() {
            self.browser
                .message("Draft preserved · finish or clear it in chat first");
        } else if self.is_responding {
            self.browser
                .message("Wait for chat to finish · F drafts a follow-up");
        } else if !self.current_origin(&session) {
            self.browser
                .message("No matching idle chat here · F3 Sessions · Esc back");
        } else {
            self.browser.open = false;
            if self.workspace.open {
                self.workspace.toggle();
            }
            self.push_system_message(&format!(
                "Follow-up · {} · session {}. Ctrl+U rewrites the draft. Esc cancels.",
                session.harness, session.id
            ));
            self.insert_str(&format!("Review {subject}. Explain what changed, which checks ran, and what remains unresolved."));
            self.follow_up = Some(session);
        }
    }

    pub(super) fn send_follow_up(&mut self, original: &store::SessionRecord, raw: &str) {
        let current = self.client.get_session(&original.id);
        if !current
            .as_ref()
            .is_ok_and(|s| s == original && self.current_origin(s))
        {
            self.push_system_message("Session changed or unavailable. Nothing sent. Refresh the review or discard this draft.");
            self.insert_str(raw);
            self.follow_up = Some(original.clone());
            return;
        }
        let Some(harness) = CastHarness::from_chat_token(&original.harness) else {
            self.push_system_message(
                "This harness does not support review follow-ups. Nothing sent.",
            );
            self.insert_str(raw);
            self.follow_up = Some(original.clone());
            return;
        };
        let intent = CastIntent::HarnessSpell {
            harness,
            prompt: raw.to_owned(),
        };
        self.auto_retry_consumed = true;
        match build_plan(intent, || Some(harness)) {
            Ok(plan) if matches!(plan.decision, SafetyDecision::Confirm { .. }) => {
                self.push_system_message("Follow-up requires further confirmation. Revise this draft or cancel and submit separately.");
                self.insert_str(raw);
                self.follow_up = Some(original.clone());
            }
            Ok(plan) => {
                self.push_user_message(raw);
                self.dispatch_cast_plan(plan);
            }
            Err(error) => self.push_system_message(&error.to_string()),
        }
    }
}

//! Presentation rules for contract `coven.reply_attribution.v1`.
//!
//! The daemon is the only authority that can verify a familiar's reply. A
//! client holds a reference, asks the daemon to resolve it and renders the
//! answer. This module turns that answer into what a client may show. It
//! decides nothing about access or authorship and fails closed: anything it
//! does not recognise is presented as unverified.

use serde_json::Value;

/// The named contract a daemon advertises in
/// `capabilities.replyAttributionContracts`.
pub const REPLY_ATTRIBUTION_CONTRACT: &str = "coven.reply_attribution.v1";

/// How a client must present a cited statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationLabel {
    /// The exact reply, in the conversation it was given in.
    DirectQuotation,
    /// A summary of a session. Never show it as the reply itself.
    AttributedSummary,
    /// The speaker was playing a role. Show the actual speaker with it.
    RepresentedRole,
    /// Output of a session that belongs to no durable conversation. Never
    /// show it as part of a continuing conversation.
    IsolatedSessionOutput,
    /// Text recorded before attribution existed. Readable, never verified.
    UnverifiedHistoricalText,
    /// Everything else: a mismatch, missing evidence, a refusal, an older
    /// daemon, or an answer this client does not understand.
    Unverified,
}

/// What a client may show for one cited statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyPresentation {
    /// `true` only when the daemon answered `verified`.
    pub verified: bool,
    pub label: PresentationLabel,
    /// The familiar the daemon recorded as the author. Present only for a
    /// verified statement; never taken from the reference.
    pub speaker: Option<String>,
    /// The role the client said the speaker was playing, echoed by the
    /// daemon. Shown beside `speaker`, never instead of it.
    pub represented_role: Option<String>,
    /// Whether the daemon would accept a continuation of this exchange.
    pub can_continue: bool,
    /// Why the statement is not verified or cannot be continued.
    pub reasons: Vec<String>,
    /// `Some(true)` only when an action claim was made and the daemon
    /// matched it to an execution receipt. `None` when no claim was made.
    pub action_verified: Option<bool>,
}

impl ReplyPresentation {
    fn unverified(label: PresentationLabel, reasons: Vec<String>) -> Self {
        Self {
            verified: false,
            label,
            speaker: None,
            represented_role: None,
            can_continue: false,
            reasons,
            action_verified: None,
        }
    }

    /// The daemon does not advertise the contract. Nothing was asked.
    pub fn unsupported_daemon() -> Self {
        Self::unverified(
            PresentationLabel::Unverified,
            vec!["daemon_unsupported".to_owned()],
        )
    }

    /// The daemon answered `attribution_not_found`: the reference matches
    /// nothing, or this caller may not see it. The two are indistinguishable
    /// by design.
    pub fn not_found() -> Self {
        Self::unverified(PresentationLabel::Unverified, vec!["not_found".to_owned()])
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Turn a resolve or mint answer into what a client may show.
pub fn present_reply(resolution: &Value) -> ReplyPresentation {
    let mut reasons = strings(resolution.get("reasons"));
    let state = resolution.get("state").and_then(Value::as_str);
    let label = resolution.get("label").and_then(Value::as_str);
    if resolution.get("contract").and_then(Value::as_str) != Some(REPLY_ATTRIBUTION_CONTRACT) {
        return ReplyPresentation::unverified(
            PresentationLabel::Unverified,
            vec!["unknown_contract".to_owned()],
        );
    }
    let action_verified = resolution.get("action").map(|action| {
        state == Some("verified") && action.get("state").and_then(Value::as_str) == Some("verified")
    });
    if state != Some("verified") {
        let label = if state == Some("legacy") {
            PresentationLabel::UnverifiedHistoricalText
        } else {
            PresentationLabel::Unverified
        };
        if reasons.is_empty() {
            reasons.push("not_verified".to_owned());
        }
        return ReplyPresentation {
            action_verified,
            ..ReplyPresentation::unverified(label, reasons)
        };
    }
    let label = match label {
        Some("direct_quotation") => PresentationLabel::DirectQuotation,
        Some("attributed_summary") => PresentationLabel::AttributedSummary,
        Some("represented_role") => PresentationLabel::RepresentedRole,
        Some("isolated_session_output") => PresentationLabel::IsolatedSessionOutput,
        _ => {
            return ReplyPresentation::unverified(
                PresentationLabel::Unverified,
                vec!["unknown_label".to_owned()],
            )
        }
    };
    // The daemon always names the harness it launched. Without it there is
    // no recorded author to show, whatever else the answer says.
    let harness = resolution
        .get("author")
        .and_then(|author| author.get("harness"))
        .and_then(Value::as_str)
        .filter(|harness| !harness.is_empty());
    let Some(harness) = harness else {
        return ReplyPresentation::unverified(
            PresentationLabel::Unverified,
            vec!["missing_author".to_owned()],
        );
    };
    let speaker = resolution["author"]
        .get("familiarId")
        .and_then(Value::as_str)
        .filter(|familiar| !familiar.is_empty())
        .or(Some(harness))
        .map(str::to_owned);
    let continuation = resolution.get("continuation");
    let can_continue = continuation
        .and_then(|value| value.get("eligible"))
        .and_then(Value::as_bool)
        == Some(true);
    if !can_continue {
        if let Some(reason) = continuation
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str)
        {
            reasons.push(reason.to_owned());
        }
    }
    ReplyPresentation {
        verified: true,
        label,
        speaker,
        represented_role: resolution
            .get("representedRole")
            .and_then(Value::as_str)
            .map(str::to_owned),
        can_continue,
        reasons,
        action_verified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn verified(label: &str) -> Value {
        json!({
            "contract": REPLY_ATTRIBUTION_CONTRACT,
            "state": "verified",
            "label": label,
            "reasons": [],
            "author": { "familiarId": "nova", "harness": "claude", "bindingDigest": "d" },
            "continuation": { "eligible": true },
        })
    }

    #[test]
    fn a_verified_direct_quotation_names_the_daemon_recorded_speaker() {
        let shown = present_reply(&verified("direct_quotation"));
        assert!(shown.verified);
        assert_eq!(shown.label, PresentationLabel::DirectQuotation);
        assert_eq!(shown.speaker.as_deref(), Some("nova"));
        assert!(shown.can_continue);
        assert_eq!(shown.action_verified, None);
    }

    #[test]
    fn a_represented_role_is_shown_beside_the_actual_speaker() {
        let mut answer = verified("represented_role");
        answer["representedRole"] = json!("The Captain");
        let shown = present_reply(&answer);
        assert_eq!(shown.label, PresentationLabel::RepresentedRole);
        assert_eq!(shown.speaker.as_deref(), Some("nova"));
        assert_eq!(shown.represented_role.as_deref(), Some("The Captain"));
    }

    #[test]
    fn summaries_and_isolated_output_keep_their_own_labels_and_do_not_continue() {
        for (label, expected, reason) in [
            (
                "attributed_summary",
                PresentationLabel::AttributedSummary,
                "not_a_reply",
            ),
            (
                "isolated_session_output",
                PresentationLabel::IsolatedSessionOutput,
                "isolated_session",
            ),
        ] {
            let mut answer = verified(label);
            answer["continuation"] = json!({ "eligible": false, "reason": reason });
            let shown = present_reply(&answer);
            assert!(shown.verified, "{label}");
            assert_eq!(shown.label, expected);
            assert!(!shown.can_continue, "{label}");
            assert_eq!(shown.reasons, vec![reason.to_owned()]);
        }
    }

    #[test]
    fn a_mismatch_shows_no_speaker_and_keeps_the_daemons_reasons() {
        let mut answer = verified("direct_quotation");
        answer["state"] = json!("unverified");
        answer["reasons"] = json!(["content_mismatch"]);
        let shown = present_reply(&answer);
        assert!(!shown.verified);
        assert_eq!(shown.label, PresentationLabel::Unverified);
        assert_eq!(shown.speaker, None);
        assert!(!shown.can_continue);
        assert_eq!(shown.reasons, vec!["content_mismatch".to_owned()]);
    }

    #[test]
    fn legacy_and_unavailable_history_carry_no_verified_claim() {
        let legacy = present_reply(&json!({
            "contract": REPLY_ATTRIBUTION_CONTRACT,
            "state": "legacy",
            "label": "unverified_historical_text",
            "reasons": ["no_attribution_record"],
        }));
        assert!(!legacy.verified);
        assert_eq!(legacy.label, PresentationLabel::UnverifiedHistoricalText);
        assert_eq!(legacy.speaker, None);

        let mut unavailable = verified("direct_quotation");
        unavailable["state"] = json!("unavailable");
        unavailable["reasons"] = json!(["history_unavailable"]);
        let shown = present_reply(&unavailable);
        assert!(!shown.verified);
        assert_eq!(shown.label, PresentationLabel::Unverified);
        assert_eq!(shown.reasons, vec!["history_unavailable".to_owned()]);
    }

    #[test]
    fn an_answer_this_client_does_not_understand_is_unverified() {
        let mut other_contract = verified("direct_quotation");
        other_contract["contract"] = json!("coven.reply_attribution.v2");
        let mut new_label = verified("hologram");
        new_label["state"] = json!("verified");
        let mut no_author = verified("direct_quotation");
        no_author.as_object_mut().unwrap().remove("author");
        let mut new_state = verified("direct_quotation");
        new_state["state"] = json!("probably");
        let mut empty_author = verified("direct_quotation");
        empty_author["author"] = json!({});
        let mut nameless_author = verified("direct_quotation");
        nameless_author["author"] = json!({ "familiarId": "nova", "harness": "" });

        for answer in [
            other_contract,
            new_label,
            no_author,
            empty_author,
            nameless_author,
            new_state,
            json!({}),
            json!("x"),
        ] {
            let shown = present_reply(&answer);
            assert!(!shown.verified, "{answer}");
            assert_eq!(shown.speaker, None, "{answer}");
            assert!(!shown.can_continue, "{answer}");
            assert!(!shown.reasons.is_empty(), "{answer}");
        }
    }

    #[test]
    fn an_action_is_shown_as_verified_only_with_a_verified_receipt_and_reply() {
        let mut backed = verified("direct_quotation");
        backed["action"] = json!({ "state": "verified", "reasons": [] });
        assert_eq!(present_reply(&backed).action_verified, Some(true));

        let mut message_only = verified("direct_quotation");
        message_only["action"] = json!({ "state": "unverified", "reasons": ["receipt_required"] });
        let shown = present_reply(&message_only);
        assert!(shown.verified, "the statement itself is still attributed");
        assert_eq!(shown.action_verified, Some(false));

        let mut unverified_reply = backed.clone();
        unverified_reply["state"] = json!("unverified");
        assert_eq!(
            present_reply(&unverified_reply).action_verified,
            Some(false)
        );
    }

    #[test]
    fn an_older_daemon_and_a_refusal_are_both_unverified() {
        for shown in [
            ReplyPresentation::unsupported_daemon(),
            ReplyPresentation::not_found(),
        ] {
            assert!(!shown.verified);
            assert_eq!(shown.label, PresentationLabel::Unverified);
            assert!(!shown.can_continue);
        }
        assert_eq!(
            ReplyPresentation::unsupported_daemon().reasons,
            vec!["daemon_unsupported".to_owned()]
        );
    }
}

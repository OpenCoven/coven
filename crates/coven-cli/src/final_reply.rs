//! Optional retention for one native stream query. Never persist the wire
//! frame, user input, tool payloads, partial text or reasoning.
use crate::privacy::{redact_text_with_config, PrivacyConfig};
use serde_json::{json, Value};

#[derive(Default)]
pub(crate) struct FinalReply {
    candidate: Option<String>,
    confirmed: bool,
    invalid: bool,
}

impl FinalReply {
    pub(crate) fn observe(&mut self, frame: &Value, privacy: &PrivacyConfig) {
        if self.confirmed || self.invalid {
            self.invalid = true;
            self.candidate = None;
            return;
        }
        match frame["type"].as_str() {
            Some("assistant") => self.candidate = assistant_text(frame, privacy),
            Some("result") => {
                let matching = match frame.get("result") {
                    None => true,
                    Some(Value::String(text)) if text.len() <= LIMIT => {
                        self.candidate.as_deref()
                            == Some(redact_text_with_config(text, privacy).as_str())
                    }
                    _ => false,
                };
                self.confirmed =
                    matching && frame["is_error"] == false && frame["subtype"] == "success";
                self.invalid = !self.confirmed;
            }
            _ => self.candidate = None,
        }
    }

    pub(crate) fn into_output(self) -> Option<String> {
        if self.invalid || !self.confirmed {
            return None;
        }
        let text = self.candidate?;
        Some(
            json!({"type":"assistant","message":{"role":"assistant",
            "content":[{"type":"text","text":text}]}})
            .to_string(),
        )
    }
}

const LIMIT: usize = 64 * 1024;

fn assistant_text(frame: &Value, privacy: &PrivacyConfig) -> Option<String> {
    if !frame["parent_tool_use_id"].is_null() || frame["is_error"] == true {
        return None;
    }
    let message = &frame["message"];
    if message.get("role").is_some_and(|role| role != "assistant") {
        return None;
    }
    let [block] = message["content"].as_array()?.as_slice() else {
        return None;
    };
    if block["type"] != "text" {
        return None;
    }
    let text = block["text"].as_str()?;
    if text.trim().is_empty() || text.len() > LIMIT {
        return None;
    }
    let redacted = redact_text_with_config(text, privacy);
    (redacted.len() <= LIMIT).then_some(redacted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(text: &str) -> Value {
        json!({"type":"assistant","message":{"role":"assistant","private":"ignored",
            "content":[{"type":"text","text":text}]}})
    }

    fn capture(frames: &[Value]) -> Option<String> {
        let mut state = FinalReply::default();
        let privacy = PrivacyConfig {
            extra_patterns: vec!["private-name".into()],
            ..Default::default()
        };
        for frame in frames {
            state.observe(frame, &privacy);
        }
        state.into_output()
    }

    #[test]
    fn only_final_redacted_text_survives() {
        let success = json!({"type":"result","subtype":"success","is_error":false,"result":"hello private-name"});
        let output = capture(&[
            reply("draft"),
            json!({"type":"user","text":"secret input"}),
            reply("hello private-name"),
            success,
        ])
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({"type":"assistant",
            "message":{"role":"assistant","content":[{"type":"text","text":"hello [REDACTED]"}]}})
        );
    }

    #[test]
    fn missing_ambiguous_or_failed_final_text_is_not_retained() {
        let success = json!({"type":"result","subtype":"success","is_error":false});
        for frame in [
            json!({"type":"user"}),
            json!({"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hidden"}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","input":"hidden"}]}}),
            reply(&"a".repeat(LIMIT + 1)),
        ] {
            assert!(capture(&[reply("draft"), frame, success.clone()]).is_none());
        }
        assert!(capture(&[reply("draft")]).is_none());
        assert!(capture(&[reply("draft"), success.clone(), success]).is_none());
        for result in [
            json!({"type":"result","subtype":"success","is_error":true}),
            json!({"type":"result","subtype":"success","is_error":false,"result":"different"}),
        ] {
            assert!(capture(&[reply("draft"), result]).is_none());
        }
    }
}

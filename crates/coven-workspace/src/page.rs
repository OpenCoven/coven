//! A generated page is inert data, never an instruction to run a tool, follow
//! a link, request a permission, or assert that an action really happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub title: String,
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub detail: String,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Note,
    Task,
    Percent(u8),
}

#[cfg(feature = "local-layout")]
mod generation {
    use super::*;
    use crate::board::local::{port, send, MODEL};
    use serde::Deserialize;
    use serde_json::{json, Value};

    const INVALID: &str = "Invalid page · previous view kept";
    type Result<T> = std::result::Result<T, &'static str>;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Draft {
        title: String,
        rows: Vec<Block>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Block {
        kind: String,
        label: String,
        detail: String,
        value: u8,
    }

    fn valid(s: &str, max: usize) -> bool {
        !s.trim().is_empty()
            && s.chars().count() <= max
            && !s.contains('\n')
            && crate::clean(s) == s
    }

    fn decode(raw: &str) -> Result<Page> {
        let draft: Draft = serde_json::from_str(raw).map_err(|_| INVALID)?;
        if !valid(&draft.title, 72) || !(1..=12).contains(&draft.rows.len()) {
            return Err(INVALID);
        }
        let mut rows = Vec::new();
        for item in draft.rows {
            if !valid(&item.label, 80) || !valid(&item.detail, 320) {
                return Err(INVALID);
            }
            let kind = match item.kind.as_str() {
                "task" => Kind::Task,
                "note" => Kind::Note,
                "bar" if item.value <= 100 => Kind::Percent(item.value),
                _ => return Err(INVALID),
            };
            rows.push(Row {
                label: item.label,
                detail: item.detail,
                kind,
            });
        }
        Ok(Page {
            title: draft.title,
            rows,
        })
    }

    // The only inputs are an explicit instruction and, on edit, the last
    // generated document. Never include chat, daemon records or reader text.
    fn request(prompt: &str, previous: Option<&Page>) -> Result<Value> {
        if !valid(prompt, 400) {
            return Err("Use 1–400 characters on one line");
        }
        let previous = previous.map(|p| {
            json!({
                "title":p.title,
                "rows":p.rows.iter().map(|r| {
                    let (kind,value)=match r.kind {
                        Kind::Task=>("task",0),Kind::Note=>("note",0),Kind::Percent(n)=>("bar",n)
                    };
                    json!({"label":r.label,"detail":r.detail,"kind":kind,"value":value})
                }).collect::<Vec<_>>()
            })
        });
        let schema = json!({"type":"object","additionalProperties":false,"required":["title","rows"],
        "properties":{"title":{"type":"string"},"rows":{"type":"array","minItems":1,"maxItems":12,"items":{
            "type":"object","additionalProperties":false,"required":["kind","label","detail","value"],
            "properties":{"kind":{"type":"string","enum":["task","note","bar"]},
            "label":{"type":"string"},"detail":{"type":"string"},"value":{"type":"integer","minimum":0,"maximum":100}}
        }}}});
        Ok(
            json!({"model":MODEL,"stream":false,"think":"low","keep_alive":0,"format":schema,
            "messages":[{"role":"system","content":"Compose a compact terminal page as JSON only. Return title and rows. Each row has kind (task for a checkbox, bar for a percentage, note for information), label (short title), detail (one short nonempty sentence), value (integer 0 to 100, use 0 except for bars). Use 3 to 6 rows unless asked otherwise, maximum 12. Plain text only. Never claim actions were executed. When editing, return the full revised page."},
            {"role":"user","content":json!({"instruction":prompt,"previous":previous}).to_string()}],
            "options":{"temperature":0,"num_predict":1400,"num_ctx":8192}}),
        )
    }

    pub fn generate(
        prompt: &str,
        previous: Option<&Page>,
    ) -> Result<std::sync::mpsc::Receiver<Result<Page>>> {
        let port = port()?;
        let body = request(prompt, previous)?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(send(port, body).and_then(|raw| decode(&raw)));
        });
        Ok(rx)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn reject_active_or_malformed_content_before_display() {
            let row =
                json!({"kind":"bar","label":"Build","detail":"Estimated progress","value":23});
            let mut draft = json!({"title":"Plan","rows":[row.clone()]});
            assert_eq!(
                decode(&draft.to_string()).unwrap().rows[0].kind,
                Kind::Percent(23)
            );
            for (key, value) in [
                ("value", json!(101)),
                ("kind", json!("command")),
                ("label", json!("\x1b[0m")),
                ("detail", json!("\u{202e}")),
                ("href", json!("https://example.org")),
            ] {
                draft["rows"][0] = row.clone();
                draft["rows"][0][key] = value;
                assert!(decode(&draft.to_string()).is_err());
            }
            draft["rows"] = json!(vec![row; 13]);
            assert!(decode(&draft.to_string()).is_err());
            assert!(request(" ", None).is_err());
        }
    }
}

#[cfg(feature = "local-layout")]
pub use generation::generate;

/// Project a user-selected transcript excerpt into a local scratch page.
/// Only ordinary Markdown list items participate. A model cannot pre-check
/// tasks, trigger navigation, assert authority, or send text to another model.
pub fn from_reply(text: &str) -> Result<Page, &'static str> {
    if text.len() > 64 * 1024 {
        return Err("Reply too long · ask for a shorter list");
    }
    let mut title = "Chat list".to_string();
    let mut rows = Vec::new();
    let mut fenced = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if rows.is_empty() && line.starts_with('#') {
            title = crate::clean(line.trim_start_matches('#').trim())
                .chars()
                .take(72)
                .collect();
        }
        let Some(item) = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("• "))
        else {
            continue;
        };
        let item = crate::clean(item);
        let item = item.trim();
        let (kind, content) = if let Some(task) = ["[ ] ", "[x] ", "[X] "]
            .iter()
            .find_map(|marker| item.strip_prefix(marker))
        {
            (Kind::Task, task)
        } else if let Some((n, rest)) = item
            .split_once("% ")
            .and_then(|(n, rest)| Some((n.parse::<u8>().ok()?, rest)))
            .filter(|(n, _)| *n <= 100)
        {
            (Kind::Percent(n), rest)
        } else {
            (Kind::Note, item)
        };
        if content.trim().is_empty() {
            continue;
        }
        if rows.len() >= 32 || content.chars().count() > 512 {
            return Err("Ask for up to 32 short list items");
        }
        let (label, detail) = content.split_once(": ").unwrap_or((content, ""));
        let long = label.chars().count() > 72;
        rows.push(Row {
            label: label.chars().take(72).collect(),
            detail: if long { content } else { detail }.into(),
            kind,
        });
    }
    if rows.is_empty() {
        return Err("No bullets · ask chat for a Markdown checklist");
    }
    Ok(Page { title, rows })
}

#[cfg(test)]
mod reply_tests {
    use super::*;
    #[test]
    fn only_display_inert_bullets() {
        let page = from_reply(
            "# Travel\n- [x] Pack: sun hat\n- 40% Rail\n```\n- ignored\n```\n* /run do nothing",
        )
        .unwrap();
        assert_eq!(page.title, "Travel");
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[0].kind, Kind::Task);
        assert_eq!(page.rows[1].kind, Kind::Percent(40));
        assert_eq!(page.rows[2].kind, Kind::Note);
        assert!(from_reply("no list").is_err());
        assert!(from_reply(&"- Task\n".repeat(33)).is_err());
    }
}

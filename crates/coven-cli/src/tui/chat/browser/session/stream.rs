//! Display-only projection. The journal and timeline still see every original event.
use super::{text, EventRecord, Value};

#[derive(Default)]
pub(super) struct Excerpt {
    pub body: String,
    pub fragments: usize,
    pub mixed: bool,
    clipped: bool,
}

impl Excerpt {
    fn append(&mut self, s: &str) {
        if self.clipped {
            return;
        }
        let left = 8000usize.saturating_sub(self.body.len());
        let end = s.floor_char_boundary(left.min(s.len()));
        self.body.push_str(&s[..end]);
        if end < s.len() {
            self.body.push_str("\n… excerpt");
            self.clipped = true;
        }
    }

    fn block(&mut self, s: &str) {
        self.mixed = true;
        if !self.body.is_empty() {
            self.append("\n\n");
        }
        self.append(s);
    }

    pub fn frame(&mut self, frame: &Value) {
        let v = if frame["type"] == "stream_event" {
            &frame["event"]
        } else {
            frame
        };
        let part = if v["type"] == "content_block_delta" {
            &v["delta"]
        } else {
            v
        };
        if part["type"] == "text_delta" {
            if let Some(delta) = part["text"].as_str() {
                self.fragments += 1;
                self.append(delta);
                return;
            }
        }
        self.mixed = true;
        match v["type"].as_str() {
            Some("result") => {
                if let Some(result) = v["result"].as_str() {
                    if self.fragments > 0 && self.body == result {
                        return;
                    }
                    self.block(result);
                }
            }
            Some("assistant" | "user") => {
                if let Some(parts) = v["message"]["content"].as_array() {
                    for p in parts {
                        self.frame(p);
                    }
                }
            }
            Some("text") => self.block(v["text"].as_str().unwrap_or_default()),
            Some("tool_use") => self.block(&format!(
                "Tool · {}",
                v["name"].as_str().unwrap_or("unknown")
            )),
            Some("tool_result") => {
                self.block(if v["is_error"] == true {
                    "Tool error"
                } else {
                    "Tool result"
                });
                if let Some(s) = v["content"].as_str() {
                    self.block(s);
                }
                if let Some(parts) = v["content"].as_array() {
                    for p in parts {
                        if let Some(s) = p["text"].as_str() {
                            self.block(s);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

// Only adjacent plain deltas can share a row. Never combine a tool, receipt,
// input or a result frame with another event. Bound the work per update.
pub(super) struct Burst {
    start: i64,
    first: String,
    end: i64,
    fragments: usize,
    body: String,
}

impl Burst {
    pub fn push(
        slot: &mut Option<Self>,
        e: &EventRecord,
        chunk: &Excerpt,
    ) -> (bool, String, String) {
        let merge = slot.as_ref().is_some_and(|b| {
            b.end.checked_add(1) == Some(e.seq)
                && b.body.len() + chunk.body.len() <= 8000
                && e.seq.saturating_sub(b.start) < 64
        });
        if !merge {
            *slot = Some(Self {
                start: e.seq,
                first: e.id.clone(),
                end: e.seq,
                fragments: 0,
                body: String::new(),
            });
        }
        let b = slot.as_mut().unwrap();
        b.end = e.seq;
        b.fragments += chunk.fragments;
        b.body.push_str(&chunk.body);
        let source = if merge {
            format!(
                "Events #{}–{} · {} fragments\n{} → {}",
                b.start, b.end, b.fragments, b.first, e.id
            )
        } else {
            format!("Event #{} · {}", e.seq, e.id)
        };
        let label = if b.fragments == 1 {
            "Streaming text".into()
        } else {
            format!("Streaming text · {} fragments", b.fragments)
        };
        (
            merge,
            label,
            format!("{}\n\n{}\n{source}", text(&b.body, 8000), e.created_at),
        )
    }
}

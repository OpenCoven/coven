//! Explicit loopback-only layout requests. The worker receives no daemon identifiers,
//! source documents, prompts from a transcript, pins, access decisions or record text.
use super::{Board, Filter, Layout, Section};
use reqwest::{blocking::Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::Read,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const INVALID: &str = "Layout refused";
const UNAVAILABLE: &str = "Local model unavailable";
const STALE: &str = "Evidence or layout changed";
pub(crate) const MODEL: &str = "gpt-oss:20b";
const TIMEOUT: Duration = Duration::from_secs(90);
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    blocks: Vec<String>,
    focus: Vec<String>,
    density: String,
}

struct Vocabulary {
    revision: u64,
    ids: Vec<(String, Section)>,
}
impl Vocabulary {
    fn new(board: &Board) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let salt = NEXT.fetch_add(1, Ordering::Relaxed);
        Self {
            revision: board.revision,
            ids: board
                .records
                .iter()
                .enumerate()
                .map(|(i, r)| (format!("v{salt:x}r{i:x}"), r.section))
                .collect(),
        }
    }

    fn request(&self, instruction: &str) -> Result<Value> {
        if instruction.trim().is_empty()
            || instruction.len() > 320
            || instruction.chars().any(char::is_control)
            || self.ids.is_empty()
            || self.ids.len() > 32
        {
            return Err(INVALID);
        }
        let blocks = Section::ALL.map(|s| s.name().to_ascii_lowercase());
        let ids = self
            .ids
            .iter()
            .map(|(id, s)| (id, s.name().to_ascii_lowercase()))
            .collect::<Vec<_>>();
        let schema = json!({"type":"object","properties":{
            "blocks":{"type":"array","minItems":1,"maxItems":4,"items":{"type":"string","enum":blocks}},
            "focus":{"type":"array","maxItems":12,"items":{"type":"string","enum":ids.iter().map(|(id,_)|id).collect::<Vec<_>>()}},
            "density":{"type":"string","enum":["regular","compact"]}},
            "required":["blocks","focus","density"],"additionalProperties":false});
        Ok(
            json!({"model":MODEL,"stream":false,"think":"low","keep_alive":0,"format":schema,
            "messages":[{"role":"system","content": format!("Return one JSON object with exactly three keys: blocks, focus, density. blocks is an ordered array of lowercase names (handoff, change, signals, sources). focus is [] unless specific IDs are requested, then an array of IDs in block order. density is compact or regular. ID and block pairs: {}",json!(ids))},
            {"role":"user","content":instruction}],"options":{"temperature":0,"num_predict":480,"num_ctx":2048}}),
        )
    }

    fn apply(self, raw: &str, board: &mut Board) -> Result<()> {
        if self.revision != board.revision || self.ids.len() != board.records.len() {
            return Err(STALE);
        }
        if raw.len() > 512 {
            return Err(INVALID);
        }
        let p: Proposal = serde_json::from_str(raw).map_err(|_| INVALID)?;
        let compact = match p.density.as_str() {
            "compact" => true,
            "regular" => false,
            _ => return Err(INVALID),
        };
        if p.blocks.is_empty() || p.blocks.len() > 4 || p.focus.len() > 12 {
            return Err(INVALID);
        }
        let mut order = vec![];
        for block in p.blocks {
            let section = Section::ALL
                .into_iter()
                .find(|s| s.name().to_ascii_lowercase() == block)
                .ok_or(INVALID)?;
            if order.contains(&section) || !self.ids.iter().any(|(_, s)| s == &section) {
                return Err(INVALID);
            }
            order.push(section);
        }
        let filter = if p.focus.is_empty() {
            Filter::All
        } else {
            let mut keys = vec![];
            let mut groups = vec![];
            for id in p.focus {
                let i = self
                    .ids
                    .iter()
                    .position(|(key, _)| key == &id)
                    .ok_or(INVALID)?;
                let record = &board.records[i];
                if keys.contains(&record.key) {
                    return Err(INVALID);
                }
                if groups.last() != Some(&record.section) {
                    groups.push(record.section);
                }
                keys.push(record.key.clone());
            }
            if groups != order {
                return Err(INVALID);
            }
            Filter::Keys(keys)
        };
        board.apply(Layout {
            order,
            compact,
            filter,
            selected: None,
        });
        Ok(())
    }
}

pub(crate) fn port() -> Result<u16> {
    std::env::var("COVEN_WORKSPACE_OLLAMA_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p >= 1024)
        .ok_or("Set a private local model port")
}

pub(crate) fn send(port: u16, request: Value) -> Result<String> {
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| UNAVAILABLE)?;
    let base = format!("http://127.0.0.1:{port}/api");
    let receive = |req: reqwest::blocking::RequestBuilder| -> Result<Value> {
        let response = req.send().map_err(|_| UNAVAILABLE)?;
        if response.status() != 200 {
            return Err(UNAVAILABLE);
        }
        let mut bytes = vec![];
        response
            .take(32769)
            .read_to_end(&mut bytes)
            .map_err(|_| UNAVAILABLE)?;
        if bytes.len() > 32768 {
            return Err(INVALID);
        }
        serde_json::from_slice(&bytes).map_err(|_| INVALID)
    };
    let tags = receive(client.get(format!("{base}/tags")))?;
    let local = tags["models"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["name"] == MODEL
                && row["remote_model"].is_null()
                && row["remote_host"].is_null()
                && row["size"].as_u64().is_some_and(|size| size > 0)
        })
    });
    if !local {
        return Err(UNAVAILABLE);
    }
    let answer = receive(
        client
            .post(format!("{base}/chat"))
            .header("Content-Type", "application/json")
            .body(request.to_string()),
    )?;
    let message = &answer["message"];
    if answer["model"] != MODEL
        || answer["done"] != true
        || answer["done_reason"] != "stop"
        || message["role"] != "assistant"
        || !message["tool_calls"].is_null()
    {
        return Err(INVALID);
    }
    message["content"].as_str().map(String::from).ok_or(INVALID)
}

pub(crate) struct Pending {
    vocab: Vocabulary,
    rx: mpsc::Receiver<Result<String>>,
    start: Instant,
}
impl Pending {
    pub fn start(board: &Board, instruction: &str) -> Result<Self> {
        let port = port()?;
        let vocab = Vocabulary::new(board);
        let body = vocab.request(instruction)?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(send(port, body));
        });
        Ok(Self {
            vocab,
            rx,
            start: Instant::now(),
        })
    }
    pub fn poll(slot: &mut Option<Self>, board: &mut Board) -> Option<Result<()>> {
        let pending = slot.as_ref()?;
        let answer = if pending.start.elapsed() >= TIMEOUT {
            Err("Layout timed out")
        } else {
            match pending.rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(_) => Err(UNAVAILABLE),
                Ok(result) => result,
            }
        };
        let request = slot.take()?;
        Some(answer.and_then(|raw| request.vocab.apply(&raw, board)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{Record, Status};
    fn board() -> Board {
        let mut board = Board::default();
        for section in Section::ALL {
            board.records.push(Record {
                section,
                key: format!("private-key-{section:?}"),
                title: "private name",
                detail: "secret text from external document".into(),
                status: Status::Denied,
            });
        }
        board.resolve();
        board
    }
    #[test]
    fn strict_proposals_and_stale_responses_are_atomic() {
        let mut board = board();
        let v = Vocabulary::new(&board);
        let ask = v.request("signals first").unwrap().to_string();
        for secret in ["private", "secret", "Denied", "https:"] {
            assert!(!ask.contains(secret));
        }
        let good = json!({"blocks":["signals","change"],"focus":[v.ids[2].0,v.ids[1].0],"density":"compact"});
        v.apply(&good.to_string(), &mut board).unwrap();
        assert_eq!(board.visible(), [2, 1]);
        assert!(board.compact());
        let old = board.revision();
        for bad in [
            good.to_string(),
            "{}".into(),
            "[]".into(),
            " ".repeat(513),
            r#"{"blocks":["handoff"],"density":"compact","density":"regular","focus":[]}"#.into(),
        ] {
            assert!(Vocabulary::new(&board).apply(&bad, &mut board).is_err());
        }
        for (k, value) in [
            ("blocks", json!([])),
            ("blocks", json!(["change", "change"])),
            ("blocks", json!(["https://docs.rs"])),
            ("focus", json!(["unauthorized"])),
            ("grant", json!(true)),
            ("action", json!("execute")),
            ("receipt", json!("verified")),
            ("density", json!("admin")),
        ] {
            let mut bad = json!({"blocks":["signals"],"focus":[],"density":"compact"});
            bad[k] = value;
            assert!(Vocabulary::new(&board)
                .apply(&bad.to_string(), &mut board)
                .is_err());
        }
        assert_eq!(board.revision(), old);
        let pending = Vocabulary::new(&board);
        board.undo();
        assert_eq!(pending.apply(&good.to_string(), &mut board), Err(STALE));
        assert_eq!(board.visible(), [0, 1, 2, 3]);
    }
    #[test]
    fn timeout_and_cancel_keep_view() {
        let mut b = board();
        for cancel in [false, true] {
            let (tx, rx) = mpsc::channel();
            let mut slot = Some(Pending {
                rx,
                vocab: Vocabulary::new(&b),
                start: Instant::now() - TIMEOUT,
            });
            if cancel {
                slot.take();
            }
            assert_eq!(
                Pending::poll(&mut slot, &mut b),
                if cancel {
                    None
                } else {
                    Some(Err("Layout timed out"))
                }
            );
            assert!(tx.send(Ok(String::new())).is_err());
            assert_eq!(b.revision(), 0);
        }
    }
    #[test]
    #[ignore = "requires the explicitly opted-in, offline loopback model"]
    fn local_model() {
        let mut board = board();
        let mut slot = Some(
            Pending::start(
                &board,
                "Show only signals followed by change. Use empty focus and compact density.",
            )
            .unwrap(),
        );
        loop {
            if let Some(r) = Pending::poll(&mut slot, &mut board) {
                r.unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(board.visible(), [2, 1]);
        assert!(board.compact());
    }
}

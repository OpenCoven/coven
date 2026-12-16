//! Assemble evidence on the same authenticated peer as the selected reply.
//! All other reads are optional and may only narrow what we can show.
use super::{clean, Execution, Problem, Reply, Target};
use coven_client::HealthCapabilities;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Handoff,
    Change,
    Signals,
    Sources,
}
use Section::*;

impl Section {
    pub const ALL: [Self; 4] = [Handoff, Change, Signals, Sources];
    pub fn name(self) -> &'static str {
        match self {
            Handoff => "Handoff",
            Change => "Change",
            Signals => "Signals",
            Sources => "Sources",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Observed,
    Review,
    Excluded,
    Unknown,
    Denied,
    Stale,
    Unavailable,
}
impl Status {
    pub fn unresolved(self) -> bool {
        !matches!(self, Self::Observed | Self::Excluded)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Observed => "Observed",
            Self::Review => "Review",
            Self::Excluded => "Excluded",
            Self::Unknown => "Unknown",
            Self::Denied => "Denied",
            Self::Stale => "Stale",
            Self::Unavailable => "Unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub key: String,
    pub section: Section,
    pub title: &'static str,
    pub status: Status,
    pub detail: String,
}
impl Record {
    fn new(
        section: Section,
        key: impl Into<String>,
        title: &'static str,
        status: Status,
        detail: impl AsRef<str>,
    ) -> Self {
        let mut detail = clean(detail.as_ref());
        if let Some((index, _)) = detail.char_indices().nth(8192) {
            detail.truncate(index);
            detail.push_str("… [truncated]");
        }
        Self {
            section,
            key: key.into(),
            title,
            status,
            detail,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub target: Target,
    pub reply: Reply,
    pub records: Vec<Record>,
}

fn segment(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn handoff(target: &Target, speaker: &str, row: &Value) -> Option<Vec<Record>> {
    let generation = row["generation"].as_i64().filter(|n| *n > 0)?;
    let cursor = row["event_cursor"].as_i64().filter(|n| *n >= 0)?;
    let packet: Value = serde_json::from_str(row["packet_json"].as_str()?).ok()?;
    if row["session_id"] != target.scope.session
        || packet["schema"] != "coven.handoff.v1"
        || packet["meta"]["sessionId"] != target.scope.session
        || packet["from"]["harness"] != target.scope.harness
    {
        return None;
    }
    let destination = packet["to"]["harness"].as_str().filter(|s| segment(s))?;
    let context = packet["currentState"]["loadedContextSummary"].as_str()?;
    let state = row["state"].as_str()?;
    let prefix = format!("handoff/{generation}/{cursor}");
    let status = if cursor < target.seq || packet["verification"]["stale"] == true {
        Status::Stale
    } else {
        Status::Review
    };
    Some(vec![
        Record::new(Handoff,format!("{prefix}/identity"),"Identity",Status::Observed,
            format!("{speaker} · {} → {destination}\nSource binding only. Destination identity needs its own check.",target.scope.harness)),
        Record::new(Handoff,format!("{prefix}/context"),"Context",status,
            format!("Untrusted proposal · {state} · generation {generation} · cursor {cursor}\n“{context}”")),
        Record::new(Handoff,format!("{prefix}/access"),"Write access",Status::Excluded,
            "No grants transfer. Inspection does not claim, acknowledge or import the offer."),
    ])
}

fn receipt(id: &str, session: &str, value: &Value) -> Option<Record> {
    if value["id"] != id || value["sessionId"] != session {
        return None;
    }
    let revision = value["provenanceHighWater"].as_i64().filter(|n| *n >= 0)?;
    let (status, detail) = match value["state"].as_str()? {
        "recorded" => {
            let sha = value["commit"].as_str().filter(|s| {
                matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
            })?;
            (Status::Observed, format!("Git commit {sha}"))
        }
        "stale" => (
            Status::Stale,
            "Receipt no longer matches this revision".into(),
        ),
        "failed" => (Status::Unknown, "Materialization failed".into()),
        "missing" => (Status::Unknown, "Missing write receipt".into()),
        _ => return None,
    };
    Some(Record::new(
        Change,
        format!("afs/{id}/receipt"),
        "Write receipt",
        status,
        format!("{id} · revision {revision}\n{detail}"),
    ))
}

fn encode_path(path: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            write!(out, "%{b:02X}").expect("write to String");
        }
    }
    out
}

type Read<'a> = dyn FnMut(&str) -> Result<Value, Problem> + 'a;

fn changes(
    id: &str,
    session: &str,
    supports_receipt: bool,
    get: &mut Read<'_>,
) -> Result<Vec<Record>, Problem> {
    let route = format!("/api/v1/afs/sessions/{id}");
    let receipt_path = format!("{route}/receipt?sessionId={session}");
    let before = if supports_receipt {
        Some(get(&receipt_path)?)
    } else {
        None
    };
    let diff = get(&format!("{route}/diff"))?;
    let entries = diff["changes"].as_array().ok_or(Problem::Unavailable)?;
    let mut records = vec![];
    for entry in entries.iter().take(4) {
        let path = entry["path"]
            .as_str()
            .filter(|p| p.starts_with('/') && p.len() < 1024)
            .ok_or(Problem::Stale)?;
        let file = get(&format!("{route}/diff?path={}", encode_path(path)))?;
        if file["path"] != path {
            return Err(Problem::Stale);
        }
        let patch = if file["binary"] == true {
            "[binary]"
        } else {
            file["patch"].as_str().ok_or(Problem::Unavailable)?
        };
        let suffix = if file["truncated"] == true {
            "\n[truncated]"
        } else {
            ""
        };
        records.push(Record::new(
            Change,
            format!("afs/{id}/diff/{path}"),
            "Diff",
            if entry["attribution"] == "recorded" {
                Status::Observed
            } else {
                Status::Unknown
            },
            format!("{id} · {path}\n{patch}{suffix}"),
        ));
    }
    if entries.len() > 4 || diff["truncated"] == true {
        records.push(Record::new(
            Change,
            format!("afs/{id}/more"),
            "More changes",
            Status::Review,
            "Partial view · at most four files per delta",
        ));
    }
    let bound = get(&route)?;
    if bound["id"] != id || bound["binding"]["sessionId"] != session {
        return Err(Problem::Stale);
    }
    let row = if let Some(before) = before {
        let after = get(&receipt_path)?;
        if before != after {
            return Err(Problem::Stale);
        }
        receipt(id, session, &after).ok_or(Problem::Stale)?
    } else {
        Record::new(
            Change,
            format!("afs/{id}/receipt"),
            "Write receipt",
            Status::Unavailable,
            "Older daemon · write unverified",
        )
    };
    records.push(row);
    Ok(records)
}

fn decision(audit: &Value, familiar: &str, proposal: &str) -> Option<Record> {
    if audit["familiarId"] != familiar || audit["ok"] != true {
        return None;
    }
    let row = audit["records"]
        .as_array()?
        .iter()
        .find(|r| r["proposalId"] == proposal)?;
    let (status, verdict) = match row["eventType"].as_str()? {
        "proposal_approved" => (Status::Observed, "Approved"),
        "proposal_rejected" | "proposal_vetoed" => (Status::Denied, "Denied"),
        _ => return None,
    };
    let time = row["recordedAt"].as_str()?;
    Some(Record::new(Change,format!("ward/{proposal}"),"Decision",status,format!("{verdict} · Ward proposal {proposal}\n{time}\nProposal only. No session or AgentFS link established.")))
}

impl Snapshot {
    pub(crate) fn load(
        target: &Target,
        reply: Reply,
        caps: &HealthCapabilities,
        author: &Value,
        proposal: Option<&str>,
        get: &mut Read<'_>,
    ) -> Self {
        let session = &target.scope.session;
        let mut records = vec![];
        let offer = if caps.session_handoff && segment(session) {
            get(&format!("/api/v1/sessions/{session}/handoffs?latest=true"))
                .ok()
                .and_then(|answer| handoff(target, &reply.speaker, &answer["handoffs"][0]))
        } else {
            None
        };
        if let Some(rows) = offer {
            records.extend(rows)
        } else {
            records.push(Record::new(
                Handoff,
                "handoff",
                "Handoff",
                Status::Unavailable,
                "No matching offer available. No grants transfer.",
            ));
        }
        if caps.afs && segment(session) {
            if let Ok(answer) = get("/api/v1/afs/sessions") {
                let matching = answer["sessions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|s| s["binding"]["sessionId"] == *session);
                for (i, delta) in matching.enumerate() {
                    if i >= 2 {
                        records.push(Record::new(
                            Change,
                            "more",
                            "More deltas",
                            Status::Review,
                            "Partial view · two bound deltas shown",
                        ));
                        break;
                    }
                    let Some(id) = delta["id"]
                        .as_str()
                        .filter(|s| s.starts_with("afs-") && segment(s))
                    else {
                        continue;
                    };
                    match changes(id, session, caps.afs_commit_receipt, get) {
                        Ok(rows) => records.extend(rows),
                        Err(problem) => records.push(Record::new(
                            Change,
                            format!("afs/{id}"),
                            "Change",
                            if problem == Problem::Stale {
                                Status::Stale
                            } else {
                                Status::Unavailable
                            },
                            problem.description(),
                        )),
                    }
                }
            }
        }
        if !records.iter().any(|r| r.section == Change) {
            records.push(Record::new(
                Change,
                "diff",
                "Diff",
                Status::Unavailable,
                "No session-bound patch available.",
            ));
            records.push(Record::new(
                Change,
                "receipt",
                "Write receipt",
                Status::Unknown,
                "Missing write receipt. Execution unknown.",
            ));
        }
        // A matching familiar alone is insufficient. Only an explicitly
        // selected proposal may appear, and always in its own scope.
        let review = proposal.filter(|p| segment(p)).and_then(|id| {
            let familiar = author["familiarId"].as_str().filter(|s| segment(s))?;
            let audit = get(&format!("/api/v1/familiars/{familiar}/audit?limit=100")).ok()?;
            decision(&audit, familiar, id)
        });
        records.push(review.unwrap_or_else(|| {
            Record::new(
                Change,
                "decision",
                "Decision",
                Status::Unknown,
                "No linked approval. Use /decision <proposal-id> for a separate Ward review.",
            )
        }));
        records.push(Record::new(
            Signals,
            "reply",
            "Reply",
            Status::Observed,
            format!(
                "{} · {} · {}\n{}",
                reply.speaker, reply.source, reply.at, reply.text
            ),
        ));
        records.push(Record::new(
            Signals,
            "signin",
            "Sign-in",
            Status::Unknown,
            "A launch cannot establish an authenticated principal.",
        ));
        records.push(Record::new(
            Signals,
            "permission",
            "Permission",
            Status::Unknown,
            "No matching permission record.",
        ));
        let (status, detail) = match &reply.execution {
            Execution::NoClaim => (Status::Observed, "No action claimed".into()),
            Execution::Completed(id) => (
                Status::Observed,
                format!("Completed · session only\nExit {id}"),
            ),
            Execution::Unknown(reason) => (Status::Unknown, reason.clone()),
        };
        records.push(Record::new(
            Signals,
            "execution",
            "Execution",
            status,
            detail,
        ));
        records.push(Record::new(
            Sources,
            "source",
            "Daemon event",
            Status::Observed,
            format!(
                "Session {session}\nReply {} · seq {}\n{}",
                target.event, target.seq, reply.at
            ),
        ));
        Self {
            target: target.clone(),
            reply,
            records,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn offers_are_proposals_scoped_to_a_cursor() {
        let target = crate::tests::target();
        let packet = json!({"schema":"coven.handoff.v1","meta":{"sessionId":"s"},"from":{"harness":"codex"},"to":{"harness":"claude"},"currentState":{"loadedContextSummary":"draft"},"grants":"sensitive"});
        let mut row = json!({"session_id":"s","generation":2,"event_cursor":3,"state":"offered","packet_json":packet.to_string()});
        let records = handoff(&target, "nova", &row).unwrap();
        assert_eq!(records[1].status, Status::Review);
        assert_eq!(records[2].status, Status::Excluded);
        assert!(!format!("{records:?}").contains("sensitive"));
        row["event_cursor"] = json!(1);
        assert_eq!(
            handoff(&target, "nova", &row).unwrap()[1].status,
            Status::Stale
        );
        row["packet_json"] = json!(packet.to_string().replace("\"s\"", "\"other\""));
        assert!(handoff(&target, "nova", &row).is_none());
    }
    #[test]
    fn a_ward_decision_requires_the_exact_proposal() {
        let answer = json!({"ok":true,"familiarId":"nova","records":[{"eventType":"proposal_rejected","recordedAt":"now","proposalId":"a"}]});
        assert!(decision(&answer, "nova", "b").is_none());
        assert!(decision(&answer, "other", "a").is_none());
        assert_eq!(
            decision(&answer, "nova", "a").unwrap().status,
            Status::Denied
        );
    }
    #[test]
    fn changes_recheck_revision_and_binding() {
        for (changed, wrong_session) in [(false, false), (true, false), (false, true)] {
            let mut reads = 0;
            let result = changes("afs-id", "s", true, &mut |path| {
                if path.contains("/receipt?") {
                    reads += 1;
                    return Ok(
                        json!({"id":"afs-id","sessionId":"s","state":"recorded","provenanceHighWater":if changed{reads}else{1},"commit":"a".repeat(40)}),
                    );
                }
                if path.ends_with("/diff") {
                    return Ok(json!({"changes":[{"path":"/a b","attribution":"recorded"}]}));
                }
                if path.ends_with("diff?path=%2Fa%20b") {
                    return Ok(json!({"path":"/a b","patch":"-old\n+new"}));
                }
                Ok(
                    json!({"id":"afs-id","binding":{"sessionId":if wrong_session{"other"}else{"s"}}}),
                )
            });
            if changed || wrong_session {
                assert_eq!(result, Err(Problem::Stale))
            } else {
                let rows = result.unwrap();
                assert!(rows[0].detail.contains("+new"));
                assert!(rows[1].detail.contains("Git commit"));
            }
        }
    }
}

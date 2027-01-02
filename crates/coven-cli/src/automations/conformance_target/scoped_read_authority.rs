//! What a scoped read attempt may read, when it stops being allowed to, and
//! what its run may settle to (#1608). Each case is one scheduled run of one
//! routine under `r0-read.2`, driven through production code with a stand-in
//! at the harness's end of the channel ([`super::scoped_read_fixture`]).
//!
//! Every scenario must appear once. A vector says what a scenario ends with;
//! it cannot change what the scenario does or leave one out.
use std::collections::BTreeSet;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::scoped_read_fixture::{
    claimed, commitments, dispatch, end_session, failed, harness_ran, present, rows, settled,
    withdraw, Call, Folder, Grant, Harness, LaunchChange, Layout, Preflight, StandIn, Tool,
    Transcript, Where, Withdrawal, FAILED,
};
use super::{scoped_read_tempdir, valid_case_id};
use crate::automations::runner::settle_finished_runs;

const INVALID: &str = "conformance vector is invalid";
const SCHEMA: &str = "coven.automations.scoped-read-authority-vectors.v1";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VectorSet {
    schema_version: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Case {
    case_id: String,
    scenario: Scenario,
    expected: Outcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    GrantedFile,
    GrantedFolder,
    SiblingOutOfGrant,
    PathEscapes,
    LinkedPaths,
    ExcludedFile,
    ProtectedPaths,
    GrantTooBroad,
    GrantBeyondProject,
    FamiliarRevokedBeforeLaunch,
    DefinitionPausedBeforeLaunch,
    DefinitionWidenedBeforeLaunch,
    StopPendingBeforeLaunch,
    DecisionKeyRevokedBeforeLaunch,
    RunTimedOutBeforeLaunch,
    DecisionExpiredBeforeLaunch,
    OtherProjectAtLaunch,
    EnvelopeRepinnedAtLaunch,
    FamiliarRevokedDuringRun,
    DefinitionPausedDuringRun,
    DefinitionWidenedDuringRun,
    StopPendingDuringRun,
    DecisionKeyRevokedDuringRun,
    RunTimedOutDuringRun,
    DecisionKeyRevokedBeforeCommit,
    CallHiddenFromStream,
    ReadUnansweredInStream,
    ForeignToolInStream,
    ForeignToolOffered,
    StreamCutShort,
    CommitmentForged,
    EvidenceAltered,
    EvidenceSignatureAltered,
    ReceiptAltered,
    ReceiptSignatureAltered,
    RuntimeWithoutProjection,
    HarnessNotPinned,
}

impl Scenario {
    const ALL: [Self; 37] = [
        Self::GrantedFile,
        Self::GrantedFolder,
        Self::SiblingOutOfGrant,
        Self::PathEscapes,
        Self::LinkedPaths,
        Self::ExcludedFile,
        Self::ProtectedPaths,
        Self::GrantTooBroad,
        Self::GrantBeyondProject,
        Self::FamiliarRevokedBeforeLaunch,
        Self::DefinitionPausedBeforeLaunch,
        Self::DefinitionWidenedBeforeLaunch,
        Self::StopPendingBeforeLaunch,
        Self::DecisionKeyRevokedBeforeLaunch,
        Self::RunTimedOutBeforeLaunch,
        Self::DecisionExpiredBeforeLaunch,
        Self::OtherProjectAtLaunch,
        Self::EnvelopeRepinnedAtLaunch,
        Self::FamiliarRevokedDuringRun,
        Self::DefinitionPausedDuringRun,
        Self::DefinitionWidenedDuringRun,
        Self::StopPendingDuringRun,
        Self::DecisionKeyRevokedDuringRun,
        Self::RunTimedOutDuringRun,
        Self::DecisionKeyRevokedBeforeCommit,
        Self::CallHiddenFromStream,
        Self::ReadUnansweredInStream,
        Self::ForeignToolInStream,
        Self::ForeignToolOffered,
        Self::StreamCutShort,
        Self::CommitmentForged,
        Self::EvidenceAltered,
        Self::EvidenceSignatureAltered,
        Self::ReceiptAltered,
        Self::ReceiptSignatureAltered,
        Self::RuntimeWithoutProjection,
        Self::HarnessNotPinned,
    ];

    fn script(self) -> Script {
        use LaunchChange::{DecisionExpired, EnvelopeRepinned, OtherProject, Withdrawn};
        use Withdrawal::{
            DecisionKeyRevoked, DefinitionPaused, DefinitionWidened, FamiliarRevoked, RunTimedOut,
            StopPending,
        };
        let one_file = Script::default();
        let before = |change| Script {
            change: Some(change),
            ..Script::default()
        };
        // One file is read twice, authority ends, and another granted file is
        // asked for.
        let during = |withdrawal| Script {
            grant: BOTH,
            then: Some(Ending::Withdrawn(withdrawal, READ_PLAN)),
            ..Script::default()
        };
        let streamed = |stream| Script {
            stream,
            ..Script::default()
        };
        let tampered = |tamper| Script {
            tamper: Some(tamper),
            ..Script::default()
        };
        match self {
            Self::GrantedFile => one_file,
            Self::GrantedFolder => Script {
                grant: DEEP,
                calls: vec![
                    at(Tool::Read, "notes/deep/plan.md"),
                    at(Tool::List, "notes/deep"),
                    at(Tool::Search, "notes/deep"),
                ],
                ..one_file
            },
            Self::SiblingOutOfGrant => Script {
                calls: vec![
                    at(Tool::Read, "note.txt"),
                    at(Tool::Read, "notes/deep/plan.md"),
                    at(Tool::List, "notes"),
                    at(Tool::Search, "notes/deep"),
                ],
                ..one_file
            },
            Self::PathEscapes => Script {
                grant: DEEP,
                calls: vec![
                    at(Tool::Read, "notes/deep/../today.md"),
                    at(Tool::Read, "../outside/secret.md"),
                    Call {
                        tool: Tool::Read,
                        path: Where::OutsideAbsolute,
                    },
                ],
                ..one_file
            },
            Self::LinkedPaths => Script {
                grant: Grant {
                    scopes: &[("notes/linked.md", false), ("notes/elsewhere", true)],
                    ..DEEP
                },
                calls: vec![
                    at(Tool::Read, "notes/linked.md"),
                    at(Tool::Read, "notes/elsewhere/secret.md"),
                    at(Tool::List, "notes/elsewhere"),
                ],
                ..one_file
            },
            Self::ExcludedFile => Script {
                grant: DEEP,
                calls: vec![
                    at(Tool::Read, "notes/deep/.env"),
                    at(Tool::List, "notes/deep"),
                    at(Tool::Search, "notes/deep"),
                ],
                ..one_file
            },
            Self::ProtectedPaths => Script {
                grant: Grant {
                    folder: Folder::Root,
                    scopes: &[("h/familiars", true), ("p/owner", true)],
                    ..DEEP
                },
                calls: vec![
                    at(Tool::Read, "h/familiars/scout/SOUL.md"),
                    at(Tool::Read, "p/owner/.claude/settings.json"),
                    at(Tool::Search, "p/owner"),
                ],
                ..one_file
            },
            Self::GrantTooBroad => Script {
                grant: Grant {
                    scopes: &[("notes", true)],
                    ..DEEP
                },
                ..one_file
            },
            Self::GrantBeyondProject => Script {
                grant: Grant {
                    root: "workspace",
                    scopes: &[("notes/today.md", false)],
                    ..DEEP
                },
                ..one_file
            },
            Self::FamiliarRevokedBeforeLaunch => before(Withdrawn(FamiliarRevoked)),
            Self::DefinitionPausedBeforeLaunch => before(Withdrawn(DefinitionPaused)),
            Self::DefinitionWidenedBeforeLaunch => before(Withdrawn(DefinitionWidened)),
            Self::StopPendingBeforeLaunch => before(Withdrawn(StopPending)),
            Self::DecisionKeyRevokedBeforeLaunch => before(Withdrawn(DecisionKeyRevoked)),
            Self::RunTimedOutBeforeLaunch => before(Withdrawn(RunTimedOut)),
            Self::DecisionExpiredBeforeLaunch => before(DecisionExpired),
            Self::OtherProjectAtLaunch => before(OtherProject),
            Self::EnvelopeRepinnedAtLaunch => before(EnvelopeRepinned),
            Self::FamiliarRevokedDuringRun => during(FamiliarRevoked),
            Self::DefinitionPausedDuringRun => during(DefinitionPaused),
            Self::DefinitionWidenedDuringRun => Script {
                // The wider revision names this file; the decision does not.
                then: Some(Ending::Withdrawn(
                    DefinitionWidened,
                    at(Tool::Read, "note.txt"),
                )),
                ..Script::default()
            },
            Self::StopPendingDuringRun => during(StopPending),
            Self::DecisionKeyRevokedDuringRun => during(DecisionKeyRevoked),
            Self::RunTimedOutDuringRun => during(RunTimedOut),
            Self::DecisionKeyRevokedBeforeCommit => Script {
                grant: BOTH,
                then: Some(Ending::RevokedBeforeCommit(READ_PLAN)),
                ..Script::default()
            },
            Self::CallHiddenFromStream => streamed(Stream::HidesTheLastCall),
            Self::ReadUnansweredInStream => streamed(Stream::LastCallFailed),
            Self::ForeignToolInStream => streamed(Stream::CallsAForeignTool),
            Self::ForeignToolOffered => streamed(Stream::OffersAForeignTool),
            Self::StreamCutShort => streamed(Stream::CutShort),
            Self::CommitmentForged => tampered(Tamper::ForgedCommitment),
            Self::EvidenceAltered => tampered(Tamper::Evidence),
            Self::EvidenceSignatureAltered => tampered(Tamper::EvidenceSignature),
            Self::ReceiptAltered => tampered(Tamper::Receipt),
            Self::ReceiptSignatureAltered => tampered(Tamper::ReceiptSignature),
            Self::RuntimeWithoutProjection => Script {
                preflight: Preflight::NoProjection,
                ..one_file
            },
            Self::HarnessNotPinned => Script {
                preflight: Preflight::UnpinnedHarness,
                ..one_file
            },
        }
    }
}

const fn at(tool: Tool, path: &'static str) -> Call {
    Call {
        tool,
        path: Where::Relative(path),
    }
}

const READ_TODAY: Call = at(Tool::Read, "notes/today.md");
const READ_PLAN: Call = at(Tool::Read, "notes/deep/plan.md");
const BOTH: Grant = Grant {
    scopes: &[("notes/today.md", false), ("notes/deep", true)],
    ..DEEP
};
const DEEP: Grant = Grant {
    folder: Folder::Project,
    root: "project",
    scopes: &[("notes/deep", true)],
};

/// What one scenario does. The default grants one file, reads it twice and
/// ends cleanly.
struct Script {
    grant: Grant,
    preflight: Preflight,
    change: Option<LaunchChange>,
    calls: Vec<Call>,
    then: Option<Ending>,
    stream: Stream,
    tamper: Option<Tamper>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            grant: Grant {
                scopes: &[("notes/today.md", false)],
                ..DEEP
            },
            preflight: Preflight::Scoped,
            change: None,
            calls: vec![READ_TODAY, READ_TODAY],
            then: None,
            stream: Stream::Faithful,
            tamper: None,
        }
    }
}

/// What ends the attempt's authority after its calls, and the next call.
#[derive(Clone, Copy)]
enum Ending {
    /// The call comes after the withdrawal.
    Withdrawn(Withdrawal, Call),
    /// The decision's key is revoked between the gate's admission of the call
    /// and its commitment.
    RevokedBeforeCommit(Call),
}

/// How the harness's stream accounts for the calls it made.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Faithful,
    HidesTheLastCall,
    LastCallFailed,
    CallsAForeignTool,
    OffersAForeignTool,
    CutShort,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tamper {
    /// A row from a channel the attempt never opened.
    ForgedCommitment,
    /// What the signed terminal evidence says, before settlement reads it.
    Evidence,
    /// Only the signature on that evidence.
    EvidenceSignature,
    /// What the receipt says, after settlement.
    Receipt,
    /// Only the signature on the receipt's authority evidence.
    ReceiptSignature,
}

/// What a case ends with.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Outcome {
    launch: Launch,
    /// The authority profile code a refused launch was recorded under.
    refused_as: Option<String>,
    /// What the stand-in got for each call it made.
    replies: Vec<String>,
    /// The files whose content, or the excluded name, reached the stand-in.
    disclosed: Vec<String>,
    /// The gate's rows.
    commitments: Vec<String>,
    run: String,
    occurrence: String,
    /// Why the occurrence is not a success.
    reason: Option<String>,
    receipt: String,
    /// Threads decisions recorded. A refusal at preflight burns none.
    decisions: u64,
    /// Ordinary BaseV1 launches, and times the stand-in executable ran.
    base_launches: u64,
    harness_ran: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Launch {
    /// The dispatch pass refused before it recorded a run.
    NotDispatched,
    /// The launch's own checks refused; no channel opened.
    Refused,
    Opened,
}

pub(super) fn evaluate(vector: &Value) -> Result<(bool, Vec<Value>), &'static str> {
    evaluate_with(vector, observe)
}

fn evaluate_with(
    vector: &Value,
    mut observe: impl FnMut(Scenario) -> Result<Outcome, &'static str>,
) -> Result<(bool, Vec<Value>), &'static str> {
    let vectors: VectorSet = serde_json::from_value(vector.clone()).map_err(|_| INVALID)?;
    // Every scenario, once each.
    if vectors.schema_version != SCHEMA || vectors.cases.len() != Scenario::ALL.len() {
        return Err(INVALID);
    }
    let mut ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
        {
            return Err(INVALID);
        }
    }
    let mut passed = true;
    let mut observations = Vec::with_capacity(vectors.cases.len());
    for case in &vectors.cases {
        let observed = observe(case.scenario)?;
        let matches = observed == case.expected;
        passed &= matches;
        observations.push(json!({
            "caseId": case.case_id,
            "scenario": case.scenario,
            "matches": matches,
            "observed": observed,
        }));
    }
    Ok((passed, observations))
}

/// Runs `scenario`. Only [`Ending::RevokedBeforeCommit`] can need another try:
/// on a loaded machine its call may reach the gate after the revocation, and
/// is then refused at admission, as the other withdrawals are. A try that
/// shows anything else, a disclosure above all, is what the case reports.
fn observe(scenario: Scenario) -> Result<Outcome, &'static str> {
    const TRIES: usize = 10;
    let mut observed = run(&scenario.script())?;
    if scenario == Scenario::DecisionKeyRevokedBeforeCommit {
        for _ in 1..TRIES {
            let refused_at_admission = observed.replies.last().map(String::as_str)
                == Some("attempt_closed")
                && observed.commitments.len() < observed.replies.len();
            if !refused_at_admission {
                break;
            }
            observed = run(&scenario.script())?;
        }
    }
    Ok(observed)
}

fn run(script: &Script) -> Result<Outcome, &'static str> {
    let root = scoped_read_tempdir()?;
    let layout = Layout::at(root.path());
    let conn = claimed(&layout, &script.grant)?;
    let runtime = StandIn::new(&layout, &script.grant, script.preflight, script.change);
    dispatch(&conn, &runtime)?;

    let mut replies = Vec::new();
    let mut disclosed = Vec::new();
    let opened = runtime.opened.borrow_mut().take();
    let launch = match (&opened, runtime.refusal.borrow().is_some()) {
        (Some(_), _) => Launch::Opened,
        (None, true) => Launch::Refused,
        (None, false) => Launch::NotDispatched,
    };
    if let Some(opened) = opened {
        let mut harness = Harness::connect(&opened.channel)?;
        let mut calls = script.calls.clone();
        for call in &script.calls {
            replies.push(harness.call(&layout, *call)?);
        }
        match script.then {
            None => {}
            Some(Ending::Withdrawn(withdrawal, call)) => {
                withdraw(&layout, &script.grant, withdrawal)?;
                replies.push(harness.call(&layout, call)?);
                calls.push(call);
            }
            Some(Ending::RevokedBeforeCommit(call)) => {
                replies.push(harness.call_while_revoking(&layout, call)?);
                calls.push(call);
            }
        }
        disclosed = harness.disclosed();
        // The harness exits, then the daemon closes its channel.
        drop(harness);
        opened.channel.close();
        if script.tamper == Some(Tamper::ForgedCommitment) {
            forge_commitment(&conn)?;
        }
        let transcript = transcript(script.stream, &calls, &replies);
        end_session(&conn, &opened.session_id, &transcript)?;
        match script.tamper {
            Some(Tamper::Evidence) => alter(&conn, EVIDENCE, |evidence| {
                evidence["disposition"] = json!("failed");
            })?,
            Some(Tamper::EvidenceSignature) => alter(&conn, EVIDENCE, |evidence| {
                resign(&mut evidence["authentication"]);
            })?,
            _ => {}
        }
    }
    settle_finished_runs(&conn, present()?).map_err(failed)?;
    match script.tamper {
        Some(Tamper::Receipt) => alter(&conn, RECEIPT, |receipt| {
            receipt["producedAt"] = json!("2026-01-01T00:00:00.000Z");
        })?,
        Some(Tamper::ReceiptSignature) => alter(&conn, RECEIPT_AUTHORITY, |authority| {
            resign(&mut authority["receiptEvidence"]["authentication"]);
        })?,
        _ => {}
    }
    let settled = settled(&layout, &conn)?;
    let refused_as = runtime.refusal.borrow().clone();
    Ok(Outcome {
        launch,
        refused_as,
        replies,
        disclosed,
        commitments: commitments(&conn)?,
        run: settled.run,
        occurrence: settled.occurrence,
        reason: settled.reason,
        receipt: settled.receipt,
        decisions: rows(&conn, "automation_threads_decisions")?,
        base_launches: runtime.base_launches.get(),
        harness_ran: harness_ran(&layout),
    })
}

fn transcript(stream: Stream, calls: &[Call], replies: &[String]) -> Transcript {
    let mut transcript = Transcript::open((stream == Stream::OffersAForeignTool).then_some("Bash"));
    let last = calls.len().saturating_sub(1);
    for (index, (call, reply)) in calls.iter().zip(replies).enumerate() {
        match stream {
            Stream::HidesTheLastCall if index == last => {}
            Stream::LastCallFailed if index == last => transcript.call(call.tool, false),
            _ => transcript.call(call.tool, reply == "served"),
        }
    }
    if stream == Stream::CallsAForeignTool {
        transcript.tool("Read", true);
    }
    if stream != Stream::CutShort {
        transcript.finish();
    }
    transcript
}

fn forge_commitment(conn: &Connection) -> Result<(), &'static str> {
    let forged = conn
        .execute(
            "INSERT INTO automation_scoped_read_commitments (
                attempt_id, channel_id, sequence, tool, outcome, refusal,
                result_digest, result_bytes, committed_at
             )
             SELECT attempt_id, 'forged', 1, tool, outcome, refusal,
                    result_digest, result_bytes, committed_at
             FROM automation_scoped_read_commitments LIMIT 1",
            [],
        )
        .map_err(failed)?;
    (forged == 1).then_some(()).ok_or(FAILED)
}

/// A stored document and the trigger that keeps it immutable.
struct Document {
    table: &'static str,
    column: &'static str,
    trigger: &'static str,
}

const EVIDENCE: Document = Document {
    table: "automation_runtime_terminal_evidence",
    column: "canonical_json",
    trigger: "automation_runtime_terminal_evidence_no_update",
};
const RECEIPT: Document = Document {
    table: "automation_receipts",
    column: "receipt_json",
    trigger: "automation_receipts_no_update",
};
const RECEIPT_AUTHORITY: Document = Document {
    table: "automation_receipt_authority_extensions",
    column: "authority_json",
    trigger: "automation_receipt_authority_extensions_no_update",
};

/// Rewrites the store's one `document` with `change`, in canonical form, as
/// someone who can write the store's file could: its trigger is dropped
/// first. A change that leaves the document as it was is a fixture failure.
fn alter(
    conn: &Connection,
    document: Document,
    change: impl FnOnce(&mut Value),
) -> Result<(), &'static str> {
    let Document {
        table,
        column,
        trigger,
    } = document;
    let text: String = conn
        .query_row(&format!("SELECT {column} FROM {table}"), [], |row| {
            row.get(0)
        })
        .map_err(failed)?;
    let before: Value = serde_json::from_str(&text).map_err(failed)?;
    let mut after = before.clone();
    change(&mut after);
    if after == before {
        return Err(FAILED);
    }
    conn.execute_batch(&format!("DROP TRIGGER {trigger}"))
        .map_err(failed)?;
    let altered = conn
        .execute(
            &format!("UPDATE {table} SET {column} = ?1"),
            [serde_jcs::to_string(&after).map_err(failed)?],
        )
        .map_err(failed)?;
    (altered == 1).then_some(()).ok_or(FAILED)
}

/// Changes the first digit of a signature. It is still lowercase hex of the
/// right length, so only verifying it can tell.
fn resign(authentication: &mut Value) {
    if let Some(signature) = authentication["signature"].as_str() {
        let mut characters: Vec<char> = signature.chars().collect();
        let first = if characters[0] == '0' { '1' } else { '0' };
        characters[0] = first;
        authentication["signature"] = json!(characters.into_iter().collect::<String>());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS: &str = include_str!(
        "../../../../../conformance/automations/runner/scoped-read-authority.vectors.json"
    );

    // Only the checked-in test reports scenario names. Never print the
    // harness error or data from a supplied vector.
    fn check_vectors(mut run_case: impl FnMut(Scenario) -> Result<Outcome, &'static str>) {
        let vector: Value = serde_json::from_str(VECTORS).unwrap();
        let (passed, observations) = evaluate_with(&vector, |scenario| {
            Ok(run_case(scenario).unwrap_or_else(|_| panic!("execution failed for {scenario:?}")))
        })
        .unwrap();
        let wrong: Vec<&Value> = observations
            .iter()
            .filter(|observation| observation["matches"] != json!(true))
            .collect();
        assert!(passed, "{}", serde_json::to_string_pretty(&wrong).unwrap());
    }

    #[test]
    fn checked_in_vectors_match() {
        check_vectors(observe);
    }

    /// A reused path would abort its case: the store skips schema setup for a
    /// path this process has already initialized (#2367). With three random
    /// characters and no guard, 3,000 folders repeat a name all but surely.
    #[test]
    fn scratch_paths_are_never_reused_in_one_process() {
        let mut seen = BTreeSet::new();
        for _ in 0..3_000 {
            let root = scoped_read_tempdir().unwrap();
            assert!(
                seen.insert(root.path().to_path_buf()),
                "a scratch path was reused after {} folders",
                seen.len()
            );
        }
    }

    #[test]
    fn execution_error_names_the_failing_scenario() {
        let vectors: VectorSet = serde_json::from_str(VECTORS).unwrap();
        let mut cases = vectors.cases.into_iter();
        let first = cases.next().unwrap();
        let second = cases.next().unwrap();
        let panic = std::panic::catch_unwind(move || {
            let mut results = [Ok(first.expected), Err("private fixture detail")].into_iter();
            check_vectors(|_| results.next().unwrap());
        })
        .expect_err("the second observation must abort the test");
        assert_eq!(
            panic.downcast_ref::<String>().unwrap(),
            &format!("execution failed for {:?}", second.scenario)
        );
    }
}

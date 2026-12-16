// Criterion 2 at the final commit for the two human approval paths
// (OpenCoven/coven#2036). The owner's approve route and the scheduler share
// `decide_threads_proposal_inner`, so the same fixture pause holds a real
// daemon between admission and the final commit.
use super::final_commit_cases::{
    arm_final_commit_pause, release_final_commit_pause, wait_for_final_commit_pause,
};
use super::*;

#[derive(Clone, Copy)]
enum HumanPath {
    Review,
    Required,
}

impl HumanPath {
    fn seed(self, home: &Path, workspace: &Path, case: &Value) -> Result<()> {
        match self {
            Self::Review => seed_reviewed_human_case(home, workspace, case),
            Self::Required => seed_human_required_case(home, workspace, case),
        }
    }

    /// The compiled approval path the seeded Ward must produce.
    fn kind(self) -> &'static str {
        match self {
            Self::Review => "human_approval",
            Self::Required => "human_approval_with_rationale",
        }
    }

    /// Fail unless the staged proposal took this path.
    fn ensure_staged(self, staged: &Value) -> Result<()> {
        let kind = &staged["scheduledProposal"]["classification"]["approval_path"]["kind"];
        anyhow::ensure!(
            kind == self.kind(),
            "{} staged on approval path {kind}",
            self.label()
        );
        Ok(())
    }

    fn label(self) -> &'static str {
        match self {
            Self::Review => "human_review",
            Self::Required => "human_required",
        }
    }
}

/// The reviewed-human seed, with the rationale-carrying gate instead.
fn seed_human_required_case(home: &Path, workspace: &Path, case: &Value) -> Result<()> {
    seed_reviewed_human_case(home, workspace, case)?;
    let path = workspace.join("ward.toml");
    let mut ward: toml::Value = toml::from_str(&fs::read_to_string(&path)?)?;
    let tiers = ward["approval_tiers"]
        .as_table_mut()
        .context("approval tiers")?;
    let mut required = tiers.remove("human_review").context("human declaration")?;
    required
        .as_table_mut()
        .context("human declaration table")?
        .insert(
            "gate".to_owned(),
            toml::Value::String("human_approval_with_rationale".to_owned()),
        );
    tiers.insert("human_required".to_owned(), required);
    fs::write(path, toml::to_string(&ward)?)?;
    Ok(())
}

/// A stricter Ward policy for a surface the proposal writes: the authority the
/// owner approved under is no longer the authority in force.
fn tighten_ward_policy(fixture: &ThreadsFixture) -> Result<()> {
    let path = fixture.workspace.join("ward.toml");
    let mut ward: toml::Value = toml::from_str(&fs::read_to_string(&path)?)?;
    let mut tightened = false;
    for surface in ward["surface"].as_array_mut().context("Ward surfaces")? {
        if surface["path"].as_str() == Some("HEARTBEAT.md") {
            surface["tier"] = toml::Value::Integer(1);
            tightened = true;
        }
    }
    anyhow::ensure!(tightened, "the seeded Ward has no HEARTBEAT.md surface");
    fs::write(path, toml::to_string(&ward)?)?;
    Ok(())
}

fn approved_evidence(fixture: &ThreadsFixture, id: &str) -> Result<(i64, i64)> {
    let conn = fixture.store()?;
    let approved: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_approved'",
        [id],
        |row| row.get(0),
    )?;
    let applied: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    Ok((approved, applied))
}

fn still_pending(fixture: &mut ThreadsFixture, id: &str) -> Result<bool> {
    let listed = fixture.request("GET", "/api/v1/threads/proposals", None)?;
    anyhow::ensure!(listed.status == 200, "proposal listing failed: {listed:?}");
    Ok(listed.body["proposals"]
        .as_array()
        .context("listed proposals")?
        .iter()
        .any(|proposal| proposal["proposalId"] == id))
}

/// Approve `id` from the owner while the daemon is held at the final commit,
/// run `while_paused` there, and always release the pause. If the request
/// never reaches the pause, the error carries the daemon's own answer.
fn approve_through_final_commit(
    fixture: &mut ThreadsFixture,
    capability: &str,
    id: &str,
    payload: Value,
    while_paused: impl FnOnce(&ThreadsFixture) -> Result<()>,
) -> Result<(u16, Value)> {
    arm_final_commit_pause(fixture, capability)?;
    let home = fixture.coven_home.clone();
    let route = format!("/api/v1/threads/proposals/{id}/approve");
    let approve = thread::spawn(move || daemon_http_request(&home, "POST", &route, Some(&payload)));
    let paused = wait_for_final_commit_pause(fixture);
    let changed = if paused.is_ok() {
        while_paused(fixture)
    } else {
        Ok(())
    };
    let released = release_final_commit_pause(fixture, capability);
    let answer = approve
        .join()
        .map_err(|_| anyhow::anyhow!("approve thread panicked"))?;
    if let Err(error) = paused {
        let answer = answer.map_or_else(
            |error| format!("{error:#}"),
            |(s, b)| format!("HTTP {s} {b}"),
        );
        return Err(error.context(format!("the approval never paused; it answered {answer}")));
    }
    changed?;
    released?;
    let (status, body) = answer?;
    Ok((status, serde_json::from_str(&body)?))
}

/// Matching authority: the approval reaches the final commit unchanged and
/// applies exactly once, with no veto window.
fn run_human_final_commit_matching(scenario: &str, path: HumanPath) -> Result<()> {
    let corpus = retired_ward_corpus()?;
    let case = retired_review_case(&corpus)?;
    run_clocked_journey(
        scenario,
        |home, workspace| path.seed(home, workspace, case),
        |fixture, capability| {
            let staged = submit_retired_case(fixture, case)?;
            let id = staged["proposalId"].as_str().context("proposal id")?;
            path.ensure_staged(&staged)?;
            anyhow::ensure!(
                staged["scheduledProposal"]["veto_deadline"].is_null(),
                "{} acquired a veto window",
                path.label()
            );
            tick_scheduler(fixture, capability)?;
            assert_corpus_bytes(fixture, case, "before")?;
            let payload = proposal_decision_payload(fixture, id, "Synthetic owner rationale")?;
            let (status, body) =
                approve_through_final_commit(fixture, capability, id, payload, |_| Ok(()))?;
            anyhow::ensure!(
                status == 200 && body["decision"] == "approved",
                "matching {} approval failed: HTTP {status} {body}",
                path.label()
            );
            assert_corpus_bytes(fixture, case, "after")?;
            anyhow::ensure!(
                approved_evidence(fixture, id)? == (1, 1),
                "matching approval did not apply exactly once"
            );
            anyhow::ensure!(
                !still_pending(fixture, id)?,
                "applied proposal remains pending"
            );
            Ok(())
        },
    )
}

/// Stale authority: the Ward policy changes while the daemon holds the
/// approval at the final commit. The daemon refuses, writes nothing, records
/// no applied evidence, and keeps the proposal pending for a fresh decision.
fn run_human_final_commit_stale(scenario: &str, path: HumanPath) -> Result<()> {
    let corpus = retired_ward_corpus()?;
    let case = retired_review_case(&corpus)?;
    run_clocked_journey(
        scenario,
        |home, workspace| path.seed(home, workspace, case),
        |fixture, capability| {
            let staged = submit_retired_case(fixture, case)?;
            let id = staged["proposalId"].as_str().context("proposal id")?;
            path.ensure_staged(&staged)?;
            tick_scheduler(fixture, capability)?;
            let payload = proposal_decision_payload(fixture, id, "Synthetic owner rationale")?;
            let (status, body) = approve_through_final_commit(
                fixture,
                capability,
                id,
                payload,
                tighten_ward_policy,
            )?;
            anyhow::ensure!(
                status == 409
                    && body["why"] == "proposal-revalidation-failed"
                    && body["terminal"] == false,
                "stale {} authority was not refused at the final commit: HTTP {status} {body}",
                path.label()
            );
            assert_corpus_bytes(fixture, case, "before")?;
            anyhow::ensure!(
                approved_evidence(fixture, id)? == (0, 0),
                "stale authority produced applied-write evidence"
            );
            let refusals: i64 = fixture.store()?.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id = ?1
                 AND event_type = 'validation_verdict' AND decision = 'proposal-revalidation-failed'",
                [id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(
                refusals == 1,
                "the refusal was not audited exactly once: {refusals}"
            );
            anyhow::ensure!(
                still_pending(fixture, id)?,
                "a refused human approval was not restored for a fresh decision"
            );
            Ok(())
        },
    )
}

#[test]
#[cfg(feature = "threads-test-clock")]
fn human_review_final_commit_applies_matching_authority() -> Result<()> {
    run_human_final_commit_matching("human-review-final-commit-matching", HumanPath::Review)
}

#[test]
#[cfg(feature = "threads-test-clock")]
fn human_review_final_commit_refuses_stale_authority() -> Result<()> {
    run_human_final_commit_stale("human-review-final-commit-stale", HumanPath::Review)
}

#[test]
#[cfg(feature = "threads-test-clock")]
fn human_required_final_commit_applies_matching_authority() -> Result<()> {
    run_human_final_commit_matching("human-required-final-commit-matching", HumanPath::Required)
}

#[test]
#[cfg(feature = "threads-test-clock")]
fn human_required_final_commit_refuses_stale_authority() -> Result<()> {
    run_human_final_commit_stale("human-required-final-commit-stale", HumanPath::Required)
}

#[test]
#[cfg(feature = "threads-test-clock")]
fn human_required_approval_without_rationale_is_refused() -> Result<()> {
    let corpus = retired_ward_corpus()?;
    let case = retired_review_case(&corpus)?;
    run_clocked_journey(
        "human-required-missing-rationale",
        |home, workspace| seed_human_required_case(home, workspace, case),
        |fixture, capability| {
            let staged = submit_retired_case(fixture, case)?;
            let id = staged["proposalId"].as_str().context("proposal id")?;
            tick_scheduler(fixture, capability)?;
            let mut payload = proposal_decision_payload(fixture, id, "unused")?;
            payload
                .as_object_mut()
                .context("decision payload")?
                .remove("note");
            let refused = fixture.request(
                "POST",
                &format!("/api/v1/threads/proposals/{id}/approve"),
                Some(&payload),
            )?;
            anyhow::ensure!(
                refused.status == 409 && refused.body["why"] == "proposal-rationale-required",
                "an approval without a rationale was not refused: {refused:?}"
            );
            assert_corpus_bytes(fixture, case, "before")?;
            anyhow::ensure!(
                approved_evidence(fixture, id)? == (0, 0),
                "a refused approval produced applied-write evidence"
            );
            anyhow::ensure!(
                still_pending(fixture, id)?,
                "a refused proposal left the queue"
            );
            Ok(())
        },
    )
}

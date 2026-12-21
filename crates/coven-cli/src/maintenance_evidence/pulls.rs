use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Stdio};

use super::Scope;

#[derive(Deserialize, Serialize, PartialEq)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Ref {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
    repo: Option<Repository>,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Pull {
    number: u64,
    state: String,
    draft: bool,
    head: Ref,
    base: Ref,
    merged_at: Option<String>,
}

pub(super) fn repo_name(name: &str) -> bool {
    let mut parts = name.split('/');
    let valid = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    parts.next().is_some_and(valid) && parts.next().is_some_and(valid) && parts.next().is_none()
}

impl Pull {
    fn identity(&self) -> Result<(String, u64)> {
        let base = &self
            .base
            .repo
            .as_ref()
            .context("PR base unavailable")?
            .full_name;
        ensure!(
            repo_name(base) && self.number > 0 && matches!(self.state.as_str(), "open" | "closed"),
            "malformed PR identity"
        );
        ensure!(
            !self.base.name.is_empty()
                && !self.head.name.is_empty()
                && self.head.sha.len() == 40
                && self.head.sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "malformed PR refs"
        );
        ensure!(
            self.head
                .repo
                .as_ref()
                .is_none_or(|repo| repo_name(&repo.full_name)),
            "malformed PR head repository"
        );
        Ok((base.to_ascii_lowercase(), self.number))
    }
}

fn get(endpoint: &str, fields: &[(&str, String)]) -> Result<Value> {
    let mut cmd = Command::new("gh");
    cmd.args([
        "api",
        "--hostname",
        "github.com",
        "--method",
        "GET",
        endpoint,
    ]);
    for (key, value) in fields {
        cmd.args(["-f", &format!("{key}={value}")]);
    }
    let output = cmd
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .output()?;
    ensure!(output.status.success(), "GitHub REST source unavailable");
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn associations(repository: &str, oid: &str) -> Result<Vec<Pull>> {
    ensure!(repo_name(repository), "invalid repository");
    let route = format!("repos/{repository}/commits/{oid}/pulls");
    let mut records = Vec::new();
    let mut seen = BTreeSet::new();
    for page in 1..=11 {
        let batch: Vec<Pull> = serde_json::from_value(get(
            &route,
            &[("per_page", "100".into()), ("page", page.to_string())],
        )?)?;
        let count = batch.len();
        for pr in batch {
            ensure!(seen.insert(pr.identity()?), "duplicate commit association");
            records.push(pr);
        }
        ensure!(records.len() <= 1000, "association limit reached");
        if count < 100 {
            return Ok(records);
        }
    }
    anyhow::bail!("commit association pagination incomplete")
}

#[derive(Deserialize)]
struct Hit {
    number: u64,
    repository_url: String,
    pull_request: Option<Value>,
}

#[derive(Deserialize)]
struct Page {
    total_count: usize,
    incomplete_results: bool,
    items: Vec<Hit>,
}

fn search(
    query: &str,
    mut fetch: impl FnMut(&str, usize) -> Result<Page>,
) -> Result<BTreeSet<(String, u64)>> {
    let mut seen = BTreeSet::new();
    let mut expected = None;
    for page in 1..=10 {
        let result = fetch(query, page)?;
        ensure!(
            !result.incomplete_results && result.total_count <= 1000,
            "incomplete PR search"
        );
        ensure!(
            *expected.get_or_insert(result.total_count) == result.total_count,
            "search count changed"
        );
        let count = result.items.len();
        for item in result.items {
            let repo = item
                .repository_url
                .strip_prefix("https://api.github.com/repos/")
                .context("unknown search repository")?;
            ensure!(
                item.pull_request.is_some()
                    && item.number > 0
                    && repo_name(repo)
                    && seen.insert((repo.to_ascii_lowercase(), item.number)),
                "ambiguous search record"
            );
        }
        if seen.len() == result.total_count {
            return Ok(seen);
        }
        ensure!(
            count == 100 && seen.len() < result.total_count,
            "search page missing"
        );
    }
    anyhow::bail!("search pagination incomplete")
}

fn exact_heads(scope: &Scope) -> Result<Vec<Pull>> {
    let mut keys = BTreeSet::new();
    // Include closed drafts and cross-repository PRs. Never interpolate a
    // branch into GitHub search syntax unless it is a single literal operand.
    ensure!(
        scope
            .branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
        "unsupported exact-head search operand"
    );
    let queries = std::iter::once(format!("is:pr head:{}", scope.branch))
        .chain(scope.heads.iter().map(|oid| format!("is:pr {oid}")));
    for query in queries {
        keys.extend(search(&query, |query, page| {
            Ok(serde_json::from_value(get(
                "search/issues",
                &[
                    ("q", query.into()),
                    ("per_page", "100".into()),
                    ("page", page.to_string()),
                ],
            )?)?)
        })?);
    }
    let mut records = BTreeMap::new();
    for (repo, number) in keys {
        let pr: Pull = serde_json::from_value(get(&format!("repos/{repo}/pulls/{number}"), &[])?)?;
        let key = pr.identity()?;
        ensure!(key == (repo, number), "search detail changed identity");
        if pr.head.name == scope.branch || scope.heads.contains(&pr.head.sha) {
            let head_repo = &pr
                .head
                .repo
                .as_ref()
                .context("matching PR head repository unavailable")?
                .full_name;
            // A fork can still hold the exact audited commit. Only branch
            // name matches require the same source repository.
            if scope.heads.contains(&pr.head.sha)
                || head_repo.eq_ignore_ascii_case(&scope.repository)
            {
                records.insert(key, pr);
            }
        }
    }
    ensure!(
        records.len() <= 1000,
        "combined exact-head search exceeds limit"
    );
    Ok(records.into_values().collect())
}

pub(super) fn evidence(scope: &Scope) -> (Vec<Value>, Value) {
    // Anonymous REST queries can succeed while silently omitting private PRs.
    let authenticated =
        get("user", &[]).is_ok_and(|user| user["id"].as_u64().is_some_and(|id| id > 0));
    if !authenticated {
        return (
            scope
                .heads
                .iter()
                .map(|oid| json!({"oid":oid,"complete":false,"pullRequests":null}))
                .collect(),
            json!({"total_count":null,"incomplete_results":true,"pullRequests":null}),
        );
    }
    let associations = scope
        .heads
        .iter()
        .map(|oid| match associations(&scope.repository, oid) {
            Ok(prs) => json!({"oid":oid,"complete":true,"pullRequests":prs}),
            Err(_) => json!({"oid":oid,"complete":false,"pullRequests":null}),
        })
        .collect();
    let head_search = match exact_heads(scope) {
        Ok(prs) => json!({"total_count":prs.len(),"incomplete_results":false,"pullRequests":prs}),
        Err(_) => json!({"total_count":null,"incomplete_results":true,"pullRequests":null}),
    };
    (associations, head_search)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_search_never_becomes_an_empty_inventory() {
        for (total, incomplete) in [(0, true), (1, false), (1001, false)] {
            assert!(search("fixture", |_, _| Ok(Page {
                total_count: total,
                incomplete_results: incomplete,
                items: vec![]
            }))
            .is_err());
        }
    }
}

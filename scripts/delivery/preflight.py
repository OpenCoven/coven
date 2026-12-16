#!/usr/bin/env python3
"""Read-only publication preflight with a deterministic blocked-delivery handoff.

Run it before long work and again before publishing. It answers one question:
can this session turn its commits into a pull request, and if not, exactly
what does a maintainer need to finish the delivery? It never pushes, creates,
merges, deletes or edits anything, never calls GraphQL, and never prints tool
output, so credentials cannot leak through it. The only files it writes are
the optional patch and bundle in a --handoff-dir outside the worktree.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import platform
import re
import tempfile
import subprocess
import sys
from pathlib import Path
from typing import Callable

Runner = Callable[[list[str]], "subprocess.CompletedProcess[str]"]

# Observed failure text -> state. Order matters: the first match wins.
CLASSIFIERS = (
    ("merge-queue-405", re.compile(r"merge queue|HTTP 405|405 Method Not Allowed", re.I)),
    ("graphql-rate-limit", re.compile(r"GraphQL:? API rate limit|graphql.*rate limit", re.I)),
    ("rest-rate-limit", re.compile(r"API rate limit (?:already )?exceeded|HTTP 403.*rate limit", re.I)),
    ("missing-workflow-scope", re.compile(r"refusing to allow an OAuth App to create or update workflow", re.I)),
    ("missing-auth", re.compile(r"not logged in|gh auth login|Bad credentials|HTTP 401|Authentication failed"
                                r"|Permission to \S+ denied|Permission denied \(publickey\)|could not read Username", re.I)),
    ("missing-remote", re.compile(r"does not appear to be a git repository|No such remote|no upstream", re.I)),
    ("network", re.compile(r"Could not resolve host|Failed to connect|Connection timed out|network is unreachable", re.I)),
    ("missing-tool", re.compile(r"command not found|No such file or directory|not recognized as an internal", re.I)),
    ("non-fast-forward", re.compile(r"non-fast-forward|\[rejected\].*fetch first", re.I)),
)
# block: no pull request can be opened from here, so the delivery is a handoff.
# degraded: a pull request can still be opened, but only by the listed fallback.
# info: changes no command. Anything unrecognized blocks.
LEVELS = {
    "graphql-rate-limit": "degraded", "merge-queue-405": "degraded",
    "merge-queue-required": "info", "existing-pr": "info",
}


def load_checkpoint():
    # Importing must not leave __pycache__ in the checkout being inspected.
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location("delivery_checkpoint", Path(__file__).with_name("checkpoint.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def load_allocator():
    """The guarded allocator's budget, or None when this checkout has no allocator."""
    path = Path(__file__).resolve().parent.parent / "task-worktree.py"
    if not path.is_file():
        return None
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location("task_worktree", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def run(argv: list[str]) -> "subprocess.CompletedProcess[str]":
    try:
        return subprocess.run(argv, capture_output=True, text=True, check=False, timeout=60)
    except FileNotFoundError:
        return subprocess.CompletedProcess(argv, 127, "", f"{argv[0]}: command not found")
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(argv, 124, "", "Connection timed out")


def classify(text: str) -> str:
    for state, pattern in CLASSIFIERS:
        if pattern.search(text):
            return state
    return "unknown-failure"


class Preflight:
    def __init__(self, repo: str, base: str, runner: Runner = run, integration: str = "", base_ref: str = "",
                 issue: str = ""):
        self.repo, self.base, self.runner, self.integration = repo, base, runner, integration
        self.base_ref, self.issue = base_ref, issue
        self.facts: dict = {"repo": repo, "base": base}
        self.states: list[dict] = []
        self.root = None
        self.number = issue.removeprefix("#")

    def ok(self, *argv: str) -> str | None:
        result = self.runner(list(argv))
        return result.stdout if result.returncode == 0 else None

    def state(self, name: str, detail: str, level: str | None = None) -> None:
        if name not in {s["state"] for s in self.states}:
            self.states.append({"state": name, "level": level or LEVELS.get(name, "block"), "detail": detail})

    def probe(self, observed: list[str]) -> dict:
        facts = self.facts
        if self.ok("git", "--version") is None:
            self.state("missing-git", "git is not installed; nothing can be published or handed off")
            return self.report()
        top = self.ok("git", "rev-parse", "--show-toplevel")
        if top is None:
            self.state("not-a-repository", "the working directory is not inside a git checkout")
            return self.report()
        self.root = top.strip()
        if not re.fullmatch(r"[1-9][0-9]*", self.number):
            self.state("missing-issue", "supply the positive issue number with --issue")
            self.number = ""
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", self.repo) or self.base != "main":
            self.state("invalid-target", "confirm the repository and protected main branch")
            return self.report()
        facts["full_sha"] = (self.ok("git", "rev-parse", "HEAD") or "").strip()
        sha = facts["full_sha"]
        if not re.fullmatch("[0-9a-f]{40}", sha):
            facts["full_sha"] = ""
            self.state("missing-head", "commit the work before publication")
            return self.report()
        facts["tree"] = (self.ok("git", "rev-parse", sha + "^{tree}") or "").strip()
        if not re.fullmatch("[0-9a-f]{40}", facts["tree"]):
            self.state("missing-tree", "cannot verify the commit tree")
        if self.ok("git", "--no-optional-locks", "status", "--porcelain") != "":
            self.state("uncommitted", "check git status and commit intended changes. Only HEAD is handed off")
        branch = self.ok("git", "branch", "--show-current")
        facts["branch"] = branch.strip() if branch else None
        if facts["branch"] and not load_checkpoint().BRANCH.fullmatch(facts["branch"]):
            self.state("invalid-branch", "use a canonical task branch name")
            facts["branch"] = None
            return self.report()
        if facts["branch"] is None:
            self.state("detached-head", "HEAD is detached; a pull request needs a branch")
        elif facts["branch"] == self.base:
            self.state("on-default-branch", f"on {self.base}; work is published from a task branch, never {self.base}")
        if facts["branch"] in (None, self.base):
            self.allocation()
        remote = self.ok("git", "remote", "get-url", "origin")
        facts["remote"] = bool(remote)
        if not remote:
            self.state("missing-remote", "no origin remote; the branch cannot be pushed from here")
        elif facts["branch"] and facts["branch"] != self.base:
            self.origin(remote.strip())
        facts["merge_base"] = None
        for ref in [self.base_ref] if self.base_ref else [f"refs/remotes/origin/{self.base}"]:
            found = self.ok("git", "merge-base", "--", sha, ref)
            if found:
                facts["merge_base"], facts["merge_base_ref"] = found.strip(), ref
                break
        if facts["merge_base"] == sha:
            self.state("no-changes", "HEAD has no new commits relative to the base")
        elif remote and not facts["merge_base"]:
            self.state("missing-base", "fetch origin main and check the merge base")
        try:
            self.github()
        except (KeyError, TypeError, ValueError, AttributeError):
            self.state("incomplete-rest", "cannot confirm repository permissions, issue, rules or open PRs")
        for text in observed:
            name = classify(text)
            self.state(name, f"observed while publishing: {name}")
        return self.report()

    def origin(self, remote: str) -> None:
        branch = self.facts["branch"]
        destination = self.ok("git", "remote", "get-url", "--push", "--all", "origin")
        urls = {prefix + self.repo.lower() for prefix in
                ("https://github.com/", "git@github.com:", "ssh://git@github.com/")}
        if any(url.lower().removesuffix(".git") not in urls for url in (remote, (destination or "").strip())):
            self.state("wrong-origin", "confirm both origin URLs identify the intended repository")
            return
        ref = "refs/heads/" + branch
        result = self.ok("git", "ls-remote", "--heads", "origin", ref)
        if result is None:
            self.state("network", "cannot read the remote task ref")
            return
        tip, _, found = result.strip().partition("\t")
        if result and (found != ref or not re.fullmatch("[a-f0-9]{40}", tip)):
            self.state("unknown-remote", "cannot establish the remote branch identity")
            return
        sha = self.facts["full_sha"]
        self.facts["remote_sha"] = tip or None
        if tip and tip != sha and self.ok("git", "merge-base", "--is-ancestor", tip, sha) is None:
            self.state("non-fast-forward", "fetch and reconcile the remote commits before publishing")

    def allocation(self) -> None:
        allocator = load_allocator()
        if allocator is None:
            self.state("allocation-unavailable", "restore the repository allocator before creating a worktree")
            return
        raw = self.ok(sys.executable, str(Path(allocator.__file__).resolve()), "inventory")
        try:
            counts = json.loads(raw)["counts"]
            self.facts["allocation"] = {"counts": counts, "limits": allocator.LIMITS}
            allocator.check(counts, creating=True)
        except (KeyError, TypeError, json.JSONDecodeError):
            self.state("allocation-unavailable", "cannot read the shared worktree inventory")
        except ValueError as error:
            self.state("allocation-capacity", str(error))

    def github(self) -> None:
        facts = self.facts
        pushable = ["task-worktree"] if facts.get("remote") else []
        if self.ok("gh", "--version") is None:
            # A missing gh alone does not stop a session whose harness publishes
            # through its own connected integration.
            if self.integration:
                self.state("missing-tool", "gh CLI absent. Reconcile ownership through the declared integration", "degraded")
            else:
                self.state("missing-tool", "gh CLI is not installed and no publication integration is declared")
            facts["paths"] = pushable + (["integration"] if self.integration else [])
            return
        status = self.runner(["gh", "auth", "status"])
        if status.returncode != 0:
            self.state("missing-auth", "gh is not authenticated for github.com")
            return
        limits = self.ok("gh", "api", "rate_limit")
        if limits is None:
            self.state("network", "GitHub REST is unreachable")
            return
        resources = json.loads(limits).get("resources", {})
        core, graphql = resources.get("core", {}), resources.get("graphql", {})
        facts["rate"] = {"core_remaining": core.get("remaining"), "graphql_remaining": graphql.get("remaining"),
                         "graphql_reset": graphql.get("reset"), "core_reset": core.get("reset")}
        if not isinstance(core.get("remaining"), int):
            raise ValueError
        if core.get("remaining") == 0:
            self.state("rest-rate-limit", f"REST quota exhausted until epoch {core.get('reset')}")
            return
        if graphql.get("remaining") == 0:
            self.state("graphql-rate-limit",
                       f"GraphQL quota exhausted until epoch {graphql.get('reset')}; REST still works")
        repo = self.ok("gh", "api", f"repos/{self.repo}")
        if repo is None:
            raise ValueError
        if self.number:
            issue = json.loads(self.ok("gh", "api", f"repos/{self.repo}/issues/{self.number}"))
            if issue["state"] != "open" or "pull_request" in issue or issue["number"] != int(self.number):
                self.state("inactive-issue", "confirm the open tracking issue before proceeding")
        permissions = json.loads(repo).get("permissions", {})
        facts["push_permission"] = bool(permissions.get("push"))
        if not permissions.get("push"):
            self.state("missing-push-permission", f"this account cannot push to {self.repo}")
        rules = self.ok("gh", "api", f"repos/{self.repo}/rules/branches/{self.base}")
        if rules is None:
            raise ValueError
        types = {rule.get("type") for rule in json.loads(rules)}
        facts["merge_queue"] = "merge_queue" in types
        if facts["merge_queue"]:
            self.state("merge-queue-required", f"{self.base} merges only through the merge queue; "
                       "a REST merge returns 405")
        facts["required_checks"] = sorted(
            check.get("context") for rule in json.loads(rules) if rule.get("type") == "required_status_checks"
            for check in rule.get("parameters", {}).get("required_status_checks", []))
        branch = facts.get("branch")
        if self.number:
            self.open_pulls(branch)
        graphql = [] if any(s["state"] == "graphql-rate-limit" for s in self.states) else ["gh-graphql"]
        facts["paths"] = pushable + ["gh-rest"] + graphql + (["integration"] if self.integration else [])

    def open_pulls(self, branch: str | None) -> None:
        checkpoint = load_checkpoint()
        page, matches = 1, []
        while True:
            path = f"repos/{self.repo}/pulls?state=open&per_page=100"
            rows = json.loads(self.ok("gh", "api", path if page == 1 else f"{path}&page={page}"))
            if not isinstance(rows, list):
                raise ValueError
            for pull in rows:
                ref = pull["head"]["ref"]
                if ref != branch or branch == self.base:
                    if self.number and any(checkpoint.mentions(value, int(self.number)) for value in
                                           (ref, pull.get("title"), pull.get("body"))):
                        self.state("overlap", f"inspect potential overlap with #{pull['number']} before proceeding")
                    continue
                if (pull["head"]["repo"]["full_name"].lower() != self.repo.lower()
                        or pull["base"]["ref"] != self.base or pull["state"] != "open"
                        or pull["head"]["sha"] != self.facts.get("remote_sha")):
                    self.state("ambiguous-pr", "reconcile the PR source, base and live remote head")
                    continue
                matches.append({"number": pull["number"], "state": "open", "draft": pull["draft"],
                                "head_sha": pull["head"]["sha"]})
                self.state("existing-pr", f"#{pull['number']} is open for {branch}. Reuse it")
            if len(rows) < 100:
                break
            page += 1
        if len(matches) > 1:
            self.state("ambiguous-pr", "reconcile multiple matching PRs")
        self.facts["pulls"] = matches

    def report(self) -> dict:
        levels = {s["level"] for s in self.states}
        delivery = "handoff" if "block" in levels else "pr-degraded" if "degraded" in levels else "pr"
        return {"facts": self.facts, "states": self.states, "delivery": delivery,
                "next": next_commands(self.facts, self.states, self.repo, self.base, self.issue)}


def next_commands(facts: dict, states: list[dict], repo: str, base: str, issue: str = "") -> list[str]:
    """Exact commands for whoever finishes the delivery. Never a push to the base,
    never a REST merge, never a branch delete chained to a merge, never a task
    branch outside the guarded allocator, and queue advice only for a real PR."""
    branch = facts.get("branch") or "<task-branch>"
    sha = facts.get("full_sha") or "<full-sha>"
    open_prs = [p for p in facts.get("pulls", []) if p["state"] == "open"]
    # The queue takes a ready PR at exactly this HEAD; any other PR would be
    # queued at a commit nobody verified, or refused.
    candidates = [p for p in open_prs if not p.get("draft") and facts.get("full_sha")
                  and p.get("head_sha") == facts["full_sha"]]
    names = [s["state"] for s in states if s["level"] != "info"]
    commands = []
    number = issue.removeprefix("#")
    valid_issue = bool(re.fullmatch("[1-9][0-9]*", number))
    if not valid_issue:
        commands.append("# identify the open issue and rerun preflight with --issue NUMBER")
    if "allocation-capacity" in names or "allocation-unavailable" in names:
        commands.append("python3 scripts/task-worktree.py inventory   # see docs/development/worktree-lifecycle.md")
    elif "overlap" in names or "ambiguous-pr" in names:
        commands.append("# Inspect the matching PR and coordinate with its owner before continuing")
    elif (valid_issue and "pulls" in facts and not facts["pulls"] and "incomplete-rest" not in names
          and ("detached-head" in names or "on-default-branch" in names)):
        path = f".worktrees/issue-{number}-recovery"
        commands.extend(["# Reconcile the issue, open PRs and claims before allocating. Preserve pending edits first.",
                         f"git fetch origin main && python3 scripts/task-worktree.py create --issue {number} "
                         f"--branch fix/{number}-recovery --path {path}",
                         f"cd {path} && coven claim acquire issue-{number} && git merge --ff-only {sha}"])
    if "missing-remote" in names:
        commands.append(f"git remote add origin https://github.com/{repo}.git   # maintainer: or apply the handoff patch/bundle")
    if "missing-auth" in names or "missing-push-permission" in names:
        commands.append("gh auth login   # a maintainer with push access; never inject a broad token")
    if "missing-workflow-scope" in names:
        commands.append("gh auth refresh -h github.com -s workflow   # only with approval, then rerun preflight")
    if "missing-tool" in names:
        commands.append("# Restore gh or use a maintainer checkout. Recheck ownership and run preflight there.")
    if "rest-rate-limit" in names:
        commands.append("gh api rate_limit --jq .resources.core.reset   # wait for the reset, then rerun this preflight")
    if "graphql-rate-limit" in names:
        reset = facts.get("rate", {}).get("graphql_reset")
        commands.append(f"# GraphQL unavailable. Wait for reset epoch {reset} before requesting queue operations")
    if "non-fast-forward" in names:
        if facts.get("branch") and branch != base:
            commands.append(f"git fetch origin refs/heads/{branch} && git log --oneline HEAD..FETCH_HEAD")
    if "network" in names:
        commands.append("# network: retry once the host resolves; publication is unchanged")
    if "unknown-failure" in names:
        commands.append("# unrecognized publication failure: read the failed command's own output, fix the cause, "
                        "then rerun this preflight with --observed <file>")
    blocked = any(s["level"] == "block" for s in states)
    if blocked or "missing-tool" in names:
        if valid_issue:
            commands.append(f"python3 scripts/delivery/preflight.py --issue {number}")
        return commands or ["# restore the missing prerequisites and rerun preflight"]
    if not valid_issue or not re.fullmatch("[0-9a-f]{40}", sha) or branch in ("<task-branch>", base, "main"):
        return commands or ["# establish the issue, task branch and full commit first"]
    commands.extend([f"coven claim status   # confirm issue-{number} belongs to this worktree",
                     f"gh api repos/{repo}/issues/{number}   # reconcile assignees and latest checkpoint",
                     f"gh api repos/{repo}/commits/{sha}/check-runs?per_page=100 "
                     "--jq '.check_runs[] | [.name, .conclusion] | @tsv'"])
    if facts.get("remote_sha") != sha:
        commands.extend(["# Only after confirming ownership and a clean committed checkout. Inspect all failures.",
                         f'git fetch origin main && test "$(git rev-parse HEAD)" = {sha} && '
                         "bash scripts/dev-verify.sh --pr && "
                         f"python3 scripts/task-worktree.py publish --issue {number} --expected-head {sha} "
                         f"--expected-branch {branch}",
                         f"python3 scripts/delivery/preflight.py --issue {number}"])
    elif not open_prs and "merge-queue-405" not in names:
        commands.extend(["# Only after confirming verification for this exact head, checking for duplicate PRs "
                         "and reviewing the rendered PR body.",
                         f"gh api -X POST repos/{repo}/pulls -f head={branch} -f base={base} "
                         "-f title='<conventional title>' -F body=@pr-body.md -F draft=true"])
    elif len(open_prs) == 1:
        commands.append(f"gh api repos/{repo}/pulls/{open_prs[0]['number']}   # reuse this PR")
        if candidates and "graphql-rate-limit" not in names and (facts.get("merge_queue") or "merge-queue-405" in names):
            commands.extend(["# Only with explicit GraphQL authorization, required reviews and green checks:",
                             f"gh pr merge {candidates[0]['number']} --match-head-commit {sha}"])
    else:
        commands.append("# reconcile the missing PR before proceeding")
    return commands


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def handoff(report: dict, runner: Runner, directory: Path | None, fields: dict) -> dict:
    """Patch, bundle and checkpoint for a blocked delivery. Files only in `directory`."""
    facts = report["facts"]
    sha, base_sha = facts.get("full_sha"), facts.get("merge_base")
    name = (sha or "head")[:12]
    changed = bool(sha and sha != base_sha)
    revision = f"{base_sha}..{sha}" if base_sha and changed else None
    # A bundle records refs, not bare commits, so it is cut from HEAD. Without a
    # merge base it carries the whole history: complete, but large.
    tips = f"{base_sha}..HEAD" if base_sha else "HEAD"
    bundle = {"full_sha": sha, "branch": facts.get("branch"), "merge_base": base_sha,
              "patch_command": f"git format-patch --stdout {revision} > {name}.patch" if revision else None,
              "bundle_command": f"git bundle create {name}.bundle {tips}"}
    if not changed:
        bundle["bundle_command"] = None
        bundle["bundle_omitted"] = bundle["patch_omitted"] = "no committed delta to transfer"
    elif revision is None:
        bundle["patch_omitted"] = "no merge base with the base branch here; rerun with --base-ref <commit>"
    stat = runner(["git", "diff", "--stat", revision]) if revision else None
    bundle["diffstat"] = stat.stdout.strip() if stat is not None and stat.returncode == 0 else None
    if directory is not None and changed:
        directory.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=directory) as temporary:
            target = Path(temporary) / f"{name}.bundle"
            made = runner(["git", "bundle", "create", str(target), tips])
            tips_read = runner(["git", "bundle", "list-heads", str(target), "HEAD"]) if not made.returncode else None
            if tips_read is None or tips_read.returncode or tips_read.stdout.strip() != f"{sha} HEAD":
                bundle["bundle_error"] = "cannot confirm bundle HEAD. Recheck the checkout and rerun preflight"
            else:
                final = directory / target.name
                try:
                    os.link(target, final)
                    bundle["bundle"] = {"path": final.name, "sha256": sha256(final),
                                        "fetch": f"git fetch {final.name} HEAD   # inspect FETCH_HEAD before recovery"}
                    if revision:
                        patch = runner(["git", "format-patch", "--stdout", revision])
                        if patch.returncode == 0 and patch.stdout:
                            path = directory / f"{name}.patch"
                            with path.open("x") as handle:
                                handle.write(patch.stdout)
                            bundle["patch"] = {"path": path.name, "sha256": sha256(path)}
                        else:
                            bundle["patch_error"] = "patch unavailable. Use the verified bundle"
                except FileExistsError:
                    bundle["bundle_error"] = "preserved existing artifacts. Choose a fresh handoff directory"
    open_prs = [p for p in facts.get("pulls", []) if p["state"] == "open"]
    states = [s for s in report["states"] if s["level"] != "info"]
    checkpoint = load_checkpoint()
    values = {
        "ISSUE": fields.get("issue") or "#<issue>",
        "OWNER": fields.get("owner"),
        "ENVIRONMENT": fields.get("environment"),
        "BRANCH": facts.get("branch") or checkpoint.DETACHED,
        "FULL_SHA": sha or "",
        "TREE": facts.get("tree", ""),
        "PR": f"#{open_prs[0]['number']}" if open_prs else
              "none (publication blocked)" if report["delivery"] == "handoff" else "none",
        "COMPLETED": fields.get("completed") or "none",
        "CHECKS": fields.get("checks") or f"publication preflight -> {report['delivery']}",
        "DECISIONS": "none",
        "BLOCKERS": "\n".join(f"{s['state']}: {s['detail']}" for s in states) or "none",
        "NEXT": "\n".join(report["next"]),
    }
    bundle["checkpoint"] = checkpoint.render(values)
    bundle["checkpoint_errors"] = checkpoint.validate(bundle["checkpoint"])[1]
    if bundle["checkpoint_errors"]:
        bundle["checkpoint"] = ""
    return bundle


def render_text(report: dict) -> str:
    facts = report["facts"]
    lines = [f"delivery: {report['delivery']}",
             f"branch: {facts.get('branch') or '(detached HEAD)'} at {facts.get('full_sha') or 'unknown'}",
             f"paths: {', '.join(facts.get('paths', [])) or 'none'}"]
    for item in report["states"]:
        lines.append(f"{item['level'].upper():8} {item['state']}: {item['detail']}")
    lines.append("next:")
    lines.extend(f"  {command}" for command in report["next"])
    if "handoff" in report:
        bundle = report["handoff"]
        lines.append("handoff:")
        for key in ("patch", "bundle"):
            if key + "_error" in bundle:
                lines.append(f"  {key}: {bundle[key + '_error']}")
            elif key in bundle:
                lines.append(f"  {key}: {bundle[key]['path']} sha256 {bundle[key]['sha256']}")
            elif bundle.get(key + "_command"):
                lines.append(f"  {key}: {bundle[key + '_command']}")
            else:
                lines.append(f"  {key}: omitted ({bundle[key + '_omitted']})")
        lines.extend(bundle["checkpoint_errors"])
        lines.append(bundle["checkpoint"].rstrip())
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None, runner: Runner = run, env=None) -> int:
    env = os.environ if env is None else env
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repo", default="OpenCoven/coven")
    parser.add_argument("--base", default="main")
    parser.add_argument("--base-ref", default="", help="commit or ref to cut the patch from (default: refs/remotes/origin/<base>)")
    parser.add_argument("--issue", help="issue reference for the handoff checkpoint, e.g. #1452")
    parser.add_argument("--owner", help="public checkpoint OWNER")
    parser.add_argument("--environment", help="public checkpoint ENVIRONMENT")
    parser.add_argument("--checks", help="checkpoint CHECKS: commands already run and their results")
    parser.add_argument("--observed", action="append", default=[], metavar="FILE",
                        help="text of a failed publication attempt to classify (repeatable)")
    parser.add_argument("--handoff-dir", type=Path, help="write the patch and bundle here (outside the worktree)")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    integration = env.get("COVEN_PUBLICATION_INTEGRATION", "")
    observed = [Path(path).read_text(encoding="utf-8", errors="replace") for path in args.observed]
    preflight = Preflight(args.repo, args.base, runner, integration, args.base_ref, args.issue or "")
    report = preflight.probe(observed)
    root = preflight.root
    if args.handoff_dir is not None and root:
        target = args.handoff_dir.resolve()
        if target == Path(root).resolve() or Path(root).resolve() in target.parents:
            print("refusing --handoff-dir inside the worktree: preflight must not change the checkout", file=sys.stderr)
            return 2
    if report["delivery"] != "pr":
        report["handoff"] = handoff(report, runner, args.handoff_dir, {
            "issue": f"#{preflight.number}" if preflight.number else "", "owner": args.owner or "",
            "environment": args.environment or f"{platform.system()} {platform.machine()} (undeclared)",
            "checks": args.checks})
    print(json.dumps(report, indent=2, sort_keys=True) if args.json else render_text(report), end="" if not args.json else "\n")
    if report.get("handoff", {}).get("bundle_error"):
        return 6
    return 5 if report["delivery"] == "handoff" else 0


if __name__ == "__main__":
    sys.exit(main())

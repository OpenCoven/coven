#!/usr/bin/env python3
"""Durable GitHub delivery checkpoints: validate, render, audit and reconcile.

A checkpoint is the only state a later session (another worktree, another VM,
another harness) is allowed to resume from. It lives in one fenced
```checkpoint block inside a GitHub issue comment. This tool never writes to
GitHub, git or the claim registry: `gather` only reads (REST and local git),
every other command is offline.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import subprocess
import sys
from typing import Callable, Iterable

REQUIRED = ("ISSUE", "OWNER", "ENVIRONMENT", "BRANCH", "FULL_SHA", "PR",
            "COMPLETED", "CHECKS", "DECISIONS", "BLOCKERS", "NEXT")
KEYS = REQUIRED[:5] + ("TREE", "PR", "FILES") + REQUIRED[6:]
# Fields where "none" is a real answer; everywhere else it hides missing state.
NONE_ALLOWED = {"PR", "COMPLETED", "DECISIONS", "BLOCKERS", "FILES"}
DETACHED = "(detached HEAD)"

FENCE = re.compile(r"^```checkpoint[ \t]*\n(.*?)^```[ \t]*$", re.M | re.S)
KEY_LINE = re.compile(r"^([A-Z][A-Z_]*):(?:[ \t]+(.*))?$")
ISSUE_REF = re.compile(r"^(?:[\w.-]+/[\w.-]+)?#([1-9]\d*)(?: \([^\n]*\))?$")
FULL_SHA = re.compile(r"^[0-9a-f]{40}$")
PR_REF = re.compile(r"^(?:none|#[1-9]\d*|https://github\.com/[\w.-]+/[\w.-]+/pull/[1-9]\d*)"
                    r"(?: \([^#\n]*\))?$", re.I)
BRANCH = re.compile(r"^(?!-)(?!.*\.\.)(?!.*//)[A-Za-z0-9._/-]+(?<![/.])$")
# Values a checkpoint must never carry. Kept small and literal; the repository
# secret scan stays authoritative for committed files.
LEAKS = (
    ("github token", re.compile(r"gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{20,}")),
    ("api key", re.compile(r"sk-(?:ant-)?[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{20,}")),
    ("private key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("home directory path", re.compile(r"(?:/Users/|/home/)[a-z0-9._-]+/", re.I)),
)


class Checkpoint(dict):
    """Field name -> value, in canonical order."""


def blocks(text: str) -> list[str]:
    return [match.group(1) for match in FENCE.finditer(text)]


def parse(text: str) -> tuple[Checkpoint | None, list[str]]:
    found = blocks(text)
    if not found:
        return None, ["no ```checkpoint block found"]
    if len(found) > 1:
        return None, [f"{len(found)} ```checkpoint blocks found; post exactly one per comment"]
    fields: dict[str, list[str]] = {}
    errors: list[str] = []
    current = None
    for number, line in enumerate(found[0].splitlines(), 1):
        if not line.strip():
            continue
        if line[0] in " \t":
            if current is None:
                errors.append(f"line {number}: continuation before any field")
            else:
                fields[current].append(line.strip())
            continue
        match = KEY_LINE.match(line)
        if not match:
            errors.append(f"line {number}: expected FIELD: value")
            current = None
            continue
        key, value = match.group(1), (match.group(2) or "").strip()
        if key not in KEYS:
            errors.append(f"line {number}: unknown field {key}")
            current = None
            continue
        if key in fields:
            errors.append(f"line {number}: duplicate field {key}")
            current = None
            continue
        fields[key] = [value] if value else []
        current = key
    checkpoint = Checkpoint((key, "\n".join(fields[key])) for key in KEYS if key in fields)
    return checkpoint, errors


def validate(text: str, head: str | None = None, *, tree: str | None = None,
             issue: int | None = None) -> tuple[Checkpoint | None, list[str], list[str]]:
    """Return (checkpoint, errors, stale). Errors make the checkpoint unusable."""
    checkpoint, errors = parse(text)
    if checkpoint is None:
        return None, errors, []
    for key in REQUIRED:
        if key not in checkpoint:
            errors.append(f"missing required field {key}")
        elif not checkpoint[key]:
            errors.append(f"{key} is empty")
        elif checkpoint[key].lower() == "none" and key not in NONE_ALLOWED:
            errors.append(f"{key} cannot be 'none'")
    value = checkpoint.get
    if value("ISSUE") and not ISSUE_REF.match(value("ISSUE")):
        errors.append("ISSUE must start with an issue reference such as #1451")
    reference = ISSUE_REF.fullmatch(value("ISSUE", ""))
    if issue is not None and (not reference or reference[1] != str(issue)):
        errors.append("ISSUE does not match the requested issue")
    if ("TREE" in checkpoint or tree is not None) and not FULL_SHA.fullmatch(value("TREE", "")):
        errors.append("TREE must be exactly 40 lowercase hex characters")
    sha = value("FULL_SHA")
    if sha and not FULL_SHA.match(sha):
        if re.fullmatch(r"[0-9a-fA-F]{4,39}", sha):
            errors.append(f"FULL_SHA is a {len(sha)}-character short SHA; record the full 40-character commit")
        else:
            errors.append("FULL_SHA must be exactly 40 lowercase hex characters")
    branch = value("BRANCH")
    if branch and branch != DETACHED and not BRANCH.match(branch):
        errors.append(f"BRANCH must be a single branch name or {DETACHED!r}")
    if value("PR") and not PR_REF.match(value("PR")):
        errors.append("PR must be none, #<number> or a pull request URL")
    body = "\n".join(checkpoint.values())
    for label, pattern in LEAKS:
        if pattern.search(body):
            errors.append(f"checkpoint contains a {label}; remove it before posting")
    stale = []
    for name, live in (("head", head), ("tree", tree)):
        if live is not None and not FULL_SHA.fullmatch(live):
            errors.append(f"live {name} is missing or malformed")
    if errors:
        return checkpoint, errors, []
    if tree is not None and tree != value("TREE"):
        stale.append("stale: checkpoint TREE differs from the live commit tree")
    if head is not None and head != sha:
        stale.append(f"stale: checkpoint FULL_SHA {sha} but the live head is {head}; "
                     "read the new commits before continuing")
    return checkpoint, errors, stale


def render(fields: dict[str, str]) -> str:
    lines = ["```checkpoint"]
    for key in KEYS:
        if key not in fields:
            continue
        first, *rest = (fields[key] or "").splitlines() or [""]
        lines.append(f"{key}: {first}".rstrip())
        lines.extend(f"  {line}" for line in rest)
    lines.append("```")
    return "\n".join(lines) + "\n"


AUDIT_ALIASES = {"FULL_SHA": ("FULL_HEAD_SHA",), "CHECKS": ("CHECKS_WITH_EXACT_RESULTS",),
                 "NEXT": ("NEXT_ACTIONS",)}
# Free-form checkpoints also write "ISSUE #1450 · OWNER x"; only these
# identity fields are recognized without a colon, and PR only before a value.
BARE = {"ISSUE", "OWNER", "ENVIRONMENT", "BRANCH", "FULL_SHA"}


def audit(text: str) -> dict:
    """Report which fields a free-form (pre-schema) checkpoint names."""
    present = []
    for key in REQUIRED:
        for name in (key,) + AUDIT_ALIASES.get(key, ()):
            labelled = re.search(rf"\b{name}\b\**\s*[:=]", text, re.I)
            bare = key in BARE and re.search(rf"\b{name}\b\**\s+\S", text)
            pr = key == "PR" and re.search(r"\bPR\b\**\s+(?:#\d|https://github\.com/|none\b)", text)
            if labelled or bare or pr:
                present.append(key)
                break
    return {
        "present": present,
        "missing": [key for key in REQUIRED if key not in present],
        "full_sha_values": sorted(set(re.findall(r"(?<![0-9a-f])[0-9a-f]{40}(?![0-9a-f])", text))),
        "canonical_block": bool(blocks(text)),
    }


def mentions(text: str | None, issue: int) -> bool:
    return bool(text) and re.search(rf"(?<![\d.]){issue}(?!\d)", text) is not None


def decide(state: dict, now: dt.datetime | None = None, fresh_hours: float = 2.0) -> list[dict]:
    """Pre-edit conflict findings from read-only state. Pure; see `gather`."""
    issue = int(state["issue"]["number"])
    environment = state.get("environment", "")
    findings = []
    for pull in state.get("pulls", []):
        reasons = [where for where, text in (("branch", pull.get("head", {}).get("ref")),
                                            ("title", pull.get("title")), ("body", pull.get("body")))
                   if mentions(text, issue)]
        if reasons:
            merged = pull.get("merged_at") is not None
            findings.append({
                "kind": "open-pr" if pull.get("state") == "open" else "closed-pr",
                "blocking": pull.get("state") == "open",
                "detail": f"#{pull['number']} ({'merged' if merged else pull.get('state')}) "
                          f"{pull.get('head', {}).get('ref', '')} matches in {', '.join(reasons)}",
            })
    pr_refs = {pull.get("head", {}).get("ref") for pull in state.get("pulls", [])}
    for branch in state.get("remote_branches", []):
        name = branch["ref"].removeprefix("refs/heads/")
        if mentions(name, issue) and name not in pr_refs:
            findings.append({"kind": "remote-branch", "blocking": False,
                             "detail": f"{name} at {branch['sha']} has no PR; inspect before starting"})
    for claim in state.get("claims", []):
        if claim.get("branch") == f"issue-{issue}" and claim.get("state") == "active" \
                and claim.get("agent") != state.get("agent"):
            findings.append({"kind": "local-claim", "blocking": True,
                             "detail": f"issue-{issue} is held by {claim.get('agent')} in this checkout"})
    if state["issue"].get("state") != "open":
        findings.append({"kind": "inactive-issue", "blocking": True, "detail": "confirm the issue is open"})
    owner = state.get("owner", "").removeprefix("@").casefold()
    assigned = state["issue"].get("assignees", [])
    if assigned and owner and owner not in {name.casefold() for name in assigned}:
        findings.append({"kind": "assignee", "blocking": True,
                         "detail": "coordinate with the GitHub assignee before claiming this issue"})
    latest = None
    invalid = False
    for comment in state.get("comments", []):
        body = comment.get("body") or ""
        if "```checkpoint" not in body:
            continue
        checkpoint, errors, _ = validate(body, issue=issue)
        invalid = bool(errors)
        if checkpoint is not None and not errors:
            latest = (comment, checkpoint)
    if latest is None:
        findings.append({"kind": "no-checkpoint", "blocking": False,
                         "detail": "no valid checkpoint on the issue; the claim registry alone "
                                   "says nothing about other machines"})
    else:
        comment, checkpoint = latest
        posted = dt.datetime.fromisoformat(comment["created_at"].replace("Z", "+00:00"))
        age = ((now or dt.datetime.now(dt.timezone.utc)) - posted).total_seconds() / 3600
        elsewhere = checkpoint["ENVIRONMENT"] != environment
        findings.append({
            "kind": "recent-checkpoint-elsewhere" if elsewhere and age < fresh_hours else "checkpoint",
            "blocking": elsewhere and age < fresh_hours,
            "detail": f"{comment.get('html_url', 'comment')} ({age:.1f} h old) from "
                      f"{checkpoint['ENVIRONMENT']!r} on {checkpoint['BRANCH']} at {checkpoint['FULL_SHA']}",
        })
        live = {branch["ref"].removeprefix("refs/heads/"): branch["sha"]
                for branch in state.get("remote_branches", [])}
        head = live.get(checkpoint["BRANCH"])
        if head and head != checkpoint["FULL_SHA"]:
            findings.append({"kind": "stale-checkpoint", "blocking": True,
                             "detail": f"{checkpoint['BRANCH']} is now {head}, not {checkpoint['FULL_SHA']}; "
                                       "reconcile the new commits before resuming"})
    if invalid:
        findings.append({"kind": "invalid-checkpoint", "blocking": True,
                         "detail": "reconcile the latest malformed or mismatched checkpoint before continuing"})
    return findings


Runner = Callable[[list[str]], "subprocess.CompletedProcess[str]"]


def run(argv: list[str]) -> "subprocess.CompletedProcess[str]":
    return subprocess.run(argv, capture_output=True, text=True, check=False)


def default_agent(runner: Runner) -> str:
    """Coven's fallback claim identity: $USER@<worktree directory name>."""
    top = runner(["git", "rev-parse", "--show-toplevel"])
    slug = os.path.basename(top.stdout.strip()) if top.returncode == 0 else ""
    if not slug:
        raise RuntimeError("cannot determine claim identity")
    slug = re.sub(r"[^a-zA-Z0-9._-]", "-", slug).strip("-") or "worktree"
    user = os.environ.get("USER", "")
    return f"{user if user.strip() else 'unknown-agent'}@{slug}"


def gather(repo: str, issue: int, environment: str, runner: Runner = run) -> dict:
    """Read-only: GitHub REST (never GraphQL), `git ls-remote` and claim status."""
    def api(path: str):
        result = runner(["gh", "api", path])
        if result.returncode != 0:
            raise RuntimeError(f"gh api {path} failed (exit {result.returncode})")
        return json.loads(result.stdout)
    def pages(path: str):
        rows = []
        page = 1
        while True:
            batch = api(path if page == 1 else f"{path}&page={page}")
            if not isinstance(batch, list) or any(not isinstance(item, dict) for item in batch):
                raise RuntimeError("malformed GitHub list")
            rows.extend(batch)
            if len(batch) < 100:
                return rows
            page += 1

    data = api(f"repos/{repo}/issues/{issue}")
    explicit_agent = os.environ.get("COVEN_AGENT_ID", "")
    state = {
        "issue": {"number": issue, "state": data.get("state"),
                  "assignees": [user["login"] for user in data.get("assignees", [])]},
        "comments": pages(f"repos/{repo}/issues/{issue}/comments?per_page=100"),
        "pulls": pages(f"repos/{repo}/pulls?state=all&per_page=100"),
        "environment": environment,
        "agent": explicit_agent if explicit_agent.strip() else default_agent(runner),
        "remote_branches": [],
        "claims": [],
    }
    remote = runner(["git", "ls-remote", "--heads", "origin"])
    if remote.returncode or not remote.stdout.strip():
        raise RuntimeError("cannot read origin heads")
    for line in remote.stdout.splitlines():
        sha, _, ref = line.partition("\t")
        if not FULL_SHA.fullmatch(sha) or not ref.startswith("refs/heads/"):
            raise RuntimeError("malformed origin head")
        state["remote_branches"].append({"sha": sha, "ref": ref})
    claims = runner(["coven", "claim", "status", "--json"])
    if claims.returncode:
        raise RuntimeError("cannot read claim registry")
    try:
        entries = json.loads(claims.stdout)["claims"]
        if not isinstance(entries, list):
            raise ValueError
        for entry in entries:
            if (not all(isinstance(entry[key], str) and entry[key] for key in ("branch", "agent_id"))
                    or entry["state"] not in ("active", "expired")):
                raise ValueError
            state["claims"].append({"branch": entry["branch"], "agent": entry["agent_id"], "state": entry["state"]})
    except (ValueError, TypeError, KeyError):
        raise RuntimeError("malformed claim registry") from None
    return state


def read(path: str) -> str:
    return sys.stdin.read() if path == "-" else open(path, encoding="utf-8").read()


def main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("validate", help="validate the one checkpoint block in a comment body")
    check.add_argument("path", help="markdown file, or - for stdin")
    check.add_argument("--head", help="live branch head; a different FULL_SHA is reported stale (exit 3)")
    check.add_argument("--tree", help="require TREE and compare with the verified commit tree")
    check.add_argument("--issue", type=int, help="require this primary issue number")
    check.add_argument("--branch", help="require this exact task branch")
    make = sub.add_parser("render", help="print a checkpoint block (validated) from FIELD=value pairs")
    make.add_argument("fields", nargs="+", metavar="FIELD=value")
    make.add_argument("--from-git", action="store_true", help="fill BRANCH, FULL_SHA and TREE from HEAD")
    legacy = sub.add_parser("audit", help="report which fields a free-form checkpoint names")
    legacy.add_argument("path")
    conflicts = sub.add_parser("conflicts", help="pre-edit conflict findings (exit 4 if blocking)")
    conflicts.add_argument("--state", help="state JSON from `gather`; default: gather live")
    conflicts.add_argument("--repo", default="OpenCoven/coven")
    conflicts.add_argument("--issue", type=int)
    conflicts.add_argument("--environment", default="")
    conflicts.add_argument("--owner", help="intended GitHub login to compare against the issue assignees")
    conflicts.add_argument("--fresh-hours", type=float, default=2.0)
    collect = sub.add_parser("gather", help="print read-only conflict state as JSON")
    collect.add_argument("--repo", default="OpenCoven/coven")
    collect.add_argument("--issue", type=int, required=True)
    collect.add_argument("--environment", required=True)
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.command == "validate":
        checkpoint, errors, stale = validate(read(args.path), args.head, tree=args.tree, issue=args.issue)
        if checkpoint and args.branch is not None and args.branch != checkpoint.get("BRANCH"):
            errors.append("BRANCH does not match the requested task branch")
        for line in errors + stale:
            print(line)
        if errors:
            return 1
        print(f"checkpoint ok: {checkpoint['ISSUE']} {checkpoint['BRANCH']} {checkpoint['FULL_SHA']}")
        return 3 if stale else 0
    if args.command == "render":
        fields = {}
        for pair in args.fields:
            key, sep, value = pair.partition("=")
            if not sep:
                parser.error(f"expected FIELD=value, got {pair!r}")
            fields[key] = value
        if args.from_git:
            fields["FULL_SHA"] = run(["git", "rev-parse", "HEAD"]).stdout.strip()
            fields["TREE"] = run(["git", "rev-parse", fields["FULL_SHA"] + "^{tree}"]).stdout.strip()
            branch = run(["git", "symbolic-ref", "--quiet", "--short", "HEAD"])
            fields["BRANCH"] = branch.stdout.strip() if branch.returncode == 0 else DETACHED
        text = render(fields)
        _, errors, _ = validate(text)
        for line in errors:
            print(line, file=sys.stderr)
        if errors:
            return 1
        print(text, end="")
        return 0
    if args.command == "audit":
        print(json.dumps(audit(read(args.path)), indent=2))
        return 0
    try:
        if args.command == "gather":
            print(json.dumps(gather(args.repo, args.issue, args.environment), indent=2))
            return 0
        if args.state:
            state = json.loads(read(args.state))
        elif args.issue is not None:
            state = gather(args.repo, args.issue, args.environment)
        else:
            parser.error("conflicts needs --state or --issue")
        if args.owner:
            state["owner"] = args.owner
        if args.issue is not None and state["issue"]["number"] != args.issue:
            raise ValueError
        findings = decide(state, fresh_hours=args.fresh_hours)
    except (OSError, RuntimeError, ValueError, KeyError, TypeError, AttributeError):
        print("BLOCK incomplete ownership evidence. Check REST, origin and local claim access.", file=sys.stderr)
        return 4
    for finding in findings:
        print(f"{'BLOCK' if finding['blocking'] else 'INFO '} {finding['kind']}: {finding['detail']}")
    return 4 if any(finding["blocking"] for finding in findings) else 0


if __name__ == "__main__":
    sys.exit(main())

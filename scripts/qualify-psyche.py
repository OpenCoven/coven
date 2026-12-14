#!/usr/bin/env python3
"""Qualify this Coven revision against the Psyche revision it records, with one command.

Builds Coven at the checkout's HEAD and Psyche at the revision named in
scripts/psyche-qualification.json, builds the predecessors that file names,
and runs every delivered owner-local Psyche route against the installed pair
on disposable state, then each refusal an owner meets when the installed
Psyche is not the pinned one. Prints one JSON report naming both source revisions,
every executable's SHA-256, and each route's result and host entry counts.

    python3 scripts/qualify-psyche.py --work "$HOME/.cache/coven-psyche-qualification"

Builds are kept under --work and reused only when the clone is still clean at
the same commit. Pass --psyche-source <clone> to read Psyche from a local
repository instead of fetching it. Use --only <route> to rerun one route and
--logs <directory> to keep every route's output.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

REPO = Path(__file__).resolve().parents[1]
RECORD = "scripts/psyche-qualification.json"
SCHEMA = "coven.psyche-qualification.v1"
SHA = re.compile(r"[0-9a-f]{40}")
PROFILE = "profiles/authenticated-automation"
COVEN_BINS = ("coven",)
PSYCHE_BINS = ("psyche", "psyche-digest-worker", "psyche-verifier-worker")
PSYCHE_EXAMPLES = ("psyche-fault-worker",)
# The matched earlier pair each route replays against: the pre-opt-in digest pair, the pair before
# event pages, and the readers that knew the first protected profile.
PREDECESSORS = ("digest", "events", "protected")
CLOSE_CASES = ("expiry", "expiry-race", "withdrawal", "approval", "race", "issued", "rollback")
MISMATCH_CASES = ("digest", "unpinned", "newer-host")
OUTCOME_CASES = ("match", "mismatch", "lost-ack")
CHECKER_CASES = ("match", "mismatch")
STOP_CASES = ("before", "between", "race")
TIMEOUT_CASES = ("timeout", "ambiguous")
ROLE_CASES = ("pair", "before", "between", "race")
ROLE_INTERRUPT_CASES = ("before", "control", "lost-ack")


class Refusal(Exception):
    """The qualification cannot start, or its inputs disagree."""


def load_record(text: str) -> dict:
    try:
        record = json.loads(text)
    except ValueError as error:
        raise Refusal(f"{RECORD} is not JSON: {error}") from None
    if not isinstance(record, dict) or record.get("schema") != SCHEMA:
        raise Refusal(f"{RECORD} must declare schema {SCHEMA}")
    psyche = record.get("psyche")
    if not isinstance(psyche, dict) or set(psyche) != {"repository", "revision"}:
        raise Refusal(f"{RECORD} psyche must hold exactly a repository and a revision")
    pairs = record.get("predecessors")
    if not isinstance(pairs, dict) or set(pairs) != set(PREDECESSORS):
        raise Refusal(f"{RECORD} predecessors must hold exactly the {', '.join(PREDECESSORS)} pairs")
    if set(record) != {"schema", "psyche", "predecessors"}:
        raise Refusal(f"{RECORD} has unknown members")
    revisions = [psyche["revision"]]
    for name, pair in pairs.items():
        if not isinstance(pair, dict) or set(pair) != {"coven", "psyche"}:
            raise Refusal(f"{RECORD} predecessor {name} must hold exactly a coven and a psyche revision")
        revisions += [pair["coven"], pair["psyche"]]
    for revision in revisions:
        if not isinstance(revision, str) or not SHA.fullmatch(revision):
            raise Refusal(f"{RECORD} names {revision!r}, which is not a full commit")
    if not isinstance(psyche["repository"], str) or not psyche["repository"].startswith("https://"):
        raise Refusal(f"{RECORD} psyche repository must be an https URL")
    return record


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def run(args, **kwargs):
    return subprocess.run([str(a) for a in args], capture_output=True, **kwargs)


def git(cwd: Path, *args: str) -> str:
    done = run(["git", "-C", cwd, *args])
    if done.returncode:
        raise Refusal(f"git {' '.join(args[:2])} failed in {cwd}: {done.stderr.decode(errors='replace').strip()[:300]}")
    return done.stdout.decode().strip()


def toolchain_env() -> dict:
    """Prefer rustup's shims so each clone's rust-toolchain file selects its own compiler."""
    env = dict(os.environ)
    shims = Path.home() / ".cargo" / "bin"
    if shims.is_dir():
        env["PATH"] = str(shims) + os.pathsep + env.get("PATH", "")
    return env


class Builder:
    """Detached, clean clones under one work directory, built once per commit."""

    def __init__(self, work: Path, cargo: str, sources: dict):
        self.work, self.cargo, self.sources = work, cargo, sources

    def clone(self, repository: str, revision: str) -> Path:
        path = self.work / f"{repository}-{revision[:12]}"
        if not (path / ".git").exists():
            path.mkdir(parents=True, exist_ok=True)
            git(path, "init", "--quiet")
            git(path, "fetch", "--quiet", "--depth", "1", self.sources[repository], revision)
            git(path, "checkout", "--quiet", "--detach", "FETCH_HEAD")
        head = git(path, "rev-parse", "HEAD")
        if head != revision:
            raise Refusal(f"{path} is at {head}, not {revision}")
        if git(path, "status", "--porcelain", "--untracked-files=no"):
            raise Refusal(f"{path} has local changes; remove it to rebuild")
        return path

    def build(self, repository: str, revision: str, package: str, bins, examples=()) -> dict:
        path = self.clone(repository, revision)
        outputs = {name: path / "target" / "debug" / name for name in bins}
        outputs.update({name: path / "target" / "debug" / "examples" / name for name in examples})
        stamp = path / "target" / "debug" / ".qualified-build"
        if not (stamp.is_file() and stamp.read_text() == revision and all(p.is_file() for p in outputs.values())):
            env = toolchain_env()
            if repository == "coven":
                env["COVEN_BUILD_COMMIT"] = revision
            command = [self.cargo, "build", "--locked", "-p", package]
            for name in bins:
                command += ["--bin", name]
            for name in examples:
                command += ["--example", name]
            done = subprocess.run(command, cwd=path, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            if done.returncode or not all(p.is_file() for p in outputs.values()):
                tail = done.stderr.decode(errors="replace").strip().splitlines()[-3:]
                raise Refusal(f"building {repository} {revision[:12]} failed: {' | '.join(tail)[:500]}")
            stamp.write_text(revision)
        return {"revision": revision, "source": path,
                "executables": {name: {"path": p, "sha256": sha256(p)} for name, p in outputs.items()}}


def counts(value, found):
    """Collect each distinct member named as a count or as entries: the routes' independent host observations."""
    if isinstance(value, dict):
        for key, item in value.items():
            if "count" in key.lower() or "entries" in key.lower():
                if {key: item} not in found:
                    found.append({key: item})
            else:
                counts(item, found)
    elif isinstance(value, list):
        for item in value:
            counts(item, found)


def run_route(name: str, script: Path, arguments, timeout: int, logs: Path | None = None) -> dict:
    started = time.monotonic()
    # Assertions carry the checks in several route scripts. A caller's environment must not
    # silently disable them even though this command itself never passes -O.
    command = [sys.executable, "-B", script, *arguments]
    env = toolchain_env()
    env.pop("PYTHONOPTIMIZE", None)
    try:
        done = run(command, cwd=script.parent, timeout=timeout, env=env)
        code, out, err = done.returncode, done.stdout, done.stderr
    except subprocess.TimeoutExpired as expired:
        code, out, err = None, expired.stdout or b"", expired.stderr or b""
    if logs is not None:
        (logs / f"{name}.stdout").write_bytes(out)
        (logs / f"{name}.stderr").write_bytes(err)
    observations, host_counts = 0, []
    for line in out.decode(errors="replace").splitlines():
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict):
            observations += 1
            counts(value, host_counts)
    result = {"route": name, "exit": code, "seconds": round(time.monotonic() - started, 1),
              "observations": observations, "hostCounts": host_counts}
    if code != 0:
        text = err.decode(errors="replace").strip().splitlines()
        result["error"] = (text or ["timed out" if code is None else "no diagnostic"])[-1][:400]
    return result


def routes(coven: dict, psyche: dict, before: dict):
    """Every delivered owner-local route, as (name, script, arguments)."""
    profile = psyche["source"] / PROFILE
    exe = lambda build, name: build["executables"][name]["path"]
    pair = ["--coven", exe(coven, "coven"), "--psyche", exe(psyche, "psyche")]
    workers = ["--digest", exe(psyche, "psyche-digest-worker"), "--verifier", exe(psyche, "psyche-verifier-worker")]
    previous = lambda name: ["--previous-coven", exe(before[name][0], "coven"),
                             "--previous-psyche", exe(before[name][1], "psyche")]
    yield "digest", profile / "qualify_installed.py", pair
    yield ("events", coven["source"] / "scripts" / "qualify-psyche-events.py",
           ["--profile", profile / "qualify_installed.py", *pair, *previous("events")])
    yield "pair", profile / "qualify_pair.py", [*pair, *workers]
    yield "pair-lost-ack", profile / "qualify_pair.py", [*pair, *workers, "--lose-dispatch-ack"]
    yield "protected", profile / "qualify_protected.py", [*pair, *workers, *previous("digest")]
    yield "protected-expiry", profile / "qualify_protected.py", [*pair, *workers, *previous("digest"), "--expiry-only"]
    for case in CLOSE_CASES:
        yield (f"protected-close-{case}", profile / "qualify_protected_close.py",
               ["--case", case, *pair, *workers, *previous("protected")])
    for journey in ("operation", "mission"):
        yield (f"retention-{journey}", coven["source"] / "scripts" / "qualify-psyche-retention.py",
               ["--profile", profile / "qualify_installed.py", *pair, "--only", journey])
    for case in MISMATCH_CASES:
        yield (f"mismatch-{case}", coven["source"] / "scripts" / "qualify-psyche-mismatch.py",
               ["--profile", profile / "qualify_installed.py", *pair, "--only", case])
    yield "project-mismatch", profile / "qualify_project_mismatch.py", pair
    for case in OUTCOME_CASES:
        arguments = [*pair, *workers, "--expectation", "mismatch" if case == "lost-ack" else case]
        if case == "lost-ack":
            arguments.append("--lose-dispatch-ack")
        yield f"outcome-{case}", profile / "qualify_outcome.py", arguments
    for case in CHECKER_CASES:
        yield (f"checker-{case}", coven["source"] / "scripts" / "qualify-psyche-checker.py",
               ["--profile", profile, *pair, *workers, "--expectation", case, "--lose-dispatch-ack"])
    for case in STOP_CASES:
        yield f"stop-{case}", profile / "qualify_stop.py", [*pair, *workers, "--case", case]
    for case in TIMEOUT_CASES:
        arguments = [*pair, *workers]
        if case == "timeout":
            arguments += ["--fault-worker", exe(psyche, "psyche-fault-worker")]
        yield f"timeout-{case}", profile / "qualify_timeout.py", [*arguments, "--case", case]
    for case in ROLE_CASES:
        yield f"role-{case}", profile / "qualify_role.py", [*pair, *workers, "--case", case]
    for case in ROLE_INTERRUPT_CASES:
        yield (f"role-interrupt-{case}", profile / "qualify_role_interrupt.py",
               [*pair, *workers, "--case", case])


def identity(build: dict) -> dict:
    return {"revision": build["revision"],
            "sha256": {name: item["sha256"] for name, item in build["executables"].items()}}


def qualify(record: dict, coven_revision: str, builder: Builder, only, timeout: int, logs: Path | None = None) -> dict:
    coven = builder.build("coven", coven_revision, "coven-cli", COVEN_BINS)
    psyche = builder.build("psyche", record["psyche"]["revision"], "psyche-cli", PSYCHE_BINS, PSYCHE_EXAMPLES)
    previous = {}
    for name, pair in record["predecessors"].items():
        previous[name] = (builder.build("coven", pair["coven"], "coven-cli", COVEN_BINS),
                          builder.build("psyche", pair["psyche"], "psyche-cli", ("psyche",)))
    report = {
        "schema": "coven.psyche-qualification-report.v1",
        "coven": identity(coven),
        "psyche": identity(psyche),
        "predecessors": {name: {"coven": identity(c), "psyche": identity(p)} for name, (c, p) in previous.items()},
        "platform": " ".join(os.uname()[i] for i in (0, 2, 4)),
        "routes": [],
    }
    planned = list(routes(coven, psyche, previous))
    unknown = sorted(set(only or ()) - {name for name, _, _ in planned})
    if unknown:
        raise Refusal(f"unknown route: {', '.join(unknown)}")
    for name, script, arguments in planned:
        if only and name not in only:
            continue
        if not script.is_file():
            raise Refusal(f"{script} is missing at the recorded revision")
        report["routes"].append(run_route(name, script, arguments, timeout, logs))
    report["complete"] = not only
    report["qualified"] = bool(report["routes"]) and all(r["exit"] == 0 and r["observations"] for r in report["routes"])
    return report


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--work", type=Path, required=True, help="directory that keeps the clones and builds")
    parser.add_argument("--psyche-source", type=Path, help="a local Psyche clone to fetch the recorded revisions from")
    parser.add_argument("--cargo", default="cargo", help=argparse.SUPPRESS)
    parser.add_argument("--only", action="append", help="run one route; repeat for several")
    parser.add_argument("--timeout", type=int, default=1800, help="seconds allowed for each route")
    parser.add_argument("--logs", type=Path, help="keep each route's output in this directory")
    args = parser.parse_args(argv)
    try:
        record = load_record((REPO / RECORD).read_text(encoding="utf-8"))
        if git(REPO, "status", "--porcelain", "--untracked-files=no"):
            raise Refusal("this checkout has uncommitted changes; qualify a commit")
        revision = git(REPO, "rev-parse", "HEAD")
        sources = {"coven": str(REPO), "psyche": str(args.psyche_source or record["psyche"]["repository"])}
        args.work.mkdir(parents=True, exist_ok=True)
        if args.logs:
            args.logs.mkdir(parents=True, exist_ok=True)
        report = qualify(record, revision, Builder(args.work.resolve(), args.cargo, sources), args.only, args.timeout,
                         args.logs)
    except (Refusal, OSError, subprocess.SubprocessError) as error:
        print(json.dumps({"qualified": False, "refused": str(error)}, sort_keys=True))
        return 2
    print(json.dumps(report, sort_keys=True, default=str))
    return 0 if report["qualified"] else 1


if __name__ == "__main__":
    sys.exit(main())

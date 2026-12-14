"""Require a desktop qualification from the protected Chat branch before release."""

import argparse
import base64
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tomllib


def api(endpoint):
    return json.loads(subprocess.check_output(
        ["gh", "api", "repos/OpenCoven/chat/" + endpoint], timeout=45
    ))


def distributed():
    # REST lists releases by creation date. Use publication time, including
    # releases published from older drafts. Preserve both active channels.
    channels = {}
    for page in range(1, 21):
        rows = api(f"releases?per_page=100&page={page}")
        for row in rows:
            if row["draft"] or not row["published_at"]:
                continue
            channel = "preview" if row["prerelease"] else "stable"
            if channel not in channels or row["published_at"] > channels[channel]["published_at"]:
                channels[channel] = row
        if len(rows) < 100:
            break
    else:
        raise ValueError("Cannot establish the full Chat release history")
    if not channels:
        raise ValueError("No distributed Chat release found")
    result = {}
    for channel, row in channels.items():
        tag = row["tag_name"]
        if not re.fullmatch(r"v[0-9][0-9a-zA-Z.+-]*", tag):
            raise ValueError("Unexpected Chat release tag")
        result[channel] = {"tag": tag, "commit": api(f"commits/{tag}")["sha"],
                           "releaseId": row["id"]}
    return result


def candidate(root, tag):
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
    threads, = [p for p in packages if p["name"] == "coven-threads-core"]
    revision = threads["source"].split("#")[-1]
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("Missing pinned Threads revision")
    models = (root / "crates/coven-client/src/models.rs").read_text()
    protocol, = re.findall(r'^pub const PROTOCOL_VERSION: &str = "([^"]+)";', models, re.M)
    engine = (root / "crates/coven-cli/engine.lock").read_bytes()
    return {"tag": tag, "commit": sha, "threads": revision, "daemon": protocol,
            "engine": tomllib.loads(engine.decode())["version"],
            "engineLockSha256": hashlib.sha256(engine).hexdigest()}


def verify(expected, record):
    if record.get("contract") != expected:
        raise ValueError("Chat qualification is stale or belongs to another candidate")
    for key in ("migration", "daemon", "engine", "onboarding", "continuity"):
        if record.get("passed", {}).get(key) is not True:
            raise ValueError(f"Missing desktop qualification for {key}")
    if not re.fullmatch(r"https://github.com/OpenCoven/(chat|coven)/(issues|pull|actions/runs)/[1-9][0-9]*(#[a-zA-Z0-9-]+)?",
                        record.get("evidence", "")):
        raise ValueError("Missing qualification evidence link")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("--source", type=Path, default=Path("."))
    parser.add_argument("--describe", action="store_true")
    args = parser.parse_args()
    contract = {"cli": candidate(args.source, args.tag), "chat": distributed()}
    print(json.dumps(contract, indent=2), flush=True)
    if args.describe:
        return
    path = "docs/cli-qualification/" + contract["cli"]["commit"] + ".json"
    print(f"Checking OpenCoven/chat main at {path}", flush=True)
    try:
        content = api(f"contents/{path}?ref=main")
    except subprocess.SubprocessError as error:
        raise SystemExit("Cannot verify Chat qualification. Check access and the reviewed "
                         "record described in docs/reference/releasing.md.") from error
    verify(contract, json.loads(base64.b64decode(content["content"])))
    print("Desktop release qualification matched Chat blob", content["sha"])


if __name__ == "__main__":
    main()

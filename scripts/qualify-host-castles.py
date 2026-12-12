#!/usr/bin/env python3
"""Qualify an installed Coven CLI against the coven-host revision this checkout pins.

One command reruns the installed Castle journeys. It reads the pin from
crates/coven-cli/Cargo.toml and Cargo.lock, takes the journeys from coven-host
at exactly that revision, runs them against the given installed binary on
disposable state, and prints one JSON report naming both revisions, the
binary's SHA-256 and every journey's result.

    python3 scripts/qualify-host-castles.py --coven "$(command -v coven)" \\
        --coven-revision <40-hex commit the binary was built from>

Pass --host-source <checkout> to read coven-host from a local clone instead
of fetching it. Nothing is written outside a temporary directory.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import signal
import subprocess
import sys
import tempfile
import time

REPO = Path(__file__).resolve().parents[1]
HOST_URL = "https://github.com/OpenCoven/coven-host"
MANIFEST = "crates/coven-cli/Cargo.toml"
LOCK = "Cargo.lock"
# Installed-CLI journeys shipped by coven-host. Each takes the binary as its only argument.
JOURNEYS = (
    "tests/test_named_castles.py",
    "tests/installed_profile_recovery.py",
    "tests/installed_deletion.py",
    "tests/test_multi_client.py",
)
SHA = re.compile(r"[0-9a-f]{40}")


class Refusal(Exception):
    """The qualification cannot start, or its inputs disagree."""


def manifest_pin(text: str) -> str:
    """The coven-host revision named by the CLI manifest."""
    found = re.findall(
        r'^coven-host\s*=\s*\{[^}\n]*\bgit\s*=\s*"' + re.escape(HOST_URL) + r'(?:\.git)?"[^}\n]*\brev\s*=\s*"([^"]+)"',
        text,
        flags=re.MULTILINE,
    )
    if len(found) != 1:
        raise Refusal(f"{MANIFEST} must name exactly one coven-host git revision; found {len(found)}")
    if not SHA.fullmatch(found[0]):
        raise Refusal(f"{MANIFEST} pins coven-host to {found[0]!r}, which is not a full commit")
    return found[0]


def lock_pin(text: str) -> str:
    """The coven-host revision the lockfile resolved."""
    found = set(re.findall(
        r'source = "git\+' + re.escape(HOST_URL) + r'(?:\.git)?\?rev=([0-9a-f]+)#([0-9a-f]+)"', text))
    if len(found) != 1:
        raise Refusal(f"{LOCK} must resolve exactly one coven-host source; found {len(found)}")
    requested, resolved = next(iter(found))
    if requested != resolved or not SHA.fullmatch(resolved):
        raise Refusal(f"{LOCK} resolves coven-host {requested} to {resolved}")
    return resolved


def pinned_revision(read) -> str:
    """The single revision both files agree on. `read` returns a tracked file's text."""
    manifest, lock = manifest_pin(read(MANIFEST)), lock_pin(read(LOCK))
    if manifest != lock:
        raise Refusal(f"{MANIFEST} pins coven-host {manifest} but {LOCK} resolves {lock}")
    return manifest


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def native_executable(binary: Path) -> Path:
    """Follow an npm wrapper to the native executable it launches, when there is one."""
    resolved = binary.resolve(strict=True)
    if resolved.suffix != ".js":
        return resolved
    # The bundled wrapper forwards every argument to the CLI. Only infer its
    # native path when its resolver matches the checked-in implementation.
    packaged = REPO / "packages/cli/bin/coven.js"
    if resolved.read_bytes() == packaged.read_bytes():
        result = run(["node", "-p", "process.platform + '/' + process.arch"], timeout=60)
        target = os.fsdecode(result.stdout).strip()
        if result.returncode or not re.fullmatch(r"[a-z0-9]+/[a-z0-9]+", target):
            raise Refusal("cannot determine the packaged wrapper's Node platform")
        native = resolved.parents[1] / "native" / target / ("coven.exe" if os.name == "nt" else "coven")
        if not native.is_file() or not os.access(native, os.X_OK):
            raise Refusal("packaged wrapper has no executable for this platform")
        return native.resolve(strict=True)
    # Use the wrapper's platform selection and Node resolution, including
    # hoisted packages and the nested dependency preferred over a sibling.
    result = run([resolved, "--print-native-binary-path"], timeout=60)
    paths = os.fsdecode(result.stdout).splitlines()
    if result.returncode or len(paths) != 1 or not Path(paths[0]).is_absolute() or not Path(paths[0]).is_file():
        raise Refusal("npm wrapper did not resolve a native executable")
    return Path(paths[0]).resolve(strict=True)


def embeds(path: Path, revision: str) -> bool:
    needle, tail = revision.encode(), b""
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            if needle in tail + block:
                return True
            tail = block[-len(needle):]
    return False


def run(args, **kwargs):
    return subprocess.run([str(a) for a in args], capture_output=True, **kwargs)


def git(cwd: Path, *args: str) -> str:
    done = run(["git", "-C", cwd, *args])
    if done.returncode:
        raise Refusal(f"git {' '.join(args[:2])} failed in {cwd}: {done.stderr.decode(errors='replace').strip()[:300]}")
    return done.stdout.decode()


def export_journeys(revision: str, source: Path | None, into: Path) -> None:
    """Write coven-host's tests/ at exactly `revision` under `into`."""
    if source is None:
        source = into / "coven-host.git"
        done = run(["git", "init", "--quiet", "--bare", source])
        if done.returncode:
            raise Refusal("could not create a scratch repository for coven-host")
        git(source, "fetch", "--quiet", "--depth", "1", HOST_URL, revision)
    resolved = git(source, "rev-parse", "--verify", revision + "^{commit}").strip()
    if resolved != revision:
        raise Refusal(f"coven-host resolved {revision} to {resolved}")
    archive = into / "tests.tar"
    with archive.open("wb") as handle:
        done = subprocess.run(["git", "-C", str(source), "archive", "--format=tar", revision, "tests"], stdout=handle,
                              stderr=subprocess.PIPE)
    if done.returncode:
        raise Refusal(f"coven-host {revision} has no tests directory: {done.stderr.decode(errors='replace')[:200]}")
    done = run(["tar", "-xf", archive, "-C", into])
    if done.returncode:
        raise Refusal("could not unpack the coven-host journeys")
    missing = [name for name in JOURNEYS if not (into / name).is_file()]
    if missing:
        raise Refusal(f"coven-host {revision} lacks {', '.join(missing)}")


# Two Darwin journeys explicitly choose /tmp for short socket paths. Keep
# their temporary profiles inside our short private root even on timeout.
JOURNEY_MAIN = """
import runpy, sys, tempfile
sys.argv = sys.argv[1:]
original = tempfile.TemporaryDirectory
def private_directory(*args, **kwargs):
    kwargs['dir'] = tempfile.gettempdir()
    return original(*args, **kwargs)
tempfile.TemporaryDirectory = private_directory
runpy.run_path(sys.argv[0], run_name='__main__')
"""


def stop_profiles(binary: Path, scratch: Path, env: dict) -> None:
    """Detached daemons escape the journey group. Stop them through their own CLI."""
    for state in scratch.rglob("daemon.json"):
        if state.is_symlink() or state.resolve() != state or not state.is_file():
            raise Refusal("unsafe daemon state in the journey directory")
        stopped = run([binary, "daemon", "stop"], env=dict(env, COVEN_HOME=str(state.parent)), timeout=45)
        if stopped.returncode:
            raise Refusal("could not stop a disposable journey daemon")


def run_journey(script: Path, binary: Path, scratch: Path, timeout: int) -> dict:
    scratch = scratch.resolve(strict=True)
    env = dict(os.environ, TMPDIR=str(scratch), TEMP=str(scratch), TMP=str(scratch), PYTHONDONTWRITEBYTECODE="1")
    for name in ("COVEN_HOME", "COVEN_HOST_STATE", "PYTHONOPTIMIZE"):
        env.pop(name, None)
    started = time.monotonic()
    command = [sys.executable, "-B", "-c", JOURNEY_MAIN, script.name, str(binary)]
    with subprocess.Popen(command, cwd=script.parent, env=env, start_new_session=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            out, err = proc.communicate(timeout=timeout)
            code = proc.returncode
        except subprocess.TimeoutExpired:
            # Kill the whole private group before reaping its leader. A detached
            # daemon may keep pipes open, so stop it before draining output.
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait(timeout=30)
            stop_profiles(binary, scratch, env)
            out, err = proc.communicate(timeout=10)
            code = None
    lines = out.decode(errors="replace").splitlines()
    result = {
        "journey": script.name,
        "exit": code,
        "seconds": round(time.monotonic() - started, 1),
        "passed": [line for line in lines if line.startswith("PASS")],
    }
    if code != 0:
        result["error"] = (err.decode(errors="replace").strip().splitlines() or ["timed out" if code is None else ""])[-1][:400]
    return result


def qualify(binary: Path, revision: str, coven_revision: str | None, host_source: Path | None, timeout: int) -> dict:
    binary = binary.absolute()
    native = native_executable(binary)
    if coven_revision is not None:
        if not SHA.fullmatch(coven_revision):
            raise Refusal("--coven-revision takes a full 40-character commit")
        if not embeds(native, coven_revision):
            raise Refusal(f"{native} does not embed Coven revision {coven_revision}")
    version = run([binary, "--version"], timeout=60)
    if version.returncode:
        raise Refusal(f"{binary} --version exited {version.returncode}")
    report = {
        "covenHostRevision": revision,
        "covenRevision": coven_revision,
        "covenVersion": version.stdout.decode(errors="replace").strip(),
        "covenSha256": sha256(native),
        "platform": f"{platform.system()} {platform.release()} {platform.machine()}",
        "journeys": [],
    }
    # Darwin counts the whole profile path against its Unix socket limit, so keep the scratch root short.
    base = "/private/tmp" if sys.platform == "darwin" else None
    with tempfile.TemporaryDirectory(prefix="chq-", dir=base) as temp:
        work = Path(temp).resolve()
        export_journeys(revision, host_source, work)
        scratch = work / "t"
        scratch.mkdir()
        # Peers are stopped by PID. A synchronous JS wrapper can exit on
        # SIGTERM while leaving the native server alive with open pipes.
        # Run exactly the native executable whose digest we report.
        for name in JOURNEYS:
            report["journeys"].append(run_journey(work / name, native, scratch, timeout))
    report["qualified"] = all(j["exit"] == 0 and j["passed"] for j in report["journeys"])
    return report


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--coven", type=Path, required=True, help="the installed coven executable or npm wrapper")
    parser.add_argument("--coven-revision", help="require the executable to embed this full Coven commit, and read the pin at it")
    parser.add_argument("--host-source", type=Path, help="a local coven-host clone to read the pinned revision from")
    parser.add_argument("--timeout", type=int, default=900, help="seconds allowed for each journey")
    args = parser.parse_args(argv)
    try:
        if args.coven_revision:
            revision = pinned_revision(lambda path: git(REPO, "show", f"{args.coven_revision}:{path}"))
        else:
            revision = pinned_revision(lambda path: (REPO / path).read_text(encoding="utf-8"))
        report = qualify(args.coven, revision, args.coven_revision, args.host_source, args.timeout)
    except (Refusal, OSError, subprocess.SubprocessError) as error:
        print(json.dumps({"qualified": False, "refused": str(error)}, sort_keys=True))
        return 2
    print(json.dumps(report, sort_keys=True))
    return 0 if report["qualified"] else 1


if __name__ == "__main__":
    sys.exit(main())

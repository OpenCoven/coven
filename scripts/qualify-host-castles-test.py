#!/usr/bin/env python3
"""Tests for the one-command installed Castle qualification."""
from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("qualify-host-castles.py")
spec = importlib.util.spec_from_file_location("qualify_host_castles", SCRIPT)
qualify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(qualify)

PIN = "d031b333498c06250fd9410f702401851caa330f"
OTHER = "e455ee4000000000000000000000000000000000"
MANIFEST = f'coven-host = {{ git = "https://github.com/OpenCoven/coven-host", rev = "{PIN}", version = "0.1.0" }}\n'
LOCK = f'source = "git+https://github.com/OpenCoven/coven-host?rev={PIN}#{PIN}"\n'


def reader(manifest=MANIFEST, lock=LOCK):
    return lambda path: manifest if path.endswith("Cargo.toml") else lock


class Pin(unittest.TestCase):
    def test_manifest_and_lock_agree_on_one_full_commit(self):
        self.assertEqual(qualify.pinned_revision(reader()), PIN)

    def test_this_checkout_pins_one_revision(self):
        revision = qualify.pinned_revision(lambda path: (qualify.REPO / path).read_text(encoding="utf-8"))
        self.assertRegex(revision, r"^[0-9a-f]{40}$")

    def test_disagreement_between_manifest_and_lock_is_refused(self):
        with self.assertRaisesRegex(qualify.Refusal, "but Cargo.lock resolves"):
            qualify.pinned_revision(reader(lock=LOCK.replace(PIN, OTHER)))

    def test_branch_tag_or_short_revision_is_refused(self):
        for value in ("main", "v0.1.2", PIN[:12]):
            with self.subTest(value=value), self.assertRaisesRegex(qualify.Refusal, "not a full commit"):
                qualify.manifest_pin(MANIFEST.replace(PIN, value))

    def test_missing_or_duplicated_dependency_is_refused(self):
        for text in ("", MANIFEST * 2, MANIFEST.replace("OpenCoven/coven-host", "example/coven-host")):
            with self.subTest(text=text[:40]), self.assertRaisesRegex(qualify.Refusal, "exactly one"):
                qualify.manifest_pin(text)

    def test_lock_that_resolved_another_commit_is_refused(self):
        with self.assertRaisesRegex(qualify.Refusal, "resolves coven-host"):
            qualify.lock_pin(LOCK.replace("#" + PIN, "#" + OTHER))


class Journeys(unittest.TestCase):
    """Run the real driver against a disposable coven-host repository and a stand-in binary."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.binary = self.root / "coven"
        self.coven_revision = "a" * 40
        self.binary.write_text(f"#!/bin/sh\n# built from {self.coven_revision}\necho 'coven v9.9.9 (test)'\n")
        self.binary.chmod(self.binary.stat().st_mode | stat.S_IXUSR)
        self.host = self.root / "coven-host"
        (self.host / "tests").mkdir(parents=True)
        self.git("init", "--quiet", "--initial-branch=main")
        for name in qualify.JOURNEYS:
            self.journey(name, 'print("PASS " + __file__.rsplit("/", 1)[-1])')
        self.revision = self.commit("journeys")

    def git(self, *args):
        env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
                   GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
        return subprocess.run(["git", "-C", str(self.host), "-c", "commit.gpgsign=false", *args], check=True,
                              capture_output=True, env=env).stdout.decode().strip()

    def journey(self, name, body):
        (self.host / name).write_text("import os, sys\n" + body + "\n")

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "--quiet", "-m", message)
        return self.git("rev-parse", "HEAD")

    def test_passing_journeys_qualify_and_name_both_revisions_and_the_binary(self):
        report = qualify.qualify(self.binary, self.revision, self.coven_revision, self.host, 60)
        self.assertTrue(report["qualified"])
        self.assertEqual(report["covenHostRevision"], self.revision)
        self.assertEqual(report["covenRevision"], self.coven_revision)
        self.assertEqual(report["covenSha256"], qualify.sha256(self.binary))
        self.assertEqual(report["covenVersion"], "coven v9.9.9 (test)")
        self.assertEqual([j["journey"] for j in report["journeys"]], [Path(n).name for n in qualify.JOURNEYS])
        self.assertTrue(all(j["exit"] == 0 and len(j["passed"]) == 1 for j in report["journeys"]))

    def test_journeys_come_from_the_pinned_commit_not_the_checkout(self):
        self.journey(qualify.JOURNEYS[0], "sys.exit(7)")
        later = self.commit("a later, failing journey")
        self.assertTrue(qualify.qualify(self.binary, self.revision, None, self.host, 60)["qualified"])
        report = qualify.qualify(self.binary, later, None, self.host, 60)
        self.assertFalse(report["qualified"])
        self.assertEqual(report["journeys"][0]["exit"], 7)
        self.assertEqual([j["exit"] for j in report["journeys"][1:]], [0, 0, 0], "later journeys still run")

    def test_journey_that_exits_zero_without_a_pass_line_does_not_qualify(self):
        self.journey(qualify.JOURNEYS[1], "pass")
        self.assertFalse(qualify.qualify(self.binary, self.commit("silent"), None, self.host, 60)["qualified"])

    def test_failing_journey_is_reported_and_later_journeys_still_run(self):
        self.journey(qualify.JOURNEYS[1], "import sys; print('PASS early'); print('lost the peer', file=sys.stderr); sys.exit(3)")
        report = qualify.qualify(self.binary, self.commit("failing"), None, self.host, 60)
        self.assertFalse(report["qualified"])
        self.assertEqual([journey["exit"] for journey in report["journeys"]], [0, 3, 0, 0])
        self.assertEqual(report["journeys"][1]["error"], "lost the peer")
        self.assertEqual(report["journeys"][1]["passed"], ["PASS early"])

    def test_journeys_receive_the_binary_and_no_inherited_profile(self):
        self.journey(qualify.JOURNEYS[2], 'assert "COVEN_HOME" not in os.environ and "COVEN_HOST_STATE" not in os.environ\n'
                                          'assert os.path.isfile(sys.argv[1]) and os.path.isdir(os.environ["TMPDIR"])\n'
                                          'print("PASS isolated")')
        revision = self.commit("isolation probe")
        previous = {name: os.environ.get(name) for name in ("COVEN_HOME", "COVEN_HOST_STATE")}
        os.environ.update(COVEN_HOME="/nonexistent/profile", COVEN_HOST_STATE="/nonexistent/state")
        try:
            report = qualify.qualify(self.binary, revision, None, self.host, 60)
        finally:
            for name, value in previous.items():
                os.environ.pop(name, None) if value is None else os.environ.__setitem__(name, value)
        self.assertEqual(report["journeys"][2]["passed"], ["PASS isolated"])

    def test_binary_built_from_another_commit_is_refused_before_any_journey(self):
        with self.assertRaisesRegex(qualify.Refusal, "does not embed Coven revision"):
            qualify.qualify(self.binary, self.revision, "b" * 40, self.host, 60)

    def test_unknown_host_revision_and_missing_journey_are_refused(self):
        with self.assertRaises(qualify.Refusal):
            qualify.qualify(self.binary, "c" * 40, None, self.host, 60)
        (self.host / qualify.JOURNEYS[3]).unlink()
        with self.assertRaisesRegex(qualify.Refusal, "lacks tests/test_multi_client.py"):
            qualify.qualify(self.binary, self.commit("dropped a journey"), None, self.host, 60)

    def test_timeout_is_reported_as_a_failed_journey(self):
        self.journey(qualify.JOURNEYS[0], "import time; time.sleep(30)")
        report = qualify.qualify(self.binary, self.commit("hang"), None, self.host, 1)
        self.assertFalse(report["qualified"])
        self.assertIsNone(report["journeys"][0]["exit"])

    def test_wrapper_resolves_the_platform_binary_in_nested_and_hoisted_installs(self):
        wrapper = self.root / "lib/node_modules/@opencoven/cli/bin/coven.js"
        wrapper.parent.mkdir(parents=True)
        wrapper.write_bytes((qualify.REPO / "npm/coven/bin/coven.js").read_bytes())
        wrapper.chmod(0o755)
        with self.assertRaises(qualify.Refusal):
            qualify.native_executable(wrapper)
        package = subprocess.check_output(
            ["node", "-p", "({ 'darwin-arm64':'cli-macos', 'darwin-x64':'cli-macos-x64',"
             "'linux-x64':'cli-linux-x64' })[process.platform+'-'+process.arch]"], text=True).strip()
        for root in (wrapper.parents[2], wrapper.parents[1] / "node_modules/@opencoven"):
            native = root / package / "bin/coven"
            native.parent.mkdir(parents=True)
            native.write_text("fixture")
            self.assertEqual(qualify.native_executable(wrapper), native)

    def test_packaged_wrapper_uses_its_platform_binary_even_with_a_decoy(self):
        from shutil import copy2
        package = self.root / "packaged"
        wrapper = package / "bin/coven.js"
        wrapper.parent.mkdir(parents=True)
        source = qualify.REPO / "packages/cli"
        copy2(source / "package.json", package)
        copy2(source / "bin/coven.js", wrapper)
        wrapper.chmod(0o755)
        platform, arch = subprocess.check_output(
            ["node", "-p", "process.platform+' '+process.arch"], text=True).split()
        native = package / "native" / platform / arch / "coven"
        native.parent.mkdir(parents=True)
        copy2(self.binary, native)
        other = package / "native/decoy/other/coven"
        other.parent.mkdir(parents=True)
        other.write_text("wrong executable")
        self.journey(qualify.JOURNEYS[0], f'assert sys.argv[1] == {str(native)!r}\nprint("PASS native peer")')
        report = qualify.qualify(wrapper, self.commit("peer path"), self.coven_revision, self.host, 60)
        self.assertEqual(report["covenSha256"], qualify.sha256(native))
        self.assertTrue(report["qualified"])
        native.unlink()
        with self.assertRaises(qualify.Refusal):
            qualify.native_executable(wrapper)

    def test_relative_binary_and_optimized_environment(self):
        from unittest.mock import patch
        self.journey(qualify.JOURNEYS[0], 'assert __debug__ and os.path.isabs(sys.argv[1])\n'
                                          'if not __debug__ or not os.path.isfile(sys.argv[1]): sys.exit(3)\n'
                                          'print("PASS checked")')
        with patch.dict(os.environ, PYTHONOPTIMIZE="1"):
            report = qualify.qualify(Path(os.path.relpath(self.binary)), self.commit("relative"), None, self.host, 60)
        self.assertTrue(report["qualified"], report)

    def test_optimized_parent_cannot_turn_a_failed_assertion_into_a_pass(self):
        from unittest.mock import patch
        self.journey(qualify.JOURNEYS[0], 'assert False, "wrong route"\nprint("PASS misleading")')
        with patch.dict(os.environ, PYTHONOPTIMIZE="1"):
            result = qualify.run_journey(self.host / qualify.JOURNEYS[0], self.binary, self.root, 60)
        self.assertNotEqual(result["exit"], 0)
        self.assertIn("wrong route", result["error"])

    def test_timeout_cleans_up_the_process_group_and_stops_only_disposable_profiles(self):
        import fcntl
        from unittest.mock import patch
        scratch = self.root / "scratch"
        scratch.mkdir()
        ready = self.root / "ready"
        stopped = self.root / "stopped"
        self.binary.write_text(f'#!/bin/sh\ntest "$1 $2" = "daemon stop" || exit 1\n'
                               f'echo "$COVEN_HOME" > "{stopped}"\n')
        child = ("import fcntl,sys,time; f=open(sys.argv[1],'w'); fcntl.flock(f,fcntl.LOCK_EX); "
                 "f.write('ready'); f.flush(); time.sleep(30)")
        self.journey(qualify.JOURNEYS[0], f"""import subprocess, tempfile, time
from pathlib import Path
profile = Path(tempfile.mkdtemp()) / 'profile'
profile.mkdir()
(profile / 'daemon.json').touch()
subprocess.Popen([sys.executable, '-c', {child!r}, {str(ready)!r}])
time.sleep(30)""")
        # Deliver the timeout only after the child owns the lock.
        original = subprocess.Popen.communicate

        def communicate(proc, *args, **kwargs):
            if proc.args[0] == sys.executable and kwargs.get("timeout") == 30:
                import time
                deadline = time.monotonic() + 15
                while not ready.exists() or not ready.stat().st_size:
                    if proc.poll() is not None or time.monotonic() > deadline:
                        self.fail("child did not acquire its lock")
                    time.sleep(0.01)
                raise subprocess.TimeoutExpired(proc.args, 30)
            return original(proc, *args, **kwargs)

        with patch.object(subprocess.Popen, "communicate", communicate):
            result = qualify.run_journey(self.host / qualify.JOURNEYS[0], self.binary, scratch, 30)
        self.assertIsNone(result["exit"])
        self.assertTrue(Path(stopped.read_text().strip()).is_relative_to(scratch))
        with ready.open() as handle:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_command_line_prints_one_json_report_and_exit_status(self):
        done = subprocess.run([sys.executable, "-B", str(SCRIPT), "--coven", str(self.binary),
                               "--coven-revision", "not-a-commit"], capture_output=True)
        self.assertEqual(done.returncode, 2)
        self.assertFalse(json.loads(done.stdout)["qualified"])


if __name__ == "__main__":
    unittest.main()

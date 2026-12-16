#!/usr/bin/env python3
"""Tests for the one-command Psyche qualification driver, against disposable repositories."""
from __future__ import annotations

from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).with_name("qualify-psyche.py")
spec = importlib.util.spec_from_file_location("qualify_psyche", SCRIPT)
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)

EVENT_SCRIPT = Path(__file__).with_name("qualify-psyche-events.py")
event_spec = importlib.util.spec_from_file_location("qualify_psyche_events", EVENT_SCRIPT)
events = importlib.util.module_from_spec(event_spec)
event_spec.loader.exec_module(events)

A, B, C, D, E, F, G = (letter * 40 for letter in "abcdef0")


def record(**changes):
    value = {
        "schema": driver.SCHEMA,
        "psyche": {"repository": "https://github.com/OpenCoven/psyche", "revision": A},
        "predecessors": {"digest": {"coven": B, "psyche": C}, "events": {"coven": F, "psyche": G},
                         "protected": {"coven": D, "psyche": E}},
    }
    value.update(changes)
    return value


class Record(unittest.TestCase):
    def test_the_tracked_record_is_valid(self):
        driver.load_record((driver.REPO / driver.RECORD).read_text(encoding="utf-8"))

    def test_valid_record_round_trips(self):
        self.assertEqual(driver.load_record(json.dumps(record()))["psyche"]["revision"], A)

    def test_refusals(self):
        cases = {
            "not JSON": "{",
            "must declare schema": json.dumps(record(schema="other")),
            "not a full commit": json.dumps(record(psyche={"repository": "https://x", "revision": "main"})),
            "must be an https URL": json.dumps(record(psyche={"repository": "git@github.com:x/y", "revision": A})),
            "exactly the digest, events, protected pairs": json.dumps(
                record(predecessors={"digest": {"coven": B, "psyche": C}})),
            "exactly a coven and a psyche revision": json.dumps(record(predecessors={
                "digest": {"coven": B}, "events": {"coven": F, "psyche": G}, "protected": {"coven": D, "psyche": E}})),
            "unknown members": json.dumps(record(extra=1)),
        }
        for message, text in cases.items():
            with self.subTest(message=message), self.assertRaisesRegex(driver.Refusal, message):
                driver.load_record(text)


class EventPredecessors(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.current_coven = self.root / "current-coven"
        self.previous_coven = self.root / "previous-coven"
        self.previous_psyche = self.root / "previous-psyche"
        for path in (self.current_coven, self.previous_coven, self.previous_psyche):
            path.write_text("fixture")

    def test_historical_issuer_must_report_the_exact_current_store_refusal(self):
        home = type("Home", (), {"env": {"COVEN_HOME": str(self.root)}, "root": self.root})()
        refused = subprocess.CompletedProcess([], 1, b"", b"Error: unsupported ward_audit schema fingerprint\n")
        with mock.patch.object(events.subprocess, "run", return_value=refused) as run:
            self.assertEqual(events.historical_issuer_refusal(home, self.previous_coven),
                             "unsupported ward_audit schema fingerprint")
        run.assert_called_once_with([self.previous_coven, "daemon", "serve"], env=home.env, cwd=home.root,
                                    capture_output=True, timeout=15, check=False)
        for result in (subprocess.CompletedProcess([], 0, b"", b""),
                       subprocess.CompletedProcess([], 2, b"", refused.stderr),
                       subprocess.CompletedProcess([], -9, b"", refused.stderr),
                       subprocess.CompletedProcess([], 1, b"unexpected", refused.stderr),
                       subprocess.CompletedProcess([], 1, b"", refused.stderr + b"another failure\n"),
                       subprocess.CompletedProcess([], 1, b"", b"another failure")):
            with self.subTest(result=result), mock.patch.object(events.subprocess, "run", return_value=result), \
                    self.assertRaises(AssertionError):
                events.historical_issuer_refusal(home, self.previous_coven)

    def test_predecessor_check_never_starts_the_historical_issuer_on_the_current_home(self):
        current_coven, result = self.current_coven, {"executionId": "psyche-execution:fixture"}

        class Home:
            coven = current_coven
            bridge = self.root / "bridge"

            @contextmanager
            def running(inner):
                self.assertEqual(inner.coven, current_coven)
                yield

            def action(inner, command, expected=None):
                if expected == 422:
                    return "CAPABILITY_UNSUPPORTED"
                if command == "dispatch":
                    return {"result": result}
                raise AssertionError(command)

            def count(inner):
                return 1

        Home.bridge.mkdir()
        profile = {"write_private": mock.Mock(), "digest": mock.Mock(return_value="sha256:legacy")}
        with mock.patch.object(events, "historical_issuer_refusal",
                               return_value="unsupported ward_audit schema fingerprint") as refusal:
            observed = events.qualify_predecessors(Home(), self.previous_coven, self.previous_psyche, current_coven,
                                                   profile, {"action": "events"}, "dispatch", result)
        refusal.assert_called_once()
        self.assertEqual(observed, ("unsupported ward_audit schema fingerprint", True))
        profile["write_private"].assert_called_once()


FAKE_CARGO = """#!/bin/sh
# Stand-in for cargo: writes one executable per --bin or --example that records the commit it was built at.
echo "$PWD $*" >> "{log}"
[ -f fail-build ] && {{ echo "error: could not compile" >&2; exit 101; }}
mkdir -p target/debug
while [ $# -gt 0 ]; do
  if [ "$1" = "--bin" ]; then
    printf '#!/bin/sh\\n# %s %s %s\\n' "$2" "$(git rev-parse HEAD)" "${{COVEN_BUILD_COMMIT:-none}}" > "target/debug/$2"
    chmod +x "target/debug/$2"; shift
  elif [ "$1" = "--example" ]; then
    mkdir -p target/debug/examples
    printf '#!/bin/sh\\n# %s %s %s\\n' "$2" "$(git rev-parse HEAD)" "${{COVEN_BUILD_COMMIT:-none}}" > "target/debug/examples/$2"
    chmod +x "target/debug/examples/$2"; shift
  fi
  shift
done
"""
ROUTE = """import json, sys
args = sys.argv[1:]
print(json.dumps({{"observation": "{name}", "workerDispatchCounts": [0, 1, 1], "args": args}}))
print(json.dumps({{"control": "repeat", "workerDispatchCounts": [0, 1, 1], "nested": {{"workerEntries": [1, 1]}}}}))
{tail}
"""


class Drive(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.log = self.root / "cargo.log"
        self.cargo = self.root / "cargo"
        self.cargo.write_text(FAKE_CARGO.format(log=self.log))
        self.cargo.chmod(self.cargo.stat().st_mode | stat.S_IXUSR)
        self.coven, self.psyche = self.root / "coven-src", self.root / "psyche-src"
        (self.coven / "scripts").mkdir(parents=True)
        (self.psyche / driver.PROFILE).mkdir(parents=True)
        for repo in (self.coven, self.psyche):
            self.git(repo, "init", "--quiet", "--initial-branch=main")
        self.script(self.coven / "scripts/qualify-psyche-events.py", "events")
        self.script(self.coven / "scripts/qualify-psyche-retention.py", "retention")
        self.script(self.coven / "scripts/qualify-psyche-mismatch.py", "mismatch")
        self.script(self.coven / "scripts/qualify-psyche-checker.py", "checker")
        for name in ("qualify_installed", "qualify_pair", "qualify_protected", "qualify_protected_close",
                     "qualify_project_mismatch", "qualify_outcome", "qualify_stop", "qualify_timeout",
                     "qualify_role", "qualify_role_interrupt"):
            self.script(self.psyche / driver.PROFILE / f"{name}.py", name)
        self.old_coven, self.old_psyche = self.commit(self.coven, "old"), self.commit(self.psyche, "old")
        self.mid_coven, self.mid_psyche = self.commit(self.coven, "mid"), self.commit(self.psyche, "mid")
        self.late_coven, self.late_psyche = self.commit(self.coven, "late"), self.commit(self.psyche, "late")
        (self.coven / "note").write_text("newer")
        (self.psyche / "note").write_text("newer")
        self.new_coven, self.new_psyche = self.commit(self.coven, "new"), self.commit(self.psyche, "new")
        self.record = record(psyche={"repository": "https://github.com/OpenCoven/psyche", "revision": self.new_psyche},
                             predecessors={"digest": {"coven": self.old_coven, "psyche": self.old_psyche},
                                           "events": {"coven": self.late_coven, "psyche": self.late_psyche},
                                           "protected": {"coven": self.mid_coven, "psyche": self.mid_psyche}})
        self.builder = driver.Builder(self.root / "work", str(self.cargo),
                                      {"coven": str(self.coven), "psyche": str(self.psyche)})

    def git(self, repo, *args):
        env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
                   GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
        return subprocess.run(["git", "-C", str(repo), "-c", "commit.gpgsign=false", *args], check=True,
                              capture_output=True, env=env).stdout.decode().strip()

    def script(self, path, name, tail=""):
        path.write_text(ROUTE.format(name=name, tail=tail))

    def commit(self, repo, message):
        self.git(repo, "add", "-A")
        self.git(repo, "commit", "--quiet", "--allow-empty", "-m", message)
        return self.git(repo, "rev-parse", "HEAD")

    def qualify(self, only=None, timeout=60):
        return driver.qualify(self.record, self.new_coven, self.builder, only, timeout)

    def test_every_route_runs_against_the_recorded_pair_and_the_report_names_it(self):
        report = self.qualify()
        self.assertTrue(report["qualified"] and report["complete"])
        self.assertEqual(report["coven"]["revision"], self.new_coven)
        self.assertEqual(report["psyche"]["revision"], self.new_psyche)
        self.assertEqual(set(report["psyche"]["sha256"]), set(driver.PSYCHE_BINS + driver.PSYCHE_EXAMPLES))
        self.assertEqual(report["predecessors"]["digest"]["coven"]["revision"], self.old_coven)
        names = [route["route"] for route in report["routes"]]
        self.assertEqual(names, ["digest", "events", "pair", "pair-lost-ack", "protected", "protected-expiry"]
                         + [f"protected-close-{case}" for case in driver.CLOSE_CASES]
                         + ["retention-operation", "retention-mission"]
                         + [f"mismatch-{case}" for case in driver.MISMATCH_CASES]
                         + [f"outcome-{case}" for case in driver.OUTCOME_CASES]
                         + [f"checker-{case}" for case in driver.CHECKER_CASES]
                         + [f"stop-{case}" for case in driver.STOP_CASES]
                         + [f"timeout-{case}" for case in driver.TIMEOUT_CASES]
                         + [f"role-{case}" for case in driver.ROLE_CASES]
                         + [f"role-interrupt-{case}" for case in driver.ROLE_INTERRUPT_CASES])
        for route in report["routes"]:
            self.assertEqual((route["exit"], route["observations"]), (0, 2), route)
            self.assertEqual(route["hostCounts"], [{"workerDispatchCounts": [0, 1, 1]}, {"workerEntries": [1, 1]}],
                             "each distinct count once, at any depth")

    def test_executables_are_built_from_detached_clones_at_the_exact_commits(self):
        self.qualify(only=["digest"])
        work = self.root / "work"
        built = (work / f"coven-{self.new_coven[:12]}/target/debug/coven").read_text()
        self.assertIn(f"coven {self.new_coven} {self.new_coven}", built, "Coven embeds its own commit")
        previous = (work / f"psyche-{self.old_psyche[:12]}/target/debug/psyche").read_text()
        self.assertIn(f"psyche {self.old_psyche} none", previous)
        fault = work / f"psyche-{self.new_psyche[:12]}/target/debug/examples/psyche-fault-worker"
        self.assertTrue(fault.is_file(), "the diagnostic worker is a Cargo example, not a bin target")
        current_build = next(line for line in self.log.read_text().splitlines()
                             if f"psyche-{self.new_psyche[:12]}" in line)
        self.assertIn("--example psyche-fault-worker", current_build)

    def test_a_finished_build_is_reused_and_a_moved_or_edited_clone_is_refused(self):
        self.qualify(only=["digest"])
        builds = len(self.log.read_text().splitlines())
        self.qualify(only=["digest"])
        self.assertEqual(len(self.log.read_text().splitlines()), builds, "no rebuild at the same commit")
        clone = self.root / "work" / f"coven-{self.new_coven[:12]}"
        (clone / "note").write_text("edited")
        with self.assertRaisesRegex(driver.Refusal, "has local changes"):
            self.qualify(only=["digest"])
        self.git(clone, "checkout", "--quiet", "--", "note")
        self.git(clone, "fetch", "--quiet", str(self.coven), self.old_coven)
        self.git(clone, "checkout", "--quiet", "--detach", self.old_coven)
        with self.assertRaisesRegex(driver.Refusal, f"not {self.new_coven}"):
            self.qualify(only=["digest"])

    def test_routes_receive_the_pair_the_workers_and_the_right_predecessors(self):
        self.logs = self.root / "logs"
        self.logs.mkdir()
        report = driver.qualify(self.record, self.new_coven, self.builder,
                                ["protected", "protected-close-rollback", "events", "retention-mission",
                                 "mismatch-newer-host"], 60, self.logs)
        self.assertFalse(report["complete"])
        work = self.root / "work"
        current = str(work / f"coven-{self.new_coven[:12]}/target/debug/coven")
        previous = {"protected": (self.old_coven, self.old_psyche), "events": (self.late_coven, self.late_psyche),
                    "protected-close-rollback": (self.mid_coven, self.mid_psyche)}
        seen = {route["route"]: json.loads((self.logs / f"{route['route']}.stdout").read_text().splitlines()[0])["args"]
                for route in report["routes"]}
        self.assertEqual(set(seen), {"protected", "protected-close-rollback", "events", "retention-mission",
                                     "mismatch-newer-host"})
        self.assertEqual(seen.pop("mismatch-newer-host"),
                         ["--profile", str(work / f"psyche-{self.new_psyche[:12]}/{driver.PROFILE}/qualify_installed.py"),
                          "--coven", current, "--psyche", str(work / f"psyche-{self.new_psyche[:12]}/target/debug/psyche"),
                          "--only", "newer-host"])
        self.assertEqual(seen.pop("retention-mission"),
                         ["--profile", str(work / f"psyche-{self.new_psyche[:12]}/{driver.PROFILE}/qualify_installed.py"),
                          "--coven", current, "--psyche", str(work / f"psyche-{self.new_psyche[:12]}/target/debug/psyche"),
                          "--only", "mission"])
        psyche = str(work / f"psyche-{self.new_psyche[:12]}/target/debug")
        self.assertEqual(seen["events"][:6], ["--profile", f"{psyche[:-13]}/{driver.PROFILE}/qualify_installed.py",
                                              "--coven", current, "--psyche", f"{psyche}/psyche"])
        for name, (coven, psyche_before) in previous.items():
            args = seen[name]
            self.assertEqual(args[args.index("--coven") + 1], current)
            self.assertEqual(args[args.index("--previous-coven") + 1],
                             str(work / f"coven-{coven[:12]}/target/debug/coven"))
            self.assertEqual(args[args.index("--previous-psyche") + 1],
                             str(work / f"psyche-{psyche_before[:12]}/target/debug/psyche"))
            if name != "events":
                self.assertEqual(args[args.index("--digest") + 1], f"{psyche}/psyche-digest-worker")
                self.assertEqual(args[args.index("--verifier") + 1], f"{psyche}/psyche-verifier-worker")
        self.assertEqual(seen["protected-close-rollback"][:2], ["--case", "rollback"])

    def test_current_pair_routes_receive_exact_profile_workers_and_case_arguments(self):
        self.logs = self.root / "current-logs"
        self.logs.mkdir()
        selected = ["outcome-lost-ack", "checker-mismatch", "stop-between", "timeout-timeout",
                    "timeout-ambiguous", "role-pair", "role-interrupt-lost-ack"]
        report = driver.qualify(self.record, self.new_coven, self.builder, selected, 60, self.logs)
        self.assertTrue(report["qualified"])
        work = self.root / "work"
        current = str(work / f"coven-{self.new_coven[:12]}/target/debug/coven")
        psyche_bin = str(work / f"psyche-{self.new_psyche[:12]}/target/debug")
        profile = str(work / f"psyche-{self.new_psyche[:12]}/{driver.PROFILE}")
        seen = {route["route"]: json.loads((self.logs / f"{route['route']}.stdout").read_text().splitlines()[0])["args"]
                for route in report["routes"]}
        for name in selected:
            self.assertEqual(seen[name][seen[name].index("--coven") + 1], current)
            self.assertEqual(seen[name][seen[name].index("--psyche") + 1], f"{psyche_bin}/psyche")
        self.assertEqual(seen["outcome-lost-ack"][-3:], ["--expectation", "mismatch", "--lose-dispatch-ack"])
        self.assertEqual(seen["checker-mismatch"][:2], ["--profile", profile])
        self.assertEqual(seen["checker-mismatch"][-3:], ["--expectation", "mismatch", "--lose-dispatch-ack"])
        self.assertEqual(seen["stop-between"][-2:], ["--case", "between"])
        self.assertEqual(seen["timeout-timeout"][-4:],
                         ["--fault-worker", f"{psyche_bin}/examples/psyche-fault-worker", "--case", "timeout"])
        self.assertNotIn("--fault-worker", seen["timeout-ambiguous"])
        self.assertEqual(seen["timeout-ambiguous"][-2:], ["--case", "ambiguous"])
        self.assertEqual(seen["role-pair"][-2:], ["--case", "pair"])
        self.assertEqual(seen["role-interrupt-lost-ack"][-2:], ["--case", "lost-ack"])

    def test_a_failing_route_does_not_qualify_and_later_routes_still_run(self):
        self.script(self.psyche / driver.PROFILE / "qualify_pair.py", "pair", "sys.exit('worker entered twice')")
        self.record["psyche"]["revision"] = self.commit(self.psyche, "regression")
        report = self.qualify()
        self.assertFalse(report["qualified"])
        failed = [route for route in report["routes"] if route["exit"] != 0]
        self.assertEqual([route["route"] for route in failed], ["pair", "pair-lost-ack"])
        self.assertEqual(failed[0]["error"], "worker entered twice")
        self.assertEqual(report["routes"][-1]["exit"], 0)

    def test_a_route_that_prints_no_observation_does_not_qualify(self):
        (self.psyche / driver.PROFILE / "qualify_installed.py").write_text("pass\n")
        self.record["psyche"]["revision"] = self.commit(self.psyche, "silent")
        self.assertFalse(self.qualify(only=["digest"])["qualified"])

    def test_parent_python_optimize_cannot_disable_route_assertions(self):
        self.script(self.psyche / driver.PROFILE / "qualify_installed.py", "digest",
                    "assert False, 'route assertions remain enabled'")
        self.record["psyche"]["revision"] = self.commit(self.psyche, "assertion control")
        before = os.environ.get("PYTHONOPTIMIZE")
        os.environ["PYTHONOPTIMIZE"] = "1"
        try:
            report = self.qualify(only=["digest"])
        finally:
            if before is None:
                os.environ.pop("PYTHONOPTIMIZE", None)
            else:
                os.environ["PYTHONOPTIMIZE"] = before
        self.assertFalse(report["qualified"])
        self.assertEqual(report["routes"][0]["exit"], 1)
        self.assertIn("route assertions remain enabled", report["routes"][0]["error"])

    def test_refused_before_any_route_runs(self):
        with self.assertRaisesRegex(driver.Refusal, "unknown route: nonsense"):
            self.qualify(only=["nonsense"])
        (self.psyche / driver.PROFILE / "qualify_pair.py").unlink()
        self.record["psyche"]["revision"] = self.commit(self.psyche, "dropped a route")
        with self.assertRaisesRegex(driver.Refusal, "missing at the recorded revision"):
            self.qualify()
        (self.psyche / "fail-build").write_text("x")
        self.record["psyche"]["revision"] = self.commit(self.psyche, "does not compile")
        with self.assertRaisesRegex(driver.Refusal, "building psyche .* failed: error: could not compile"):
            self.qualify()

    def test_route_output_is_kept_when_a_log_directory_is_given(self):
        logs = self.root / "logs"
        logs.mkdir()
        driver.qualify(self.record, self.new_coven, self.builder, ["pair"], 60, logs)
        self.assertEqual(sorted(p.name for p in logs.iterdir()), ["pair.stderr", "pair.stdout"])
        self.assertEqual(json.loads((logs / "pair.stdout").read_text().splitlines()[0])["observation"], "qualify_pair")

    def command_line(self, *extra):
        """Install the driver and a record into the disposable Coven repository and run it as a user would."""
        scripts = self.coven / "scripts"
        (scripts / SCRIPT.name).write_bytes(SCRIPT.read_bytes())
        (scripts / "psyche-qualification.json").write_text(json.dumps(self.record))
        head = self.commit(self.coven, "add the qualification driver")
        run = lambda: subprocess.run(
            [sys.executable, "-B", str(scripts / SCRIPT.name), "--work", str(self.root / "cli-work"),
             "--psyche-source", str(self.psyche), "--cargo", str(self.cargo), *extra], capture_output=True)
        return head, run

    def test_command_line_qualifies_the_commit_it_is_checked_out_at(self):
        head, run = self.command_line("--logs", str(self.root / "cli-logs"))
        done = run()
        report = json.loads(done.stdout)
        self.assertEqual((done.returncode, report["qualified"], report["complete"]), (0, True, True), done.stderr)
        self.assertEqual(report["coven"]["revision"], head)
        self.assertEqual(report["psyche"]["revision"], self.new_psyche)
        self.assertEqual(len(report["routes"]), 35)
        self.assertTrue((self.root / "cli-logs" / "retention-mission.stdout").is_file())

    def test_command_line_refuses_uncommitted_changes_and_reports_a_failed_route(self):
        _, run = self.command_line("--only", "digest")
        (self.coven / "note").write_text("edited after the commit")
        done = run()
        self.assertEqual(done.returncode, 2)
        self.assertIn("uncommitted changes", json.loads(done.stdout)["refused"])
        self.git(self.coven, "checkout", "--quiet", "--", "note")
        self.script(self.psyche / driver.PROFILE / "qualify_installed.py", "digest", "sys.exit(3)")
        self.record["psyche"]["revision"] = self.commit(self.psyche, "regression")
        _, run = self.command_line("--only", "digest")
        done = run()
        report = json.loads(done.stdout)
        self.assertEqual((done.returncode, report["qualified"], report["complete"]), (1, False, False))

    def test_timeout_is_a_failed_route(self):
        self.script(self.psyche / driver.PROFILE / "qualify_installed.py", "digest", "import time; time.sleep(30)")
        self.record["psyche"]["revision"] = self.commit(self.psyche, "hang")
        report = self.qualify(only=["digest"], timeout=2)
        self.assertFalse(report["qualified"])
        self.assertIsNone(report["routes"][0]["exit"])


if __name__ == "__main__":
    unittest.main()

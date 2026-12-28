"""Run native launch tests on a disposable host. Preserve raw rows on failure."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess
import sys
import tempfile
import time

SUITE = "pty_runner::launch_lifecycle_tests::"
CASES = {"plain": 1, "sealed": 1, "maintenance": 1, "setup": 1,
         "executor": 1, "pty": 1, "overlap": 3, "peers": 4}


def summary(text):
    rows = {}
    for line in text.splitlines():
        if not line.startswith("launch,"):
            continue
        _, iteration, case, micros, resources = line.split(",")
        key = (int(iteration), case)
        if key in rows:
            raise ValueError(f"duplicate sample {key}")
        rows[key] = int(micros), int(resources)
    expected = {(i, case) for i in range(105) for case in CASES}
    if rows.keys() != expected:
        raise ValueError(f"unexpected launch matrix ({len(rows)} rows)")
    paired = [rows[i, "sealed"][0] - rows[i, "plain"][0] for i in range(5, 105)]
    print("median paired overhead us", statistics.median(paired), flush=True)
    for case, count in CASES.items():
        values = [rows[i, case][0] for i in range(5, 105)]
        ordered = sorted(values)
        yield dict(case=case, launches=100 * count,
                   median_us=statistics.median(values),
                   p90_us=ordered[89], p95_us=ordered[94], p99_us=ordered[98],
                   maximum_us=max(values), throughput_per_s=count * 1e8 / sum(values),
                   first_10_us=statistics.median(values[:10]),
                   last_10_us=statistics.median(values[-10:]))


def idle_sample():
    # Ignore the first iostat snapshot, which covers time since boot.
    # Allow a busy hosted Mac up to five minutes to settle after compilation.
    for _ in range(15):
        text = subprocess.check_output(
            ["iostat", "-n", "0", "-c", "21", "-w", "1"], text=True, timeout=60)
        idle = [float(x) for x in re.findall(r"^ *[0-9]+ +[0-9]+ +([0-9]+) +", text, re.M)][1:]
        print("idle percentages", idle, flush=True)
        if len(idle) == 20 and min(idle) >= 75 and statistics.median(idle) >= 90:
            return True
    return False


def run_test(exe, name, env, ignored=False):
    cmd = [str(exe), "--exact", name, "--nocapture", "--test-threads=1"]
    if ignored:
        cmd.append("--ignored")
    if sys.platform == "darwin":
        cmd = ["/usr/bin/time", "-l", *cmd]
    start = time.monotonic()
    print("starting", name, flush=True)
    try:
        result = subprocess.run(cmd, env=env, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True, timeout=600)
    except subprocess.TimeoutExpired as exc:
        print((exc.stdout or b"").decode(errors="replace"), flush=True)
        raise
    print(result.stdout, flush=True)
    print(name, "elapsed seconds", time.monotonic() - start, flush=True)
    result.check_returncode()
    if "test result: ok. 1 passed;" not in result.stdout:
        raise RuntimeError(f"missing exact test {name}")
    return result.stdout


def main():
    print(platform.platform(), platform.machine(), os.cpu_count(), flush=True)
    for cmd in (["git", "rev-parse", "HEAD", "HEAD^{tree}"], ["rustc", "-Vv"]):
        subprocess.run(cmd, check=True)
    if sys.platform == "darwin":
        subprocess.run(["sysctl", "hw.memsize", "hw.logicalcpu"], check=True)
        subprocess.run(["vm_stat"], check=True)
    # The coven binary delegates to the library. Its own test harness is empty.
    unit = "coven_cli"
    targets = [unit, "process_supervisor", "automations_events_daemon",
               "windows_daemon_lifecycle" if os.name == "nt" else "smoke"]
    cmd = ["cargo", "test", "--locked", "-p", "coven-cli", "--no-run",
           "--message-format=json", "--lib"]
    for target in targets[1:]:
        cmd.extend(["--test", target])
    print("build", cmd, flush=True)
    build = subprocess.run(cmd, stdout=subprocess.PIPE, text=True)
    built = build.stdout
    if build.returncode:
        for event in map(json.loads, built.splitlines()):
            if event["reason"] == "compiler-message":
                print(event["message"]["rendered"])
        build.check_returncode()
    bins = {}
    for event in map(json.loads, built.splitlines()):
        if event.get("executable") and event["profile"]["test"]:
            bins[event["target"]["name"]] = Path(event["executable"])
    for target in targets:
        with bins[target].open("rb") as stream:
            digest = hashlib.sha256()
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
            print(target, digest.hexdigest(), flush=True)
    with tempfile.TemporaryDirectory() as home:
        env = dict(os.environ, COVEN_HOME=home)
        run_test(bins[unit], SUITE+"concurrent_strict_children_observe_independent_eof_and_cancellation", env)
        run_test(bins[unit], SUITE+"completed_pty_releases_startup_observer_before_deadline", env)
        if os.name == "nt":
            run_test(bins[unit], SUITE+"windows_pty_resource_phases", env, True)
            run_test(bins[unit], "pty_runner::tests::windows_detached_pty_stub_completes_after_terminal_replies", env)
            run_test(bins[unit], "pty_runner::tests::windows_detached_pty_timeout_fails_and_kills_descendant", env)
        elif sys.platform == "darwin":
            run_test(bins[unit], SUITE+"detached_pty_drains_short_lived_child_before_reporting_exit", env)
        run_test(bins["process_supervisor"], "supervisor_owner_eof_terminates_and_reaps_descendants", env)
        # Separate profiles in each fixture, with simultaneous requests within
        # the Unix session test. Repeat to exercise teardown and recreation.
        target, session = (("windows_daemon_lifecycle", "daemon_stop_kills_live_piped_descendants")
                           if os.name == "nt" else ("smoke", "parallel_sessions_have_independent_live_descendants"))
        for cycle in range(3):
            print("integration cycle", cycle, flush=True)
            with ThreadPoolExecutor(max_workers=2) as pool:
                automation = pool.submit(run_test, bins["automations_events_daemon"],
                                         "real_daemon_event_pages_join_and_stay_minimized", env)
                run_test(bins[target], session, env)
                automation.result()
        if os.name == "nt":
            run_test(bins["windows_daemon_lifecycle"], "abrupt_daemon_termination_kills_child_stalled_before_per_session_job_attachment", env)
            run_test(bins[unit], "pty_runner::tests::windows_kill_on_job_close_backstop_kills_descendant", env)
        else:
            for name in ["concurrent_daemon_start_commands_share_one_daemon",
                         "main_session_native_conversation_survives_real_daemon_restart",
                         "daemon_stop_terminates_live_piped_session_descendants"]:
                run_test(bins["smoke"], name, env)
        for trial in range(2):
            idle = sys.platform == "darwin" and idle_sample()
            print("trial", trial, "macOS idle eligible", idle, flush=True)
            raw = run_test(bins[unit], SUITE+"sustained_launch_qualification", env, True)
            for row in summary(raw):
                print(json.dumps(row), flush=True)


if __name__ == "__main__":
    main()

---
title: "Process launch qualification"
summary: "How to check stream ownership and measure native launch cost for Coven CLI."
read_when:
  - Adding a subprocess to a daemon request or scheduler path
  - Investigating delayed EOF, child cancellation or startup latency
source_adjacent_reason: "Maps the process creation sites and native test harness in coven-cli."
---

# Process launch qualification

A concurrently created pipe or terminal can be visible to another child between allocation and marking it close-on-exec. An extra writer delays EOF until the unrelated child exits. In [#1844](https://github.com/OpenCoven/coven/issues/1844), a Git wrapper observed extra descriptors on 12 of 1,200 piped requests and 69 of 1,200 PTY requests on macOS at `0050dc5a`. The sealed comparison recorded zero in each set of 1,200. The remaining setup probe separately inherited terminals in 33 of 120 four-client trials. Those observations show inheritance with synthetic harnesses. They do not establish the cause of a particular customer timeout.

[PR #1936](https://github.com/OpenCoven/coven/pull/1936) landed at `06c5588912704b0eb8e402bed1ef513895a871e5` (tree `33149f79628e071a600d61dbc974311426c0046d`). [PR #2081](https://github.com/OpenCoven/coven/pull/2081) extended the sweep to setup at `4eef7e14313af339e4600f6a779c5bc24292f7c5` (tree `65af1e84c6e9d29139ffdd626f1b19c1e20a799c`). Keep the two-second version budget and existing post-exit waits. The setup spawn mutex only exists in test builds. Locking a single caller cannot protect a multithreaded daemon from other allocators.

## Launch inventory

Source baseline `5395c14bd916d0158fd56b9af6e3ae2f007fe215`, tree `86430c9981ca7c7ef39b7f14ef0fedbc81fd6940`. Locations are under crates/coven-cli/src unless qualified. Grouped rows share the same ownership contract. CLI-only means no overlapping daemon request found at this revision. Recheck callers if a helper moves into a worker. All platforms apply unless qualified. An inspection entry has no separate inheritance experiment.

Daemon connection handlers can run alongside scheduler work. The adapter builds a harness command for Codex, Claude Code or Coven Code. The session launch in daemon.rs chooses a stream, observed pipe or detached terminal. Harness names alone do not identify the launcher.

| Location and function | Context, streams and lifetime | Owner, isolation and evidence |
| --- | --- | --- |
| pty_runner.rs 2192 spawn_configured_strict_child_process_tree, called by piped sessions, supervisor and mobile worker | Concurrent, piped child tree for a turn or worker | Strict tree owns cancellation. Unix creates a session and sweeps descriptors before exec. Windows starts suspended and attaches to a job before resume. Peer, supervisor and shutdown tests |
| pty_runner.rs 5750 spawn_detached_with_observer_and_timeout, 3702 run_attached_captured, 6354 run_attached_with_pty_system | Concurrent daemon or foreground terminal for a session | portable-pty 0.9.0 manages terminal endpoints, reader and waiter report output and exit. Detached PTY probe and adapter tests |
| pty_runner.rs 3761 run_piped_attached, 3996 run_piped_attached_captured | CLI foreground, inherited or piped prompt, inherited, null or captured output | Caller waits and drains selected streams through std process. Inspect separately from strict daemon containment |
| pty_runner.rs 2585 install | Unix fork for lifetime monitoring | Dedicated monitor, no new harness command. Inspect with supervisor tests |
| daemon.rs 2859 and 4157 start_background_server | CLI bootstrap, detached server, null streams | Platform background launcher and daemon stop. Startup, restart and shutdown tests |
| executor_node.rs 685 run_process_with_timeout | Concurrent local or SSH process, piped output, may last until timeout | Executor seals before spawn, drains both outputs and waits. Planted descriptor test and local transport probe |
| maintenance_gate.rs 179 and 211 discover and discover_optional | Concurrent per-project Git query, short captured output | Sealed command, synchronous wait. Probe and independent sealed-command regression |
| handoff.rs 206 capture, afs.rs 1256 git_branch_exists, 1281–1339 materialize, 1560–1573 cleanup_failed_materialization, 1729 git_head | Concurrent Git operations, captured output per command | Sealed command and synchronous wait. Shared helper regression, individual sites inspected |
| automations/psyche_bridge/host.rs 152 converse, automations/scoped_read/admission.rs 449 installed_version | Scheduler alongside requests, bounded piped bridge and version query | Sealed command with caller-managed child. Shared helper regression and inspection |
| setup/process.rs 32 spawn_serialized via spawn_managed and probe_version | CLI and scoped daemon profile checks, short piped version query | Probe seals before managed launch. Setup deadlines and injected cleanup failure. Other callers of spawn_serialized require their own isolation |
| afs_mount.rs 266 spawn_and_mount, 364 run_mount, 380 unmount_path | macOS helper with control pipes for mount lifetime, null streams for short mount commands | Mount owner closes control pipe and manages helper. Standard command, inspected separately from Git materialization |
| harness_models.rs 110 list_models | CLI catalog lookup with piped output | Bounded child and reader threads. Inspect again before daemon reuse |
| main.rs 3466 and 3472 exec_engine, engine_install.rs 163 install_with, engine_update.rs 239 download, memory_dashboard.rs 104 run_open | CLI delegation, install, download or browser launch, foreground status or Unix process replacement | OS exec or caller waits, standard stream configuration. Inspection |
| eval_loop_cli.rs 505 git_out and 557 git_is_ancestor, openclaw_repo.rs 209 run_git, verification.rs 63 run_command | CLI evaluation, repository and verification commands with captured output | Standard command waits for exit and EOF. Inspection |
| maintenance_evidence.rs 26 git, maintenance_evidence/processes.rs 14 observe, maintenance_evidence/pulls.rs 90 get | CLI evidence queries, short captured output | Standard synchronous command. Inspection |
| parallel_protocol.rs 673 worktree_dirty, 1072 git_config, 1085 git_stdout, 1100 git_success, 1109 run_git | CLI coordination Git subprocesses, captured output | Standard synchronous command. Inspection |
| coven-restricted-runtime-macos/src/backend.rs 660 spawn_guardian and guardian.rs 178 spawn | macOS guardian and worker with explicit control and worker streams | Dedicated runtime owns worker lifetime. Separate from CLI adapter probes, inspection |
| packages/cli/bin/coven.js 24 and packages/channels/src/onepassword.ts 78 | Node CLI synchronous inherited streams and asynchronous captured provider output | Node child_process manages each child outside the Rust daemon. Inspection only |

The scan also found build-time Git calls in coven-cli/build.rs and separate conformance fixtures in automations/conformance_target.rs (scheduler_leadership_contender_acquired), command_process_crash_recovery.rs (spawn_worker), legacy_import_source_preservation.rs (start_daemon) and coven-conformance-supervisor/src/job.rs (Windows spawn_suspended). Exclude these and test fixtures from application launch counts. A method-name ban would also match thread spawns and unrelated status methods. Review new concurrent callers at the shared launcher boundary and keep the planted-descriptor tests as controls.

## Running the checks

Run `python3 -u scripts/qualify-launches.py` on a disposable native host from the repository root, or dispatch Release stress for the candidate ref. Record the actual runner, commit, tree and executable digests. The script builds locked test binaries before timing and requires one named test to pass for each invocation. Inspect the launch-lifecycle artifact even after a failure. Standard Windows commands rely on platform stream handling. Job membership controls lifetime and does not itself prove handle isolation. Check EOF independently and retain native Windows results.

Each trial alternates order, retains five warm-up rounds and measures 100 rounds. The plain and sealed commands reproduce the former and current command construction in one executable. This isolates the incremental Unix sweep cost. Windows uses a no-op seal. Other rows characterize current end-to-end costs. Count 1,300 measured launches per trial, excluding failed-start controls and repository initialization. Overlap and peer timings are batch durations. Compare first and last ten medians and per-row resource counts. Zero unexpected failures, mixed output, timeouts or persistent growth are acceptable.

For macOS require 20 one-second CPU samples before each trial, median idle at least 90 percent and minimum at least 75 percent. Busy runs provide functional evidence only. Investigate a median increase exceeding both 20 percent and 1 ms or a p95 increase exceeding both 25 percent and 2 ms across both trials. Keep outliers and cold samples. The time utility reports whole-test CPU and memory, including fixture overhead. Automation and session integration fixtures use separate disposable profiles. Overlap between separate processes tests load, while the two Unix session requests exercise one daemon.

## Detached macOS terminal lifetime

The original sustained comparison lost the expected echo after a successful exit in rounds 4 and 10 of two runs. A separate macOS controlling-terminal experiment lost 3 of 100 immediate reads and 2 of 100 delayed reads when the parent closed its slave immediately. Retaining it during concurrent drain preserved all 200 outputs. Waiting for child exit before starting the reader can stall terminal drain.

The macOS detached waiter now holds the original slave while the reader drains concurrently, releases it after child exit and then publishes status. This adds one endpoint per active detached session. The observer still reports exit only after draining. The native regression checks 16 short-lived children. Two loaded arm64 development runs passed 1,300 measured launches each in 28.30 and 26.20 seconds including warm-up, with four observed descriptors both after warm-up and at completion. These are functional checks only. See [the tracking issue](https://github.com/OpenCoven/coven/issues/1844) for candidate and runner evidence.

## Windows startup timer lifetime

The first Windows trial (Actions run 49631595140, job 152853901949) ended at 762 handles after warming up at 162. Each measured round launches two detached PTYs. The isolated controls (Actions run 49649961036, job 152919749225) showed steady counts for command construction, system console allocation and a directly supervised portable-pty child. The detached observer retained three handles per launch during the 30-second startup window. The output observer remained reachable after exit in a separate forced-timer regression.

The timer now waits for a wake-up or the original deadline. Meaningful output or exit cancels it. The waiter joins a cancelled timer before reporting exit and never waits on a timeout winner calling the observer. The atomic startup state still arbitrates the deadline. Exercise both the successful terminal-query exchange and a real timeout that must kill the descendant. Keep separate checks for job ownership, output EOF and handle count.

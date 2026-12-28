#!/usr/bin/env python3
from __future__ import annotations

import json
import os
import pathlib
import re
import runpy
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

CI_WORKFLOW = pathlib.Path(__file__).resolve().parents[1] / '.github' / 'workflows' / 'ci.yml'
RELEASE_WORKFLOW = pathlib.Path(__file__).resolve().parents[1] / '.github' / 'workflows' / 'release-npm.yml'
RELEASE_CRATES_WORKFLOW = pathlib.Path(__file__).resolve().parents[1] / '.github' / 'workflows' / 'release-crates.yml'
RELEASE_GITHUB_WORKFLOW = pathlib.Path(__file__).resolve().parents[1] / '.github' / 'workflows' / 'release-github.yml'
RELEASE_STRESS_WORKFLOW = pathlib.Path(__file__).resolve().parents[1] / '.github' / 'workflows' / 'release-stress.yml'
DEPENDABOT_AUTO_MERGE_WORKFLOW = CI_WORKFLOW.parent / 'dependabot-auto-merge.yml'
CACHE_SHA = "55cc8345863c7cc4c66a329aec7e433d2d1c52a9"
SETUP_NODE_SHA = "8fccf151e3ba8038c300f83b40c8fd1e94f9c5ce"
CI_TEXT = CI_WORKFLOW.read_text(encoding='utf-8')
RELEASE_TEXT = RELEASE_WORKFLOW.read_text(encoding='utf-8')
RELEASE_GITHUB_TEXT = RELEASE_GITHUB_WORKFLOW.read_text(encoding='utf-8')
DEPENDABOT_AUTO_MERGE_TEXT = DEPENDABOT_AUTO_MERGE_WORKFLOW.read_text(encoding='utf-8')


def workflow_code(text: str) -> str:
    """Return workflow text without its whole-line comments.

    A comment may name an event or command to explain why the workflow avoids
    it. Only the remaining lines can configure a trigger or run anything.
    """
    return ''.join(
        line for line in text.splitlines(keepends=True) if not line.lstrip().startswith('#')
    )


def ci_job_block(job: str) -> str:
    """Return the ci.yml text belonging to one top-level job.

    Kept deliberately text-based: none of the repository's guards depend on
    PyYAML, and adding that dependency for one assertion would make the whole
    policy job harder to run.
    """
    marker = f"\n  {job}:\n"
    if marker not in CI_TEXT:
        raise AssertionError(f'ci.yml has no job named {job!r}')
    remainder = CI_TEXT[CI_TEXT.index(marker) + 1 :]
    following_job = re.search(r"\n  [A-Za-z0-9_-]+:\n", remainder)
    return remainder[: following_job.start()] if following_job else remainder


# Windows Rust legs run in the merge queue and on main, never on a pull request.
WINDOWS_RUST_ROUTE = (
    "if: ${{ github.event_name != 'pull_request'"
    " && needs.changes.outputs.rust == 'true' }}"
)
MACOS_RUST_JOBS = ('rust-test-macos', 'threads-test-macos')
WINDOWS_RUST_JOBS = ('rust-test-windows', 'relay-test-windows', 'threads-test-windows')

THREADS_FEATURE_COMMAND = (
    "cargo test --locked -p coven-cli --test threads_e2e --features threads-test-clock "
    "--test threads_identity_invariants --test threads_protected_intake "
    "--test threads_terminal_recovery --no-fail-fast"
)


class CheckCiWorkflowTests(unittest.TestCase):
    def test_dependency_audit_verifies_native_binary_before_running_all_checks(self) -> None:
        job = ci_job_block("cargo-deny")
        self.assertNotIn("cargo-deny-action", job)
        self.assertIn("set -euo pipefail", job)
        self.assertRegex(job, r'(?m)^ +digest=[a-f0-9]{64}$')
        verify = job.index("sha256sum -c")
        extract = job.index("tar -xzf")
        audit = job.index("--all-features check advisories licenses bans sources")
        self.assertLess(verify, extract)
        self.assertLess(extract, audit)
        self.assertIn("- cargo-deny", ci_job_block("pr-gate"))

    def test_crate_release_uses_only_the_pushed_tag(self) -> None:
        workflow = workflow_code(RELEASE_CRATES_WORKFLOW.read_text(encoding='utf-8'))
        triggers = workflow.split('\non:\n', 1)[1].split('\npermissions:', 1)[0]
        self.assertEqual(triggers.strip(), "push:\n    tags:\n      - 'coven-client-v*'")
        self.assertNotIn('inputs.tag', workflow)
        self.assertIn('group: release-crates-${{ github.ref_name }}', workflow)
        self.assertIn('tag="$GITHUB_REF_NAME"', workflow)

    def test_ci_routes_pull_requests_through_gate(self) -> None:
        self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", CI_TEXT)
        self.assertIn('git diff --name-only --diff-filter=ACMRD "$range"', CI_TEXT)
        self.assertIn("\n  changes:\n", CI_TEXT)
        self.assertIn("\n  pr-gate:\n", CI_TEXT)
        self.assertIn("name: PR gate", CI_TEXT)
        self.assertIn(
            "if: ${{ always() && !cancelled() }}",
            CI_TEXT,
        )

    def test_ci_contains_expected_jobs(self) -> None:
        for job_name in [
            'rust-lint-linux',
            'rust-lint-windows',
            'native-audit-linux',
            'rust-test-linux',
            'threads-test-linux',
            'rust-test-windows',
            'relay-test-windows',
            'threads-test-windows',
            'rust-test-macos',
            'threads-test-macos',
            'restricted-runtime-macos',
            'afs-mount-linux',
            'afs-mount-macos',
        ]:
            self.assertIn(f"\n  {job_name}:\n", CI_TEXT)
        self.assertNotIn("\n  rust:\n", CI_TEXT)

    def test_restricted_runtime_macos_gate_is_pull_request_only_and_path_scoped(self) -> None:
        # This job is the only pre-merge coverage for a crate that compiles to
        # nothing off macOS. Assert its shape, not just its existence: if the
        # condition, the packages or the gate wiring drift, the coverage is
        # silently gone while every other guard still passes.
        job = ci_job_block('restricted-runtime-macos')
        self.assertIn("name: Restricted runtime (macOS)", job)
        self.assertIn(
            "if: ${{ github.event_name == 'pull_request'"
            " && needs.changes.outputs.restricted_runtime == 'true' }}",
            job,
        )
        self.assertIn('runs-on: macos-26', job)
        for command in (
            'cargo test --locked -p coven-restricted-runtime-macos'
            ' -p coven-restricted-runtime --no-fail-fast',
            'cargo clippy --locked -p coven-restricted-runtime-macos'
            ' -p coven-restricted-runtime --all-targets -- -D warnings',
        ):
            self.assertIn(command, job)
        # A gate nothing depends on is advisory, not a gate.
        self.assertIn('\n      - restricted-runtime-macos\n', ci_job_block('pr-gate'))
        # The classifier must expose the category the condition reads.
        self.assertIn(
            'restricted_runtime: ${{ steps.classify.outputs.restricted_runtime }}',
            ci_job_block('changes'),
        )

    def test_windows_lint_runs_on_pull_requests_and_gates_them(self) -> None:
        # #1961: the Linux lint job never compiles cfg(windows) code and the
        # Windows Rust legs skip pull requests, so this is the only check that
        # keeps the documented clippy gate passing on Windows before merge.
        job = ci_job_block('rust-lint-windows')
        self.assertIn("name: Rust lint (Windows)", job)
        self.assertIn("if: ${{ needs.changes.outputs.rust == 'true' }}", job)
        self.assertNotIn("github.event_name", job)
        self.assertIn('runs-on: windows-latest', job)
        self.assertIn(
            'cargo clippy --locked --workspace --all-targets -- -D warnings',
            job,
        )
        self.assertNotIn('continue-on-error:', job)
        self.assertIn('\n      - rust-lint-windows\n', ci_job_block('pr-gate'))

    def test_bootstrap_matrix_is_required_when_routed_and_preserves_safe_evidence(self) -> None:
        job = ci_job_block('bootstrap-contract')
        self.assertIn("needs.changes.outputs.bootstrap == 'true'", job)
        self.assertIn('image: [debian12, debian13, ubuntu24]', job)
        self.assertIn('fail-fast: false', job)
        self.assertIn('scripts/bootstrap-contract/runner.py', job)
        self.assertIn('if: ${{ always() }}', job)
        self.assertIn('/*.json', job)
        self.assertNotIn('continue-on-error:', job)
        self.assertNotIn('actions/cache', job)
        self.assertIn('\n      - bootstrap-contract\n', ci_job_block('pr-gate'))
        self.assertIn('bootstrap: ${{ steps.classify.outputs.bootstrap }}', ci_job_block('changes'))

    def test_full_macos_workspace_suite_stays_push_only(self) -> None:
        # macOS runners bill at ~10x Linux; the workspace suite is push-only by
        # design and the PR-scoped job above exists so that split can hold.
        for name in MACOS_RUST_JOBS:
            with self.subTest(job=name):
                self.assertIn(
                    "if: ${{ github.event_name == 'push' && needs.changes.outputs.rust == 'true' }}",
                    ci_job_block(name),
                )
        self.assertIn('cargo test --workspace --locked --no-fail-fast', ci_job_block('rust-test-macos'))

    def test_ci_uses_expected_timeouts_and_cache_policy(self) -> None:
        # The queue onboarding job gives Linux and Windows 20 minutes via its matrix.
        queue = ci_job_block('npm-onboarding-queue')
        self.assertIn('timeout-minutes: ${{ matrix.job-timeout }}', queue)
        for target in ('linux-x64', 'windows'):
            self.assertRegex(queue, rf'npm-target: {target}\n[^\n]+\n            job-timeout: 20\n')
        self.assertIn('\n    timeout-minutes: 20\n', ci_job_block('npm-onboarding-pr'))
        self.assertGreaterEqual(CI_TEXT.count('timeout-minutes: 20') + 1, 10)
        self.assertIn(f"actions/cache@{CACHE_SHA}", CI_TEXT)
        self.assertNotIn('actions/cache@v', CI_TEXT)

    def test_windows_rust_gate_has_shared_runner_headroom(self) -> None:
        windows = ci_job_block('rust-test-windows')
        self.assertIn('\n    timeout-minutes: ${{ matrix.job-timeout }}\n', windows)
        budgets = re.findall(
            r"- shard: (\S+)\n\s+test-args: '[^'\n]+'\n\s+job-timeout: (\d+)\n",
            windows,
        )
        self.assertEqual(len(budgets), 3)
        self.assertEqual(dict(budgets), {'automations': '30', 'core': '30', 'rest': '45'})

    def test_windows_workspace_shards_partition_one_name_predicate(self) -> None:
        # The Windows workspace suite runs as three mutually exclusive,
        # collectively exhaustive shards (#1227, #2334). Prove the partition
        # across every boolean combination of the shard tokens so no test can
        # ever run twice or be dropped.
        windows = ci_job_block('rust-test-windows')
        self.assertIn('name: Rust tests (Windows, ${{ matrix.shard }})', windows)
        self.assertIn('\n      fail-fast: false\n', windows)
        self.assertIn(
            '\n      - run: cargo test --workspace --locked --exclude coven-relay -- ${{ matrix.test-args }}\n',
            windows,
        )
        self.assertEqual(windows.count('run: cargo test'), 1)
        shards = dict(re.findall(r"- shard: (\S+)\n\s+test-args: '([^'\n]+)'\n", windows))
        self.assertEqual(sorted(shards), ['automations', 'core', 'rest'])

        def parse_libtest_filter(args: str) -> tuple[list[str], list[str]]:
            tokens = args.split()
            include: list[str] = []
            skip: list[str] = []
            idx = 0
            while idx < len(tokens):
                if tokens[idx] == '--skip':
                    self.assertLess(idx + 1, len(tokens))
                    skip.append(tokens[idx + 1])
                    idx += 2
                else:
                    self.assertFalse(tokens[idx].startswith('-'), tokens[idx])
                    include.append(tokens[idx])
                    idx += 1
            return include, skip

        parsed = {name: parse_libtest_filter(args) for name, args in shards.items()}
        all_tokens = sorted({t for inc, skp in parsed.values() for t in (*inc, *skp)})
        self.assertTrue(all_tokens)

        def matches(name: str, inc: list[str], skp: list[str]) -> bool:
            included = True if not inc else any(token in name for token in inc)
            skipped = any(token in name for token in skp)
            return included and not skipped

        # Exhaustive truth-table proof across all 2^len(all_tokens) subsets.
        for mask in range(1 << len(all_tokens)):
            synthetic = '::'.join(
                token for bit, token in enumerate(all_tokens) if mask & (1 << bit)
            ) or 'unrelated_test'
            hits = [
                shard for shard, (inc, skp) in parsed.items()
                if matches(synthetic, inc, skp)
            ]
            self.assertEqual(len(hits), 1, f'{synthetic!r} matched {hits!r}')

        # Spot-check real test paths span all three shards cleanly.
        for test_name, expected_shard in (
            ('automations::daemon_tick::tests::scheduler_start_pins_its_generation_on_scheduled_work', 'automations'),
            ('api::tests::threads::threads_proposals_lists_staged_coherence_proposal', 'core'),
            ('store::tests::sessions_and_events::list_events_uses_index', 'core'),
            ('daemon::tests::startup_and_recovery::restarts_cleanly', 'core'),
            ('mobile_memory::transport::storage::v2::tests::process_crash::counter', 'core'),
            ('tui::chat::app::tests::renders_prompt', 'rest'),
            ('integration_smoke', 'rest'),
        ):
            hits = [
                shard for shard, (inc, skp) in parsed.items()
                if matches(test_name, inc, skp)
            ]
            self.assertEqual(hits, [expected_shard], test_name)

    def test_windows_relay_partition_keeps_every_package_required(self) -> None:
        # Excluding the slow relay from both name shards is safe only when its
        # complete package runs under the same Rust routing and required gate.
        workspace = ci_job_block('rust-test-windows')
        command = re.findall(r'^      - run: (cargo test .+)$', workspace, re.MULTILINE)
        self.assertEqual(len(command), 1)
        self.assertEqual(re.findall(r'--exclude (\S+)', command[0]), ['coven-relay'])
        self.assertIn('--workspace --locked', command[0])
        relay = ci_job_block('relay-test-windows')
        self.assertIn('runs-on: windows-latest', relay)
        for job in (workspace, relay):
            self.assertIn('needs: changes', job)
            self.assertIn(WINDOWS_RUST_ROUTE, job)
            self.assertNotIn('continue-on-error:', job)
        self.assertEqual(
            re.findall(r'^      - run: (cargo test .+)$', relay, re.MULTILINE),
            ['cargo test --locked -p coven-relay'],
        )
        self.assertIn('\n      - relay-test-windows\n', ci_job_block('pr-gate'))

    def test_windows_rust_legs_skip_pull_requests_and_stay_required_in_the_queue(self) -> None:
        # Pull requests no longer spend Windows runners on the Rust legs. That
        # is safe only while the merge queue and main still run all three and
        # the gate refuses a queue entry or main commit where one was skipped.
        for name in WINDOWS_RUST_JOBS:
            with self.subTest(job=name):
                job = ci_job_block(name)
                self.assertIn(f"\n    {WINDOWS_RUST_ROUTE}\n", job)
                self.assertEqual(len(re.findall(r'^    if: ', job, re.MULTILINE)), 1)
                self.assertIn(f"\n      - {name}\n", ci_job_block('pr-gate'))
        self.assert_rust_gate_results(WINDOWS_RUST_JOBS, [
            ('pull_request', 'true', 'skipped', True),
            ('pull_request', 'true', 'failure', False),
            ('merge_group', 'true', 'success', True),
            ('merge_group', 'true', 'skipped', False),
            ('merge_group', 'true', 'failure', False),
            ('push', 'true', 'success', True),
            ('push', 'true', 'skipped', False),
            ('merge_group', 'false', 'skipped', True),
            ('push', 'false', 'skipped', True),
        ])

    def test_macos_rust_jobs_are_required_only_on_rust_pushes(self) -> None:
        self.assert_rust_gate_results(MACOS_RUST_JOBS, [
            ('pull_request', 'true', 'skipped', True),
            ('merge_group', 'true', 'skipped', True),
            ('push', 'false', 'skipped', True),
            ('push', 'true', 'success', True),
            ('push', 'true', 'skipped', False),
            ('push', 'true', 'cancelled', False),
            ('push', 'true', 'failure', False),
        ])

    def assert_rust_gate_results(self, selected_jobs, cases) -> None:
        gate = ci_job_block('pr-gate')
        script = textwrap.dedent(gate.split("python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0])
        always = ('changes', 'policy-guard', 'automations-protocol-bundle', 'automations-authority-profile-bundle')
        linux = ('native-audit-linux', 'rust-test-linux')
        for event, rust, outcome, accepted in cases:
            for job in selected_jobs:
                with self.subTest(event=event, rust=rust, outcome=outcome, job=job):
                    jobs = {name: {'result': 'success'} for name in always + linux + WINDOWS_RUST_JOBS + MACOS_RUST_JOBS}
                    jobs['changes']['outputs'] = {'rust': rust, 'npm_packaging': 'false'}
                    jobs['npm-onboarding-pr'] = {'result': 'skipped'}
                    jobs['npm-onboarding-queue'] = {'result': 'skipped'}
                    jobs['npm-onboarding-main'] = {'result': 'success' if event == 'push' else 'skipped'}
                    if outcome != 'success':
                        jobs[job] = {'result': outcome}
                    result = subprocess.run(
                        [sys.executable, '-c', script], capture_output=True, text=True,
                        env={**os.environ, 'JOB_RESULTS': json.dumps(jobs), 'GITHUB_EVENT_NAME': event},
                    )
                    self.assertEqual(result.returncode == 0, accepted, result.stderr)
                    if not accepted:
                        self.assertIn(f'{job}={outcome}', result.stderr)

    def test_macos_relay_runs_once_even_if_threads_fails(self) -> None:
        job = ci_job_block('threads-test-macos')
        self.assertEqual(job.count('cargo test --locked -p coven-relay'), 1)
        self.assertIn(
            '\n      - name: Run the relay suite\n'
            '        if: ${{ !cancelled() }}\n'
            '        run: cargo test --locked -p coven-relay --no-fail-fast\n',
            job,
        )

    def test_macos_test_cache_readers_and_writers_share_a_lean_test_profile(self) -> None:
        # The workspace shards populate the cache that Threads and relay restore.
        # A fallback to the old profile restores incompatible build products.
        prefix = "${{ runner.os }}-rust-test-no-debug-v1-"
        for name in MACOS_RUST_JOBS:
            job = ci_job_block(name)
            with self.subTest(job=name, contract="profile"):
                self.assertIn('\n    env:\n      CARGO_PROFILE_TEST_DEBUG: "0"\n      CARGO_INCREMENTAL: "0"\n', job)
                self.assertNotIn("CARGO_PROFILE_TEST_DEBUG_ASSERTIONS", job)
                self.assertNotIn("CARGO_PROFILE_TEST_OVERFLOW_CHECKS", job)
            with self.subTest(job=name, contract="cache"):
                self.assertIn("key: " + prefix + "${{ hashFiles('Cargo.lock') }}\n", job)
                self.assertEqual(re.findall(r"^            (.+-rust-test-.*)$", job, re.M), [prefix])

    def test_macos_workspace_shards_partition_one_name_predicate(self) -> None:
        # The macOS workspace suite stays on two complementary shards so main
        # pushes do not spend a third macOS runner, and the Threads feature
        # build runs in its own job instead of after the workspace (#1687).
        macos = ci_job_block('rust-test-macos')
        threads = ci_job_block('threads-test-macos')
        self.assertIn('name: Rust tests (macOS, ${{ matrix.shard }})', macos)
        self.assertIn('\n      fail-fast: false\n', macos)
        self.assertIn(
            '\n      - run: cargo test --workspace --locked --no-fail-fast --exclude coven-relay -- ${{ matrix.test-args }}\n',
            macos,
        )
        self.assertEqual(macos.count('run: cargo test'), 1)
        shards = dict(re.findall(r"- shard: (\S+)\n\s+test-args: '([^'\n]+)'\n", macos))
        self.assertEqual(sorted(shards), ['named', 'rest'])
        named = shards['named'].split()
        rest = shards['rest'].split()
        self.assertTrue(named)
        self.assertFalse([token for token in named if token.startswith('-')])
        self.assertEqual(rest[0::2], ['--skip'] * len(named))
        self.assertEqual(rest[1::2], named)
        self.assertEqual(len(rest), 2 * len(named))
        self.assertNotIn('--features threads-test-clock', macos)
        self.assertNotIn('cargo test --workspace', threads)
        for step in ["Exercise isolated Threads clock feature", "Exercise real-daemon Threads journeys"]:
            self.assertIn(f"- name: {step}\n        if: ${{{{ !cancelled() }}}}", threads)
        for job in (macos, threads):
            self.assertIn("\n    timeout-minutes: 30\n", job)
            self.assertIn("runs-on: macos-26", job)
            self.assertNotIn("continue-on-error:", job)
        self.assertIn(f"uses: actions/cache/restore@{CACHE_SHA}", threads)
        self.assertNotIn("uses: actions/cache@", threads)
        gate = ci_job_block("pr-gate")
        self.assertIn("\n      - rust-test-macos\n", gate)
        self.assertIn("\n      - threads-test-macos\n", gate)

    def test_linux_workspace_gate_restores_without_post_job_cache_packing(self) -> None:
        linux = ci_job_block('rust-test-linux')
        self.assertIn(f"uses: actions/cache/restore@{CACHE_SHA}", linux)
        self.assertNotIn("uses: actions/cache@", linux)
        self.assertNotIn("uses: actions/cache/save@", linux)
        self.assertIn("\n    timeout-minutes: ${{ matrix.job-timeout }}\n", linux)
        budgets = dict(re.findall(
            r"- shard: (\S+)\n\s+test-args: '[^'\n]+'\n\s+job-timeout: (\d+)\n",
            linux,
        ))
        self.assertEqual(budgets, {'storage': '20', 'rest': '30'})
        for command in (
            "cargo test --workspace --locked",
            "node crates/coven-cli/tests/fixtures/passkey-recovery/daemon-e2e.mjs",
        ):
            self.assertIn(command, linux)
        self.assertIn("node conformance/automations/runner/audit.mjs",
                      ci_job_block('native-audit-linux'))

    def test_linux_workspace_shards_cover_complementary_test_names(self) -> None:
        # A drift between inclusion and exclusion silently loses default tests.
        linux = ci_job_block('rust-test-linux')
        self.assertIn('name: Rust tests (Linux, ${{ matrix.shard }})', linux)
        self.assertIn('\n      fail-fast: false\n', linux)
        self.assertIn(
            '\n      - run: cargo test --workspace --locked -- ${{ matrix.test-args }}\n',
            linux,
        )
        self.assertEqual(linux.count('run: cargo test'), 1)
        shards = dict(re.findall(r"- shard: (\S+)\n\s+test-args: '([^'\n]+)'\n", linux))
        self.assertEqual(sorted(shards), ['rest', 'storage'])
        included = shards['storage'].split()
        excluded = shards['rest'].split()
        self.assertTrue(included)
        self.assertFalse([token for token in included if token.startswith('-')])
        self.assertEqual(excluded[0::2], ['--skip'] * len(included))
        self.assertEqual(excluded[1::2], included)
        self.assertEqual(len(excluded), 2 * len(included))
        # Hand-picked names span the slow default matrices and unrelated targets.
        for name, want_storage in (
            ('mobile_memory::transport::storage::v2::tests::process_crash::counter', True),
            ('mobile_memory::transport::storage::v2::restore::install::mixed_sources', True),
            ('mobile_memory::gateway::transport_tests::v2_journeys::handover', False),
            ('automations::daemon_tick::tests::scheduler_start_pins_its_generation_on_scheduled_work', True),
            ('ws::wire::idle_peer_expires_at_the_unchanged_production_deadline', False),
            ('integration_smoke', False),
        ):
            selected = any(token in name for token in included)
            skipped = any(token in name for token in excluded[1::2])
            self.assertEqual(selected, want_storage, name)
            self.assertEqual(int(selected) + int(not skipped), 1, name)
        self.assertNotIn('--exclude', linux)
        self.assertNotIn('--ignored', linux)
        self.assertNotIn('continue-on-error:', linux)

    def test_linux_passkey_journey_and_receipt_run_only_in_rest_shard(self) -> None:
        linux = ci_job_block('rust-test-linux')
        # Both steps must share the condition: an unconditional upload makes
        # the storage shard fail for a receipt it deliberately never creates.
        for name in ('Exercise passkey recovery through the real daemon',
                     'Upload passkey recovery receipt'):
            self.assertIn(
                f"- name: {name}\n        if: ${{{{ matrix.shard == 'rest' }}}}",
                linux,
            )

    def test_manual_linux_cache_writer_uses_the_acceptance_cache(self) -> None:
        warm = (CI_WORKFLOW.parent / 'warm-linux-test-cache.yml').read_text(encoding='utf-8')
        self.assertIn("\non:\n  workflow_dispatch:\n", warm)
        self.assertNotRegex(warm, r"(?m)^  (push|pull_request|workflow_run):")
        self.assertIn("if: ${{ github.ref == 'refs/heads/main' }}", warm)
        self.assertIn("permissions:\n  contents: read", warm)
        self.assertIn("runs-on: ubuntu-latest", warm)
        self.assertIn("timeout-minutes: 45", warm)
        self.assertIn("cargo test --workspace --locked --no-run", warm)
        self.assertIn("bash scripts/install-native-link-dependencies.sh", warm)
        self.assertNotIn("continue-on-error:", warm)
        linux = ci_job_block('rust-test-linux')
        audit = ci_job_block('native-audit-linux')
        expected_cache = (
            "          path: |\n"
            "            ~/.cargo/registry\n"
            "            ~/.cargo/git\n"
            "            ${{ runner.temp }}/coven-target\n"
            "          key: ${{ runner.os }}-ci-test-no-debug-v1-${{ hashFiles('Cargo.lock') }}\n"
            "          restore-keys: |\n"
            "            ${{ runner.os }}-ci-test-no-debug-v1-"
        )
        for workflow, action in ((warm, 'cache'), (linux, 'cache/restore'), (audit, 'cache/restore')):
            with self.subTest(action=action):
                self.assertIn(f"uses: actions/{action}@{CACHE_SHA}", workflow)
                self.assertIn(expected_cache, workflow)
                self.assert_windows_test_profile(workflow)
                self.assertLess(
                    workflow.index('CARGO_TARGET_DIR=${{ runner.temp }}/coven-target'),
                    workflow.index(f'uses: actions/{action}@'),
                )

    def test_scheduled_ci_test_cache_warmer_matches_acceptance_profiles(self) -> None:
        warmer = (CI_WORKFLOW.parent / 'warm-ci-test-cache.yml').read_text(encoding='utf-8')
        code = workflow_code(warmer)
        self.assertIn("permissions:\n  contents: read\n", code)
        self.assertNotIn("write", code)
        self.assertIn("  push:\n    branches: [main]\n", code)
        self.assertIn("  schedule:\n", code)
        self.assertIn("  workflow_dispatch:\n", code)
        self.assertNotRegex(code, r"(?m)^  (pull_request|merge_group|workflow_run):")
        linux = code.split("\n  linux:\n", 1)[1].split("\n  windows:\n", 1)[0]
        windows = code.split("\n  windows:\n", 1)[1]
        for platform, job, target_dir in (
            ('linux', linux, '${{ runner.temp }}/coven-target'),
            ('windows', windows, 'target'),
        ):
            with self.subTest(platform=platform):
                self.assertIn("if: ${{ github.ref == 'refs/heads/main' }}", job)
                self.assertIn(f"uses: actions/cache@{CACHE_SHA}", job)
                self.assert_windows_test_profile(job)
                self.assertIn(f"            {target_dir}\n", job)
                self.assertIn("cargo test --workspace --locked --no-run", job)
                self.assertNotIn("continue-on-error:", job)
        self.assertIn("bash scripts/install-native-link-dependencies.sh", linux)

    def assert_windows_test_profile(self, job: str) -> None:
        # The opt-in reliability experiment restores Windows-rust-test-*.
        # Nesting the new key under that prefix would mix build profiles.
        prefix = "${{ runner.os }}-ci-test-no-debug-v1-"
        job = workflow_code(job)
        self.assertIn(
            '\n    env:\n      CARGO_PROFILE_TEST_DEBUG: "0"\n      CARGO_INCREMENTAL: "0"\n',
            job,
        )
        self.assertEqual(job.count('CARGO_PROFILE_TEST_'), 1)
        self.assertEqual(job.count('CARGO_INCREMENTAL'), 1)
        # Match the full restore list through the next step. Even a second
        # fallback can load artifacts from a different profile.
        self.assertEqual(job.count('          key: '), 1)
        cache = job.split('\n          key: ', 1)[1].split('\n      - ', 1)[0]
        self.assertEqual(cache.splitlines(), [
            prefix + "${{ hashFiles('Cargo.lock') }}",
            "          restore-keys: |",
            "            " + prefix,
        ])

    def test_windows_rust_gate_restores_without_post_job_cache_packing(self) -> None:
        for job in WINDOWS_RUST_JOBS:
            windows = ci_job_block(job)
            self.assertIn(f"uses: actions/cache/restore@{CACHE_SHA}", windows)
            self.assertNotIn("uses: actions/cache@", windows)
            self.assertNotIn("uses: actions/cache/save@", windows)
            with self.subTest(job=job):
                self.assert_windows_test_profile(windows)
            if job == 'rust-test-windows':
                self.assertIn('timeout-minutes: ${{ matrix.job-timeout }}', windows)
            else:
                self.assertIn("timeout-minutes: 30", windows)
            self.assertNotIn("continue-on-error:", windows)

    def test_engine_contract_runs_on_each_hosted_linux_and_windows_engine_platform(self) -> None:
        job = ci_job_block('engine-contract')
        for platform, runner in (
            ('linux-x86_64', 'ubuntu-latest'),
            ('linux-aarch64', 'ubuntu-24.04-arm'),
            ('windows-x86_64', 'windows-latest'),
        ):
            with self.subTest(platform=platform):
                self.assertIn(f"- platform: {platform}\n            os: {runner}\n", job)
        self.assertIn('name: engine contract (${{ matrix.platform }})', job)
        self.assertIn('runs-on: ${{ matrix.os }}', job)
        self.assertIn('timeout-minutes: ${{ matrix.job-timeout }}', job)
        self.assertIn('fail-fast: false', job)
        self.assertIn(
            "if: ${{ github.event_name == 'push' || needs.changes.outputs.engine == 'true' }}",
            job,
        )
        # Linux and Windows runners must not share a build cache across
        # architectures: both Linux legs report runner.os as Linux.
        self.assertIn(
            "key: ${{ runner.os }}-${{ runner.arch }}-rust-engine-${{ hashFiles('Cargo.lock') }}",
            job,
        )
        install = job.split('      - name: Install the pinned engine\n', 1)[1].split('      - name:', 1)[0]
        self.assertIn("          COVEN_ENGINE_INSTALL_TIMINGS: '1'", install)
        self.assertEqual(job.count('COVEN_ENGINE_INSTALL_TIMINGS'), 1)
        self.assertIn('cargo run -p coven-cli --locked -- engine install', install)
        self.assertIn('engine which', job)
        self.assertIn(
            'COVEN_ENGINE_BIN="$ENGINE" cargo test -p coven-cli --locked contract -- --nocapture',
            job,
        )
        self.assertNotIn('continue-on-error:', job)
        self.assertIn('      - engine-contract\n', ci_job_block('pr-gate'))

    def test_manual_windows_release_stress_owns_shared_test_cache_writes(self) -> None:
        stress = RELEASE_STRESS_WORKFLOW.read_text(encoding='utf-8')
        triggers = stress.split("\non:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertEqual(triggers.strip(), "workflow_dispatch:")
        windows = stress.split("\n  windows:\n", 1)[1].split("\n  launch-lifecycle:\n", 1)[0]
        self.assertIn(f"uses: actions/cache@{CACHE_SHA}", windows)
        self.assert_windows_test_profile(windows)
        self.assertIn("timeout-minutes: 45", windows)
        self.assertIn("cargo test --workspace --locked --no-run", windows)
        self.assertNotIn("continue-on-error:", windows)

    def test_ci_runs_expected_workflow_checks(self) -> None:
        for needle in [
            'python3 scripts/classify-ci-changes-test.py',
            'python3 scripts/check-workflows-test.py',
            'python3 scripts/check-ci-workflow-test.py',
            'python3 scripts/check-docs-ownership-test.py',
            'python3 scripts/check-docs-ownership.py --range',
            'scripts/check-workflows.sh',
            'node --test scripts/package-github-release-test.mjs',
            'node --test scripts/release-governance.test.mjs',
            'node --test scripts/authorize-release-publication.test.mjs',
            'node --test scripts/package-automations-authority-profile.test.mjs',
            'node --test scripts/check-action-pins.test.mjs',
            'node --test scripts/release-receipt.test.mjs scripts/release-dependency-inventory.test.mjs',
            'node --test scripts/release-stress-test.mjs',
            'node --test scripts/verify-release-tag.test.mjs',
            'automations-authority-profile-bundle',
            "needs.changes.outputs.docs_only != 'true'",
            'npm-onboarding-pr',
            "github.event_name == 'push'",
            'performance-baseline',
            'name: CLI performance baseline',
            "if: ${{ github.event_name == 'push' }}",
        ]:
            self.assertIn(needle, CI_TEXT)
        self.assertIn("\n  npm-onboarding-pr:\n", CI_TEXT)
        self.assertIn("\n  npm-onboarding-queue:\n", CI_TEXT)
        self.assertIn("\n  npm-onboarding-main:\n", CI_TEXT)
        for event in ('pull_request', 'merge_group'):
            self.assertIn(
                f"if: ${{{{ github.event_name == '{event}'"
                " && needs.changes.outputs.npm_packaging == 'true' }}",
                CI_TEXT,
            )

    def test_packaged_recovery_runs_on_queue_and_main_only(self) -> None:
        for name in ('npm-onboarding-pr', 'npm-onboarding-queue', 'npm-onboarding-main'):
            with self.subTest(job=name):
                commands = re.findall(
                    r'^      - run: node scripts/test-cli-prepublish[.]mjs (.+)$',
                    ci_job_block(name), re.MULTILINE,
                )
                self.assertEqual(len(commands), 1)
                self.assertEqual('--with-recovery' in commands[0].split(), name != 'npm-onboarding-pr')

    def test_intel_onboarding_has_scoped_outer_build_capacity(self) -> None:
        job = ci_job_block('npm-onboarding-main')
        timeout = re.search(r'^    timeout-minutes: (.+)$', job, re.MULTILINE).group(1)
        rows = re.findall(r'^          - os: ([^\n]+)\n((?:            [^\n]+\n)+)', job, re.MULTILINE)
        targets = {}
        for runner, properties in rows:
            row = dict(re.findall(r'^            ([a-z-]+): ([^\n]+)$', properties, re.MULTILINE))
            if timeout.isdecimal():
                budget = int(timeout)
            else:
                self.assertEqual(timeout, '${{ matrix.job-timeout }}')
                budget = int(row['job-timeout'])
            target = row['npm-target']
            self.assertNotIn(target, targets)
            targets[target] = (runner, row['rust-target'], budget)
        self.assertEqual(targets, {
            'macos': ('macos-26', 'aarch64-apple-darwin', 20),
            'macos-x64': ('macos-15-intel', 'x86_64-apple-darwin', 45),
            'linux-x64': ('ubuntu-24.04', 'x86_64-unknown-linux-gnu', 20),
            'windows': ('windows-latest', 'x86_64-pc-windows-msvc', 20),
        })
        self.assertIn("if: ${{ github.event_name == 'push' }}", job)
        self.assertIn('fail-fast: false', job)
        self.assertIn('cargo build --release --package coven-cli --target ${{ matrix.rust-target }}', job)
        self.assertIn('cargo build --release -p coven-afs --features mount --bins --target ${{ matrix.rust-target }}', job)
        self.assertIn('node scripts/test-cli-prepublish.mjs --target=${{ matrix.npm-target }} --skip-build --skip-secrets-scan', job)
        self.assertNotIn('continue-on-error:', job)

    def test_queue_intel_qualifies_the_landing_commit_and_builds_the_packaged_helper(self) -> None:
        job = ci_job_block('npm-onboarding-queue')
        self.assertIn(
            "\n    if: ${{ github.event_name == 'merge_group'"
            " && needs.changes.outputs.npm_packaging == 'true' }}\n", job)
        self.assertIn("os: macos-15-intel\n            npm-target: macos-x64\n"
                      "            rust-target: x86_64-apple-darwin\n            job-timeout: 45", job)
        self.assertIn("os: windows-latest\n            npm-target: windows\n", job)
        self.assertIn("os: ubuntu-24.04\n            npm-target: linux-x64\n", job)
        # The queue commit is the commit that lands; no row may build another ref.
        self.assertNotIn('ref:', job)
        self.assertIn('EXPECTED_SHA: ${{ github.sha }}', job)
        self.assertIn('test "$(git rev-parse HEAD)" = "$EXPECTED_SHA"', job)
        self.assertIn('test "$(uname -sm)" = "Darwin x86_64"', job)
        self.assertIn("if: matrix.npm-target != 'macos-x64'", job)
        self.assertIn('echo "COVEN_BUILD_VERSION=v$COVEN_NPM_DRY_RUN_VERSION" >> "$GITHUB_ENV"', job)
        self.assertIn('lipo -archs target/x86_64-apple-darwin/release/coven', job)
        self.assertIn('cargo build --release -p coven-afs --features mount --bins --target x86_64-apple-darwin', job)
        self.assertIn('node scripts/test-cli-prepublish.mjs --target=${{ matrix.npm-target }} --skip-build', job)
        self.assertNotIn('continue-on-error:', job)

    def test_pull_requests_smoke_linux_onboarding_only(self) -> None:
        # Pull requests no longer spend Windows or Intel macOS runners on the
        # onboarding smoke. That is safe only while the queue runs all three
        # rows and the gate refuses a queue entry where they were skipped.
        job = ci_job_block('npm-onboarding-pr')
        self.assertIn(
            "\n    if: ${{ github.event_name == 'pull_request'"
            " && needs.changes.outputs.npm_packaging == 'true' }}\n", job)
        self.assertEqual(re.findall(r'^          - os: (.+)$', job, re.MULTILINE), ['ubuntu-24.04'])
        self.assertNotIn('windows', job)
        self.assertNotIn('macos', job)
        self.assertIn('npm-target: linux-x64', job)
        self.assertIn('node scripts/test-cli-prepublish.mjs --target=${{ matrix.npm-target }} --skip-build --skip-secrets-scan', job)
        self.assertNotIn('continue-on-error:', job)
        for name in ('npm-onboarding-pr', 'npm-onboarding-queue', 'npm-onboarding-main'):
            self.assertIn(f'\n      - {name}\n', ci_job_block('pr-gate'))

    def test_dissolved_merge_group_cleanup_cannot_decide_a_merge(self) -> None:
        job = ci_job_block('dissolved-merge-groups')
        self.assertIn("\n    if: ${{ github.event_name == 'merge_group' }}\n", job)
        self.assertIn('\n    continue-on-error: true\n', job)
        self.assertIn('\n    permissions:\n      actions: write\n      contents: read\n', job)
        self.assertIn('persist-credentials: false', job)
        self.assertIn('python3 scripts/cancel-dissolved-merge-groups.py --repository "$GITHUB_REPOSITORY" --current-run "$GITHUB_RUN_ID"', job)
        self.assertNotIn('needs:', job)
        self.assertNotIn('dissolved-merge-groups', ci_job_block('pr-gate'))
        # No other job may hold the token that can cancel runs.
        self.assertEqual(CI_TEXT.count('actions: write'), 1)
        self.assertIn('      - run: python3 scripts/cancel-dissolved-merge-groups-test.py\n', ci_job_block('policy-guard'))

    def test_gate_requires_onboarding_when_scheduled(self) -> None:
        gate = ci_job_block('pr-gate')
        script = textwrap.dedent(gate.split("python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0])
        # (event, packaging changed, pull-request job, queue job, main job, accepted)
        cases = [
            ('push', 'false', 'skipped', 'skipped', 'success', True),
            ('push', 'false', 'skipped', 'skipped', 'skipped', False),
            ('push', 'false', 'skipped', 'skipped', 'failure', False),
            ('pull_request', 'true', 'success', 'skipped', 'skipped', True),
            ('pull_request', 'true', 'skipped', 'skipped', 'skipped', False),
            ('pull_request', 'true', 'failure', 'skipped', 'skipped', False),
            ('pull_request', 'false', 'skipped', 'skipped', 'skipped', True),
            ('merge_group', 'true', 'skipped', 'success', 'skipped', True),
            ('merge_group', 'true', 'skipped', 'skipped', 'skipped', False),
            ('merge_group', 'true', 'skipped', 'failure', 'skipped', False),
            ('merge_group', 'true', 'skipped', 'cancelled', 'skipped', False),
            ('merge_group', 'false', 'skipped', 'skipped', 'skipped', True),
        ]
        for event, packaging, pr_result, queue_result, main_result, accepted in cases:
            with self.subTest(event=event, packaging=packaging, pr=pr_result, queue=queue_result, main=main_result):
                jobs = {name: {'result': 'success'} for name in (
                    'changes', 'policy-guard', 'automations-protocol-bundle', 'automations-authority-profile-bundle'
                )}
                jobs['changes']['outputs'] = {'npm_packaging': packaging}
                jobs['npm-onboarding-pr'] = {'result': pr_result}
                jobs['npm-onboarding-queue'] = {'result': queue_result}
                jobs['npm-onboarding-main'] = {'result': main_result}
                result = subprocess.run([sys.executable, '-c', script], capture_output=True, text=True,
                                        env={**os.environ, 'JOB_RESULTS': json.dumps(jobs), 'GITHUB_EVENT_NAME': event})
                self.assertEqual(result.returncode == 0, accepted, result.stderr)
                if not accepted:
                    self.assertIn('PR gate rejected job results: npm-onboarding-', result.stderr)

    def test_ci_subscribes_to_merge_group_events(self) -> None:
        # A merge queue raises merge_group events. Without this trigger no
        # workflow starts for a queue entry, PR gate never reports, and every
        # merge into main stalls.
        self.assertIn("\non:\n  pull_request:\n  merge_group:\n", CI_TEXT)
        self.assertIn(
            'elif [[ "$EVENT_NAME" == "merge_group" ]]; then',
            CI_TEXT,
        )
        self.assertIn(
            'range="${MG_BASE_SHA}...${MG_HEAD_SHA}"',
            CI_TEXT,
        )

    def test_benchmark_harness_tests_run_outside_the_push_only_job(self) -> None:
        command = (
            'node --test scripts/benchmark-cli.test.mjs '
            'scripts/benchmark-chaos.test.mjs'
        )
        baseline = ci_job_block('performance-baseline')
        policy_guard = ci_job_block('policy-guard')

        # `performance-baseline` runs the harness tests too, but it is gated on
        # push, so its copy cannot fail a pull request that breaks the harness.
        self.assertIn(command, baseline)
        self.assertIn("if: ${{ github.event_name == 'push' }}", baseline)

        # `policy-guard` is the coverage that actually reaches a pull request,
        # so the command must be there and the job must carry no event gate of
        # its own. Asserting the command against the whole file would pass on
        # the push-only copy alone and prove nothing.
        self.assertIn(command, policy_guard)
        self.assertNotIn("\n    if:", policy_guard)
        pull_request_job = CI_TEXT.split("\n  npm-onboarding-pr:\n", 1)[1].split(
            "\n  npm-onboarding-main:\n", 1
        )[0]
        self.assertIn("npm-target: linux-x64", pull_request_job)
        self.assertIn("npm-target: windows", pull_request_job)


    def test_ci_sets_up_node_for_release_workflow_policy_tests(self) -> None:
        self.assertIn(f"actions/setup-node@{SETUP_NODE_SHA}", CI_TEXT)

    def test_linux_native_audit_has_an_independent_required_budget(self) -> None:
        audit = ci_job_block('native-audit-linux')
        workspace = ci_job_block('rust-test-linux')
        self.assertIn('node conformance/automations/runner/audit.mjs', audit)
        self.assertNotIn('cargo test --workspace', audit)
        self.assertNotIn('passkey-recovery/daemon-e2e.mjs', audit)
        self.assertNotIn('conformance/automations/runner/audit.mjs', workspace)
        self.assertIn('cargo test --workspace --locked', workspace)
        self.assertIn('passkey-recovery/daemon-e2e.mjs "$CARGO_TARGET_DIR/debug/coven"', workspace)
        self.assertIn('name: Upload passkey recovery receipt', workspace)
        for name, job in [('native-audit-linux', audit), ('rust-test-linux', workspace)]:
            with self.subTest(job=name):
                timeout = '${{ matrix.job-timeout }}' if name == 'rust-test-linux' else '20'
                self.assertIn(f'\n    timeout-minutes: {timeout}\n', job)
                self.assertIn('needs: changes', job)
                self.assertIn("if: ${{ needs.changes.outputs.rust == 'true' }}", job)
                self.assertIn('runs-on: ubuntu-latest', job)
                self.assertIn(f'uses: actions/cache/restore@{CACHE_SHA}', job)
                self.assertNotIn(f'uses: actions/cache@{CACHE_SHA}', job)
                self.assertNotIn('continue-on-error:', job)
                self.assertIn(f'\n      - {name}\n', ci_job_block('pr-gate'))

    def test_gate_requires_both_linux_acceptance_jobs_when_rust_is_routed(self) -> None:
        gate = ci_job_block('pr-gate')
        script = textwrap.dedent(gate.split("python3 - <<'PY'\n", 1)[1].split("\n          PY", 1)[0])
        for rust, audit, workspace, accepted in [
            ('true', 'success', 'success', True),
            ('true', 'skipped', 'success', False),
            ('true', 'success', 'skipped', False),
            ('true', 'failure', 'success', False),
            ('true', 'success', 'failure', False),
            ('false', 'skipped', 'skipped', True),
        ]:
            with self.subTest(rust=rust, audit=audit, workspace=workspace):
                jobs = {name: {'result': 'success'} for name in (
                    'changes', 'policy-guard', 'automations-protocol-bundle',
                    'automations-authority-profile-bundle')}
                jobs['changes']['outputs'] = {'rust': rust, 'npm_packaging': 'false'}
                jobs['native-audit-linux'] = {'result': audit}
                jobs['rust-test-linux'] = {'result': workspace}
                # The queue also requires the Windows legs; hold them at the
                # result routing gives them so only the Linux pair varies.
                for name in WINDOWS_RUST_JOBS:
                    jobs[name] = {'result': 'success' if rust == 'true' else 'skipped'}
                result = subprocess.run([sys.executable, '-c', script], capture_output=True, text=True,
                                        env={**os.environ, 'JOB_RESULTS': json.dumps(jobs),
                                             'GITHUB_EVENT_NAME': 'merge_group'})
                self.assertEqual(result.returncode == 0, accepted, result.stderr)
                if not accepted:
                    self.assertIn('PR gate rejected job results:', result.stderr)

    def test_linux_automation_audit_runs_and_retains_exact_source_evidence(self) -> None:
        linux = ci_job_block("native-audit-linux")
        command = "node conformance/automations/runner/audit.mjs"
        self.assertIn(f"actions/setup-node@{SETUP_NODE_SHA}", linux)
        self.assertIn(
            'echo "CARGO_TARGET_DIR=${{ runner.temp }}/coven-target" >> "$GITHUB_ENV"',
            linux,
        )
        self.assertIn("            ${{ runner.temp }}/coven-target", linux)
        self.assertNotIn("            target\n", linux)
        self.assertLess(
            linux.index("CARGO_TARGET_DIR="),
            linux.index("- uses: actions/cache/restore@"),
        )
        self.assertIn(command, linux)
        self.assertNotIn("cargo test --workspace --locked", linux)
        self.assertIn('--output "$AUTOMATIONS_AUDIT_DIR"', linux)
        self.assertIn(
            "AUTOMATIONS_AUDIT_DIR: ${{ runner.temp }}/automations-audit",
            linux,
        )
        self.assertIn("name: Upload native Automations audit", linux)
        upload = linux.split("- name: Upload native Automations audit\n", 1)[1]
        self.assertIn("if: ${{ always() }}", upload)
        self.assertIn(
            "name: automations-audit-linux-${{ github.sha }}-${{ github.run_id }}-${{ github.run_attempt }}",
            upload,
        )
        self.assertIn("path: ${{ runner.temp }}/automations-audit", upload)
        self.assertIn("if-no-files-found: error", upload)
        self.assertNotIn("continue-on-error:", linux)
        self.assertIn(
            "conformance/automations/runner/audit.test.mjs",
            ci_job_block("policy-guard"),
        )

    def test_all_platforms_exercise_feature_enabled_threads_daemon_journeys(self) -> None:
        command = THREADS_FEATURE_COMMAND
        for job in ("threads-test-linux", "threads-test-windows", "threads-test-macos"):
            self.assertIn(command, ci_job_block(job))
        harness = CI_WORKFLOW.parents[2] / "crates/coven-cli/tests/threads_e2e.rs"
        self.assertNotIn("#![cfg(unix)]", harness.read_text(encoding="utf-8"))

    def test_windows_threads_journeys_retain_failure_evidence(self) -> None:
        # Only the job that actually runs the Threads journeys carries the
        # evidence steps. `rust-test-windows` used to as well, because
        # `cargo test --workspace` ran `threads_e2e` a second time there; that
        # duplicate run is what flaked under load (#1116) and is now gated off
        # by the `threads-test-clock` required-feature.
        for job, artifact_name in [
            ("threads-test-windows", "threads-daemon-windows-feature"),
        ]:
            with self.subTest(job=job):
                self.assert_windows_evidence(ci_job_block(job), artifact_name)

    def test_workspace_jobs_do_not_rerun_the_threads_daemon_suites(self) -> None:
        """The real-daemon Threads suites must run once per platform, from the feature step only.

        It is the heaviest real-daemon fixture in the suite. Running it a second
        time inside `cargo test --workspace` put it in contention with the rest
        of the workspace for the runner, and daemon startup then exceeded its
        health budget (#1116). The `required-features` gate is what keeps
        `--workspace` from picking it up, so assert the gate itself rather than
        only its effect on the workflow.
        """
        manifest = (CI_WORKFLOW.parents[2] / "crates/coven-cli/Cargo.toml").read_text(
            encoding="utf-8"
        )
        for target in (
            "threads_e2e",
            "threads_identity_invariants",
            "threads_protected_intake",
            "threads_terminal_recovery",
        ):
            with self.subTest(target=target):
                gate = (
                    f'[[test]]\nname = "{target}"\n'
                    'required-features = ["threads-test-clock"]'
                )
                self.assertIn(gate, manifest)

        # The evidence steps belong to the job that runs the suite; leaving them
        # on a job that no longer produces evidence fails on
        # `if-no-files-found: error`.
        workspace_windows = ci_job_block("rust-test-windows")
        self.assertNotIn("Upload Threads daemon evidence", workspace_windows)
        self.assertNotIn("COVEN_THREADS_E2E_ARTIFACT_ROOT", workspace_windows)

        # The gate only holds while no workspace command enables the feature.
        # Checking one job would let a `--features threads-test-clock` added to
        # any other `cargo test --workspace` line bring the duplicate back
        # silently, so assert it across every workflow.
        for workflow in sorted(CI_WORKFLOW.parent.glob("*.yml")):
            for lineno, line in enumerate(
                workflow.read_text(encoding="utf-8").splitlines(), start=1
            ):
                if "cargo test --workspace" not in line:
                    continue
                with self.subTest(workflow=workflow.name, line=lineno):
                    self.assertNotIn("threads-test-clock", line)

    def test_release_gate_still_exercises_the_threads_daemon_suites(self) -> None:
        """The tag release gate must keep running the suites `--workspace` drops.

        `release-npm.yml` gates the published release on `cargo test --workspace`
        alone. Once the Threads targets require `threads-test-clock` that command
        no longer builds them, so without an explicit feature-enabled step the
        release would stop exercising the real-daemon journeys entirely.
        """
        release = (CI_WORKFLOW.parent / "release-npm.yml").read_text(encoding="utf-8")
        self.assertIn(THREADS_FEATURE_COMMAND, release)

    def assert_windows_evidence(self, windows: str, artifact_name: str) -> None:
        self.assertIn("name: Upload Threads daemon evidence", windows)
        self.assertIn("if: ${{ always() }}", windows)
        job_config, steps = windows.split("\n    steps:\n", 1)
        artifact_root = "${{ runner.temp }}/threads-e2e-${{ github.run_id }}-${{ github.run_attempt }}"
        initialization = steps.split(
            "- name: Configure Threads evidence directory\n", 1
        )[1].split("\n      - ", 1)[0]
        self.assertIn(f"COVEN_THREADS_E2E_ARTIFACT_ROOT: {artifact_root}", initialization)
        self.assertIn("shell: pwsh", initialization)
        self.assertIn(
            '"COVEN_THREADS_E2E_ARTIFACT_ROOT=$env:COVEN_THREADS_E2E_ARTIFACT_ROOT" >> $env:GITHUB_ENV',
            initialization,
        )
        self.assertLess(
            steps.index("- name: Configure Threads evidence directory"),
            steps.index("- uses: actions/cache/restore@"),
        )
        self.assertEqual(steps.count("COVEN_THREADS_E2E_ARTIFACT_ROOT:"), 1)
        self.assertNotIn("runner.", job_config)
        self.assertNotIn("COVEN_THREADS_E2E_ARTIFACT_ROOT:", job_config)
        self.assertNotIn("/../", windows)
        self.assertNotIn("path: target/e2e-artifacts/", steps)
        upload = steps.split("- name: Upload Threads daemon evidence\n", 1)[1]
        self.assertIn(
            f"name: {artifact_name}-${{{{ github.sha }}}}-${{{{ github.run_id }}}}-${{{{ github.run_attempt }}}}",
            upload,
        )
        self.assertIn(f"path: {artifact_root}", upload)
        self.assertIn("if: ${{ always() }}", upload)
        self.assertIn("if-no-files-found: error", upload)
        self.assertIn("retention-days: 14", windows)

    def test_linux_build_profiles_have_separate_required_job_budgets(self) -> None:
        workspace = ci_job_block("rust-test-linux")
        audit = ci_job_block("native-audit-linux")
        # Keep complete workspace and independent exact-source audit coverage.
        self.assertIn("cargo test --workspace --locked", workspace)
        self.assertNotIn("node conformance/automations/runner/audit.mjs", workspace)
        self.assertIn("node conformance/automations/runner/audit.mjs", audit)
        self.assertNotIn("--features threads-test-clock", workspace)
        threads = ci_job_block("threads-test-linux")
        self.assertNotIn("cargo test --workspace", threads)
        self.assertIn(THREADS_FEATURE_COMMAND, threads)
        self.assertIn(
            "cargo test --locked -p coven-cli --lib --features threads-test-clock threads_",
            threads,
        )
        for name, job in (("native-audit-linux", audit), ("rust-test-linux", workspace),
                          ("threads-test-linux", threads)):
            with self.subTest(job=name):
                self.assertIn("runs-on: ubuntu-latest", job)
                timeout = "${{ matrix.job-timeout }}" if name == "rust-test-linux" else "20"
                self.assertIn(f"\n    timeout-minutes: {timeout}\n", job)
                self.assertIn("needs: changes", job)
                self.assertIn("if: ${{ needs.changes.outputs.rust == 'true' }}", job)
                # check-action-pins.mjs governs the action SHA and toolchain version.
                self.assertIn("uses: dtolnay/rust-toolchain@", job)
                self.assertIn("bash scripts/install-native-link-dependencies.sh", job)
                self.assertIn('CARGO_TARGET_DIR=${{ runner.temp }}/coven-target', job)
                self.assertNotIn("continue-on-error:", job)
                self.assertNotIn("--test-threads", job)
                self.assertIn(f"\n      - {name}\n", ci_job_block("pr-gate"))
        # Separate keys prevent the two profiles racing to save one cache.
        self.assertIn(
            '\n    env:\n      CARGO_PROFILE_TEST_DEBUG: "0"\n      CARGO_INCREMENTAL: "0"\n',
            threads,
        )
        self.assertIn("${{ runner.os }}-ci-threads-no-debug-v1-", threads)
        self.assertIn("${{ runner.os }}-ci-test-no-debug-v1-${{ hashFiles('Cargo.lock') }}", threads)
        restore = threads.split("          restore-keys: |\n", 1)[1].split("      - name:", 1)[0]
        self.assertEqual(restore.strip().splitlines(), [
            "${{ runner.os }}-ci-threads-no-debug-v1-",
            "            ${{ runner.os }}-ci-test-no-debug-v1-${{ hashFiles('Cargo.lock') }}",
        ])

    def test_windows_build_profiles_run_in_separate_required_jobs(self) -> None:
        workspace = ci_job_block("rust-test-windows")
        windows = ci_job_block("threads-test-windows")
        self.assertIn("cargo test --workspace --locked", workspace)
        self.assertNotIn("--features threads-test-clock", workspace)
        self.assertNotIn("cargo test --workspace", windows)
        self.assertIn("\n    timeout-minutes: ${{ matrix.job-timeout }}\n", workspace)
        self.assertIn("\n    timeout-minutes: 30\n", windows)
        for job in (workspace, windows):
            self.assertIn("needs.changes.outputs.rust == 'true'", job)
            self.assertNotIn("continue-on-error:", job)
        gate = ci_job_block("pr-gate")
        self.assertIn("\n      - rust-test-windows\n", gate)
        self.assertIn("\n      - threads-test-windows\n", gate)
        for step in ["Exercise isolated Threads clock feature", "Exercise real-daemon Threads journeys"]:
            self.assertIn(f"- name: {step}\n        if: ${{{{ !cancelled() }}}}", windows)

    def test_cloud_setup_fixtures_run_in_required_policy_guard(self) -> None:
        policy = ci_job_block("policy-guard")
        for suite in ("config", "runtime", "provision", "bootstrap", "readiness"):
            self.assertIn(f"- run: python3 scripts/cloud/{suite}-test.py", policy)
        self.assertIn("- run: bash -n scripts/cloud/bootstrap.sh scripts/cloud/readiness.sh", policy)

    def test_delivery_checkpoint_fixtures_run_in_required_policy_guard(self) -> None:
        policy = ci_job_block("policy-guard")
        self.assertIn("- run: python3 scripts/delivery/checkpoint-test.py", policy)
        self.assertIn("- run: python3 scripts/delivery/preflight-test.py", policy)

    def test_native_link_dependency_installs_use_scoped_apt_helper(self) -> None:
        release_stress_text = RELEASE_STRESS_WORKFLOW.read_text(encoding='utf-8')
        for workflow_text in [CI_TEXT, RELEASE_TEXT, release_stress_text]:
            self.assertNotIn("sudo apt-get update && sudo apt-get install", workflow_text)
            self.assertNotIn(
                "apt-get install -y --no-install-recommends libopenblas-dev",
                workflow_text,
            )

        # The independent native audit owns its own native link prerequisites.
        # The pull-request and queue onboarding jobs each install their own.
        expected_invocations = 10 + 3 + 2  # Unix stress and native launch qualification
        actual_invocations = (
            CI_TEXT.count("bash scripts/install-native-link-dependencies.sh")
            + RELEASE_TEXT.count("bash scripts/install-native-link-dependencies.sh")
            + release_stress_text.count("bash scripts/install-native-link-dependencies.sh")
        )
        self.assertEqual(actual_invocations, expected_invocations)
        self.assertIn("python3 scripts/install-native-link-dependencies-test.py", CI_TEXT)

    def test_release_github_workflow_has_expected_trigger_and_permissions(self) -> None:
        self.assertIn("workflow_run:", RELEASE_GITHUB_TEXT)
        self.assertIn("Release npm packages", RELEASE_GITHUB_TEXT)
        self.assertIn("workflow_dispatch:", RELEASE_GITHUB_TEXT)
        self.assertIn("source_run_attempt:", RELEASE_GITHUB_TEXT)
        verify = RELEASE_GITHUB_TEXT.split("\n  verify-release:\n", 1)[1].split("\n  publish-release:\n", 1)[0]
        publish = RELEASE_GITHUB_TEXT.split("\n  publish-release:\n", 1)[1]
        self.assertIn("    permissions:\n      actions: read\n      contents: read\n", verify)
        self.assertNotIn("write", verify)
        # id-token signs the asset and reconciliation attestations; npm is
        # never published from this workflow.
        self.assertIn(
            "    permissions:\n      attestations: write\n      contents: write\n      id-token: write\n",
            publish,
        )
        self.assertEqual(
            RELEASE_GITHUB_TEXT.count(
                "          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}"
            ),
            8,
        )
        self.assertIn("RELEASE_GOVERNANCE_READ_TOKEN: ${{ secrets.RELEASE_GOVERNANCE_READ_TOKEN }}", verify)
        self.assertNotIn(
            "          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}",
            RELEASE_GITHUB_TEXT,
        )
        self.assertIn("cancel-in-progress: false", RELEASE_GITHUB_TEXT)
        self.assertIn(f"actions/setup-node@{SETUP_NODE_SHA}", RELEASE_GITHUB_TEXT)
        self.assertIn("actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333", RELEASE_GITHUB_TEXT)
        self.assertIn("github.event.workflow_run.run_attempt || inputs.source_run_attempt", RELEASE_GITHUB_TEXT)
        self.assertIn('--source-run-attempt "$SOURCE_RUN_ATTEMPT"', RELEASE_GITHUB_TEXT)
        self.assertIn("verify-source-run-attempt", RELEASE_GITHUB_TEXT)
        self.assertIn('--expected-tag-object-sha "$TAG_OBJECT_SHA"', RELEASE_GITHUB_TEXT)
        self.assertIn('--expected-head-sha "$HEAD_SHA"', RELEASE_GITHUB_TEXT)
        self.assertNotIn("npm publish", RELEASE_GITHUB_TEXT)

    def test_release_includes_performance_baseline_dependency(self) -> None:
        self.assertIn('performance-baseline', RELEASE_TEXT)
        self.assertIn('needs: [build-platform, npm-dry-run, performance-baseline, verify-tag]', RELEASE_TEXT)

    def test_release_requires_exact_source_acceptance_before_dependents_run(self) -> None:
        verify_tag = RELEASE_TEXT.split("\n  verify-tag:\n", 1)[1].split(
            "\n  performance-baseline:\n", 1
        )[0]
        self.assertIn("actions: read", verify_tag)
        self.assertIn("id: tag-verification", verify_tag)
        self.assertIn("node scripts/verify-release-tag.mjs", verify_tag)
        self.assertIn('--output release-tag-verification.json >> "$GITHUB_OUTPUT"', verify_tag)
        self.assertNotIn("vars.NPM_RELEASE_ALLOWED_SIGNERS", RELEASE_TEXT)
        self.assertIn("package-github-release.mjs verify-source-acceptance", verify_tag)
        self.assertIn('--head-sha "$HEAD_SHA"', verify_tag)
        self.assertIn('--tag-object-sha "$TAG_OBJECT_SHA"', verify_tag)
        self.assertIn("--output release-source-acceptance.json", verify_tag)
        self.assertIn(
            "name: coven-release-source-acceptance-${{ steps.release-context.outputs.release_tag }}",
            verify_tag,
        )
        self.assertIn(
            "path: |\n            release-tag-verification.json\n            release-source-acceptance.json\n",
            verify_tag,
        )
        self.assertNotIn("continue-on-error:", verify_tag)
        self.assertNotRegex(verify_tag, r"(?m)^\s+if:")
        self.assertLess(
            verify_tag.index("id: tag-verification"),
            verify_tag.index("package-github-release.mjs verify-source-acceptance"),
        )
        self.assertLess(
            verify_tag.index("node scripts/verify-release-tag.mjs"),
            verify_tag.index("package-github-release.mjs verify-source-acceptance"),
        )
        self.assertLess(
            verify_tag.index("package-github-release.mjs verify-source-acceptance"),
            verify_tag.index("            release-source-acceptance.json\n"),
        )

    def test_release_build_and_publish_jobs_cannot_bypass_source_acceptance(self) -> None:
        # Match job blocks, not a needs string that could belong to another job.
        jobs = dict(re.findall(
            r"(?ms)^  ([a-z][a-z0-9-]*):\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)",
            RELEASE_TEXT.split("\njobs:\n", 1)[1],
        ))
        for job_name in ('performance-baseline', 'build-platform', 'npm-dry-run', 'npm-publish'):
            with self.subTest(job=job_name):
                job = jobs[job_name]
                needs = re.search(r"(?m)^    needs: \[([^\]]+)\]$", job)
                self.assertIsNotNone(needs)
                self.assertIn('verify-tag', [name.strip() for name in needs.group(1).split(',')])
                # Default job conditions propagate dependency failures. A status
                # override or job-level continue-on-error would weaken that gate.
                self.assertNotRegex(job, r"(?m)^    (if|continue-on-error):")

    def test_release_stress_workflow_is_bounded_and_uploads_failure_evidence(self) -> None:
        stress_text = RELEASE_STRESS_WORKFLOW.read_text(encoding='utf-8')
        self.assertIn(
            "name: Release stress\n\non:\n  workflow_dispatch:\n\npermissions:",
            stress_text,
        )
        self.assertNotIn("schedule:", stress_text)
        self.assertEqual(stress_text.count("timeout-minutes: 45"), 2)
        self.assertEqual(stress_text.count("timeout-minutes: 42"), 2)
        self.assertIn("--suite unix --iterations 10 --command-timeout-ms 180000", stress_text)
        self.assertIn("--suite windows --iterations 10 --command-timeout-ms 180000", stress_text)
        self.assertEqual(stress_text.count("if: ${{ always() }}"), 3)
        self.assertEqual(stress_text.count("actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9"), 3)
        lifecycle = stress_text.split("\n  launch-lifecycle:\n", 1)[1]
        self.assertIn("os: [ubuntu-latest, macos-26, windows-latest]", lifecycle)
        self.assertIn("set -euo pipefail", lifecycle)
        self.assertIn("python3 -u scripts/qualify-launches.py | tee launch-lifecycle.log", lifecycle)
        self.assertIn("if-no-files-found: error", lifecycle)
        self.assertNotIn("continue-on-error:", lifecycle)

    def test_launch_lifecycle_selects_library_tests_and_rejects_empty_runs(self) -> None:
        runner = runpy.run_path(str(pathlib.Path(__file__).with_name("qualify-launches.py")))
        integrations = ["process_supervisor", "automations_events_daemon",
                        "windows_daemon_lifecycle" if os.name == "nt" else "smoke"]
        # Stand in for Cargo and libtest. No test binaries are built in Policy guard.

        def run(cmd, **kwargs):
            if cmd[0] == "cargo":
                self.assertIn("--locked", cmd)
                self.assertIn("--lib", cmd)
                self.assertNotIn("--bin", cmd)
                self.assertEqual([cmd[i + 1] for i, arg in enumerate(cmd) if arg == "--test"],
                                 integrations)
                rows = [
                    json.dumps({"target": {"name": name}, "profile": {"test": True},
                                "executable": __file__ if name == "coven_cli" else str(CI_WORKFLOW)})
                    for name in ["coven_cli", *integrations]
                ]
                return subprocess.CompletedProcess(cmd, 0, stdout="\n".join(rows))
            if "--exact" in cmd:
                self.assertEqual(cmd[cmd.index("--exact") - 1], __file__)
                return subprocess.CompletedProcess(cmd, 0, stdout="test result: ok. 0 passed;")
            return subprocess.CompletedProcess(cmd, 0, stdout="")

        with mock.patch("platform.platform", return_value="fixture"), \
                mock.patch.object(subprocess, "run", side_effect=run), \
                mock.patch("builtins.print"):
            with self.assertRaisesRegex(RuntimeError, "missing exact test pty_runner::"):
                runner["main"]()

    def test_release_governance_check_runs_read_only_with_the_dedicated_credential(self) -> None:
        text = (CI_WORKFLOW.parent / 'release-governance.yml').read_text(encoding='utf-8')
        self.assertIn("  workflow_dispatch:\n  schedule:\n", text)
        self.assertIn("permissions:\n  contents: read\n", text)
        self.assertNotIn("write", text)
        self.assertIn(
            "RELEASE_GOVERNANCE_READ_TOKEN: ${{ secrets.RELEASE_GOVERNANCE_READ_TOKEN }}",
            text,
        )
        self.assertNotIn("GH_TOKEN", text, "a GITHUB_TOKEN fallback cannot see bypass actors")
        self.assertIn("node scripts/release-governance.mjs check", text)
        self.assertNotRegex(text, r"(?m)^\s+continue-on-error:")

    def test_release_publish_job_authorizes_immediately_before_registry_writes(self) -> None:
        publish = RELEASE_TEXT.split("\n  npm-publish:\n", 1)[1]
        self.assertIn(
            "    concurrency:\n      group: coven-release-channel\n      cancel-in-progress: false\n",
            publish,
        )
        self.assertIn("      actions: read\n      id-token: write\n      contents: read\n", publish)
        self.assertIn("        with:\n          fetch-depth: 0\n", publish)
        self.assertIn(
            "RELEASE_GOVERNANCE_READ_TOKEN: ${{ secrets.RELEASE_GOVERNANCE_READ_TOKEN }}",
            publish,
        )
        authorize = publish.index("node scripts/authorize-release-publication.mjs")
        first_write = publish.index("--publish")
        self.assertLess(authorize, first_write)
        for download in re.finditer(r"actions/download-artifact@", publish):
            self.assertLess(download.start(), authorize, "authorize after every artifact is present")
        step = publish[publish.rindex("      - name:", 0, authorize):authorize]
        self.assertNotRegex(step, r"(?m)^\s+(if|continue-on-error):")
        retain = publish.split("      - name: Retain publication authorization\n", 1)[1].split("      - name:", 1)[0]
        self.assertIn("if: ${{ always() }}", retain)
        self.assertIn("path: release-publication-authorization/", retain)

    def test_release_npm_workflow_uses_same_tag_specific_concurrency_without_cancellation(self) -> None:
        self.assertIn(
            "concurrency:\n  group: release-npm-${{ github.ref }}\n  cancel-in-progress: false",
            RELEASE_TEXT,
        )

    def test_no_workflow_uses_the_blocked_pull_request_target_trigger(self) -> None:
        # GitHub's default Actions policy blocks pull_request_target in public
        # repositories. A workflow that names the event fails at startup on
        # every pull request, before any job or `if:` is evaluated (#1911).
        for path in sorted(CI_WORKFLOW.parent.glob('*.y*ml')):
            with self.subTest(workflow=path.name):
                self.assertNotIn('pull_request_target', workflow_code(path.read_text(encoding='utf-8')))
        self.assertIn("\non: pull_request\n", DEPENDABOT_AUTO_MERGE_TEXT)

    def test_dependabot_auto_merge_stays_limited_to_open_security_alerts(self) -> None:
        code = workflow_code(DEPENDABOT_AUTO_MERGE_TEXT)
        self.assertIn("\npermissions:\n  contents: write\n  pull-requests: write\n\njobs:\n", code)
        self.assertEqual(code.count('permissions:'), 1)
        self.assertIn(
            "\n  auto-merge:\n    runs-on: ubuntu-latest\n    if: ${{ github.actor == 'dependabot[bot]' }}\n",
            code,
        )
        self.assertIn(
            "      - name: Enable auto-merge for security updates\n"
            "        if: ${{ steps.meta.outputs.ghsa-id != '' && steps.meta.outputs.alert-state == 'OPEN' }}\n"
            "        run: gh pr merge --auto --squash \"$PR_URL\"\n",
            code,
        )
        self.assertEqual(code.count('gh pr merge'), 1)
        self.assertIn("          alert-lookup: true\n", code)
        # The job must never bring pull-request content into the workspace.
        self.assertEqual(re.findall(r"(?m)^\s+uses: (\S+)", code), [
            'dependabot/fetch-metadata@25dd0e34f4fe68f24cc83900b1fe3fe149efef98',
        ])
        self.assertNotRegex(code, r"git (fetch|clone|checkout)|gh pr checkout")

    def test_dependabot_auto_merge_guard_gates_the_action(self) -> None:
        # Under pull_request the workflow file comes from the pull request, so
        # the guard has to run before the only third-party action, and the
        # action has to require the guard's positive result.
        code = workflow_code(DEPENDABOT_AUTO_MERGE_TEXT)
        steps = re.findall(r"(?m)^      - name: (.+)$", code)
        self.assertEqual(steps, [
            'Stop if the pull request changes this workflow',
            'Fetch Dependabot security metadata',
            'Enable auto-merge for security updates',
        ])
        self.assertIn(
            "      - name: Fetch Dependabot security metadata\n"
            "        id: meta\n"
            "        if: ${{ steps.guard.outputs.workflow-unchanged == 'true' }}\n"
            "        uses: dependabot/fetch-metadata@",
            code,
        )
        self.assertIn(
            "          WORKFLOW_PATH: .github/workflows/dependabot-auto-merge.yml\n",
            code,
        )
        self.assertTrue(DEPENDABOT_AUTO_MERGE_WORKFLOW.as_posix().endswith(
            '.github/workflows/dependabot-auto-merge.yml'))

    def test_dependabot_auto_merge_guard_fails_closed(self) -> None:
        guard = DEPENDABOT_AUTO_MERGE_TEXT.split("        id: guard\n        run: |\n", 1)[1].split("        env:\n", 1)[0]
        script = textwrap.dedent(guard)
        workflow = '.github/workflows/dependabot-auto-merge.yml'
        unchanged = 'workflow-unchanged=true\n'
        many = [f'crates/file-{index}.rs' for index in range(2999)]
        cases = [
            ('ordinary update', ['Cargo.lock', 'Cargo.toml'], 0, unchanged),
            ('another workflow', ['.github/workflows/ci.yml'], 0, unchanged),
            ('near-miss paths', [f'docs/{workflow}', f'{workflow}.bak'], 0, unchanged),
            ('largest complete list', many, 0, unchanged),
            ('this workflow', ['.github/workflows/ci.yml', workflow], 0, ''),
            ('this workflow last', many[:-1] + [workflow], 0, ''),
            ('files request fails', None, 1, ''),
            ('empty list', [], 1, ''),
            ('truncated list', many + ['crates/file-2999.rs'], 1, ''),
        ]
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            stub = root / 'bin' / 'gh'
            stub.parent.mkdir()
            stub.write_text(
                '#!/usr/bin/env bash\n'
                'printf \'%s\\n\' "$*" > "$GH_CALL"\n'
                '[ -f "$GH_FILES" ] || { echo "HTTP 500" >&2; exit 1; }\n'
                'cat "$GH_FILES"\n',
                encoding='utf-8',
            )
            stub.chmod(0o755)
            for name, files, status, output in cases:
                with self.subTest(case=name):
                    listing = root / 'files'
                    listing.unlink(missing_ok=True)
                    if files is not None:
                        listing.write_text(''.join(f'{path}\n' for path in files), encoding='utf-8')
                    github_output = root / 'output'
                    github_output.write_text('', encoding='utf-8')
                    result = subprocess.run(
                        ['bash', '-c', script], capture_output=True, text=True,
                        env={
                            'PATH': f"{stub.parent}{os.pathsep}{os.environ['PATH']}",
                            'GH_FILES': str(listing), 'GH_CALL': str(root / 'call'),
                            'GITHUB_OUTPUT': str(github_output), 'GH_TOKEN': 'unused',
                            'REPO': 'OpenCoven/coven', 'PR_NUMBER': '1911', 'WORKFLOW_PATH': workflow,
                        },
                    )
                    self.assertEqual(result.returncode, status, result.stdout + result.stderr)
                    self.assertEqual(github_output.read_text(encoding='utf-8'), output)
                    self.assertIn(
                        'repos/OpenCoven/coven/pulls/1911/files',
                        (root / 'call').read_text(encoding='utf-8'),
                    )


if __name__ == '__main__':
    raise SystemExit(unittest.main())

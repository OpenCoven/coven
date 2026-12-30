#!/usr/bin/env python3
from __future__ import annotations

import importlib.util
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location('classify_ci_changes', Path(__file__).with_name('classify-ci-changes.py'))
MOD = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
SPEC.loader.exec_module(MOD)


class ClassifyTest(unittest.TestCase):
    def classify(self, *paths):
        return MOD.classify(list(paths))

    def test_docs_only(self):
        self.assertEqual(self.classify('docs/a.md'), {'docs_only': True, 'rust': False, 'afs': False, 'channels': False, 'openclaw': False, 'npm_packaging': False, 'engine': False, 'restricted_runtime': False, 'workflow': False, 'cargo_metadata': False, 'bootstrap': False})

    def test_bootstrap_contract_inputs_are_routed(self):
        for path in ('scripts/cloud/bootstrap.py', 'scripts/bootstrap-contract/inside.py',
                     'Cargo.lock', 'rust-toolchain.toml', '.node-version',
                     'packages/channels/package-lock.json', 'packages/openclaw-coven/pnpm-lock.yaml'):
            self.assertTrue(self.classify(path)['bootstrap'], path)
        self.assertFalse(self.classify('packages/channels/src/index.ts')['bootstrap'])
        self.assertFalse(self.classify('docs/guide.md')['bootstrap'])

    def test_restricted_runtime_crates(self):
        for path in (
            'crates/coven-restricted-runtime-macos/src/backend.rs',
            'crates/coven-restricted-runtime-macos/tests/seatbelt.rs',
            'crates/coven-restricted-runtime/src/lib.rs',
        ):
            self.assertTrue(self.classify(path)['restricted_runtime'], path)

    def test_other_rust_does_not_trigger_restricted_runtime(self):
        # The macOS PR job is gated on this category; an unrelated Rust change
        # must not spend a macOS runner.
        result = self.classify('crates/coven-cli/src/main.rs')
        self.assertTrue(result['rust'])
        self.assertFalse(result['restricted_runtime'])

    def test_cargo_metadata_triggers_restricted_runtime(self):
        self.assertTrue(self.classify('Cargo.lock')['restricted_runtime'])

    def test_cargo_lock(self):
        self.assertEqual(self.classify('Cargo.lock')['rust'], True)
        self.assertEqual(self.classify('Cargo.lock')['afs'], True)
        self.assertEqual(self.classify('Cargo.lock')['npm_packaging'], True)
        self.assertEqual(self.classify('Cargo.lock')['cargo_metadata'], True)

    def test_crate_manifest_is_cargo_metadata(self):
        result = self.classify('crates/coven-client/Cargo.toml')
        self.assertTrue(result['rust'])
        self.assertTrue(result['afs'])
        self.assertTrue(result['npm_packaging'])
        self.assertTrue(result['cargo_metadata'])

    def test_cli_daemon(self):
        result = self.classify('crates/coven-cli/src/daemon.rs')
        self.assertTrue(result['rust'])
        self.assertTrue(result['npm_packaging'])

    def test_afs(self):
        result = self.classify('crates/coven-afs/src/nfs.rs')
        self.assertTrue(result['rust'])
        self.assertTrue(result['afs'])

    def test_channels_only(self):
        result = self.classify('packages/channels/src/index.ts')
        self.assertTrue(result['channels'])
        self.assertFalse(result['openclaw'])
        self.assertFalse(result['npm_packaging'])

    def test_openclaw_only(self):
        result = self.classify('packages/openclaw-coven/src/client.ts')
        self.assertTrue(result['openclaw'])
        self.assertFalse(result['channels'])
        self.assertFalse(result['engine'])

    def test_npm_wrapper_only(self):
        self.assertTrue(self.classify('crates/coven-cli/src/wrapper.rs')['npm_packaging'])

    def test_npm_bin_wrapper_only(self):
        result = self.classify('npm/coven/bin/coven.js')
        self.assertTrue(result['npm_packaging'])
        self.assertFalse(result['rust'])

    def test_help_surface_routes_to_npm_packaging(self):
        for path in (
            'docs/reference/cli-daemon.md',
            'docs/guides/core-access.md',
            'docs/development/cli-core-functionality.md',
            'scripts/cli-docs-test.mjs',
        ):
            with self.subTest(path=path):
                result = self.classify(path)
                self.assertTrue(result['npm_packaging'])
                self.assertFalse(result['workflow'])

    def test_packaged_user_journey_paths_route_to_npm_packaging(self):
        for path in (
            'scripts/authorize-release-publication.mjs',
            'scripts/authorize-release-publication.test.mjs',
            'scripts/test-cli-prepublish-test.mjs',
            'scripts/user-journey-e2e.mjs',
            'scripts/user-journey-e2e-test.mjs',
            'scripts/fixtures/fake-codex.mjs',
        ):
            with self.subTest(path=path):
                result = self.classify(path)
                self.assertTrue(result['npm_packaging'])
                self.assertFalse(result['workflow'])

    def test_packaged_recovery_keeps_rust_and_runs_native_packaging(self):
        for path in (
            'scripts/packaged-recovery.mjs',
            'scripts/packaged-recovery-test.mjs',
            'scripts/fixtures/fake-harness-windows.rs',
        ):
            with self.subTest(path=path):
                result = self.classify(path)
                self.assertTrue(result['npm_packaging'])
                self.assertTrue(result['rust'])
                self.assertFalse(result['workflow'])

    def test_engine_install(self):
        result = self.classify('crates/coven-cli/src/engine_install.rs')
        self.assertTrue(result['rust'])
        self.assertTrue(result['npm_packaging'])
        self.assertTrue(result['engine'])

    def test_engine_related_paths(self):
        for path in (
            'crates/coven-cli/src/engine.rs',
            'crates/coven-cli/engine.lock',
            'scripts/pin-engine.sh',
        ):
            with self.subTest(path=path):
                result = self.classify(path)
                self.assertTrue(result['engine'])
                self.assertFalse(result['workflow'])

    def test_keyless_turn_test_runs_the_engine_job_and_the_rust_jobs(self):
        # It skips without a real engine, so only the engine job exercises it.
        result = self.classify('crates/coven-cli/tests/engine_keyless_turn.rs')
        self.assertTrue(result['engine'])
        self.assertTrue(result['rust'])
        self.assertFalse(result['workflow'])
        self.assertFalse(self.classify('crates/coven-cli/tests/smoke.rs')['engine'])

    def test_workflow_supporting_scripts_fan_out(self):
        for path in (
            'scripts/check-workflows.sh',
            'scripts/check-workflows-test.py',
            'scripts/check-ci-workflow-test.py',
            'scripts/install-native-link-dependencies.sh',
            'scripts/install-native-link-dependencies-test.py',
        ):
            with self.subTest(path=path):
                result = self.classify(path)
                self.assertFalse(result['docs_only'])
                for key, value in result.items():
                    if key != 'docs_only':
                        self.assertTrue(value, key)

    def test_workflow_fans_all(self):
        result = self.classify('.github/workflows/ci.yml')
        self.assertFalse(result['docs_only'])
        for k, v in result.items():
            if k != 'docs_only':
                self.assertTrue(v, k)

    def test_pinned_toolchains_and_action_lock_fan_all(self):
        for path in ('rust-toolchain.toml', '.node-version', '.github/actions-lock.json', 'scripts/check-action-pins.mjs'):
            result = self.classify(path)
            for key, value in result.items():
                if key != 'docs_only':
                    self.assertTrue(value, f'{path}: {key}')

    def test_unknown_non_docs(self):
        self.assertTrue(self.classify('foo/bar.txt')['rust'])

    def test_mixed_docs_channels(self):
        result = self.classify('docs/a.md', 'packages/channels/src/index.ts')
        self.assertFalse(result['docs_only'])
        self.assertTrue(result['channels'])

    def test_empty_input(self):
        result = self.classify()
        self.assertFalse(result['docs_only'])
        for name in MOD.CATEGORY_NAMES:
            if name != 'docs_only':
                self.assertTrue(result[name], name)

    def test_empty_stdin_writes_conservative_github_output(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'output'
            subprocess.run(
                [sys.executable, str(Path(MOD.__file__)), '--github-output', str(output)],
                input='\n  \n', text=True, check=True,
            )
            expected = io.StringIO()
            MOD.write_github_output(self.classify(), expected)
            self.assertEqual(output.read_text(encoding='utf-8'), expected.getvalue())

    def test_github_output_lowercase(self):
        result = self.classify('docs/a.md')
        buf = io.StringIO()
        MOD.write_github_output(result, buf)
        self.assertIn('docs_only=true', buf.getvalue())


if __name__ == '__main__':
    unittest.main()

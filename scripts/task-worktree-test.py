"""Exercise task allocation against real temporary Git repositories."""
import argparse
import contextlib
import fcntl
import importlib.util
import io
import pathlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

SCRIPT = pathlib.Path(__file__).with_name('task-worktree.py')


class GitFixture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)
        self.repo = self.root / 'repo'
        self.repo.mkdir()
        self.git('init', '-b', 'main')
        self.git('config', 'user.name', 'Fixture')
        self.git('config', 'user.email', 'fixture@example.invalid')
        self.git('commit', '--allow-empty', '-m', 'base')
        self.git('update-ref', 'refs/remotes/origin/main', 'HEAD')

    def git(self, *args):
        return subprocess.check_output(['git', '-C', str(self.repo), *args], text=True).strip()

    def run_tool(self, *args, env=None):
        env = dict(os.environ if env is None else env, HOME=str(self.root))
        return subprocess.run(['python3', str(SCRIPT), *args], cwd=self.repo, capture_output=True, text=True, env=env)


class EvidenceTests(GitFixture):
    def setUp(self):
        super().setUp()
        self.store = self.root / '.local/share/opencoven/evidence/coven'

    def test_private_location_and_symlink_refusal(self):
        self.assertNotEqual(self.run_tool('evidence-path', '--issue', '0').returncode, 0)
        path = self.store / '42'
        for _ in range(2):
            result = self.run_tool('evidence-path', '--issue', '42')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), str(path))
            self.assertEqual(path.stat().st_mode & 0o077, 0)
        (self.store / '43').symlink_to(path)
        self.assertNotEqual(self.run_tool('evidence-path', '--issue', '43').returncode, 0)

    def test_soft_limits_and_legacy_paths(self):
        (self.root / 'coven-44-evidence').mkdir()
        path = self.store / '42'
        path.mkdir(parents=True)
        with (path / 'log').open('wb') as log:
            log.truncate(501 * 1024**2)
        (path / 'loop').symlink_to(path)
        data = json.loads(self.run_tool('inventory').stdout)['evidence']
        self.assertEqual(data['legacy_siblings'], ['coven-44-evidence'])
        self.assertEqual(data['bytes'], 501 * 1024**2)
        self.assertTrue(data['over_budget'])
        self.assertTrue(data['entries']['42']['over_budget'])
        self.assertEqual(self.run_tool('check').returncode, 0)

    def test_review_requires_completed_issue_and_never_deletes(self):
        for number in range(1, 6):
            path = self.store / str(number)
            path.mkdir(parents=True)
            (path / 'first.log').write_text('keep')
        (self.store / '5' / 'link').symlink_to(self.root)
        gh = self.root / 'gh'
        gh.write_text("""#!/usr/bin/env python3
import json, sys
from datetime import datetime, timezone
n = int(sys.argv[-1].split('/')[-1])
if n == 4:
    sys.exit(1)
print(json.dumps({'number': n, 'state': 'open' if n == 2 else 'closed',
                  'state_reason': 'completed',
                  'closed_at': datetime.now(timezone.utc).isoformat() if n == 3 else '2020-01-01T00:00:00Z'}))
""")
        gh.chmod(0o700)
        env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ['PATH'])
        self.assertNotEqual(self.run_tool('evidence-prune', env=env).returncode, 0)
        result = self.run_tool('evidence-prune', '--dry-run', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads(result.stdout)['entries']
        self.assertEqual(data['1']['disposition'], 'review')
        for number in ['2', '3', '4', '5']:
            self.assertTrue(data[number]['disposition'].startswith('hold'))
        self.assertEqual(len(list(self.store.glob('*/first.log'))), 5)


class BuildTests(GitFixture):
    """Build folders are cleared only by their own task, and only when provably safe."""

    def setUp(self):
        super().setUp()
        self.root = self.root.resolve()
        self.repo = self.root / 'repo'
        (self.repo / '.gitignore').write_text('target\n')
        (self.repo / 'source.rs').write_text('keep')
        self.git('add', '.')
        self.git('commit', '-m', 'source')
        self.git('update-ref', 'refs/remotes/origin/main', 'HEAD')
        self.task = self.root / 'task-42'
        self.git('worktree', 'add', '-b', 'fix/42', str(self.task), 'HEAD')
        self.claims = self.repo / '.git/agent-claims'
        self.claims.mkdir()
        self.claim()
        self.target = self.task / 'target'
        self.env = {key: value for key, value in os.environ.items() if not key.startswith(('COVEN_', 'CARGO_'))}
        self.env.update(HOME=str(self.root), USER='tester')

    def claim(self, issue=42, agent='tester@task-42', seconds=600):
        epochs = self.repo / '.git/task-claim-generations'
        epochs.mkdir(exist_ok=True)
        generation = os.urandom(16).hex()
        (epochs / f'issue-{issue}').write_text(generation)
        (self.claims / f'issue-{issue}').write_text(
            f'generation={generation}\n'
            f'branch=issue-{issue}\nagent_id={agent}\nacquired_at=1\nexpires_at={int(time.time()) + seconds}\nhead=0\n')

    def cargo_output(self, path=None, profile='debug'):
        path = path or self.target
        for name in ('.fingerprint/a', 'build/a/out', 'deps', 'examples', 'incremental'):
            (path / profile / name).mkdir(parents=True)
        (path / 'CACHEDIR.TAG').write_text(
            'Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n')
        (path / '.rustc_info.json').write_text('{}')
        (path / profile / '.cargo-lock').touch()
        (path / profile / 'deps/liba.rlib').write_text('object')
        (path / profile / 'build/a/out/build.log').write_text('build script output')
        (path / profile / 'app').write_bytes(b'\x7fELFapp')
        return path

    def tool(self, *args, cwd=None, **env):
        return subprocess.run([sys.executable, str(SCRIPT), *map(str, args)], cwd=cwd or self.task,
                              capture_output=True, text=True, env=dict(self.env, **env))

    def register(self, *args, session='one', **kwargs):
        result = self.tool('build-register', '--issue', 42, '--familiar', 'cody', '--session', session, *args, **kwargs)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def close(self, *args, issue=42, session='one', **kwargs):
        return self.tool('build-close', '--issue', issue, '--session', session, *args, **kwargs)

    def listed(self):
        result = self.tool('build-list')
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def snapshot(self, path=None):
        path = path or self.target
        return sorted((str(item.relative_to(path)), item.lstat().st_mode,
                       item.read_bytes() if item.is_file() and not item.is_symlink() else None)
                      for item in path.rglob('*'))

    def assert_refused(self, reason, *args, path=None, **kwargs):
        before = self.snapshot(path)
        result = self.close('--delete', *args, **kwargs)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(reason, result.stdout + result.stderr)
        self.assertEqual(self.snapshot(path), before)
        self.assertEqual(list((path or self.target).parent.glob('.*clearing*')), [])

    def module(self):
        spec = importlib.util.spec_from_file_location('task_builds', SCRIPT.with_name('task_builds.py'))
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    @contextlib.contextmanager
    def inside_task(self):
        previous = os.getcwd()
        os.chdir(self.task)
        try:
            with mock.patch.dict(os.environ, self.env, clear=True), contextlib.redirect_stdout(io.StringIO()) as output:
                yield output
        finally:
            os.chdir(previous)

    def close_in_process(self, module, *keep):
        args = argparse.Namespace(issue=42, session='one', path=None, keep=list(keep), discard_binaries=False, delete=True)
        return module.close(args, lambda issue: self.root / 'evidence')

    def test_dry_run_is_the_default_and_delete_clears_only_the_build_folder(self):
        record = self.register()
        self.assertEqual((record['familiar'], record['session'], record['issue'], record['path']),
                         ('cody', 'one', 42, str(self.target)))
        self.assertTrue(record['review_by'])
        self.cargo_output()
        (self.task / 'notes.log').write_text('evidence')
        before = self.snapshot()
        result = self.close()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(json.loads(result.stdout)['folders'][0]['result'], 'would clear')
        self.assertEqual(self.snapshot(), before)

        result = self.close('--delete')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(json.loads(result.stdout)['folders'][0]['result'], 'cleared')
        self.assertFalse(self.target.exists())
        self.assertEqual(sorted(path.name for path in self.task.iterdir()), ['.git', '.gitignore', 'notes.log', 'source.rs'])
        self.assertEqual(self.listed()['active'], [])
        self.register()  # The path can be used again.

    def test_unsafe_contents_are_reported_and_left_alone(self):
        outside = self.root / 'outside'
        outside.mkdir()
        (outside / 'precious').write_text('keep')
        cases = {
            'no Cargo CACHEDIR.TAG': lambda: (self.target / 'CACHEDIR.TAG').unlink(),
            'Git metadata': lambda: (self.target / 'debug/deps/.git').mkdir(),
            'Git metadata in debug/build/a/out': lambda: [
                (self.target / 'debug/build/a/out' / name).mkdir() for name in ('HEAD', 'objects', 'refs')],
            'outside Cargo\'s layout, such as: gate.log': lambda: (self.target / 'gate.log').write_text('log'),
            'such as: package/': lambda: [(self.target / 'package').mkdir(),
                                         (self.target / 'package/app.crate').write_bytes(b'package')],
            'such as: debug/notes': lambda: (self.target / 'debug/notes').write_text('text'),
            'such as: tmp/case/out.txt': lambda: [(self.target / 'tmp/case').mkdir(parents=True),
                                                  (self.target / 'tmp/case/out.txt').write_text('x')],
            'such as: tmp/x/.cargo-lock, tmp/x/deps/out.txt': lambda: [(self.target / 'tmp/x/deps').mkdir(parents=True),
                                                    (self.target / 'tmp/x/.cargo-lock').touch(),
                                                    (self.target / 'tmp/x/deps/out.txt').write_text('x')],
            'symlink leaves the folder': lambda: (self.target / 'debug/deps/link').symlink_to(outside),
            'special file': lambda: os.mkfifo(self.target / 'debug/deps/pipe'),
            'no Cargo lock': lambda: (self.target / 'debug/.cargo-lock').unlink(),
            'final binaries need': lambda: self.cargo_output(self.target, 'release'),
        }
        for reason, spoil in cases.items():
            with self.subTest(reason):
                shutil.rmtree(self.target, ignore_errors=True)
                self.register()
                self.cargo_output()
                if reason == 'final binaries need':
                    (self.target / 'debug/app').unlink()
                spoil()
                self.assert_refused(reason)
        self.assertEqual((outside / 'precious').read_text(), 'keep')

    def test_symlinked_folder_is_refused(self):
        self.register()
        real = self.cargo_output(self.root / 'real-target')
        self.target.symlink_to(real)
        self.assert_refused('symlink', path=real)
        self.assertTrue(self.target.is_symlink())

    def test_running_build_or_open_file_blocks_removal(self):
        self.register()
        self.cargo_output()
        with (self.target / 'debug/.cargo-lock').open('r+') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assert_refused('a Cargo build holds debug/.cargo-lock')
        for code, cwd in (('import sys; f = open("target/debug/deps/liba.rlib")', self.task),
                          ('import sys', self.target / 'debug')):
            with self.subTest(cwd=cwd):
                user = subprocess.Popen([sys.executable, '-c', code + '; print("up", flush=True); sys.stdin.read()'],
                                        cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
                try:
                    self.assertEqual(user.stdout.readline(), b'up\n')
                    self.assert_refused(f'in use by process {user.pid}')
                finally:
                    user.communicate()
        self.assertEqual(self.close('--delete').returncode, 0)

    def test_only_the_registering_session_with_a_live_claim_can_close(self):
        self.cargo_output()
        self.assert_refused('registered no build folder')
        self.register()
        self.assert_refused('registered no build folder', session='two')
        self.claim(issue=43)
        self.assert_refused('registered no build folder', issue=43)
        self.assert_refused('not the shared checkout', cwd=self.repo)
        self.claim(seconds=-1)
        self.assert_refused('expired')
        self.claim(agent='someone@else')
        self.assert_refused('claimed by another session')
        (self.claims / 'issue-42').unlink()
        self.assert_refused('no claim')

    def test_a_replaced_folder_is_not_ours(self):
        self.cargo_output()
        self.register()
        self.target.rename(self.root / 'moved')
        self.cargo_output()
        self.register()  # Registering again must not adopt the replacement.
        self.assert_refused('replaced after it was registered')

    def test_same_size_rewrite_after_copy_blocks_removal(self):
        self.register()
        self.cargo_output()
        log = self.target / 'gate.log'
        log.write_bytes(b'old')
        module = self.module()
        copy = module.keep_files

        def rewrite(root, names, destination):
            copy(root, names, destination)
            log.write_bytes(b'new')

        with self.inside_task() as output, mock.patch.object(module, 'keep_files', rewrite):
            self.assertEqual(self.close_in_process(module, 'gate.log'), 1)
        self.assertIn('copy of gate.log does not match', output.getvalue())
        self.assertEqual(log.read_bytes(), b'new')
        self.assertEqual(next((self.root / 'evidence').rglob('gate.log')).read_bytes(), b'old')
        self.assertEqual(list(self.task.glob('.target*')), [])
        self.assertEqual(len(self.listed()['active']), 1)

    def test_kept_files_are_copied_out_before_removal(self):
        self.register()
        self.cargo_output()
        self.cargo_output(profile='release')
        (self.target / 'gate.log').write_text('first failure')
        self.assert_refused('final binaries need', '--keep', 'gate.log')
        self.assert_refused('names no foreign file', '--keep', '../source.rs', '--discard-binaries')
        result = self.close('--delete', '--keep', 'gate.log', '--keep', 'release/app')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        kept = pathlib.Path(json.loads(result.stdout)['folders'][0]['kept_in'])
        self.assertEqual(kept.parent, self.root / '.local/share/opencoven/evidence/coven/42')
        self.assertEqual((kept / 'gate.log').read_text(), 'first failure')
        self.assertEqual((kept / 'release/app').read_bytes(), b'\x7fELFapp')
        self.assertFalse(self.target.exists())

    def test_custom_target_dir_outside_the_checkout_with_a_target_triple(self):
        custom = self.root / 'builds/one'
        custom.parent.mkdir()
        self.register('--path', custom)
        self.cargo_output(custom, 'aarch64-apple-darwin/debug')
        (custom / 'debug').mkdir()
        (custom / 'debug/.cargo-lock').touch()
        result = self.close('--delete')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(list(custom.parent.iterdir()), [])

    def test_unsafe_locations_cannot_be_registered(self):
        (self.root / 'evidence').mkdir()
        (self.root / 'link').symlink_to(self.task)
        (self.task / 'occupied').mkdir()
        cases = {
            self.root / '.coven/target': 'protected Coven state',
            self.root / 'cave/target': 'protected Coven state',
            self.root: 'protected Coven state',
            self.root / 'evidence/target': 'retained material',
            self.root / 'coven-7-evidence/target': 'retained material',
            self.task: 'contains the checkout',
            self.task / 'build': 'not ignored by Git',
            self.task / 'source.rs': 'tracked by Git',
            self.root / 'link': 'symlink',
            pathlib.Path('/target'): 'too close',
            pathlib.Path('/'): 'too close',
        }
        for path, reason in cases.items():
            with self.subTest(str(path)):
                result = self.tool('build-register', '--issue', 42, '--familiar', 'cody', '--session', 'one',
                                   '--path', path, COVEN_CAVE_HOME=str(self.root / 'cave'))
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(reason, result.stderr)
        self.target.mkdir()
        result = self.tool('build-register', '--issue', 42, '--familiar', 'cody', '--session', 'one')
        self.assertIn('Cargo did not create it', result.stderr)
        self.assertFalse((self.repo / '.git/task-builds').exists())

    def test_a_folder_directly_under_the_temporary_directory_is_accepted(self):
        module = self.module()
        with self.inside_task():
            module.check_location(module.normalize(f'/tmp/coven-{os.getpid()}-no-such-target'))
            with self.assertRaisesRegex(module.Held, 'too close'):
                module.check_location(pathlib.Path('/target'))

    def test_overlapping_registrations_are_refused(self):
        self.register()
        for path in (self.target, self.target / 'nested'):
            result = self.tool('build-register', '--issue', 42, '--familiar', 'nova', '--session', 'two', '--path', path)
            self.assertIn('overlaps a folder owned by issue-42', result.stderr)

    def test_abandoned_folders_are_listed_for_review_and_never_removed(self):
        self.cargo_output()
        self.assertEqual(self.listed()['unregistered'], [str(self.target)])
        self.register()
        data = self.listed()
        self.assertEqual((len(data['active']), data['review'], data['unregistered']), (1, [], []))
        self.claim(seconds=-1)
        self.assertEqual(self.listed()['review'][0]['reasons'], ['claim on issue-42 expired'])
        self.claim()
        record = next((self.repo / '.git/task-builds').glob('*.json'))
        record.write_text(json.dumps(dict(json.loads(record.read_text()), review_by='2020-01-01')))
        self.assertEqual(self.listed()['review'][0]['reasons'], ['review date 2020-01-01 reached'])
        custom = self.root / 'builds'
        self.register('--path', self.cargo_output(custom))
        self.target.rename(self.root / 'elsewhere')
        self.git('worktree', 'remove', str(self.task))
        result = self.tool('build-list', cwd=self.repo)
        reasons = {row['path']: row['reasons'] for row in json.loads(result.stdout)['review']}
        self.assertIn('its worktree is gone', reasons[str(custom)])
        self.assertTrue((custom / 'debug/deps/liba.rlib').exists())

    def test_folder_returns_if_something_opens_it_at_the_last_moment(self):
        self.register()
        self.cargo_output()
        before = self.snapshot()
        module = self.module()
        calls = []

        def second_check_fails(*roots):
            calls.append(roots)
            if len(calls) == 2:
                self.assertFalse(self.target.exists())
                raise module.Held('in use by process 1')

        with self.inside_task() as output, mock.patch.object(module, 'require_idle', second_check_fails):
            self.assertEqual(self.close_in_process(module), 1)
        self.assertIn('in use by process 1', output.getvalue())
        self.assertEqual(self.snapshot(), before)
        self.assertEqual(list(self.task.glob('.target*')), [])
        self.assertEqual(len(self.listed()['active']), 1)

    def test_incomplete_open_file_listing_blocks_removal(self):
        self.register()
        self.cargo_output()
        module = self.module()
        with self.inside_task() as output, mock.patch.object(module, 'open_paths', lambda: [(1, '/elsewhere')]):
            self.assertEqual(self.close_in_process(module), 1)
        self.assertIn('listing is incomplete', output.getvalue())
        self.assertTrue((self.target / 'debug/deps/liba.rlib').exists())

    def test_interrupted_removal_goes_to_review_and_is_not_resumed(self):
        self.register()
        self.cargo_output()
        module = self.module()
        with self.inside_task(), mock.patch.object(module.shutil, 'rmtree', side_effect=OSError('disk error')):
            self.assertEqual(self.close_in_process(module), 1)
        row = self.listed()['review'][0]
        self.assertIn('removal was interrupted', row['reasons'])
        remainder = pathlib.Path(row['remainder'])
        self.assertTrue((remainder / 'debug/deps/liba.rlib').exists())
        self.assertIn('earlier removal was interrupted', self.close('--delete').stdout)
        result = self.tool('build-register', '--issue', 42, '--familiar', 'cody', '--session', 'one')
        self.assertIn('overlaps a folder', result.stderr)
        self.assertTrue(remainder.exists())

    def release_fixture(self):
        module = self.module()
        with self.inside_task():
            proof = module.release_manifest(42, int(time.time()))
            path = module.records_dir() / (proof['generation'] + '.release')
            (self.claims / 'issue-42').unlink()
            module.publish_once(path, proof, lambda: None)

    def test_lost_claim_is_not_a_release(self):
        args = self.absent_args()
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 0)
        (self.claims / 'issue-42').unlink()
        result = self.tool('build-reconcile', *args, '--apply')
        self.assertIn('require matching explicit release receipt', result.stderr)
        self.assertEqual(len(self.listed()['review']), 1)

    def test_later_generation_invalidates_unused_release(self):
        args = self.absent_args()
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 0)
        self.release_fixture()
        self.claim()
        (self.claims / 'issue-42').unlink()
        result = self.tool('build-reconcile', *args, '--apply')
        self.assertIn('require matching explicit release receipt', result.stderr)

    def absent_args(self):
        self.cargo_output()
        self.register()
        self.target.rename(self.root / 'retained')
        row = json.loads(self.tool('build-report').stdout)['rows'][0]
        self.assertEqual(row['status'], 'absent')
        self.assertEqual(row['agent'], 'tester@task-42')
        self.assertIsNotNone(row['identity'])
        return ['--issue', '42', '--session', 'one', '--path', str(self.target), '--digest', row['digest']]

    def test_owner_handoff_absent_receipt_and_replay(self):
        args = self.absent_args()
        registry = self.repo / '.git/task-builds'
        before = self.snapshot(registry)
        self.assertEqual(self.tool('build-approve', *args).returncode, 0)
        self.assertEqual(before, self.snapshot(registry))
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 0)
        self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 1)
        self.release_fixture()
        approved = self.snapshot(registry)
        self.assertEqual(self.tool('build-reconcile', *args).returncode, 0)
        self.assertEqual(approved, self.snapshot(registry))
        self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 0)
        receipt = next(registry.glob('*.receipt'))
        transaction = json.loads(receipt.read_text())
        self.assertEqual(transaction['after'], dict(transaction['before'], state='cleared'))
        self.assertEqual(receipt.stat().st_mode & 0o777, 0o400)
        self.assertEqual(self.listed()['review'], [])
        snapshot = self.snapshot(registry)
        self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 1)
        self.assertEqual(snapshot, self.snapshot(registry))
        self.assertTrue((self.root / 'retained/debug/app').is_file())
        self.assertFalse(self.target.exists())
        self.claim()
        self.register()
        self.assertEqual(len(self.listed()['active']), 1)
        self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 1)

    def test_approval_bound_to_record_owner_and_release(self):
        args = self.absent_args()
        directory = self.repo / '.git/task-builds'
        before = self.snapshot(directory)
        for pos, value in [(1, '43'), (3, 'wrong'), (5, str(self.target).upper()), (7, 'f' * 64)]:
            invalid = args.copy()
            invalid[pos] = value
            self.assertEqual(self.tool('build-approve', *invalid, '--apply').returncode, 1)
        claim = self.claims / 'issue-42'
        claim.write_text(claim.read_text().replace('acquired_at=1', 'acquired_at=2'))
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 1)
        for owner, seconds in [('other', 600), ('tester@task-42', -1)]:
            self.claim(agent=owner, seconds=seconds)
            self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 1)
        (self.claims / 'issue-42').unlink()
        for action in ['build-approve', 'build-reconcile']:
            self.assertEqual(self.tool(action, *args, '--apply').returncode, 1)
        self.assertEqual(before, self.snapshot(directory))

    def test_unavailable_and_reused_storage_remains_protected(self):
        args = self.absent_args()
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 0)
        self.release_fixture()
        registry = self.repo / '.git/task-builds'
        before = self.snapshot(registry)
        for name in ['TARGET', '.target.clearing-a', 'target']:
            candidate = self.task / name
            candidate.mkdir()
            self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 1)
            self.assertTrue(candidate.is_dir())
            candidate.rmdir()
        self.target.symlink_to(self.root / 'retained')
        self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 1)
        self.assertTrue(self.target.is_symlink())
        self.target.unlink()
        self.task.rename(self.root / 'offline')
        self.assertEqual(self.tool('build-reconcile', *args, '--apply', cwd=self.repo).returncode, 1)
        self.task.mkdir()
        self.assertEqual(self.tool('build-reconcile', *args, '--apply', cwd=self.repo).returncode, 1)
        self.assertEqual(before, self.snapshot(registry))

    def test_report_pages_and_preflight(self):
        self.cargo_output()
        self.register()
        primary = self.repo / 'target'
        primary.mkdir()
        snapshot = self.snapshot()
        self.assertEqual(self.tool('build-preflight', '--issue', 42).returncode, 1)
        first = json.loads(self.tool('build-report', '--limit', 1).stdout)
        self.assertEqual(first['rows'][0]['status'], 'active')
        second = json.loads(self.tool('build-report', '--cursor', first['next']).stdout)
        self.assertEqual(second['rows'][0]['status'], 'unknown')
        self.assertEqual(second['rows'][0]['path'], str(primary))
        self.assertIsNone(second['next'])
        self.assertEqual(snapshot, self.snapshot())
        self.target.rename(self.root / 'held')
        self.cargo_output()
        self.assertEqual(self.tool('build-report', '--cursor', first['next']).returncode, 1)
        self.assertEqual(json.loads(self.tool('build-report').stdout)['rows'][0]['status'], 'replaced')
        self.claim(seconds=-1)
        self.assertEqual(self.tool('build-preflight', '--issue', 42).returncode, 1)

    def test_common_lock_and_interrupted_commit(self):
        args = self.absent_args()
        lock = self.repo / '.git/task-worktree-allocation.lock'
        lock.mkdir()
        for action in ['build-approve', 'build-reconcile']:
            result = self.tool(action, *args, '--apply')
            self.assertIn('allocation lock exists', result.stderr)
        self.assertIn('allocation lock exists', self.close('--delete').stderr)
        lock.rmdir()
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 0)
        self.release_fixture()
        module = self.module()
        request = argparse.Namespace(command='build-reconcile', issue=42, session='one',
                                     path=args[5], digest=args[7], apply=True)
        registry = self.repo / '.git/task-builds'
        before = self.snapshot(registry)
        with self.inside_task(), mock.patch.object(module.os, 'link', side_effect=OSError('interruption')):
            with self.assertRaises(OSError):
                module.reconcile(request)
        self.assertEqual(self.snapshot(registry), before)
        self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 0)

    def test_allocation_warns_without_changing_limits(self):
        self.register()
        result = self.tool('create', '--issue', 43, '--branch', 'fix/43', '--path', self.root / 'other')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('unresolved build records', result.stderr)
        state = json.loads(self.tool('check').stdout)
        self.assertEqual(state['counts']['task worktrees'], 2)
        self.assertEqual(state['limits']['local branches'], 36)


    def test_concurrent_registration_one_owner(self):
        self.cargo_output()
        commands = [[sys.executable, str(SCRIPT), 'build-register', '--issue', '42',
                     '--familiar', 'cody', '--session', session] for session in ('red', 'blue')]
        running = [subprocess.Popen(cmd, env=self.env, cwd=self.task, stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE) for cmd in commands]
        results = [proc.communicate() for proc in running]
        self.assertEqual(sorted(proc.returncode for proc in running), [0, 1], results)
        winner = next(json.loads(out) for out, _ in results if out)
        self.assertEqual([r['session'] for r in self.listed()['active']], [winner['session']])

    def test_release_races_and_expiry(self):
        args = self.absent_args()
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 0)
        ready = self.tool('build-preflight', '--issue', 42)
        self.assertEqual(ready.returncode, 0, ready.stderr)
        self.assertEqual(json.loads(ready.stdout)['approved'][0]['digest'], args[7])
        claim = self.claims / 'issue-42'
        self.release_fixture()
        module = self.module()
        request = argparse.Namespace(command='build-reconcile', issue=42, session='one',
                                     path=args[5], digest=args[7], apply=True)
        registry = self.repo / '.git/task-builds'
        before = self.snapshot(registry)
        publish = module.publish_once
        with self.inside_task():
            for item in [claim, self.claims / '@issue-42.takeover', self.target]:
                def intervene(destination, payload, recheck):
                    item.write_text('foreign')
                    publish(destination, payload, recheck)
                with mock.patch.object(module, 'publish_once', intervene), self.assertRaises(module.Held):
                    module.reconcile(request)
                self.assertEqual(item.read_text(), 'foreign')
                item.unlink()
            with mock.patch.object(module.time, 'time', return_value=time.time() + 3601):
                with self.assertRaisesRegex(module.Held, 'expired'):
                    module.reconcile(request)
        self.assertEqual(before, self.snapshot(registry))

    def test_committed_receipt_after_failed_directory_sync(self):
        args = self.absent_args()
        self.assertEqual(self.tool('build-approve', *args, '--apply').returncode, 0)
        self.release_fixture()
        module = self.module()
        request = argparse.Namespace(command='build-reconcile', issue=42, session='one',
                                     path=args[5], digest=args[7], apply=True)
        with self.inside_task(), mock.patch.object(module.os, 'fsync', side_effect=[None, OSError()]):
            with self.assertRaisesRegex(module.Held, 'committed'):
                module.reconcile(request)
        self.assertEqual(self.listed()['review'], [])
        receipt = next((self.repo / '.git/task-builds').glob('*.receipt'))
        receipt.chmod(0o600)
        receipt.write_text('{}')
        receipt.chmod(0o400)
        self.assertTrue(self.listed()['unreadable_records'])
        self.assertEqual(self.tool('build-reconcile', *args, '--apply').returncode, 1)

    def test_no_inferred_identity_or_foreign_writes(self):
        self.register()
        registry = self.repo / '.git/task-builds'
        foreign = self.register('--path', self.root / 'other', session='two')
        before = self.snapshot(registry)
        row = json.loads(self.tool('build-report', '--session', 'one').stdout)['rows'][0]
        self.assertIsNone(row['identity'])
        result = self.tool('build-approve', '--issue', 42, '--session', 'one', '--path',
                           self.target, '--digest', row['digest'], '--apply')
        self.assertIn('unverified registration', result.stderr)
        self.assertEqual(before, self.snapshot(registry))
        self.assertIn(foreign['path'], [r['path'] for r in self.listed()['active']])


class AllocationTests(GitFixture):

    def test_create_starts_at_origin_main_and_does_not_track_it(self):
        destination = self.root / 'task'
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(destination))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(destination.is_dir())
        self.assertEqual(self.git('rev-parse', 'fix/42'), self.git('rev-parse', 'origin/main'))
        self.assertEqual(subprocess.run(['git', '-C', str(destination), 'rev-parse', '@{upstream}'], capture_output=True).returncode, 128)

    def test_local_branch_cap_refuses_without_creating_any_artifact(self):
        for n in range(36):
            self.git('branch', f'held/{n}')
        destination = self.root / 'task'
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(destination))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('local branches: 37 > 36', result.stderr)
        self.assertFalse(destination.exists())
        self.assertNotIn('fix/42', self.git('branch', '--format=%(refname:short)'))

    def test_existing_allocator_lock_fails_closed(self):
        (self.repo / '.git' / 'task-worktree-allocation.lock').mkdir()
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(self.root / 'task'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('allocation lock', result.stderr)

    def test_existing_destination_is_preserved(self):
        destination = self.root / 'task'
        destination.mkdir()
        marker = destination / 'unique.txt'
        marker.write_text('preserve')
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(destination))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(marker.read_text(), 'preserve')
        self.assertNotIn('fix/42', self.git('branch', '--format=%(refname:short)'))

    # A tag that shares a branch's name makes Git abbreviate that branch to
    # `heads/<name>` and makes the bare name resolve to the tag, so canonical
    # refs must be matched and resolved by full name.

    def test_main_is_not_a_task_branch_when_a_tag_shares_its_name(self):
        self.git('tag', 'main')
        result = self.run_tool('inventory')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)['counts']['local branches'], 0)

    def test_main_tag_does_not_consume_the_last_local_slot(self):
        self.git('tag', 'main')
        for n in range(36):
            self.git('branch', f'held/{n}', 'refs/heads/main')
        result = self.run_tool('check')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.git('branch', 'held/next', 'refs/heads/main')
        result = self.run_tool('check')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('local branches: 37 > 36', result.stderr)

    def test_symbolic_origin_head_does_not_consume_the_last_remote_slot(self):
        self.git('symbolic-ref', 'refs/remotes/origin/HEAD', 'refs/remotes/origin/main')
        for n in range(48):
            self.git('update-ref', f'refs/remotes/origin/held/{n}', 'HEAD')
        result = self.run_tool('check')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.git('update-ref', 'refs/remotes/origin/held/next', 'HEAD')
        result = self.run_tool('check')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('origin branches: 49 > 48', result.stderr)

    def test_create_starts_at_the_origin_main_tracking_ref_not_a_same_named_tag(self):
        self.git('commit', '--allow-empty', '-m', 'not origin main')
        self.git('tag', 'origin/main')
        destination = self.root / 'task'
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(destination))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git('rev-parse', 'refs/heads/fix/42'),
                         self.git('rev-parse', 'refs/remotes/origin/main'))
        self.assertNotEqual(self.git('rev-parse', 'refs/heads/fix/42'),
                            self.git('rev-parse', 'refs/tags/origin/main'))

    def test_origin_cap_refuses_even_with_local_capacity(self):
        for n in range(49):
            self.git('update-ref', f'refs/remotes/origin/held/{n}', 'HEAD')
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(self.root / 'task'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('origin branches', result.stderr)
        self.assertNotIn('fix/42', self.git('branch', '--format=%(refname:short)'))

    def test_detached_worktrees_count_toward_cap(self):
        for n in range(23):
            self.git('worktree', 'add', '--detach', str(self.root / f'held-{n}'), 'HEAD')
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(self.root / 'task'))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.run_tool('check').returncode, 0)
        result = self.run_tool('create', '--issue', '43', '--branch', 'fix/43', '--path', str(self.root / 'extra'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('task worktrees: 25 > 24', result.stderr)
        self.assertFalse((self.root / 'extra').exists())
        self.assertNotIn('fix/43', self.git('branch', '--format=%(refname:short)'))

    def test_check_allows_exact_limit_but_creation_refuses_next_branch(self):
        for n in range(36):
            self.git('branch', f'held/{n}')
        result = self.run_tool('check')
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(self.root / 'task'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('local branches', result.stderr)

    def test_competing_allocations_cannot_consume_one_remaining_slot_twice(self):
        for n in range(35):
            self.git('branch', f'held/{n}')
        processes = [subprocess.Popen(
            ['python3', str(SCRIPT), 'create', '--issue', str(42 + n), '--branch', f'fix/{42 + n}', '--path', str(self.root / f'task-{n}')],
            cwd=self.repo, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) for n in range(2)]
        results = [(p.communicate(), p.returncode) for p in processes]
        self.assertEqual(sum(status == 0 for _, status in results), 1, results)
        self.assertEqual(sum((self.root / f'task-{n}').exists() for n in range(2)), 1)
        self.assertEqual(len(self.git('branch', '--format=%(refname:short)').splitlines()), 37)

    def stray(self, count=1):
        for n in range(count):
            self.git('update-ref', f'refs/remotes/pr/{n + 1}', 'HEAD')

    def counts(self):
        result = self.run_tool('inventory')
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_inventory_reports_stray_remote_refs_without_refusing(self):
        self.stray(3)
        report = self.counts()
        self.assertEqual(report['counts']['stray remote refs'], 3)
        self.assertEqual(report['limits'], {'task worktrees': 24, 'local branches': 36, 'origin branches': 48, 'stray remote refs': 0})

    def test_clean_checkout_has_no_stray_remote_refs_and_passes_check(self):
        self.assertEqual(self.counts()['counts']['stray remote refs'], 0)
        result = self.run_tool('check')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_check_refuses_a_single_stray_remote_ref(self):
        self.stray()
        result = self.run_tool('check')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('stray remote refs: 1 > 0', result.stderr)
        self.assertIn('worktree-lifecycle.md', result.stderr)

    def test_stray_remote_ref_refuses_creation_without_any_artifact(self):
        self.stray()
        destination = self.root / 'task'
        refs = self.git('for-each-ref')
        worktrees = self.git('worktree', 'list', '--porcelain')
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(destination))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('stray remote refs: 1 > 0', result.stderr)
        self.assertFalse(os.path.lexists(destination))
        self.assertEqual(self.git('for-each-ref'), refs)
        self.assertEqual(self.git('worktree', 'list', '--porcelain'), worktrees)
        self.assertFalse((self.repo / '.git' / 'task-worktree-allocation.lock').exists())

    def test_configured_remotes_are_not_stray_and_origin_is_counted_once(self):
        self.git('remote', 'add', 'origin', str(self.root / 'origin.git'))
        self.git('remote', 'add', 'upstream', str(self.root / 'upstream.git'))
        self.git('remote', 'add', 'team/fork', str(self.root / 'fork.git'))
        self.git('update-ref', 'refs/remotes/origin/HEAD', 'HEAD')
        self.git('update-ref', 'refs/remotes/origin/held/1', 'HEAD')
        self.git('update-ref', 'refs/remotes/upstream/main', 'HEAD')
        self.git('update-ref', 'refs/remotes/upstream/held/1', 'HEAD')
        self.git('update-ref', 'refs/remotes/team/fork/main', 'HEAD')
        counts = self.counts()['counts']
        self.assertEqual(counts['stray remote refs'], 0)
        self.assertEqual(counts['origin branches'], 1)
        result = self.run_tool('create', '--issue', '42', '--branch', 'fix/42', '--path', str(self.root / 'task'))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_origin_refs_are_never_stray_without_a_configured_origin(self):
        self.git('update-ref', 'refs/remotes/origin/held/1', 'HEAD')
        counts = self.counts()['counts']
        self.assertEqual(counts['stray remote refs'], 0)
        self.assertEqual(counts['origin branches'], 1)

    def test_namespace_sharing_only_a_remote_name_prefix_is_stray(self):
        self.git('remote', 'add', 'upstream', str(self.root / 'upstream.git'))
        self.git('remote', 'add', 'team/fork', str(self.root / 'fork.git'))
        self.git('update-ref', 'refs/remotes/upstream-old/main', 'HEAD')
        self.git('update-ref', 'refs/remotes/origin-pr/7', 'HEAD')
        self.git('update-ref', 'refs/remotes/team/other/main', 'HEAD')
        self.assertEqual(self.counts()['counts']['stray remote refs'], 3)

    def test_remote_settings_without_a_url_do_not_adopt_a_namespace(self):
        self.stray()
        self.git('config', 'remote.pr.prune', 'true')
        self.assertEqual(self.counts()['counts']['stray remote refs'], 1)
        self.git('config', 'remote.pr.url', str(self.root / 'pr.git'))
        self.assertEqual(self.counts()['counts']['stray remote refs'], 0)

    def test_stray_symbolic_head_is_counted_with_its_target(self):
        self.git('update-ref', 'refs/remotes/old/main', 'HEAD')
        self.git('symbolic-ref', 'refs/remotes/old/HEAD', 'refs/remotes/old/main')
        self.assertEqual(self.counts()['counts']['stray remote refs'], 2)

    def test_removing_a_remote_configuration_exposes_leftover_refs(self):
        self.git('remote', 'add', 'upstream', str(self.root / 'upstream.git'))
        self.git('update-ref', 'refs/remotes/upstream/main', 'HEAD')
        self.assertEqual(self.counts()['counts']['stray remote refs'], 0)
        self.git('config', '--remove-section', 'remote.upstream')
        self.assertEqual(self.counts()['counts']['stray remote refs'], 1)


class PublicationTests(GitFixture):
    def setUp(self):
        super().setUp()
        self.remote = self.root / 'remote.git'
        subprocess.run(['git', 'init', '--bare', '-b', 'main', str(self.remote)], check=True, capture_output=True)
        self.git('remote', 'add', 'origin', str(self.remote))
        self.git('push', 'origin', 'main')
        self.git('checkout', '-b', 'fix/42')
        self.git('commit', '--allow-empty', '-m', 'task')

    def fill_remote(self, count):
        for n in range(count):
            subprocess.run(['git', '--git-dir', str(self.remote), 'update-ref', f'refs/heads/held/{n}', self.git('rev-parse', 'main')], check=True)

    def remote_heads(self):
        return self.git('ls-remote', '--heads', 'origin')

    def exception_environment(self, state='open'):
        tools = self.root / 'tools'
        tools.mkdir()
        gh = tools / 'gh'
        gh.write_text('''#!/usr/bin/env python3
import json, os, pathlib, sys
if 'POST' in sys.argv:
    pathlib.Path(os.environ['EXCEPTION_LOG']).write_text(sys.stdin.read())
    print('{"id":1}')
else:
    print(json.dumps({'state':os.environ['EXCEPTION_STATE']}))
''')
        gh.chmod(0o755)
        return dict(os.environ, PATH=str(tools) + os.pathsep + os.environ['PATH'],
                    EXCEPTION_LOG=str(self.root / 'exception.json'), EXCEPTION_STATE=state)

    def test_recovery_refuses_moved_head_or_switched_branch_under_lock(self):
        args = ('publish', '--issue', '42', '--expected-head', self.git('rev-parse', 'HEAD'),
                '--expected-branch', 'fix/42')
        before = self.remote_heads()
        self.git('checkout', '-b', 'fix/other')
        self.assertIn('branch changed', self.run_tool(*args).stderr)
        self.git('checkout', 'fix/42')
        self.git('commit', '--allow-empty', '-m', 'changed')
        self.assertIn('HEAD changed', self.run_tool(*args).stderr)
        self.assertEqual(before, self.remote_heads())
        self.assertEqual(self.run_tool(*args[:4], self.git('rev-parse', 'HEAD'), *args[5:]).returncode, 0)

    def test_publish_new_task_binds_the_exact_head(self):
        result = self.run_tool('publish', '--issue', '42')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(self.git('rev-parse', 'HEAD') + '\trefs/heads/fix/42', self.remote_heads())

    def test_live_remote_limit_refuses_even_with_stale_tracking_refs(self):
        self.fill_remote(48)
        result = self.run_tool('publish', '--issue', '42')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('origin branches', result.stderr)
        self.assertNotIn('refs/heads/fix/42', self.remote_heads())

    def test_existing_remote_task_can_continue_above_the_limit(self):
        self.fill_remote(48)
        self.git('push', 'origin', 'fix/42')
        self.git('commit', '--allow-empty', '-m', 'update')
        result = self.run_tool('publish', '--issue', '42')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(self.git('rev-parse', 'HEAD') + '\trefs/heads/fix/42', self.remote_heads())

    def test_main_is_never_published(self):
        self.git('checkout', 'main')
        result = self.run_tool('publish', '--issue', '42')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('main', result.stderr)

    def test_stray_remote_refs_do_not_block_publication_of_existing_work(self):
        self.git('update-ref', 'refs/remotes/pr/1', 'HEAD')
        result = self.run_tool('publish', '--issue', '42')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(self.git('rev-parse', 'HEAD') + '\trefs/heads/fix/42', self.remote_heads())

    def test_budget_exception_is_recorded_before_publication(self):
        self.fill_remote(48)
        env = self.exception_environment()
        result = self.run_tool('publish', '--issue', '42', '--exception-issue', '1626', '--reason', 'Finish the policy PR.\nRetire delivered refs after CI.', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads((self.root / 'exception.json').read_text())
        self.assertIn(self.git('rev-parse', 'HEAD'), payload['body'])
        self.assertIn('48', payload['body'])
        self.assertTrue(all('\n' not in paragraph for paragraph in payload['body'].strip().split('\n\n')))
        self.assertIn('refs/heads/fix/42', self.remote_heads())

    def test_closed_exception_issue_cannot_authorize_new_growth(self):
        self.fill_remote(48)
        result = self.run_tool('publish', '--issue', '42', '--exception-issue', '1626', '--reason', 'Deliver policy', env=self.exception_environment('closed'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('open exception issue', result.stderr)
        self.assertFalse((self.root / 'exception.json').exists())
        self.assertNotIn('refs/heads/fix/42', self.remote_heads())

    def test_non_fast_forward_update_is_not_forced(self):
        self.git('push', 'origin', 'fix/42')
        original = self.git('rev-parse', 'HEAD')
        self.git('reset', '--hard', 'main')
        self.git('commit', '--allow-empty', '-m', 'different history')
        result = self.run_tool('publish', '--issue', '42')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(original + '\trefs/heads/fix/42', self.remote_heads())

    def test_competing_publications_share_the_last_remote_slot(self):
        self.fill_remote(47)
        second = self.root / 'second-task'
        self.git('worktree', 'add', '-b', 'fix/43', str(second), 'main')
        processes = [subprocess.Popen(
            ['python3', str(SCRIPT), 'publish', '--issue', str(issue)], cwd=directory,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) for issue, directory in [(42, self.repo), (43, second)]]
        results = [(p.communicate(), p.returncode) for p in processes]
        self.assertEqual(sum(status == 0 for _, status in results), 1, results)
        self.assertEqual(len(self.remote_heads().splitlines()) - 1, 48)

    def alternate_push_remote(self):
        remote = self.root / 'push.git'
        subprocess.run(['git', 'init', '--bare', '-b', 'main', str(remote)], check=True, capture_output=True)
        self.git('push', str(remote), 'main')
        self.git('remote', 'set-url', '--push', 'origin', str(remote))
        return remote

    def test_counts_the_effective_push_destination(self):
        remote = self.alternate_push_remote()
        for n in range(48):
            subprocess.run(['git', '--git-dir', str(remote), 'update-ref', f'refs/heads/held/{n}', self.git('rev-parse', 'main')], check=True)
        result = self.run_tool('publish', '--issue', '42')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('origin branches', result.stderr)
        self.assertNotIn('refs/heads/fix/42', self.git('ls-remote', '--heads', str(remote)))

    def test_single_distinct_push_destination_can_publish_with_capacity(self):
        remote = self.alternate_push_remote()
        result = self.run_tool('publish', '--issue', '42')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(self.git('rev-parse', 'HEAD') + '\trefs/heads/fix/42', self.git('ls-remote', '--heads', str(remote)))
        self.assertNotIn('refs/heads/fix/42', self.remote_heads())

    def test_multiple_push_destinations_are_refused(self):
        remote = self.alternate_push_remote()
        self.git('config', '--add', 'remote.origin.pushurl', str(self.remote))
        result = self.run_tool('publish', '--issue', '42')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('one push destination', result.stderr)
        self.assertNotIn('refs/heads/fix/42', self.remote_heads())
        self.assertNotIn('refs/heads/fix/42', self.git('ls-remote', '--heads', str(remote)))


if __name__ == '__main__':
    unittest.main()

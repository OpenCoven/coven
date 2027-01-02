#!/usr/bin/env python3
"""Bound cooperative task allocation; never delete existing work to meet a cap.

Only build-close --delete removes anything: the calling task's own Cargo output.
"""
import argparse
from contextlib import contextmanager, nullcontext
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys

sys.dont_write_bytecode = True  # Read-only commands must not populate scripts/__pycache__.

LIMITS = {'task worktrees': 24, 'local branches': 36, 'origin branches': 48, 'stray remote refs': 0}


def git(*args):
    return subprocess.check_output(['git', *args], text=True).strip()


def inventory():
    worktrees = git('worktree', 'list', '--porcelain').split('\n\n')
    # Full names throughout: a tag named like a branch makes Git abbreviate
    # refs/heads/main to `heads/main`, and refs/remotes/origin/HEAD is always
    # abbreviated to `origin`, so short names miscount the canonical refs.
    local = git('for-each-ref', '--format=%(refname)', 'refs/heads').splitlines()
    # Remote names may contain slashes, so match whole namespace prefixes. A
    # tracking ref outside origin and every configured remote has no owner
    # that a fetch --prune would ever reconcile.
    # A remote is configured only when it has a URL; a lone setting such as
    # remote.<name>.prune must not adopt a namespace. No match exits 1.
    urls = subprocess.run(['git', 'config', '--name-only', '--get-regexp', r'^remote\..+\.url$'],
                          capture_output=True, text=True).stdout.splitlines()
    owned = tuple(f'refs/remotes/{name}/' for name in {'origin', *(key[len('remote.'):-len('.url')] for key in urls)})
    tracking = git('for-each-ref', '--format=%(refname)', 'refs/remotes').splitlines()
    return {
        'task worktrees': max(0, len(worktrees) - 1),
        'local branches': len([ref for ref in local if ref != 'refs/heads/main']),
        'origin branches': len([ref for ref in tracking if ref.startswith('refs/remotes/origin/')
                                and ref not in ('refs/remotes/origin/main', 'refs/remotes/origin/HEAD')]),
        'stray remote refs': len([ref for ref in tracking if not ref.startswith(owned)]),
    }


def check(counts, creating=False):
    # A create consumes one task worktree and local branch, not a remote branch.
    projected = dict(counts)
    if creating:
        for key in ('task worktrees', 'local branches'):
            projected[key] += 1
    failures = [f'{key}: {projected[key]} > {limit}' for key, limit in LIMITS.items() if projected[key] > limit]
    if failures:
        message = 'allocation budget exceeded; prune verified-safe owned work first: ' + '; '.join(failures)
        if projected['stray remote refs']:
            message += ('; stray remote refs are tracking refs outside origin and configured remotes: '
                        'preserve unrecoverable heads, then remove them as docs/development/worktree-lifecycle.md describes')
        raise ValueError(message)


@contextmanager
def allocation_lock(issue):
    common = Path(git('rev-parse', '--path-format=absolute', '--git-common-dir'))
    lock = common / 'task-worktree-allocation.lock'
    try:
        lock.mkdir()
    except FileExistsError:
        raise ValueError('allocation lock exists; inspect its owner before recovering a stale lock') from None
    try:
        (lock / 'owner.json').write_text(json.dumps({'pid': os.getpid(), 'issue': issue}))
        yield
    finally:
        (lock / 'owner.json').unlink(missing_ok=True)
        lock.rmdir()


def create(args):
    with allocation_lock(args.issue):
        destination = Path(args.path).absolute()
        if os.path.lexists(destination):
            raise ValueError('destination already exists; preserve it and inspect ownership')
        subprocess.run(['git', 'check-ref-format', '--branch', args.branch], check=True, stdout=subprocess.DEVNULL)
        # The full tracking ref: a bare `origin/main` would resolve to a tag of
        # that name first.
        start = 'refs/remotes/origin/main'
        subprocess.run(['git', 'rev-parse', '--verify', start + '^{commit}'], check=True, stdout=subprocess.DEVNULL)
        check(inventory(), creating=True)
        import task_builds
        task_builds.warn_unresolved()
        subprocess.run(['git', 'worktree', 'add', '--no-track', '-b', args.branch, str(destination), start], check=True)
        print(f'Retain evidence only under {EVIDENCE / str(args.issue)}. Use temporary storage for builds.')
        print(f'Created issue-{args.issue} task worktree. Enter it, then run: coven claim acquire issue-{args.issue}')
        print('Use build-register before building. Run build-close and build-preflight before releasing the claim.')


def record_publication_exception(args, branch, head, count):
    if not args.exception_issue or args.exception_issue <= 0 or not args.reason or not args.reason.strip():
        raise ValueError('origin branches budget exceeded; prune first or provide an open exception issue and reason')
    endpoint = f'repos/OpenCoven/coven/issues/{args.exception_issue}'
    issue = json.loads(subprocess.check_output(['gh', 'api', endpoint], text=True))
    if issue.get('state') != 'open':
        raise ValueError('publication requires an open exception issue')
    reason = ' '.join(args.reason.split())
    body = (f'Publication budget exception for #{args.issue}: new branch `{branch}` at `{head}`. '
            f'Live origin task branches: {count}; limit: {LIMITS["origin branches"]}; projected: {count + 1}.\n\n'
            f'Reason: {reason}\n\n'
            'This records one requested publication, not a limit change or completed push. '
            'Retire the delivered branch after protected delivery and record retained cleanup blockers on this issue.')
    comment = json.loads(subprocess.check_output(
        ['gh', 'api', '--method', 'POST', endpoint + '/comments', '--input', '-'],
        input=json.dumps({'body': body}), text=True,
    ))
    if type(comment.get('id')) is not int or comment['id'] <= 0:
        raise ValueError('publication exception was not recorded')
    print(f'Recorded budget exception on OpenCoven/coven#{args.exception_issue}, comment {comment["id"]}')


def publish(args):
    with allocation_lock(args.issue):
        branch = git('branch', '--show-current')
        if not branch or branch == 'main':
            raise ValueError('publish requires a checked-out task branch; main and detached HEAD are refused')
        head = git('rev-parse', 'HEAD')
        if args.expected_branch is not None and args.expected_branch != branch:
            raise ValueError('task branch changed since verification; rerun preflight')
        if args.expected_head is not None and args.expected_head != head:
            raise ValueError('HEAD changed since verification; verify the new commit before publication')
        # Count the actual push destination, which may differ from the fetch
        # URL. Multiple destinations cannot share one observed budget.
        destinations = git('remote', 'get-url', '--push', '--all', 'origin').splitlines()
        if len(destinations) != 1:
            raise ValueError('publication requires exactly one push destination for origin')
        destination = destinations[0]
        heads = dict(line.split('\t', 1)[::-1] for line in git('ls-remote', '--heads', destination).splitlines())
        count = sum(ref != 'refs/heads/main' for ref in heads)
        ref = 'refs/heads/' + branch
        new = ref not in heads
        if new and count + 1 > LIMITS['origin branches']:
            record_publication_exception(args, branch, head, count)
        command = ['git', 'push']
        if new:
            # Empty expectation permits creation only, never replacing a ref
            # that appeared after the live read. Updates remain fast-forward.
            command.append(f'--force-with-lease={ref}:')
        # Bind both the observed destination and source even if external Git
        # configuration or branch state changes after this snapshot.
        subprocess.run(command + [destination, f'{head}:{ref}'], check=True)
        print(f'Push accepted for {branch} at {head}; verify hosted CI and protected delivery separately.')


EVIDENCE = Path.home() / '.local/share/opencoven/evidence/coven'
ISSUE_BYTES = 25 * 1024**2
TOTAL_BYTES = 500 * 1024**2


def evidence_path(issue):
    if issue <= 0:
        raise ValueError('issue must be a positive GitHub issue number')
    directory = EVIDENCE / str(issue)
    for path in (EVIDENCE, directory):
        if path.is_symlink():
            raise ValueError(f'refusing evidence symlink: {path}')
        path.mkdir(mode=0o700, parents=True, exist_ok=True)
        if path.stat().st_mode & 0o077:
            raise ValueError(f'evidence directory must be private: {path}')
    return directory


def retention_status(number):
    try:
        record = json.loads(subprocess.check_output(
            ['gh', 'api', f'repos/OpenCoven/coven/issues/{number}'], timeout=20))
        if record['number'] != int(number) or 'pull_request' in record:
            return 'hold: unexpected issue'
        if record['state'] != 'closed' or record['state_reason'] != 'completed':
            return 'hold: incomplete'
        closed = datetime.fromisoformat(record['closed_at'].replace('Z', '+00:00'))
        if datetime.now(timezone.utc) - closed >= timedelta(days=30):
            return 'review'
        return 'hold: recently closed'
    except (OSError, subprocess.SubprocessError, KeyError, TypeError, ValueError, AttributeError):
        return 'hold: unavailable'


def evidence_inventory(review=False):
    # Never follow links or infer deletion authority from age or size.
    common = Path(git('rev-parse', '--path-format=absolute', '--git-common-dir'))
    siblings = sorted(p.name for p in common.parent.parent.iterdir()
                      if re.fullmatch(r'coven-[0-9]+-evidence', p.name))
    if EVIDENCE.is_symlink():
        raise ValueError('refusing evidence root symlink')
    entries = {}
    total = 0
    for path in sorted(EVIDENCE.iterdir()) if EVIDENCE.exists() else []:
        size = 0
        links = 0
        pending = [path]
        while pending:
            item = pending.pop()
            info = item.lstat()
            if stat.S_ISDIR(info.st_mode):
                pending.extend(item.iterdir())
            elif stat.S_ISREG(info.st_mode):
                size += info.st_size
            else:
                links += 1
        total += size
        row = {'bytes': size, 'over_budget': size > ISSUE_BYTES, 'skipped_special': links}
        if review:
            eligible = not links and path.is_dir() and re.fullmatch(r'[1-9][0-9]*', path.name)
            row['disposition'] = retention_status(path.name) if eligible else 'hold: inspect manually'
        entries[path.name] = row
    return {'legacy_siblings': siblings, 'entries': entries, 'bytes': total,
            'over_budget': total > TOTAL_BYTES, 'issue_limit': ISSUE_BYTES, 'total_limit': TOTAL_BYTES}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('inventory')
    commands.add_parser('evidence-path').add_argument('--issue', type=int, required=True)
    commands.add_parser('evidence-prune').add_argument('--dry-run', action='store_true', required=True)
    commands.add_parser('check')
    allocation = commands.add_parser('create')
    allocation.add_argument('--issue', type=int, required=True)
    allocation.add_argument('--branch', required=True)
    allocation.add_argument('--path', required=True)
    publication = commands.add_parser('publish')
    publication.add_argument('--issue', type=int, required=True)
    publication.add_argument('--expected-head', help='refuse unless HEAD still matches this full verified SHA')
    publication.add_argument('--expected-branch', help='refuse unless still on this task branch')
    publication.add_argument('--exception-issue', type=int)
    publication.add_argument('--reason')
    registration = commands.add_parser('build-register', help='record who owns a Cargo build folder')
    registration.add_argument('--familiar', required=True)
    registration.add_argument('--path', help='build folder, such as a CARGO_TARGET_DIR (default: this worktree\'s target)')
    registration.add_argument('--review-by', metavar='YYYY-MM-DD', help='default: 14 days from now')
    commands.add_parser('build-list', help='show owned, review and unregistered build folders; changes nothing')
    report = commands.add_parser('build-report', help='page through build ownership and observed identity')
    report.add_argument('--limit', type=int, default=25)
    report.add_argument('--cursor')
    report.add_argument('--issue', type=int)
    report.add_argument('--session')
    preflight = commands.add_parser('build-preflight', help='check this worktree before releasing its claim')
    preflight.add_argument('--issue', type=int, required=True)
    for name in ('build-approve', 'build-reconcile'):
        action = commands.add_parser(name, help='absent registration metadata only, dry run by default')
        action.add_argument('--issue', type=int, required=True)
        action.add_argument('--session', required=True)
        action.add_argument('--path', required=True)
        action.add_argument('--digest', required=True)
        action.add_argument('--apply', action='store_true')
    closing = commands.add_parser('build-close', help='check this task\'s own build folders; a dry run without --delete')
    closing.add_argument('--path', help='only this registered folder')
    closing.add_argument('--keep', action='append', default=[], metavar='FILE',
                         help='copy this file, relative to the folder, to the issue evidence first')
    closing.add_argument('--discard-binaries', action='store_true', help='final non-debug binaries need not be kept')
    closing.add_argument('--delete', action='store_true', help='remove each folder that passes every check')
    for owned in (registration, closing):
        owned.add_argument('--issue', type=int, required=True)
        owned.add_argument('--session', required=True)
    args = parser.parse_args()
    try:
        if args.command == 'evidence-path':
            print(evidence_path(args.issue))
        elif args.command == 'evidence-prune':
            print(json.dumps(evidence_inventory(review=True), indent=2))
        elif args.command.startswith('build-'):
            import task_builds
            try:
                writing = (args.command == 'build-register' or getattr(args, 'delete', False)
                           or getattr(args, 'apply', False))
                with allocation_lock(args.issue) if writing else nullcontext():
                    if args.command == 'build-register':
                        task_builds.register(args)
                    elif args.command == 'build-close':
                        return task_builds.close(args, evidence_path)
                    elif args.command == 'build-report':
                        print(json.dumps(task_builds.report(args), indent=2))
                    elif args.command == 'build-preflight':
                        return task_builds.preflight(args.issue)
                    elif args.command in ('build-approve', 'build-reconcile'):
                        print(json.dumps(task_builds.reconcile(args), indent=2))
                    else:
                        print(json.dumps(task_builds.listing(), indent=2))
            except task_builds.Held as reason:
                raise ValueError(str(reason)) from None
        elif args.command in ('create', 'publish'):
            if args.issue <= 0:
                raise ValueError('issue must be a positive GitHub issue number')
            if args.command == 'create':
                create(args)
            else:
                publish(args)
        else:
            counts = inventory()
            report = {'counts': counts, 'limits': LIMITS}
            if args.command == 'inventory':
                report['evidence'] = evidence_inventory()
            print(json.dumps(report, indent=2))
            if args.command == 'check':
                check(counts)
    except (ValueError, subprocess.CalledProcessError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())

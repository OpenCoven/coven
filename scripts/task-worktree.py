#!/usr/bin/env python3
"""Bound cooperative task allocation; never delete existing work to meet a cap."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import sys

LIMITS = {'task worktrees': 16, 'local branches': 36, 'origin branches': 48, 'stray remote refs': 0}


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
        subprocess.run(['git', 'worktree', 'add', '--no-track', '-b', args.branch, str(destination), start], check=True)
        print(f'Created issue-{args.issue} task worktree. Enter it, then run: coven claim acquire issue-{args.issue}')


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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('inventory')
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
    args = parser.parse_args()
    try:
        if args.command in ('create', 'publish'):
            if args.issue <= 0:
                raise ValueError('issue must be a positive GitHub issue number')
            if args.command == 'create':
                create(args)
            else:
                publish(args)
        else:
            counts = inventory()
            print(json.dumps({'counts': counts, 'limits': LIMITS}, indent=2))
            if args.command == 'check':
                check(counts)
    except (ValueError, subprocess.CalledProcessError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())

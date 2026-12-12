#!/usr/bin/env python3
"""Cancel CI runs whose merge group no longer exists.

The merge queue deletes a group's `gh-readonly-queue/...` branch when it
removes or rebuilds the entry, but the group's CI run keeps its runners until
it finishes (#1924). This cancels those runs and nothing else.

A run is cancelled only when it is an unfinished `merge_group` run of the CI
workflow, it is not the run doing the cleanup, and its queue branch is either
gone (HTTP 404) or now points at a different commit. Any other answer, such as
a permission error or a server error, leaves the run alone.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Callable

QUEUE_BRANCH_PREFIX = 'gh-readonly-queue/'
UNFINISHED_STATUSES = ('queued', 'in_progress', 'waiting', 'pending', 'requested')
WORKFLOW_FILE = 'ci.yml'
MAX_PAGES = 10

Request = Callable[[str, str], tuple[int, object]]


def unfinished_merge_group_runs(request: Request, repository: str) -> list[dict]:
    runs: dict[int, dict] = {}
    for status in UNFINISHED_STATUSES:
        for page in range(1, MAX_PAGES + 1):
            code, body = request(
                'GET',
                f'/repos/{repository}/actions/workflows/{WORKFLOW_FILE}/runs'
                f'?event=merge_group&status={status}&per_page=100&page={page}',
            )
            if code != 200 or not isinstance(body, dict):
                raise RuntimeError(f'listing {status} merge-group runs returned HTTP {code}')
            batch = body.get('workflow_runs') or []
            for run in batch:
                runs[run['id']] = run
            if len(batch) < 100:
                break
    return list(runs.values())


def group_state(request: Request, repository: str, run: dict) -> str:
    """Return 'live', 'dissolved' or 'unknown' for the run's merge group."""
    branch = run.get('head_branch') or ''
    if run.get('event') != 'merge_group' or not branch.startswith(QUEUE_BRANCH_PREFIX):
        return 'unknown'
    code, body = request('GET', f'/repos/{repository}/git/ref/heads/{urllib.parse.quote(branch)}')
    if code == 404:
        return 'dissolved'
    if code != 200 or not isinstance(body, dict):
        return 'unknown'
    # The API answers a prefix match with a list; only an exact ref is evidence.
    if body.get('ref') != f'refs/heads/{branch}':
        return 'unknown'
    sha = (body.get('object') or {}).get('sha')
    if not sha or not run.get('head_sha'):
        return 'unknown'
    return 'live' if sha == run['head_sha'] else 'dissolved'


def cancel_dissolved(request: Request, repository: str, current_run: int, dry_run: bool = False) -> dict[str, list[int]]:
    result: dict[str, list[int]] = {'cancelled': [], 'live': [], 'unknown': [], 'failed': []}
    for run in sorted(unfinished_merge_group_runs(request, repository), key=lambda item: item['id']):
        if run['id'] == current_run:
            continue
        state = group_state(request, repository, run)
        if state != 'dissolved':
            result[state].append(run['id'])
            continue
        if dry_run:
            result['cancelled'].append(run['id'])
            continue
        code, _ = request('POST', f'/repos/{repository}/actions/runs/{run["id"]}/cancel')
        # 409: the run finished between the listing and the cancel.
        result['cancelled' if code in (202, 409) else 'failed'].append(run['id'])
    return result


def github_request(token: str, api_url: str) -> Request:
    def request(method: str, path: str) -> tuple[int, object]:
        req = urllib.request.Request(
            api_url.rstrip('/') + path,
            method=method,
            headers={
                'Accept': 'application/vnd.github+json',
                'Authorization': f'Bearer {token}',
                'X-GitHub-Api-Version': '2022-11-28',
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as response:
                raw = response.read()
                return response.status, json.loads(raw) if raw else None
        except urllib.error.HTTPError as error:
            return error.code, None
    return request


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--repository', required=True)
    parser.add_argument('--current-run', required=True, type=int)
    parser.add_argument('--dry-run', action='store_true')
    args = parser.parse_args()
    token = os.environ.get('GITHUB_TOKEN')
    if not token:
        print('GITHUB_TOKEN is not set', file=sys.stderr)
        return 2
    request = github_request(token, os.environ.get('GITHUB_API_URL', 'https://api.github.com'))
    result = cancel_dissolved(request, args.repository, args.current_run, args.dry_run)
    verb = 'would cancel' if args.dry_run else 'cancelled'
    print(f'{verb}: {result["cancelled"]}')
    print(f'live, left running: {result["live"]}')
    print(f'state unknown, left running: {result["unknown"]}')
    if result['failed']:
        print(f'cancel refused: {result["failed"]}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())

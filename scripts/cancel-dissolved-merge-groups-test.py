#!/usr/bin/env python3
from __future__ import annotations

import importlib.util
import pathlib
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parent / 'cancel-dissolved-merge-groups.py'
spec = importlib.util.spec_from_file_location('cancel_dissolved_merge_groups', SCRIPT)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

REPO = 'OpenCoven/coven'
LIVE = 'gh-readonly-queue/main/pr-1-aaaa'
GONE = 'gh-readonly-queue/main/pr-2-aaaa'
REBUILT = 'gh-readonly-queue/main/pr-3-aaaa'


def run(run_id: int, branch: str, sha: str, event: str = 'merge_group') -> dict:
    return {'id': run_id, 'head_branch': branch, 'head_sha': sha, 'event': event}


class FakeApi:
    def __init__(self, runs: dict[str, list[dict]], refs: dict[str, tuple[int, object]], cancel_code: int = 202):
        self.runs = runs
        self.refs = refs
        self.cancel_code = cancel_code
        self.cancelled: list[int] = []
        self.calls: list[tuple[str, str]] = []

    def __call__(self, method: str, path: str) -> tuple[int, object]:
        self.calls.append((method, path))
        if method == 'POST':
            self.cancelled.append(int(path.split('/')[-2]))
            return self.cancel_code, None
        if '/actions/workflows/ci.yml/runs?' in path:
            self.assert_listing(path)
            status = path.split('status=')[1].split('&')[0]
            page = int(path.split('page=')[-1])
            batch = self.runs.get(status, [])
            return 200, {'workflow_runs': batch[(page - 1) * 100 : page * 100]}
        branch = path.split('/git/ref/heads/', 1)[1]
        return self.refs.get(branch, (404, None))

    @staticmethod
    def assert_listing(path: str) -> None:
        assert 'event=merge_group' in path, path


def ref(branch: str, sha: str) -> tuple[int, object]:
    return 200, {'ref': f'refs/heads/{branch}', 'object': {'sha': sha}}


class CancelDissolvedMergeGroupsTests(unittest.TestCase):
    def test_cancels_only_runs_whose_group_is_gone_or_rebuilt(self) -> None:
        api = FakeApi(
            {
                'queued': [run(10, LIVE, 'live-sha'), run(11, GONE, 'gone-sha')],
                'in_progress': [run(12, REBUILT, 'old-sha'), run(99, GONE, 'self-sha')],
            },
            {LIVE: ref(LIVE, 'live-sha'), REBUILT: ref(REBUILT, 'new-sha')},
        )
        result = module.cancel_dissolved(api, REPO, current_run=99)
        self.assertEqual(result, {'cancelled': [11, 12], 'live': [10], 'unknown': [], 'failed': []})
        self.assertEqual(api.cancelled, [11, 12])

    def test_never_cancels_the_run_doing_the_cleanup(self) -> None:
        api = FakeApi({'in_progress': [run(99, GONE, 'self-sha')]}, {})
        result = module.cancel_dissolved(api, REPO, current_run=99)
        self.assertEqual(result['cancelled'], [])
        self.assertEqual(api.cancelled, [])

    def test_an_unreadable_ref_leaves_the_run_alone(self) -> None:
        for answer in [(403, None), (500, None), (200, None), (200, [{'ref': f'refs/heads/{GONE}-x'}]),
                       (200, {'ref': f'refs/heads/{GONE}-suffix', 'object': {'sha': 'gone-sha'}}),
                       (200, {'ref': f'refs/heads/{GONE}', 'object': {}})]:
            with self.subTest(answer=answer):
                api = FakeApi({'queued': [run(11, GONE, 'gone-sha')]}, {GONE: answer})
                result = module.cancel_dissolved(api, REPO, current_run=99)
                self.assertEqual(result, {'cancelled': [], 'live': [], 'unknown': [11], 'failed': []})
                self.assertEqual(api.cancelled, [])

    def test_runs_outside_the_queue_are_never_cancelled(self) -> None:
        api = FakeApi({'queued': [
            run(20, 'main', 'sha', event='push'),
            run(21, 'feat/1-thing', 'sha', event='pull_request'),
            run(22, 'feat/2-thing', 'sha'),
            run(23, GONE, 'sha', event='pull_request'),
            run(24, '', 'sha'),
        ]}, {})
        result = module.cancel_dissolved(api, REPO, current_run=99)
        self.assertEqual(result['unknown'], [20, 21, 22, 23, 24])
        self.assertEqual(api.cancelled, [])
        self.assertFalse([path for method, path in api.calls if '/git/ref/' in path])

    def test_dry_run_reports_without_cancelling(self) -> None:
        api = FakeApi({'queued': [run(11, GONE, 'gone-sha')]}, {})
        result = module.cancel_dissolved(api, REPO, current_run=99, dry_run=True)
        self.assertEqual(result['cancelled'], [11])
        self.assertEqual(api.cancelled, [])

    def test_a_refused_cancel_is_reported_and_a_finished_run_is_not(self) -> None:
        refused = FakeApi({'queued': [run(11, GONE, 'gone-sha')]}, {}, cancel_code=403)
        self.assertEqual(module.cancel_dissolved(refused, REPO, 99)['failed'], [11])
        finished = FakeApi({'queued': [run(11, GONE, 'gone-sha')]}, {}, cancel_code=409)
        self.assertEqual(module.cancel_dissolved(finished, REPO, 99)['cancelled'], [11])

    def test_a_failed_listing_cancels_nothing(self) -> None:
        def broken(method: str, path: str) -> tuple[int, object]:
            return 502, None
        with self.assertRaises(RuntimeError):
            module.cancel_dissolved(broken, REPO, 99)

    def test_listing_pages_and_deduplicates_across_statuses(self) -> None:
        many = [run(i, GONE, f'sha-{i}') for i in range(1, 151)]
        api = FakeApi({'queued': many, 'in_progress': many[:5]}, {})
        result = module.cancel_dissolved(api, REPO, current_run=999, dry_run=True)
        self.assertEqual(result['cancelled'], list(range(1, 151)))

    def test_queue_branch_names_are_sent_as_one_exact_ref(self) -> None:
        api = FakeApi({'queued': [run(10, LIVE, 'live-sha')]}, {LIVE: ref(LIVE, 'live-sha')})
        module.cancel_dissolved(api, REPO, current_run=99)
        self.assertIn(('GET', f'/repos/{REPO}/git/ref/heads/{LIVE}'), api.calls)


if __name__ == '__main__':
    unittest.main()

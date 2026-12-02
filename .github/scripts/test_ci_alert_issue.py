"""The scheduled and release CI checks keep one open failure issue."""

from pathlib import Path
import unittest
from unittest import mock

import ci_alert_issue


class PlanTest(unittest.TestCase):
    def test_failure_opens_when_nothing_is_open(self):
        self.assertEqual(ci_alert_issue.plan('failure', []), ('open', None, []))

    def test_failure_comments_on_the_oldest_issue(self):
        self.assertEqual(ci_alert_issue.plan('failure', [4, 9]), ('comment', 4, [9]))

    def test_success_closes_the_oldest_issue_and_duplicates(self):
        self.assertEqual(ci_alert_issue.plan('success', [4, 9]), ('close', 4, [9]))

    def test_success_with_no_issue_does_nothing(self):
        self.assertEqual(ci_alert_issue.plan('success', []), ('noop', None, []))

    def test_other_results_are_rejected(self):
        with self.assertRaises(ValueError):
            ci_alert_issue.plan('cancelled', [])


class ReportTest(unittest.TestCase):
    def test_failure_creates_one_issue_with_the_run_url(self):
        calls = []

        def fake_api(repository, method, path, payload=None):
            calls.append((method, path, payload))
            if method == 'GET' and path.startswith('labels/'):
                raise RuntimeError('Not Found')
            if method == 'GET' and path.startswith('issues?'):
                return []
            if method == 'POST' and path == 'issues':
                return {'number': 12}
            return None

        with mock.patch.object(ci_alert_issue, 'api', fake_api):
            action, number = ci_alert_issue.report(
                'TraceMachina/nativelink', 'ci-asan', 'CI / Sanitizers',
                'failure', 'schedule', 'abc', 'https://example.test/run/1',
            )
        self.assertEqual((action, number), ('open', 12))
        created = next(payload for method, path, payload in calls
                       if method == 'POST' and path == 'issues')
        self.assertEqual(created['title'], 'CI / Sanitizers failed')
        self.assertEqual(created['labels'], ['ci-asan'])
        self.assertIn('https://example.test/run/1', created['body'])
        self.assertIn('`abc`', created['body'])
        self.assertIn('`schedule`', created['body'])

    def test_repeat_failure_comments_instead_of_opening_another_issue(self):
        calls = []

        def fake_api(repository, method, path, payload=None):
            calls.append((method, path, payload))
            if method == 'GET' and path.startswith('issues?'):
                return [{'number': 12}, {'number': 4, 'pull_request': {}}]
            return {}

        with mock.patch.object(ci_alert_issue, 'api', fake_api):
            action, number = ci_alert_issue.report(
                'TraceMachina/nativelink', 'ci-fuzz', 'CI / Fuzz',
                'failure', 'release', 'def', 'https://example.test/run/2',
            )
        self.assertEqual((action, number), ('comment', 12))
        self.assertFalse(any(path == 'issues' and method == 'POST' for method, path, _ in calls))
        self.assertIn(('POST', 'issues/12/comments'), [(method, path) for method, path, _ in calls])

    def test_success_comments_and_closes_the_open_issue(self):
        calls = []

        def fake_api(repository, method, path, payload=None):
            calls.append((method, path, payload))
            if method == 'GET' and path.startswith('issues?'):
                return [{'number': 9}, {'number': 15}]
            return {}

        with mock.patch.object(ci_alert_issue, 'api', fake_api):
            action, number = ci_alert_issue.report(
                'TraceMachina/nativelink', 'ci-asan', 'CI / Sanitizers',
                'success', 'schedule', 'abc', 'https://example.test/run/3',
            )
        self.assertEqual((action, number), ('close', 9))
        closed = next(payload for method, path, payload in calls
                      if method == 'PATCH' and path == 'issues/9')
        self.assertEqual(closed['state'], 'closed')
        duplicate = next(payload for method, path, payload in calls
                         if method == 'PATCH' and path == 'issues/15')
        self.assertEqual(duplicate['state'], 'closed')


class WorkflowTest(unittest.TestCase):
    def test_nightly_and_release_runs_report_an_issue(self):
        for workflow, label in (
            ('sanitizers.yaml', 'ci-asan'),
            ('clusterfuzzlite.yaml', 'ci-fuzz'),
        ):
            text = Path('.github/workflows', workflow).read_text()
            job = text.split('  report-failure:\n', 1)[1]
            self.assertIn('contains(fromJSON(\'["schedule", "release", "workflow_dispatch"]\')', job)
            self.assertNotIn('pull_request', job.split('steps:', 1)[0])
            self.assertIn('issues: write', job)
            self.assertIn('python3 .github/scripts/ci_alert_issue.py', job)
            self.assertIn(f'CI_ALERT_LABEL: {label}', job)


if __name__ == '__main__':
    unittest.main()

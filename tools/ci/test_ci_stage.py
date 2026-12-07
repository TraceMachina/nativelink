"""Every way a build starts maps to one stage."""

import os
import subprocess
import sys
import unittest
from pathlib import Path

import ci_stage

BK = {'BUILDKITE': 'true', 'BUILDKITE_SOURCE': 'webhook'}
PR = {**BK, 'BUILDKITE_PIPELINE_SLUG': 'nativelink-pre-merge', 'BUILDKITE_BRANCH': 'feature/x',
      'BUILDKITE_PULL_REQUEST': '17'}
MAIN = {**BK, 'BUILDKITE_PIPELINE_SLUG': 'nativelink-post-merge', 'BUILDKITE_BRANCH': 'main',
        'BUILDKITE_PULL_REQUEST': 'false'}
SCHEDULED = {**MAIN, 'BUILDKITE_PIPELINE_SLUG': 'nativelink-post-merge-scheduled', 'BUILDKITE_SOURCE': 'schedule'}
INDIVIDUAL = {**BK, 'BUILDKITE_PIPELINE_SLUG': 'nativelink-core-eng-individual', 'BUILDKITE_SOURCE': 'ui',
              'BUILDKITE_BRANCH': 'ci/x', 'BUILDKITE_PULL_REQUEST': 'false'}


def rebuild(env):
    """Rebuild copies the build's env and starts it from the UI."""
    return {**env, 'BUILDKITE_SOURCE': 'ui', 'BUILDKITE_REBUILT_FROM_BUILD_ID': '01a2'}


class BuildkiteStageTest(unittest.TestCase):
    def assertStage(self, env, expected):
        self.assertEqual(ci_stage.stage(env), expected)

    def test_each_pipeline_is_its_stage(self):
        self.assertStage(PR, 'pre-merge')
        self.assertStage(MAIN, 'post-merge')
        self.assertStage(SCHEDULED, 'post-merge-scheduled')
        self.assertStage({**SCHEDULED, 'STEPS': 'weekly'}, 'post-merge-scheduled')
        self.assertStage(INDIVIDUAL, 'core-eng-individual')
        self.assertStage({**INDIVIDUAL, 'BUILDKITE_BRANCH': 'main', 'CI_FULL': '1'}, 'core-eng-individual')

    def test_pre_merge_builds_everything_but_main(self):
        for branch in ('gh-readonly-queue/main/pr-17-abc', 'ci/branch-without-pr', 'ci-approved/17'):
            with self.subTest(branch=branch):
                self.assertStage({**PR, 'BUILDKITE_BRANCH': branch, 'BUILDKITE_PULL_REQUEST': 'false'}, 'pre-merge')
        # Started by hand on pre-merge: it still builds a branch, so it's pre-merge.
        self.assertStage({**PR, 'BUILDKITE_SOURCE': 'api'}, 'pre-merge')

    def test_forks_are_pre_merge(self):
        forks = {**BK, 'BUILDKITE_PIPELINE_SLUG': 'nativelink-pre-merge-forks', 'BUILDKITE_SOURCE': 'trigger_job',
                 'BUILDKITE_BRANCH': 'someone:feature', 'BUILDKITE_PULL_REQUEST': '18'}
        self.assertStage(forks, 'pre-merge')

    def test_other_branches_on_main_pipelines_are_individual(self):
        self.assertStage({**MAIN, 'BUILDKITE_SOURCE': 'ui', 'BUILDKITE_BRANCH': 'ci/x'}, 'core-eng-individual')
        self.assertStage({**SCHEDULED, 'BUILDKITE_SOURCE': 'api', 'BUILDKITE_BRANCH': 'ci/x'}, 'core-eng-individual')
        # A pull request whose head branch is called main is not main.
        self.assertStage({**MAIN, 'BUILDKITE_PULL_REQUEST': '17'}, 'core-eng-individual')

    def test_rebuild_keeps_the_original_stage(self):
        for env, expected in ((PR, 'pre-merge'), (MAIN, 'post-merge'), (SCHEDULED, 'post-merge-scheduled'),
                              (INDIVIDUAL, 'core-eng-individual')):
            with self.subTest(expected=expected):
                self.assertStage(rebuild(env), expected)
                self.assertStage(rebuild(rebuild(env)), expected)

    def test_unknown_pipelines_are_individual(self):
        for slug in ('nativelink-ci', 'nativelink-ci-nightly', 'nativelink', ''):
            with self.subTest(slug=slug):
                self.assertStage({**MAIN, 'BUILDKITE_PIPELINE_SLUG': slug}, 'core-eng-individual')


class GithubStageTest(unittest.TestCase):
    def test_events(self):
        cases = [('pull_request', 'refs/pull/17/merge', 'pre-merge'),
                 ('pull_request_target', 'refs/heads/main', 'pre-merge'),
                 ('merge_group', 'refs/heads/gh-readonly-queue/main/pr-17-abc', 'pre-merge'),
                 ('push', 'refs/heads/main', 'post-merge'),
                 ('push', 'refs/tags/v1.9.0', 'post-merge'),
                 ('push', 'refs/heads/feature/x', 'pre-merge'),
                 ('release', 'refs/tags/v1.9.0', 'post-merge'),
                 ('schedule', 'refs/heads/main', 'post-merge-scheduled'),
                 ('workflow_dispatch', 'refs/heads/main', 'core-eng-individual'),
                 ('issue_comment', 'refs/heads/main', 'core-eng-individual')]
        for event, ref, expected in cases:
            with self.subTest(event=event, ref=ref):
                env = {'GITHUB_ACTIONS': 'true', 'GITHUB_EVENT_NAME': event, 'GITHUB_REF': ref}
                self.assertEqual(ci_stage.stage(env), expected)


class EntrypointTest(unittest.TestCase):
    def test_outside_ci_is_individual(self):
        self.assertEqual(ci_stage.stage({}), 'core-eng-individual')

    def test_prints_the_stage(self):
        script = Path(ci_stage.__file__)
        env = {k: v for k, v in os.environ.items() if not k.startswith(('BUILDKITE', 'GITHUB'))}
        out = subprocess.run([sys.executable, str(script)], env={**env, **MAIN},
                             capture_output=True, text=True, check=True).stdout
        self.assertEqual(out, 'post-merge\n')


if __name__ == '__main__':
    unittest.main()

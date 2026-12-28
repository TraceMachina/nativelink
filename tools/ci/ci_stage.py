#!/usr/bin/env python3
"""Name the stage a CI build belongs to, for the dashboard's pipeline tag.

    pre-merge            pull requests, forks and the merge queue
    post-merge           pushes to main
    post-merge-scheduled scheduled builds
    core-eng-individual  builds an engineer starts by hand

On Buildkite each stage has its own pipeline, <prefix>-<stage>. Laptop builds
get core-eng-individual from the dev shell (flake.nix).
"""

import os

PRE_MERGE = 'pre-merge'
POST_MERGE = 'post-merge'
SCHEDULED = 'post-merge-scheduled'
INDIVIDUAL = 'core-eng-individual'


def buildkite_stage(environ):
    """The pipeline names the stage, so a rebuild keeps its original's."""
    slug = environ.get('BUILDKITE_PIPELINE_SLUG', '')
    on_main = (environ.get('BUILDKITE_BRANCH') == 'main'
               and environ.get('BUILDKITE_PULL_REQUEST', 'false') == 'false')
    if slug.endswith(('-pre-merge', '-pre-merge-forks')):
        return PRE_MERGE
    # Anything else built there by hand is an engineer's own build.
    if slug.endswith('-post-merge'):
        return POST_MERGE if on_main else INDIVIDUAL
    if slug.endswith('-post-merge-scheduled'):
        return SCHEDULED if on_main else INDIVIDUAL
    return INDIVIDUAL


def github_stage(environ):
    # A re-run keeps the original event, so it keeps the original stage.
    event = environ.get('GITHUB_EVENT_NAME', '')
    if event in ('pull_request', 'pull_request_target', 'merge_group'):
        return PRE_MERGE
    if event == 'push':
        ref = environ.get('GITHUB_REF', '')
        return POST_MERGE if ref == 'refs/heads/main' or ref.startswith('refs/tags/') else PRE_MERGE
    if event == 'release':
        return POST_MERGE
    if event == 'schedule':
        return SCHEDULED
    return INDIVIDUAL


def stage(environ):
    if environ.get('BUILDKITE') == 'true':
        return buildkite_stage(environ)
    if environ.get('GITHUB_ACTIONS') == 'true':
        return github_stage(environ)
    return INDIVIDUAL


if __name__ == '__main__':
    print(stage(os.environ))

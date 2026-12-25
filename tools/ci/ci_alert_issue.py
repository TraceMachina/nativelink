#!/usr/bin/env python3
"""Open, update, or close one GitHub issue for a scheduled or release CI failure.

Nightly and release-publish runs do not sit on a pull request, and GitHub
emails scheduled-workflow failures to one person. This keeps a single open
issue per check so watchers of the repository hear about it, comments on that
issue while the check stays red, and closes it when a later run passes.
"""

import json
import os
from pathlib import Path
import subprocess
import sys


def plan(result, open_issue_numbers):
    """Decide what to do with the existing open issues for this check.

    `open_issue_numbers` is oldest first. A failure comments on the oldest
    issue, or opens one when none is open. A success closes the oldest and
    any duplicates. Anything else is left alone.
    """
    if result == 'failure':
        if open_issue_numbers:
            return 'comment', open_issue_numbers[0], open_issue_numbers[1:]
        return 'open', None, []
    if result == 'success':
        if open_issue_numbers:
            return 'close', open_issue_numbers[0], open_issue_numbers[1:]
        return 'noop', None, []
    raise ValueError(f'unexpected result {result!r}')


def api(repository, method, path, payload=None):
    command = ['gh', 'api', '--method', method, f'repos/{repository}/{path}']
    if payload is not None:
        command += ['--input', '-']
    result = subprocess.run(
        command,
        input=None if payload is None else json.dumps(payload),
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode != 0:
        # A missing label is the one expected error. Callers that create it
        # inspect the message; everything else is a real failure.
        raise RuntimeError(result.stderr.strip() or f'gh api {method} {path} failed')
    return json.loads(result.stdout) if result.stdout.strip() else None


def ensure_label(repository, label):
    try:
        api(repository, 'GET', f'labels/{label}')
    except RuntimeError:
        api(repository, 'POST', 'labels', {
            'name': label,
            'color': 'b60205',
            'description': 'Open while this scheduled CI check is failing',
        })


def open_issues(repository, label):
    found = api(
        repository,
        'GET',
        f'issues?state=open&labels={label}&per_page=100',
    )
    numbers = sorted(issue['number'] for issue in found if 'pull_request' not in issue)
    return numbers


def message(name, event, sha, run_url, passed):
    status = 'passed' if passed else 'failed'
    return (
        f'{name} {status} on `{event}`.\n\n'
        f'Commit: `{sha}`\n\n'
        f'Run: {run_url}\n'
    )


def report(repository, label, name, result, event, sha, run_url):
    ensure_label(repository, label)
    action, number, extras = plan(result, open_issues(repository, label))
    body = message(name, event, sha, run_url, passed=result == 'success')
    if action == 'open':
        created = api(repository, 'POST', 'issues', {
            'title': f'{name} failed',
            'body': body,
            'labels': [label],
        })
        number = created['number']
        print(f'opened #{number}')
    elif action == 'comment':
        api(repository, 'POST', f'issues/{number}/comments', {'body': body})
        print(f'commented on #{number}')
    elif action == 'close':
        api(repository, 'POST', f'issues/{number}/comments', {'body': body})
        api(repository, 'PATCH', f'issues/{number}', {'state': 'closed', 'state_reason': 'completed'})
        print(f'closed #{number}')
    else:
        print('no open failure issue')
    for extra in extras:
        api(repository, 'POST', f'issues/{extra}/comments', {
            'body': f'Closing as a duplicate of #{number}.',
        })
        api(repository, 'PATCH', f'issues/{extra}', {'state': 'closed', 'state_reason': 'not_planned'})
        print(f'closed duplicate #{extra}')
    return action, number


def main(env):
    missing = [
        key for key in (
            'GITHUB_REPOSITORY', 'CI_ALERT_LABEL', 'CI_ALERT_NAME',
            'CI_ALERT_RESULT', 'CI_ALERT_EVENT', 'CI_ALERT_SHA', 'CI_ALERT_RUN_URL',
        )
        if not env.get(key)
    ]
    if missing:
        print(f'missing {", ".join(missing)}', file=sys.stderr)
        return 2
    result = env['CI_ALERT_RESULT']
    if result not in ('success', 'failure'):
        print(f'ignoring result {result}', file=sys.stderr)
        return 0
    report(
        env['GITHUB_REPOSITORY'],
        env['CI_ALERT_LABEL'],
        env['CI_ALERT_NAME'],
        result,
        env['CI_ALERT_EVENT'],
        env['CI_ALERT_SHA'],
        env['CI_ALERT_RUN_URL'],
    )
    return 0


if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    raise SystemExit(main(os.environ))

"""Every Buildkite step that runs a command retries when its agent is lost."""

from pathlib import Path
import re
import unittest

# .buildkite/deploy isn't here: repeating a publish or a release can be unsafe.
PIPELINES = sorted((Path(__file__).resolve().parents[2] / '.buildkite').glob('*.yml'))
LOST_AGENT = re.compile(r'- exit_status: -1\n +signal_reason: none\n +limit: [1-9]')


def command_steps(text):
    """(label, step) for each step that runs a command, without a YAML parser."""
    for step in re.split(r'^(?=  - )', text, flags=re.M)[1:]:
        if re.search(r'^(?:    |  - )command:', step, re.M):
            yield step.splitlines()[0].strip(), step


class LostAgentRetryTest(unittest.TestCase):
    def test_every_command_step_retries_a_lost_agent(self):
        checked = 0
        for path in PIPELINES:
            text = path.read_text()
            for label, step in command_steps(text):
                checked += 1
                with self.subTest(pipeline=path.name, step=label):
                    self.assertRegex(step, r'(?m)^    retry: (?:&retry$|\*retry$)')
                    if 'retry: &retry' in step:
                        self.assertRegex(step, LOST_AGENT)
        self.assertGreater(checked, 0)


if __name__ == '__main__':
    unittest.main()

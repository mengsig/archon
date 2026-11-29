"""Offline checks of the shared rubric helper with synthetic wording."""

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

import rubric


class RubricTests(unittest.TestCase):
    def test_loads_groups_and_accepts_alternative_wording(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "rubric.json"
            path.write_text(json.dumps({
                "window": 20,
                "max_chars": 100,
                "groups": [{"all": [["blue", "azure"], ["circle"]]}],
            }), encoding="utf-8")
            groups, window, limit = rubric.load_rubric(path)

        self.assertEqual((len(groups), window, limit), (1, 20, 100))
        self.assertTrue(rubric.group_matches(groups[0]["all"], "An AZURE circle", window))
        self.assertFalse(rubric.group_matches(groups[0]["all"], "An azure square", window))

    def test_unrelated_mentions_outside_the_window_do_not_match(self):
        group = [["blue"], ["circle"]]
        self.assertTrue(rubric.group_matches(group, "a blue circle", 10))
        self.assertFalse(rubric.group_matches(group, "blue" + " filler" * 10 + " circle", 10))

    def test_oversized_matching_answer_scores_zero(self):
        with tempfile.TemporaryDirectory() as directory:
            config = Path(directory) / "rubric.json"
            config.write_text(json.dumps({
                "window": 20,
                "max_chars": 30,
                "groups": [{"all": [["blue"], ["circle"]]}],
            }), encoding="utf-8")
            stdout, stderr = io.StringIO(), io.StringIO()
            answer = "blue circle" + " filler" * 10
            with (
                mock.patch.object(sys, "argv", ["rubric.py", str(config)]),
                mock.patch.object(rubric, "judged_text", return_value=answer),
                redirect_stdout(stdout),
                redirect_stderr(stderr),
                self.assertRaises(SystemExit) as exited,
            ):
                rubric.main()

        self.assertEqual(exited.exception.code, 1)
        self.assertIn("TOO LONG", stderr.getvalue())
        self.assertEqual(json.loads(stdout.getvalue()), {"score": 0})


if __name__ == "__main__":
    unittest.main()

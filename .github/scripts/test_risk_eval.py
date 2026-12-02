import contextlib
import io
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import risk_eval
import risk_eval_git


class RiskEvalTest(unittest.TestCase):
    def test_isolated_checkout_and_pinned_git_reads(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory) / "repo"
            case_dir = Path(directory) / "case"
            repo.mkdir()
            case_dir.mkdir()
            with contextlib.chdir(repo):
                risk_eval.git("init", "--quiet", "--template=")
                labels = Path(risk_eval.CASE_PATH)
                labels.parent.mkdir(parents=True)
                Path("context").write_text("unchanged caller")
                Path("link").symlink_to(labels.absolute())
                revisions = {}
                for name, parent in [
                    ("merge", None),
                    ("base", "merge"),
                    ("head", "merge"),
                    ("later", "head"),
                ]:
                    labels.write_text(f"withheld answer {name}")
                    Path("changed").write_text(name)
                    risk_eval.git("add", ".")
                    tree = risk_eval.git("write-tree").strip()
                    parents = ["-p", revisions[parent]] if parent else []
                    revisions[name] = risk_eval.git(
                        "-c",
                        "user.name=test",
                        "-c",
                        "user.email=test@example.org",
                        "commit-tree",
                        tree,
                        *parents,
                        "-m",
                        name,
                    ).strip()
                    risk_eval.git("update-ref", f"refs/heads/{name}", revisions[name])
                base, head, merge, later = (
                    revisions[k] for k in ("base", "head", "merge", "later")
                )
                worktree = risk_eval.checkout_case(case_dir, revisions, merge)
            pinned = (base, head, merge)
            self.assertEqual(
                risk_eval.git("-C", str(worktree), "rev-parse", "HEAD").strip(), base
            )
            self.assertEqual((worktree / "changed").read_text(), "base")
            self.assertEqual((worktree / "context").read_text(), "unchanged caller")
            self.assertFalse((worktree / labels).exists())
            self.assertFalse((worktree / "link").is_symlink())
            self.assertEqual(risk_eval.git("-C", str(worktree), "remote"), "")
            self.assertNotEqual(
                subprocess.run(
                    ["git", "-C", worktree, "cat-file", "-e", later],
                    check=False,
                ).returncode,
                0,
            )
            self.assertEqual(
                risk_eval_git.show(worktree, pinned, head, "changed"), "head"
            )
            self.assertEqual(
                risk_eval_git.show(worktree, pinned, base, "context"),
                "unchanged caller",
            )
            delta = risk_eval_git.diff(worktree, merge, head)
            self.assertIn("-merge", delta)
            self.assertIn("+head", delta)
            self.assertNotIn("withheld", delta)
            for path in (risk_eval.CASE_PATH, "../repo/context", "/etc/hosts"):
                with self.subTest(path=path), self.assertRaises(ValueError):
                    risk_eval_git.show(worktree, pinned, head, path)
            with self.assertRaises(ValueError):
                risk_eval_git.show(worktree, pinned, later, "context")

    def score(self, response):
        case = {
            "pr": 1,
            "title": "historical PR",
            "base": "base",
            "head": "head",
            "risk": "medium",
        }
        with (
            patch.object(risk_eval, "git", return_value="merge"),
            patch.object(risk_eval, "checkout_case", return_value=Path("/case")),
            patch.object(
                risk_eval.subprocess,
                "run",
                return_value=subprocess.CompletedProcess([], 0, json.dumps(response)),
            ),
            contextlib.redirect_stdout(io.StringIO()),
            patch.dict("os.environ", {"GITHUB_STEP_SUMMARY": ""}),
        ):
            return risk_eval.score(
                [case], "assess risk", ["--model", "opus", "--effort", "xhigh"]
            )

    def test_one_mismatch_fails_the_suite(self):
        cases = json.loads(risk_eval.CASES.read_text())
        for mismatch in (False, True):

            def assess(case, policy, settings, mismatch=mismatch):
                if mismatch and case is cases[0]:
                    return next(
                        band for band in risk_eval.BANDS if band != case["risk"]
                    )
                return case["risk"]

            with (
                self.subTest(mismatch=mismatch),
                patch.object(risk_eval, "assess", side_effect=assess),
                contextlib.redirect_stdout(io.StringIO()),
                patch.dict("os.environ", {"GITHUB_STEP_SUMMARY": ""}),
            ):
                self.assertEqual(risk_eval.score(cases, "policy", []), not mismatch)

    def test_exact_band_required(self):
        for band in ("low", "medium", "high", "unexpected", 4):
            with self.subTest(band=band):
                response = {
                    "subtype": "success",
                    "is_error": False,
                    "structured_output": {"risk": band},
                }
                self.assertEqual(self.score(response), band == "medium")

    def test_incomplete_or_failed_assessment_blocks(self):
        for response in [
            {"subtype": "success", "is_error": False},
            {"subtype": "success", "is_error": False, "structured_output": {}},
            {
                "subtype": "error",
                "is_error": True,
                "structured_output": {"risk": "medium"},
            },
        ]:
            with self.subTest(response=response):
                self.assertFalse(self.score(response))

import io
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
import zipfile
from unittest.mock import patch

import agent_approval as gate
import post_risk_thread


def review(login, state="APPROVED", sha="head", kind="User"):
    return {"user": {"login": login, "type": kind}, "state": state, "commit_id": sha}


class ApprovalTest(unittest.TestCase):
    def setUp(self):
        self.owners = gate.read_owners("@Author\n@Maintainer")
        self.pr = {
            "number": 1,
            "head": {"sha": "head", "repo": {"full_name": "org/repo"}},
            "base": {"sha": "base"},
            "user": {"login": "author"},
            "draft": False,
            "changed_files": 1,
        }
        self.files = [{"filename": "cli/file"}]
        self.reviews = []
        self.findings = []
        self.endorsers = {"author"}
        responses = {
            "files": self.files,
            "reviews": self.reviews,
            "comments": self.findings,
        }
        self.start_patch(
            "pages",
            side_effect=lambda path: responses[path.split("/")[-1].split("?")[0]],
        )
        self.assessment = self.start_patch(
            "assessment", return_value=("low", "minor", self.endorsers)
        )
        self.api = self.start_patch("api")

    def start_patch(self, name, **kwargs):
        patcher = patch.object(gate, name, **kwargs)
        self.addCleanup(patcher.stop)
        return patcher.start()

    def allowed(self):
        return gate.evaluate(
            "repos/org/repo", self.pr, self.owners, "app[bot]", self.reviews
        )[0]

    def test_owners_cover_schema_and_cli_changes(self):
        self.files.append({"filename": "cli/schemas/example.json"})
        self.pr["changed_files"] = len(self.files)
        self.endorsers.clear()
        self.endorsers.add("maintainer")
        self.assertTrue(self.allowed())
        self.pr["user"]["login"] = "visitor"
        self.assertFalse(self.allowed())

    def test_rename_from_protected_path_still_requires_human_review(self):
        self.files[0]["previous_filename"] = ".github/workflows/example.yml"
        self.assertFalse(self.allowed())
        self.api.assert_not_called()

    def test_endorsed_low_risk_approves_current_head_once(self):
        self.assertTrue(self.allowed())
        self.assertEqual(self.api.call_args.kwargs["payload"]["commit_id"], "head")
        self.reviews.append(review("app[bot]", kind="Bot"))
        self.assertTrue(self.allowed())
        self.api.assert_called_once()
        self.endorsers.clear()
        self.assertFalse(self.allowed())

    def test_human_approval_cannot_keep_bot_approval_after_risk_increases(self):
        self.reviews.append(review("maintainer"))
        self.assertTrue(self.allowed())
        self.api.assert_called_once()
        self.api.reset_mock()
        self.reviews.append(dict(review("app[bot]", kind="Bot"), id=7))
        self.assessment.return_value = "medium", "none", self.endorsers
        self.assertFalse(self.allowed())
        self.api.assert_not_called()

    def test_structured_severity_controls_approval(self):
        self.findings.append(
            {
                "user": {"login": "claude[bot]"},
                "original_commit_id": "head",
                "body": "**Critical**",
            }
        )
        self.assessment.return_value = None
        self.assertFalse(self.allowed())
        self.api.assert_not_called()
        self.assessment.return_value = "low", "minor", self.endorsers
        self.assertTrue(self.allowed())
        self.api.assert_called_once()

    def test_blockers_override_endorsement(self):
        for risk, severity, reason in [
            ("low", "important", "Important review finding blocks bot approval"),
            ("low", "critical", "Critical review finding blocks bot approval"),
            ("medium", "none", "Medium merge risk blocks bot approval"),
            ("high", "minor", "High merge risk blocks bot approval"),
            ("high", "critical", "Critical review finding blocks bot approval"),
        ]:
            with self.subTest(risk=risk, severity=severity):
                self.assessment.return_value = risk, severity, self.endorsers
                self.assertEqual(
                    gate.evaluate(
                        "repos/org/repo", self.pr, self.owners, "app[bot]", self.reviews
                    ),
                    (False, reason),
                )
        self.assessment.return_value = "low", "minor", self.endorsers
        self.reviews.append(review("maintainer", "CHANGES_REQUESTED"))
        self.assertFalse(self.allowed())
        self.reviews.append(review("maintainer", "COMMENTED"))
        self.assertFalse(self.allowed())
        self.reviews.append(review("maintainer"))
        self.endorsers.clear()
        self.endorsers.add("visitor")
        self.assertFalse(self.allowed())
        self.api.assert_not_called()

    def test_change_requests_from_any_reviewer_block_bot_approval(self):
        self.reviews.extend([
            review("visitor", "CHANGES_REQUESTED", sha="old"),
            review("lint[bot]", "CHANGES_REQUESTED", kind="Bot"),
            review("visitor", "COMMENTED"),
            review("maintainer", "APPROVED"),
        ])
        self.assertFalse(self.allowed())
        self.reviews.append(review("visitor", "APPROVED"))
        self.assertFalse(self.allowed())
        self.api.assert_not_called()
        self.reviews.append(review("lint[bot]", "COMMENTED", kind="Bot"))
        self.assertFalse(self.allowed())
        self.reviews[1] = review("lint[bot]", "DISMISSED", kind="Bot")
        self.assertTrue(self.allowed())

    def test_only_app_withdrawals_allow_reapproval(self):
        self.reviews.append(dict(review("app[bot]", "DISMISSED", kind="Bot"), id=9))
        event = {
            "event": "review_dismissed",
            "actor": {"login": "maintainer"},
            "dismissed_review": {"review_id": 9},
        }
        with patch.object(
            gate,
            "pages",
            side_effect=lambda path: (
                [event]
                if "/timeline?" in path
                else self.files if "/files?" in path else []
            ),
        ):
            self.assertFalse(self.allowed())
            event["actor"]["login"] = "app[bot]"
            self.assertTrue(self.allowed())

    def test_policy_edits_and_forks_are_ineligible_even_with_human_approval(self):
        self.files[0]["filename"] = ".github/flox-bot-codeowners"
        self.assertFalse(self.allowed())
        self.files[0]["filename"] = "cli/file"
        self.pr["head"]["repo"]["full_name"] = "fork/repo"
        self.assertFalse(self.allowed())
        self.reviews.extend([review("author"), review("app[bot]", kind="Bot")])
        self.assertFalse(self.allowed())
        self.reviews.append(review("maintainer"))
        self.assertFalse(self.allowed())
        self.api.assert_not_called()
        self.assessment.assert_not_called()


class EvidenceTest(unittest.TestCase):
    def test_thread_poster_captures_id_and_publishes_the_reviewed_head(self):
        result = {"risk": "low", "highest_severity": "minor", "rationale": "UI only"}
        pr = {"number": 1, "head": {"sha": "head"}, "base": {"sha": "base"}}
        with TemporaryDirectory() as tmp:
            event = Path(tmp) / "event.json"
            event.write_text(json.dumps({"pull_request": pr}))
            env = {
                "GITHUB_EVENT_PATH": str(event),
                "GITHUB_SERVER_URL": "https://github.com",
                "GITHUB_REPOSITORY": "org/repo",
                "GITHUB_RUN_ID": "7",
                "GITHUB_RUN_ATTEMPT": "2",
                "MERGE_BASE": "merge-base",
                "ASSESSMENT": json.dumps(result),
                "RUNNER_TEMP": tmp,
            }
            with (
                patch.dict(os.environ, env),
                patch.object(
                    post_risk_thread, "diff_anchor", return_value=("gone", "LEFT")
                ) as anchor,
                patch.object(post_risk_thread, "api", return_value={"id": 101}) as post,
            ):
                post_risk_thread.main()
            artifact = json.loads((Path(tmp) / "assessment.json").read_text())
        anchor.assert_called_once_with("merge-base", "head")
        self.assertEqual(artifact, {**result, "base": "base", "risk_comment_id": 101})
        self.assertEqual(post.call_args.args, ("repos/org/repo/pulls/1/comments",))
        payload = post.call_args.kwargs["payload"]
        body = payload.pop("body")
        self.assertEqual(
            payload,
            {
                "commit_id": "head",
                "path": "gone",
                "side": "LEFT",
                "subject_type": "file",
            },
        )
        self.assertIn("https://github.com/org/repo/actions/runs/7/attempts/2", body)
        self.assertIn("Highest finding severity: minor", body)
        self.assertIn("`low`, `medium`, or `high` on the first line", body.splitlines()[-1])
        self.assertIn("You can explain your rating on a following line", body.splitlines()[-1])

    def test_only_replies_to_the_recorded_thread_for_this_attempt_count(self):
        base = "a" * 40
        result = {
            "risk": "low",
            "rationale": "Formatting only",
            "highest_severity": "none",
            "base": base,
            "risk_comment_id": 10,
        }
        run = {
            "id": 7,
            "run_attempt": 2,
            "conclusion": "success",
            "html_url": "url",
            "pull_requests": [
                {"number": 1, "head": {"sha": "head"}, "base": {"ref": "main"}}
            ],
        }
        root = {
            "user": {"login": "github-actions[bot]", "type": "Bot"},
            "id": 10,
            "node_id": "root-node",
            "created_at": "now",
            "updated_at": "later",
            "original_commit_id": "head",
            "subject_type": "file",
            "body": gate.assessment_body(result, "head", 7, 2, "url"),
        }
        other = dict(root, id=9)
        vote = {
            "user": {"login": "owner", "type": "User"},
            "id": 11,
            "body": "low\r\nFormatting only",
            "in_reply_to_id": 9,
        }
        comments = [other, root, vote]
        artifact = {"id": 3, "expired": False, "size_in_bytes": 512}

        edit_metadata = {"lastEditedAt": None}

        def api(path, *, payload=None):
            if path == "graphql":
                self.assertEqual(payload["variables"]["id"], root["node_id"])
                return {"data": {"node": edit_metadata}}
            if "workflows/" in path:
                return {"workflow_runs": [run]}
            if path.endswith(f"/artifacts?name=assessment-1-{run['run_attempt']}"):
                return {"artifacts": [artifact]}
            self.fail(path)

        def read():
            archive = io.BytesIO()
            with zipfile.ZipFile(archive, "w") as bundle:
                bundle.writestr("assessment.json", json.dumps(result))
            with patch.object(
                gate.subprocess, "check_output", return_value=archive.getvalue()
            ):
                return gate.assessment("repos/org/repo", 1, "head", base)

        def pr_comments(path):
            self.assertEqual(path, "repos/org/repo/pulls/1/comments?per_page=100")
            return comments

        with (
            patch.object(gate, "api", side_effect=api),
            patch.object(gate, "pages", side_effect=pr_comments),
        ):
            self.assertEqual(read(), ("low", "none", set()))
            vote["in_reply_to_id"] = 10
            self.assertEqual(read(), ("low", "none", {"owner"}))
            newer = dict(vote, id=12)
            comments.append(newer)
            for body in (
                "medium\nA lock is involved",
                "high\nThis changes the stored format",
                "+1",
                "Low\nFormatting only",
                " low\nFormatting only",
                "low \nFormatting only",
                "\nlow\nFormatting only",
                "low because this changes formatting",
            ):
                with self.subTest(body=body):
                    newer["body"] = body
                    self.assertEqual(read(), ("low", "none", set()))
            for body in ("low", "low\n", "low\n\nFormatting only"):
                with self.subTest(body=body):
                    newer["body"] = body
                    self.assertEqual(read(), ("low", "none", {"owner"}))
            newer["body"] = "high\nThis changes the stored format"
            comments.pop()
            self.assertEqual(read(), ("low", "none", {"owner"}))

            for change in [
                {"original_commit_id": "old"},
                {"user": {"login": "someone-else"}},
                {"in_reply_to_id": 9},
                {"body": "edited"},
                {"subject_type": "line"},
            ]:
                with self.subTest(change=change), patch.dict(root, change):
                    self.assertIsNone(read())
            with patch.dict(edit_metadata, lastEditedAt="later"):
                self.assertIsNone(read())
            with patch.dict(run, run_attempt=3):
                self.assertIsNone(read())
            with patch.dict(run, conclusion="failure"):
                self.assertIsNone(read())
            with patch.dict(result, rationale="Different rationale"):
                self.assertIsNone(read())
            for bad_id in [True, 0, "10", 999]:
                with (
                    self.subTest(bad_id=bad_id),
                    patch.dict(result, risk_comment_id=bad_id),
                ):
                    self.assertIsNone(read())
            comments.remove(root)
            self.assertIsNone(read())
            del result["risk_comment_id"]
            self.assertIsNone(read())

    def test_withdraw_only_bot_approvals(self):
        reviews = [
            dict(review("owner"), id=4),
            dict(review("app[bot]", kind="Bot"), id=5),
            dict(review("app[bot]", "COMMENTED", kind="Bot"), id=6),
        ]
        reviews.append(dict(review("app[bot]", sha="old", kind="Bot"), id=7))
        with patch.object(gate, "api", return_value={"head": {"sha": "head"}}) as api:
            gate.withdraw_approvals(
                "pulls/1", reviews, "app[bot]", "head", False, "Endorsement withdrawn"
            )
            writes = [c for c in api.call_args_list if c.kwargs.get("method") == "PUT"]
            self.assertEqual(
                [(c.args[0], c.kwargs["payload"]["message"]) for c in writes],
                [
                    ("pulls/1/reviews/5/dismissals", "Endorsement withdrawn"),
                    (
                        "pulls/1/reviews/7/dismissals",
                        "A new commit needs fresh review.",
                    ),
                ],
            )
            api.reset_mock()
            gate.withdraw_approvals(
                "pulls/1", reviews, "app[bot]", "head", True, "Endorsed"
            )
            self.assertEqual(
                [c.args[0] for c in api.call_args_list if c.kwargs.get("method")],
                ["pulls/1/reviews/7/dismissals"],
            )
            api.reset_mock()
            api.return_value = {"head": {"sha": "new-head"}}
            gate.withdraw_approvals(
                "pulls/1", reviews, "app[bot]", "head", False, "Waiting"
            )
            api.assert_called_once_with("pulls/1")

    def test_decision_check_is_neutral_idempotent_and_updates_by_app_and_pr(self):
        checks = []
        writes = []

        def api(path, **kwargs):
            if kwargs.get("paginate"):
                return [{"check_runs": checks}]
            payload = kwargs["payload"]
            writes.append((path, payload))
            if kwargs.get("method") == "PATCH":
                checks[-1].update(payload)
            else:
                checks.append({**payload, "id": 7, "app": {"slug": "app"}})

        first_job = "https://github.com/org/repo/actions/runs/11/job/101"
        next_job = "https://github.com/org/repo/actions/runs/11/job/102"
        with (
            patch.dict(os.environ, DECISION_JOB_URL=first_job),
            patch.object(gate, "api", side_effect=api),
        ):
            args = ("repos/org/repo", 1, "head", "app")
            checks.extend(
                [
                    {"app": {"slug": "other"}, "external_id": "flox-review-pr-1"},
                    {"app": {"slug": "app"}, "external_id": "flox-review-pr-2"},
                ]
            )
            gate.publish(*args, "neutral", "Awaiting approval")
            os.environ["DECISION_JOB_URL"] = next_job
            gate.publish(*args, "neutral", "Awaiting approval")
            gate.publish(*args, "neutral", "A reviewer requested changes")
            gate.publish(*args, "success", "Owner approved")
        self.assertEqual(
            [path for path, _ in writes],
            ["repos/org/repo/check-runs", "repos/org/repo/check-runs/7", "repos/org/repo/check-runs/7"],
        )
        self.assertEqual(
            [(p["conclusion"], p["output"]["title"]) for _, p in writes],
            [
                ("neutral", "Awaiting approval"),
                ("neutral", "A reviewer requested changes"),
                ("success", "Owner approved"),
            ],
        )
        for (_, payload), job in zip(writes, (first_job, next_job, next_job), strict=True):
            self.assertEqual(payload["details_url"], job)
            self.assertIn(
                f"[Open the decision job log on main]({job})",
                payload["output"]["summary"],
            )


class ReviewScopeTest(unittest.TestCase):
    def test_push_checks_all_paths_against_base_owners(self):
        script = Path(__file__).resolve().with_name("agent_review_policy.py")
        with TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "--quiet", tmp], check=True)

            def tree():
                subprocess.run(["git", "add", "."], cwd=repo, check=True)
                return subprocess.check_output(
                    ["git", "write-tree"], cwd=repo, text=True
                ).strip()

            def eligibility(author, base, head):
                return subprocess.check_output(
                    [sys.executable, script],
                    cwd=repo,
                    text=True,
                    env={
                        **os.environ,
                        "MERGE_BASE": base,
                        "HEAD_SHA": head,
                        "PR_AUTHOR": author,
                    },
                ).strip()

            owners = repo / ".github/flox-bot-codeowners"
            owners.parent.mkdir()
            owners.write_text("@Owner")
            protected = repo / ".github/old.yml"
            protected.write_text("old")
            base = tree()
            protected.rename(repo / "moved\nfile")
            after_rename = tree()
            (repo / "README.md").write_text("docs")
            head = tree()

            self.assertEqual(eligibility("OWNER", after_rename, head), "eligible=true")
            self.assertEqual(
                eligibility("visitor", after_rename, head), "eligible=false"
            )
            self.assertEqual(eligibility("OWNER", base, head), "eligible=false")

    def test_targeted_reconciliation_uses_current_pr_state(self):
        event = {
            "workflow_run": {
                "pull_requests": [
                    {"number": 7, "head": {"sha": "old"}},
                    {"number": 7},
                    {"number": 8},
                    {"number": 9},
                ]
            }
        }
        repo = "repos/org/repo"
        pr = {"state": "open", "base": {"ref": "main"}, "head": {"sha": "current"}}
        with (
            TemporaryDirectory() as temp,
            patch.dict(
                os.environ,
                GITHUB_REPOSITORY="org/repo",
                APP_SLUG="bot",
                GITHUB_EVENT_NAME="workflow_run",
                GITHUB_EVENT_PATH=f"{temp}/event.json",
            ),
            patch.object(gate, "POLICY", Path(temp) / "owners"),
            patch.object(
                gate,
                "api",
                side_effect=[
                    pr,
                    dict(pr, state="closed"),
                    dict(pr, base={"ref": "other"}),
                ],
            ),
            patch.object(gate, "pages", return_value=[]) as pages,
            patch.object(gate, "evaluate", return_value=(False, "Awaiting review")),
            patch.object(gate, "withdraw_approvals") as withdraw,
            patch.object(gate, "publish") as publish,
        ):
            Path(os.environ["GITHUB_EVENT_PATH"]).write_text(json.dumps(event))
            gate.POLICY.write_text("@Owner")
            self.assertEqual(gate.main(), 0)
        pages.assert_called_once_with(f"{repo}/pulls/7/reviews?per_page=100")
        withdraw.assert_called_once_with(
            f"{repo}/pulls/7", [], "bot[bot]", "current", False, "Awaiting review"
        )
        publish.assert_called_once_with(
            repo, 7, "current", "bot", "neutral", "Awaiting review"
        )

    def test_unassociated_run_looks_up_its_head_branch(self):
        run = {
            "id": 15,
            "pull_requests": [],
            "head_branch": "review/cli&docs",
            "head_repository": {"full_name": "o/r"},
        }
        event = {"workflow_run": run}
        matches = [
            {"number": 4, "head": {"repo": {"full_name": "o/r"}}},
            {"number": 9, "head": {"repo": {"full_name": "o/another"}}},
        ]
        with patch.object(gate, "pages", return_value=matches) as pages:
            self.assertEqual(
                gate.affected_pr_numbers("repos/o/r", "workflow_run", event), [4]
            )
            pages.assert_called_once_with(
                "repos/o/r/pulls?state=open&base=main&per_page=100&head=o%3Areview%2Fcli%26docs"
            )
            pages.return_value = []
            self.assertEqual(
                gate.affected_pr_numbers("repos/o/r", "workflow_run", event), []
            )
            self.assertEqual(pages.call_count, 2)

    def test_only_manual_runs_sweep_open_prs(self):
        with patch.object(gate, "pages", return_value=[{"number": 4}]) as pages:
            self.assertEqual(
                gate.affected_pr_numbers(
                    "repos/o/r", "workflow_run", {"workflow_run": {"id": 15}}
                ),
                [],
            )
            self.assertEqual(gate.affected_pr_numbers("repos/o/r", "push", {}), [])
            pages.assert_not_called()
            self.assertEqual(
                gate.affected_pr_numbers("repos/o/r", "workflow_dispatch", {}), [4]
            )
            pages.assert_called_once_with(
                "repos/o/r/pulls?state=open&base=main&per_page=100"
            )


if __name__ == "__main__":
    unittest.main()

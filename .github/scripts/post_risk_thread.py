"""Post the review attempt's endorsement thread and record GitHub's comment ID."""

import json
import os
import subprocess
from pathlib import Path

from agent_approval import api, assessment_body


def diff_anchor(merge_base, head):
    # Prefer a path on the head. A deletion-only diff has a file on the left.
    for diff_filter, side in (("d", "RIGHT"), ("D", "LEFT")):
        paths = subprocess.check_output(
            [
                "git",
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                f"--diff-filter={diff_filter}",
                merge_base,
                head,
                "--",
            ]
        )
        if paths:
            return paths.split(b"\0", 1)[0].decode(), side
    raise ValueError("No changed file for the assessment thread")


def main():
    pr = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())["pull_request"]
    head = pr["head"]["sha"]
    repo = os.environ["GITHUB_REPOSITORY"]
    run_id = os.environ["GITHUB_RUN_ID"]
    run_url = f"{os.environ['GITHUB_SERVER_URL']}/{repo}/actions/runs/{run_id}"
    assessment = json.loads(os.environ["ASSESSMENT"])
    body = assessment_body(
        assessment, head, run_id, os.environ["GITHUB_RUN_ATTEMPT"], run_url
    )
    path, side = diff_anchor(os.environ["MERGE_BASE"], head)
    comment = api(
        f"repos/{repo}/pulls/{pr['number']}/comments",
        payload={
            "commit_id": head,
            "path": path,
            "side": side,
            "subject_type": "file",
            "body": body,
        },
    )
    assessment["base"] = pr["base"]["sha"]
    assessment["risk_comment_id"] = comment["id"]
    (Path(os.environ["RUNNER_TEMP"]) / "assessment.json").write_text(
        json.dumps(assessment, ensure_ascii=False), encoding="utf-8"
    )


if __name__ == "__main__":
    main()

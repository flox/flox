"""Reconcile main's PRs from the trusted default-branch workflow."""

import io
import json
import os
import re
import subprocess
import sys
import zipfile
from pathlib import Path
from urllib.parse import quote

from agent_review_policy import POLICY, policy_blocker, read_owners

CHECK_NAME = "flox-review[bot] decision"
AWAITING_ENDORSEMENT = "Awaiting an owner's low risk rating in the assessment thread"


def api(path, *, payload=None, paginate=False, method=None):
    args = ["gh", "api", path]
    if method:
        args.extend(["--method", method])
    if paginate:
        args.extend(["--paginate", "--slurp"])
    if payload is not None:
        args.extend(["--input", "-"])
    result = subprocess.run(
        args,
        input=json.dumps(payload) if payload is not None else None,
        capture_output=True,
        text=True,
    )
    if result.returncode:
        print(result.stderr.rstrip(), file=sys.stderr)
        result.check_returncode()
    return json.loads(result.stdout)


def pages(path):
    return [item for page in api(path, paginate=True) for item in page]


def outstanding_change_requests(reviews):
    objections = set()
    for review in reviews:
        login = review["user"]["login"].lower()
        if review["state"] == "CHANGES_REQUESTED":
            objections.add(login)
        elif review["state"] in {"APPROVED", "DISMISSED"}:
            objections.discard(login)
    return objections


def assessment_body(result, head, run_id, attempt, run_url):
    risk, severity, reason = (
        result[k] for k in ("risk", "highest_severity", "rationale")
    )
    if (
        risk not in ("low", "medium", "high")
        or severity not in ("none", "minor", "important", "critical")
        or not isinstance(reason, str)
        or not 0 < len(reason.strip()) <= 2000
    ):
        raise ValueError("Invalid assessment")
    return (
        f"**Claude risk assessment · {risk}**\n\n{reason}\n\nHighest finding severity: {severity}.\n\n"
        f"Reviewed {head} · [review run {run_id}, attempt {attempt}]"
        f"({run_url}/attempts/{attempt})\n\n"
        "Reply with exactly `low`, `medium`, or `high` on the first line. "
        "You can explain your rating on a following line."
    )


def assessment(repo, number, head, base):
    runs = api(
        f"{repo}/actions/workflows/claude-review.yml/runs"
        f"?head_sha={head}&event=pull_request&per_page=100"
    )
    run = next(
        (
            r
            for r in runs["workflow_runs"]
            if any(
                p["number"] == number
                and p["head"]["sha"] == head
                and p["base"]["ref"] == "main"
                for p in r["pull_requests"]
            )
        ),
        None,
    )
    if not run or run["conclusion"] != "success":
        return None
    name = f"assessment-{number}-{run['run_attempt']}"
    artifacts = api(f"{repo}/actions/runs/{run['id']}/artifacts?name={name}")[
        "artifacts"
    ]
    if len(artifacts) != 1 or artifacts[0]["expired"]:
        return None
    artifact = artifacts[0]
    if artifact["size_in_bytes"] > 32768:
        raise ValueError("Oversize assessment")
    archive = subprocess.check_output(
        ["gh", "api", f"{repo}/actions/artifacts/{artifact['id']}/zip"]
    )
    with zipfile.ZipFile(io.BytesIO(archive)) as z:
        info = z.getinfo("assessment.json")
        if info.file_size > 16384:
            raise ValueError("Oversize assessment JSON")
        result = json.loads(z.read(info))
    original_base = result["base"]
    if not re.fullmatch("[0-9a-f]{40}", original_base):
        raise ValueError("Invalid assessment base")
    if original_base != base:

        def merge_base(ref):
            return api(f"{repo}/compare/{ref}...{head}?per_page=1")[
                "merge_base_commit"
            ]["sha"]

        if merge_base(original_base) != merge_base(base):
            return None

    comment_id = result.get("risk_comment_id")
    if type(comment_id) is not int or comment_id <= 0:
        return None
    comments = pages(f"{repo}/pulls/{number}/comments?per_page=100")
    # This list is scoped to the PR, including its file-level comments and replies.
    root = next((c for c in comments if c["id"] == comment_id), None)
    expected_body = assessment_body(
        result, head, run["id"], run["run_attempt"], run["html_url"]
    )
    if (
        root is None
        or root.get("in_reply_to_id") is not None
        or root.get("subject_type") != "file"
        or root["user"]["login"] != "github-actions[bot]"
        or root["original_commit_id"] != head
        or root["body"] != expected_body
    ):
        return None

    # GitHub can update review comment metadata without editing the comment.
    node = api(
        "graphql",
        payload={
            "query": "query($id: ID!) { node(id: $id) { ... on PullRequestReviewComment { lastEditedAt } } }",
            "variables": {"id": root["node_id"]},
        },
    )["data"]["node"]
    if node is None or node["lastEditedAt"] is not None:
        return None

    endorsers = set()
    for reply in sorted(comments, key=lambda c: c["id"]):
        if reply.get("in_reply_to_id") != comment_id or reply["user"]["type"] != "User":
            continue
        login = reply["user"]["login"].lower()
        first_line = reply["body"].replace("\r\n", "\n").partition("\n")[0]
        if first_line == "low":
            endorsers.add(login)
        else:
            endorsers.discard(login)
    return result["risk"], result["highest_severity"], endorsers


def evaluate(repo, pr, owners, bot, reviews):
    number = pr["number"]
    head = pr["head"]["sha"]
    path = f"{repo}/pulls/{number}"
    if pr["draft"]:
        return False, "Draft pull request"
    if (pr["head"]["repo"] or {}).get("full_name") != repo.removeprefix("repos/"):
        return False, "Fork PRs are ineligible for bot approval"
    objections = outstanding_change_requests(reviews)
    print(f"PR #{number}: outstanding change requests from {sorted(objections)}")
    if objections:
        return False, "A reviewer requested changes"
    files = pages(f"{path}/files?per_page=100")
    if not files or len(files) != pr["changed_files"]:
        raise ValueError("Incomplete changed file list")
    paths = {f[k] for f in files for k in ("filename", "previous_filename") if k in f}
    blocker = policy_blocker(pr["user"]["login"], owners, paths)
    if blocker:
        return False, blocker
    result = assessment(repo, number, head, pr["base"]["sha"])
    if result is None:
        return False, "Awaiting a completed Claude assessment for the current changes"
    risk, severity, endorsers = result
    print(
        f"PR #{number}: risk {risk}, highest finding {severity}, endorsements {sorted(endorsers)}"
    )
    if severity not in ("none", "minor"):
        return False, f"{severity.capitalize()} review finding blocks bot approval"
    if risk != "low":
        return False, f"{risk.capitalize()} merge risk blocks bot approval"
    if owners.isdisjoint(endorsers):
        return False, AWAITING_ENDORSEMENT
    dismissed = {
        str(r["id"])
        for r in reviews
        if r["user"]["login"] == bot
        and r["state"] == "DISMISSED"
        and r["commit_id"] == head
    }
    if dismissed:
        # The app can restore its own withdrawn approval after a fresh endorsement.
        withdrawn = {
            str(event["dismissed_review"]["review_id"])
            for event in pages(f"{repo}/issues/{number}/timeline?per_page=100")
            if event["event"] == "review_dismissed"
            and (event.get("actor") or {}).get("login") == bot
        }
        if dismissed - withdrawn:
            return (
                False,
                "Bot approval dismissed by a reviewer",
            )
    if not any(
        r["user"]["login"] == bot
        and r["state"] == "APPROVED"
        and r["commit_id"] == head
        for r in reviews
    ):
        api(
            f"{path}/reviews",
            payload={
                "commit_id": head,
                "event": "APPROVE",
                "body": "Owner-authored change with an endorsed low-risk assessment.",
            },
        )
    return True, "Owner-authored, low risk and endorsed"


def withdraw_approvals(path, reviews, bot, head, allowed, reason):
    for review in reviews:
        if review["user"]["login"] != bot or review["state"] != "APPROVED":
            continue
        if review["commit_id"] == head and allowed:
            continue
        # A push can race reconciliation. Leave the new head to its own run.
        if api(path)["head"]["sha"] != head:
            return
        message = (
            reason
            if review["commit_id"] == head
            else "A new commit needs fresh review."
        )
        api(
            f"{path}/reviews/{review['id']}/dismissals",
            method="PUT",
            payload={"message": message},
        )


def publish(repo, number, head, slug, conclusion, reason):
    external_id = f"flox-review-pr-{number}"
    url = f"{repo}/commits/{head}/check-runs?filter=all&per_page=100"
    existing = next(
        (
            check
            for page in api(url, paginate=True)
            for check in page["check_runs"]
            if check["external_id"] == external_id and check["app"]["slug"] == slug
        ),
        None,
    )

    if (
        existing
        and existing["conclusion"] == conclusion
        and existing["output"]["title"] == reason
    ):
        return

    job_url = os.environ["DECISION_JOB_URL"]
    summary = (
        f"PR #{number} at `{head}`\n\n[Open the decision job log on main]({job_url})"
    )
    payload = {
        "name": CHECK_NAME,
        "status": "completed",
        "conclusion": conclusion,
        "output": {"title": reason, "summary": summary},
        "details_url": job_url,
    }
    if existing:
        api(f"{repo}/check-runs/{existing['id']}", method="PATCH", payload=payload)
    else:
        api(
            f"{repo}/check-runs",
            payload={
                **payload,
                "head_sha": head,
                "external_id": external_id,
            },
        )


def affected_pr_numbers(repo, event_name, event):
    open_prs = f"{repo}/pulls?state=open&base=main&per_page=100"
    if event_name == "workflow_dispatch":
        return [pr["number"] for pr in pages(open_prs)]
    if event_name != "workflow_run":
        return []

    run = event["workflow_run"]
    associated = run.get("pull_requests")
    if associated:
        return sorted({pr["number"] for pr in associated})

    head_repo = (run.get("head_repository") or {}).get("full_name")
    branch = run.get("head_branch")
    if head_repo and branch:
        owner = head_repo.split("/", 1)[0]
        head = quote(f"{owner}:{branch}", safe="")
        matches = [
            pr["number"]
            for pr in pages(f"{open_prs}&head={head}")
            if (pr["head"]["repo"] or {}).get("full_name", "").lower()
            == head_repo.lower()
        ]
        if matches:
            return matches
    print(f"No open PR targeting main found for workflow run {run['id']}.")
    return []


def main():
    repo = "repos/" + os.environ["GITHUB_REPOSITORY"]
    slug = os.environ["APP_SLUG"]
    bot = slug + "[bot]"
    owners = read_owners(POLICY.read_text())
    failed = False
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    for number in affected_pr_numbers(repo, os.environ["GITHUB_EVENT_NAME"], event):
        path = f"{repo}/pulls/{number}"
        try:
            pr = api(path)
        except subprocess.CalledProcessError:
            failed = True
            continue
        if pr["state"] != "open" or pr["base"]["ref"] != "main":
            continue
        head = pr["head"]["sha"]
        reviews = None
        try:
            reviews = pages(f"{path}/reviews?per_page=100")
            allowed, reason = evaluate(repo, pr, owners, bot, reviews)
            conclusion = "success" if allowed else "neutral"
        except (
            OSError,
            ValueError,
            KeyError,
            TypeError,
            subprocess.CalledProcessError,
            zipfile.BadZipFile,
        ) as error:
            print(f"PR #{number}: {error}", file=sys.stderr)
            reason = f"Could not verify approval ({type(error).__name__}). See the reconciliation log."
            conclusion = "failure"
            failed = True
        try:
            if reviews is None:
                reviews = pages(f"{path}/reviews?per_page=100")
            withdraw_approvals(
                path, reviews, bot, head, conclusion == "success", reason
            )
        except subprocess.CalledProcessError as error:
            print(f"PR #{number}: {error}", file=sys.stderr)
            conclusion, reason = (
                "failure",
                "Could not withdraw the bot approval. See the reconciliation log.",
            )
            failed = True
        print(f"PR #{number} {head}: {conclusion} — {reason}")
        try:
            publish(repo, number, head, slug, conclusion, reason)
        except subprocess.CalledProcessError as error:
            print(f"Could not publish check for PR #{number}: {error}", file=sys.stderr)
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())

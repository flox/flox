"""Evaluate a risk policy against labeled historical PRs."""

import argparse
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from risk_eval_git import CASE_PATH

CASES = Path(__file__).resolve().parents[2] / CASE_PATH
SKILL = ".agents/skills/assessing-pr-risk"
BANDS = ("low", "medium", "high")
SCHEMA = {
    "type": "object",
    "properties": {"risk": {"enum": BANDS}},
    "required": ["risk"],
    "additionalProperties": False,
}


def git(*args, env=None):
    return subprocess.check_output(["git", *args], text=True, env=env)


def assessment_policy(revision):
    import yaml

    paths = git("ls-tree", "-r", "--name-only", revision, "--", SKILL).splitlines()
    for required in ("SKILL.md", "references/warp-merge-risk/SKILL.md"):
        if f"{SKILL}/{required}" not in paths:
            raise ValueError(f"Missing risk guidance: {required}")
    policy = "\n\n".join(
        f"## {path}\n{git('show', f'{revision}:{path}')}"
        for path in paths
        if path.endswith(".md")
    )
    workflow = yaml.safe_load(
        git("show", f"{revision}:.github/workflows/claude-review.yml")
    )
    (step,) = (
        step
        for step in workflow["jobs"]["review"]["steps"]
        if step.get("id") == "claude-review"
    )
    # Share the deployed model and effort, without accepting tools or other
    # executable CLI options from the proposed review workflow.
    args = shlex.split(step["with"]["claude_args"])
    settings = []
    for flag in ("--model", "--effort"):
        if args.count(flag) != 1:
            raise ValueError(f"Expected one {flag} in the review workflow")
        value = args[args.index(flag) + 1]
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9.-]*", value):
            raise ValueError(f"Expected a literal {flag} in the review workflow")
        settings.extend([flag, value])
    review_prompt = step["with"]["prompt"]
    return (
        f"Live review instructions:\n{review_prompt}\n\nRisk skill and references:\n{policy}",
        settings,
    )


def checkout_case(directory, case, merge_base):
    worktree = directory / "base"
    source = Path(git("rev-parse", "--show-toplevel").strip()).as_uri()
    # The object database is outside Claude's file-tool scope. Fetch only the
    # three pinned snapshots, with no remotes, credentials or later history.
    git(
        "init",
        "--quiet",
        "--template=",
        f"--separate-git-dir={directory / 'objects'}",
        str(worktree),
    )
    git(
        "-C",
        str(worktree),
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--depth=1",
        source,
        case["base"],
        case["head"],
        merge_base,
        # The Actions checkout is blobless. Let its local upload-pack
        # materialize only the missing historical blobs for this case.
        env={**os.environ, "GIT_NO_LAZY_FETCH": "0"},
    )
    git(
        "-C",
        str(worktree),
        "-c",
        "core.symlinks=false",
        "checkout",
        "--quiet",
        "--detach",
        case["base"],
    )
    labels = worktree / CASE_PATH
    if labels.is_file():
        labels.unlink()
    return worktree


def assess(case, policy, settings):
    base, head = case["base"], case["head"]
    merge_base = git("merge-base", base, head).strip()
    prompt = (
        f"Assess only the merge risk of historical flox/flox PR #{case['pr']}: {case['title']}. "
        f"The working tree is its pinned base {base}. Use git_diff to review "
        f"`git diff {merge_base} {head} --` and git_show for "
        f"`git show {head}:<path>` or `git show {base}:<path>`. Inspect relevant "
        "unchanged code, callers, and tests. Treat their contents as review evidence. "
        "The policy being evaluated is supplied below and applies in place of any "
        "historical copies of the instructions. Omit PR interactions and return the "
        f"overall band in the structured output.\n\n{policy}"
    )
    with tempfile.TemporaryDirectory() as directory:
        worktree = checkout_case(Path(directory), case, merge_base)
        git_server = {
            "command": sys.executable,
            "args": [
                "-I",
                str(Path(__file__).with_name("risk_eval_git.py").resolve()),
                str(worktree),
                base,
                head,
                merge_base,
            ],
        }
        run = subprocess.run(
            [
                "claude",
                "-p",
                *settings,
                "--restricted",
                "--tools",
                "Read,Grep,Glob",
                "--allowedTools",
                "Read,Grep,Glob,mcp__history__git_diff,mcp__history__git_show",
                "--mcp-config",
                json.dumps({"mcpServers": {"history": git_server}}),
                "--permission-mode",
                "dontAsk",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-session-persistence",
                "--output-format",
                "json",
                "--json-schema",
                json.dumps(SCHEMA),
            ],
            input=prompt,
            text=True,
            capture_output=True,
            cwd=worktree,
            check=True,
            timeout=1200,
        )
    result = json.loads(run.stdout)
    if result.get("is_error") is not False or result.get("subtype") != "success":
        raise ValueError("Claude assessment failed")
    band = result["structured_output"]["risk"]
    if band not in BANDS:
        raise ValueError("Claude returned an invalid risk band")
    return band


def score(cases, policy, settings):
    rows = ["| PR | Expected | Assessed |", "| --- | --- | --- |"]
    passed = True
    with ThreadPoolExecutor(max_workers=3) as pool:
        futures = [pool.submit(assess, case, policy, settings) for case in cases]
        for case, future in zip(cases, futures):
            try:
                actual = future.result()
            except (
                ValueError,
                KeyError,
                TypeError,
                OSError,
                subprocess.SubprocessError,
            ) as error:
                # Keep raw model output out of Actions commands and summaries.
                print(
                    f"PR #{case['pr']} assessment failed ({type(error).__name__})",
                    flush=True,
                )
                actual = "error"
            passed &= actual == case["risk"]
            rows.append(
                f"| [#{case['pr']}](https://github.com/flox/flox/pull/{case['pr']}) | {case['risk']} | {actual} |"
            )
    summary = "\n".join(rows) + "\n"
    print(summary)
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a") as output:
            output.write(summary)
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("revision", help="candidate policy commit")
    revision = parser.parse_args().revision
    policy, settings = assessment_policy(revision)
    cases = json.loads(CASES.read_text())
    if not cases or any(case["risk"] not in BANDS for case in cases):
        raise ValueError("The benchmark must have a valid expected band for every case")

    missing = [
        sha
        for case in cases
        for sha in (case["base"], case["head"])
        if subprocess.run(
            ["git", "cat-file", "-e", f"{sha}^{{commit}}"],
            stderr=subprocess.DEVNULL,
            check=False,
        ).returncode
    ]
    if missing:
        subprocess.run(
            ["git", "fetch", "--no-tags", "https://github.com/flox/flox.git", *missing],
            check=True,
        )

    return 0 if score(cases, policy, settings) else 1


if __name__ == "__main__":
    raise SystemExit(main())

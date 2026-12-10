"""Owner and path policy shared by repeat Claude reviews and bot approval."""

import os
import re
import subprocess
from pathlib import Path

POLICY = Path(".github/flox-bot-codeowners")


def read_owners(contents):
    handles = contents.split()
    if not handles or not all(re.fullmatch(r"@[A-Za-z0-9-]+", h) for h in handles):
        raise ValueError("Expected a list of GitHub user handles")
    return {handle[1:].lower() for handle in handles}


def policy_blocker(author, owners, paths):
    protected = sorted(
        p
        for p in paths
        if p.startswith((".github/", ".agents/", ".claude/"))
        or p.split("/")[-1] == "AGENTS.md"
    )
    if protected:
        return f"Bot approval is disabled for `{protected[0]}`"
    if author.lower() not in owners:
        return "The author is not in the owner list"
    return None


def review_on_push(author, base, head):
    # With renames disabled both the removed and added path are checked.
    changed = subprocess.check_output(
        ["git", "diff", "--no-renames", "--name-only", "-z", base, head, "--"]
    )
    paths = os.fsdecode(changed).split("\0")[:-1]
    return policy_blocker(author, read_owners(POLICY.read_text()), paths) is None


if __name__ == "__main__":
    eligible = review_on_push(
        os.environ["PR_AUTHOR"], os.environ["MERGE_BASE"], os.environ["HEAD_SHA"]
    )
    print(f"eligible={str(eligible).lower()}")

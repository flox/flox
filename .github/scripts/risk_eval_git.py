"""Read-only Git source access for a single historical assessment."""

import subprocess
import sys

CASE_PATH = ".github/risk-eval/cases.json"


def read_git(repo, *args, offset):
    if offset < 0:
        raise ValueError("Offset must be nonnegative")
    result = subprocess.check_output(
        ["git", "-C", repo, *args], text=True, errors="replace"
    )
    end = offset + 24000
    page = result[offset:end]
    if end < len(result):
        page += f"\n[More output: call again with offset={end}]"
    return page


def validate_path(path):
    if any(part in {"", ".", ".."} for part in path.split("/")) or path == CASE_PATH:
        raise ValueError("Use a repository-relative source path")


def show(repo, revisions, revision, path, offset=0):
    if revision not in revisions:
        raise ValueError("Use a supplied historical commit SHA")
    validate_path(path)
    obj = f"{revision}:{path}"
    if subprocess.check_output(
        ["git", "-C", repo, "cat-file", "-t", obj], text=True
    ).strip() not in {"blob", "tree"}:
        raise ValueError("Use a tracked file or directory")
    return read_git(repo, "show", "--no-textconv", obj, offset=offset)


def diff(repo, merge_base, head, path="", offset=0):
    paths = [":/", f":(top,exclude){CASE_PATH}"]
    if path:
        validate_path(path)
        paths[0] = f":(top,literal){path}"
    return read_git(
        repo,
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        merge_base,
        head,
        "--",
        *paths,
        offset=offset,
    )


def main():
    from mcp.server.fastmcp import FastMCP

    repo, base, head, merge_base = sys.argv[1:]
    server = FastMCP("Historical Git")

    @server.tool()
    def git_show(revision: str, path: str, offset: int = 0) -> str:
        """Read git show <revision>:<path>. Use offset to continue long outputs."""
        return show(repo, (base, head, merge_base), revision, path, offset)

    @server.tool()
    def git_diff(path: str = "", offset: int = 0) -> str:
        """Read git diff <merge-base> <head> -- [path] for the case's pinned commits."""
        return diff(repo, merge_base, head, path, offset)

    server.run()


if __name__ == "__main__":
    main()

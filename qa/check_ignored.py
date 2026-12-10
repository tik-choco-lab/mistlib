"""Check the ignored Rust test allowlist without executing tests."""

import json
from pathlib import Path
import subprocess

from gate import load, require


def ignored_identities(listing):
    # Nextest's JUnit classname is its binary ID (package for library tests,
    # package::target for integration tests); name is the full libtest name.
    # Even with --run-ignored only, the JSON listing includes non-ignored tests.
    return {
        f"{suite['binary-id']}:{name}"
        for suite in listing["rust-suites"].values()
        for name, case in suite["testcases"].items()
        if case["ignored"]
    }


def check(listing, policy):
    allowed = policy.get("tests", [])
    require(policy.get("schema") == 1 and type(allowed) is list and len(allowed) == len(set(allowed)), "invalid ignored-test policy")
    allowed = set(allowed)
    skipped = ignored_identities(listing)
    require(skipped == allowed, f"ignored tests changed; unexpected={sorted(skipped - allowed)}, missing={sorted(allowed - skipped)}")
    return {"ignored": len(skipped)}


NEXTEST_HINT = (
    "cargo-nextest is required for the ignored-test check but was not found; "
    "install it with `cargo install cargo-nextest --version 0.9.148 --locked` "
    "(the version pinned in GitHub Actions)"
)


def require_nextest(root, run=subprocess.run):
    try:
        run(["cargo", "nextest", "--version"], cwd=root, check=True,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except (FileNotFoundError, subprocess.CalledProcessError):
        raise ValueError(NEXTEST_HINT) from None


if __name__ == "__main__":
    qa = Path(__file__).resolve().parent
    try:
        require_nextest(qa.parent)
        listing = subprocess.run(
            ["cargo", "nextest", "list", "--workspace", "--features", "mistlib-core/sim",
             "--locked", "--run-ignored", "only", "--message-format", "json"],
            cwd=qa.parent, check=True, stdout=subprocess.PIPE, text=True,
        )
        print(check(json.loads(listing.stdout), load(qa / "ignored-tests.json")))
    except (ValueError, subprocess.CalledProcessError, FileNotFoundError) as error:
        raise SystemExit(str(error)) from None

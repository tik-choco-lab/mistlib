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


if __name__ == "__main__":
    qa = Path(__file__).resolve().parent
    try:
        listing = subprocess.run(
            ["cargo", "nextest", "list", "--workspace", "--features", "mistlib-core/sim",
             "--locked", "--run-ignored", "only", "--message-format", "json"],
            cwd=qa.parent, check=True, stdout=subprocess.PIPE, text=True,
        )
        print(check(json.loads(listing.stdout), load(qa / "ignored-tests.json")))
    except (ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error)) from None

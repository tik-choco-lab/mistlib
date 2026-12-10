"""The local runner offers exactly the browsers the release policy names."""

import json
from pathlib import Path
import unittest

import local


class LocalBrowsersTest(unittest.TestCase):
    def test_required_then_record_only_browsers_are_selectable(self):
        policy = json.loads(Path(__file__).with_name("policy.json").read_text())
        self.assertEqual(local.BROWSERS, policy["browsers"] + policy["advisoryBrowsers"])
        self.assertEqual(local.BROWSERS, ["chromium", "firefox", "webkit"])


if __name__ == "__main__":
    unittest.main()

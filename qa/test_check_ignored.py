import json
import unittest

from check_ignored import check, ignored_identities


LISTING = json.loads('''{
    "test-count": 3,
    "rust-suites": {
        "mistlib-native": {
            "binary-id": "mistlib-native",
            "testcases": {
                "signaling::nostr::tests::live_relay": {
                    "kind": "test", "ignored": true, "filter-match": {"status": "matches"}
                },
                "signaling::nostr::tests::required": {
                    "kind": "test", "ignored": false, "filter-match": {"status": "mismatch", "reason": "ignored"}
                }
            }
        },
        "mistlib-native::loopback_media": {
            "binary-id": "mistlib-native::loopback_media",
            "testcases": {
                "media_test": {"kind": "test", "ignored": true, "filter-match": {"status": "matches"}}
            }
        },
        "mistlib-core": {
            "binary-id": "mistlib-core",
            "testcases": {}
        }
    }
}''')

LIBRARY = "mistlib-native:signaling::nostr::tests::live_relay"
INTEGRATION = "mistlib-native::loopback_media:media_test"


class IgnoredTest(unittest.TestCase):
    def test_junit_identities_include_only_ignored_tests(self):
        self.assertEqual(ignored_identities(LISTING), {LIBRARY, INTEGRATION})
        self.assertEqual(check(LISTING, {"schema": 1, "tests": [INTEGRATION, LIBRARY]}), {"ignored": 2})

    def test_unexpected_ignored_test(self):
        with self.assertRaises(ValueError) as error:
            check(LISTING, {"schema": 1, "tests": [LIBRARY]})
        self.assertEqual(str(error.exception), f"ignored tests changed; unexpected={[INTEGRATION]}, missing=[]")

    def test_missing_ignored_test(self):
        required = "mistlib-native:signaling::nostr::tests::required"
        with self.assertRaises(ValueError) as error:
            check(LISTING, {"schema": 1, "tests": [LIBRARY, INTEGRATION, required]})
        self.assertEqual(str(error.exception), f"ignored tests changed; unexpected=[], missing={[required]}")

    def test_invalid_policy(self):
        for policy in ({"schema": 2}, {"schema": 1, "tests": LIBRARY},
                       {"schema": 1, "tests": [LIBRARY, LIBRARY]}):
            with self.subTest(policy=policy), self.assertRaisesRegex(ValueError, "invalid ignored-test policy"):
                check(LISTING, policy)

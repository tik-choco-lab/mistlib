import unittest

from qmux_room import SCENARIOS, analyze, markdown, ok, stream

CUT, NOTICED, BACK = 10, 17, 19
EVENTS = [[CUT + 7, "disconnected"], [CUT + 9, "connected"]]


def room(scenario, lose=(), repeat=(), events=None, path_after=None):
    """Reports of a room where messages leave once a second and arrive 1 ms later.

    `lose` and `repeat` hold (from, to, seq). By default nothing arrives on a broken pair.
    """
    scenario = SCENARIOS[scenario]
    times = list(range(1, 30))
    peers = {me: {"cut": CUT if me == "b" else None, "sent": {}, "received": {}, "events": [], "routes": []}
             for me in scenario.peers}
    for pair in scenario.pairs():
        before, after = scenario.path(pair, False), scenario.path(pair, True)
        for me, other in (pair, pair[::-1]):
            peers[me]["sent"][other] = times
            down = range(CUT, BACK if after else 99) if before != after else ()
            got = [[seq, at + 0.001] for seq, at in enumerate(times)
                   if at not in down and (me, other, seq) not in lose]
            got += [[seq, 40] for who, to, seq in repeat if (who, to) == (me, other)]
            peers[other]["received"][me] = got
            if before != after:
                peers[me]["events"] += [[*event, other] for event in EVENTS[:2 if after else 1]]
    for who, event in events or ():
        peers[who]["events"].append(event)
    for me, peer in peers.items():
        for stamp, cut in ((1, False), (25, True)):
            peer["routes"].append([stamp, {
                other: ["connected", scenario.path(me + other, cut), None]
                for other in scenario.peers if other != me}])
        for other, path in (path_after or {}).get(me, {}).items():
            peer["routes"][-1][1][other][1] = path
    return scenario, peers


def judge(*args, **kwargs):
    result = analyze(*room(*args, **kwargs))
    rows = result["pairs"].values()
    return result, all(r["link_ok"] for r in rows), all(r["delivery_ok"] is not False for r in rows)


class ScenarioTests(unittest.TestCase):
    def test_paths_follow_udp_and_configuration(self):
        mixed, plain, control = SCENARIOS["mixed4"], SCENARIOS["c-without-qmux"], SCENARIOS["no-qmux"]
        self.assertEqual([mixed.path(p, False) for p in ("ab", "ac", "ad", "bd")],
                         ["iceQuic", "qmux", "iceQuic", "iceQuic"])
        self.assertEqual([mixed.path(p, True) for p in ("ab", "bc", "ad", "bd")],
                         ["qmux", "qmux", "iceQuic", "qmux"])
        self.assertEqual([plain.path(p, True) for p in ("ab", "ac", "bc")], ["qmux", "iceQuic", None])
        self.assertEqual([control.path(p, True) for p in ("ab", "ac")], [None, "iceQuic"])


class StreamTests(unittest.TestCase):
    def test_messages_count_in_the_period_they_were_sent_in(self):
        sent = [0, 1, 2, 3, 4]
        periods = {"before": (0, 2), "after": (2, 9)}
        result = stream(sent, [[0, 5], [3, 5], [2, 5.5], [3, 6]], periods)
        self.assertEqual(result["before"], {"sent": 2, "missing": 1, "duplicates": 0,
                                            "out_of_order": 0, "max_delay_ms": 5000})
        self.assertEqual(result["after"], {"sent": 3, "missing": 1, "duplicates": 1,
                                           "out_of_order": 1, "max_delay_ms": 3500})


class AnalyzeTests(unittest.TestCase):
    def test_loss_during_the_outage_is_reported_but_not_a_failure(self):
        result, links, delivery = judge("mixed")
        self.assertTrue(links and delivery)
        self.assertEqual({name: (row["sent"], row["missing"]) for name, row in result["streams"]["ab"].items()},
                         {"before": (9, 0), "unnoticed": (7, 7), "reconnecting": (2, 2), "after": (11, 0)})
        self.assertEqual(result["pairs"]["ab"]["reconnected_ms"], 9000)
        self.assertEqual(result["streams"]["ac"]["after"]["sent"], 20)

    def test_reconnecting_does_not_hide_lost_messages(self):
        _, links, delivery = judge("mixed", lose=[("a", "b", 25)])
        self.assertEqual((links, delivery), (True, False))

    def test_a_link_that_does_not_come_back_fails_apart_from_delivery(self):
        scenario, peers = room("mixed")
        peers["a"]["events"] = peers["a"]["events"][:1]
        row = analyze(scenario, peers)["pairs"]["ab"]
        self.assertFalse(row["link_ok"])
        self.assertIsNone(row["delivery_ok"])

    def test_flapping_or_the_wrong_path_is_not_a_clean_recovery(self):
        _, links, _ = judge("mixed", events=[("a", [24, "disconnected", "b"]), ("a", [25, "connected", "b"])])
        self.assertFalse(links)
        _, links, _ = judge("mixed", path_after={"b": {"a": "peerRelay"}})
        self.assertFalse(links)

    def test_peers_that_keep_their_link_may_not_lose_or_notice_anything(self):
        for changes, expected in [
            ({"lose": [("a", "c", 12)]}, (True, False)),
            ({"lose": [("c", "a", 2)]}, (True, False)),
            ({"repeat": [("a", "c", 12)]}, (True, False)),
            ({"events": [("c", [12, "disconnected", "a"])]}, (False, True)),
        ]:
            with self.subTest(changes):
                self.assertEqual(judge("mixed", **changes)[1:], expected)

    def test_a_pair_without_qmux_is_expected_to_stay_apart(self):
        result, links, delivery = judge("c-without-qmux")
        self.assertTrue(links and delivery)
        self.assertIsNone(result["pairs"]["bc"]["delivery_ok"])
        self.assertTrue(judge("no-qmux")[1])


class ReportTests(unittest.TestCase):
    def test_failed_trials_stay_visible(self):
        good = {"scenario": "mixed", "trial": 1, "links_ok": True, "delivery_ok": True, **analyze(*room("mixed"))}
        bad = {"scenario": "mixed", "trial": 2, "error": "the room did not connect completely"}
        self.assertTrue(ok(good))
        self.assertFalse(ok(bad))
        text = markdown([good, bad])
        self.assertIn("| mixed | a-b | iceQuic → qmux | 1/1 | 7000–7000 | 9000–9000 |", text)
        self.assertIn("| mixed | a-b | unnoticed | 14 | 14 | 0 | 0 | — |", text)
        self.assertIn("- mixed #2: the room did not connect completely", text)


if __name__ == "__main__":
    unittest.main()

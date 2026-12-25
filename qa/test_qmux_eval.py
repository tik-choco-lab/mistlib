import unittest

from qmux_eval import (
    PHASES, arm_config, container_command, finish_result, markdown, observed_path,
    percentiles, trial_matrix,
)


class MatrixTests(unittest.TestCase):
    def test_cartesian_matrix_preserves_selection_order(self):
        matrix = trial_matrix(" quic, webrtc ", "loss,open", "none,tls", 2)
        self.assertEqual(len(matrix), 16)
        self.assertEqual(matrix[:5], [
            ("quic", "loss", "none", 1),
            ("quic", "loss", "none", 2),
            ("quic", "loss", "tls", 1),
            ("quic", "loss", "tls", 2),
            ("quic", "open", "none", 1),
        ])
        self.assertEqual(matrix[-1], ("webrtc", "open", "tls", 2))
        self.assertEqual(trial_matrix("qmux", "loss-tcp,nat-tcp", "peer", 1),
                         [("qmux", "loss-tcp", "peer", 1), ("qmux", "nat-tcp", "peer", 1)])

    def test_invalid_or_duplicate_selections_and_trial_count(self):
        for args in [("sctp", "open", "none", 1), ("quic,quic", "open", "none", 1),
                     ("quic", "open,", "none", 1), ("quic", "open", "dtls", 1),
                     ("quic", "open", "none", 0)]:
            with self.subTest(args=args), self.assertRaises(ValueError):
                trial_matrix(*args)

    def test_plain_configs_for_current_and_prospective_transports(self):
        self.assertEqual(arm_config("webrtc", "192.0.2.4", "open"), {"webrtcIceQuic": False})
        self.assertEqual(arm_config("quic", "192.0.2.4", "open"), {})
        self.assertEqual(arm_config("qmux", "192.0.2.4", "tcp443"),
                         {"webrtcQmux": True, "webrtcQmuxPort": 443,
                          "webrtcQmuxAddresses": ["192.0.2.4:443"]})


class SummaryTests(unittest.TestCase):
    def test_percentiles_use_median_and_nearest_rank(self):
        self.assertEqual(percentiles([]), {"p50": None, "p95": None, "p99": None})
        self.assertEqual(percentiles([0]), {"p50": 0, "p95": 0, "p99": 0})
        self.assertEqual(percentiles(reversed(range(1, 21))), {"p50": 10.5, "p95": 19, "p99": 20})
        self.assertEqual(percentiles([7, 1, 5]), {"p50": 5, "p95": 7, "p99": 7})

    def test_summary_keeps_failures_in_denominator(self):
        group = {"arm": "quic", "condition": "udp-blocked", "turn": "none"}
        report = markdown([
            {**group, "connected": False, "success": False, "peers": [{}, {}]},
            {**group, "connected": True, "success": False,
             "peers": [{"connect_ms": 123}, {"connect_ms": 90}]},
        ])
        self.assertIn("| quic | udp-blocked | none | 2 | 50% | 0% | 123.00 / 123.00 |", report)
        self.assertIn("| — | — | — | — | — | — |", report)

    def test_report_shows_path_tail_and_resources(self):
        def peer(p99, cpu, received):
            return {"connect_ms": 10, "path": "qmux",
                    "phases": {name: {"rtt_ms": {"p50": 1, "p95": 2, "p99": p99}} for name in PHASES},
                    "bulk": {"received_messages": received, "mbit_s": 8},
                    "usage": {"cpu_s": cpu, "peak_rss_kib": 2048,
                              "interface_bytes": {"eth0": {"tx": 32768}, "lo": {"tx": 9}}}}

        report = markdown([{"arm": "qmux", "condition": "loss-tcp", "turn": "none", "connected": True,
                            "success": True, "peers": [peer(3, 1, 0), peer(4, 2, 1)]}])
        self.assertIn("| qmux | loss-tcp | none | qmux | 4.00 | 4.00 | 4.00 | 4.00 |"
                      " 2.00 / 2.00 | 2.00 / 2.00 | 2.00 / 2.00 |", report)

    def test_path_uses_first_active_route_when_join_stats_are_stale(self):
        peer = {"routes_at_connect": [{"path": None}],
                "route_history": [{"routes": [{"path": None}]}, {"routes": [{"path": "iceQuic"}]}],
                "routes_after": [{"path": "webrtc"}]}
        self.assertEqual(observed_path(peer), "iceQuic")
        self.assertEqual(observed_path({"routes_at_connect": [], "routes_after": [{"path": "webrtc"}]}),
                         "webrtc")
        self.assertIsNone(observed_path({"routes_at_connect": [{"path": None}]}))

    def test_recovery_uses_post_cut_echoes_from_both_peers(self):
        def peer(cut, arrival):
            return {
                "cut_at": cut,
                "phases": {name: {"sent": 1, "received": 1, "echoed": 1} for name in PHASES},
                "bulk": {"received_messages": 1},
                "recovery_echoes": {"recovery_unreliable": [(9.5, 10.1), (10.125, arrival)],
                                    "recovery_reliable": [(9.5, 10.2)]},
            }

        row = {"arm": "quic", "condition": "udp-cut", "peers": [peer(9.9, 10.25), peer(10, 10.5)]}
        finish_result(row)
        self.assertTrue(row["success"])
        self.assertEqual(row["recovery_ms"], 500)
        self.assertIsNone(row["peers"][0]["recovery_by_method_ms"]["recovery_reliable"])


class ContainerCommandTests(unittest.TestCase):
    def test_host_tools_and_library_are_mounted_read_only(self):
        cmd = container_command(
            "mistqmux-123-0-peer", "mistqmux-123-0-wan", "192.0.2.4",
            ("python3", "/repo/qa/qmux_eval.py", "peer", "/native.so"),
            host_tools=True, mounts=[("/work tree", "/repo"), ("/build/libmistlib.so", "/native.so")],
            options=("--env", "SSL_CERT_FILE=/run/ca.pem"),
        )
        self.assertEqual(cmd[:12], ["docker", "run", "--rm", "--detach", "--name", "mistqmux-123-0-peer",
                                    "--cap-add", "NET_ADMIN", "--network", "mistqmux-123-0-wan",
                                    "--ip", "192.0.2.4"])
        for path in ("/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc/alternatives"):
            self.assertIn(f"type=bind,source={path},target={path},readonly", cmd)
        self.assertIn("type=bind,source=/work tree,target=/repo,readonly", cmd)
        self.assertIn("type=bind,source=/build/libmistlib.so,target=/native.so,readonly", cmd)
        self.assertIn("SSL_CERT_FILE=/run/ca.pem", cmd)
        self.assertNotIn("--privileged", cmd)
        self.assertNotIn("--publish", cmd)
        self.assertEqual(cmd[-5:], ["alpine:3", "python3", "/repo/qa/qmux_eval.py", "peer", "/native.so"])

    def test_turn_uses_its_own_image_and_entrypoint(self):
        cmd = container_command(
            "mistqmux-123-0-turn", "mistqmux-123-0-wan", "192.0.2.3", ["--no-tls"],
            image="coturn/coturn:4.7.0", options=["--entrypoint", "turnserver"],
        )
        self.assertEqual(cmd[-4:], ["--entrypoint", "turnserver", "coturn/coturn:4.7.0", "--no-tls"])
        self.assertNotIn("--mount", cmd)

    def test_turn_route_helper_uses_the_turn_namespace(self):
        cmd = container_command(
            "mistqmux-123-0-turn-route", "container:mistqmux-123-0-turn", None,
            ["ip", "route", "replace", "192.0.2.4/32", "via", "198.51.100.4"],
            host_tools=True, detached=False,
        )
        self.assertIn("--rm", cmd)
        self.assertIn("container:mistqmux-123-0-turn", cmd)
        self.assertNotIn("--detach", cmd)
        self.assertNotIn("--ip", cmd)

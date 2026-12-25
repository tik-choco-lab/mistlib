#!/usr/bin/env python3
"""Three or more native peers in one room while one of them loses UDP.

qmux_eval.py measures one pair. This asks what a pair cannot show: links of one room on
different transports, and whether the peers that keep their links notice anything. Every peer
sends numbered ReliableOrdered messages to every other one the whole time.

Reconnecting and delivering are judged apart. A message belongs to the period it was sent in:
before the cut, while neither the library nor the app knew of it, while reconnecting, or after both
ends of the pair reported PeerConnected again. Only messages sent after that have to arrive on such
a pair. Every message has to arrive on a pair that keeps its link.

Runs in disposable Docker networks and never changes the network of the host.
"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import ctypes as C
import hashlib
from itertools import combinations, permutations
import json
import os
from pathlib import Path
import secrets
import signal
import sys
import tempfile
import time

from qmux_eval import (
    CONNECT_TIMEOUT, HEADER, MAGIC, PING, PYTHON, RELIABLE, ROOT, STOP, SCRIPT, DockerTrial,
    NativePeer, arm_config, checked, emit, firewall, positive, wait_for_listener,
)

ROOM_SCRIPT = "/repo/qa/qmux_room.py"
CONNECTED, DISCONNECTED = 2, 3
INTERVAL = 0.05
SETTLE, BEFORE, DRAIN = 1, 4, 3
QUIC, QMUX = "iceQuic", "qmux"


def udp_drop(how):
    """Rules that stop UDP. With "error" the sender's own system refuses each packet. With "silent"
    packets vanish below it, as when a router on the way drops them."""
    if how == "error":
        return firewall("udp-blocked")
    return """table netdev qmux_room {
    chain in { type filter hook ingress device "eth0" priority 0; policy accept; meta l4proto udp drop; }
    chain out { type filter hook egress device "eth0" priority 0; policy accept; meta l4proto udp drop; }
}
"""


class Scenario:
    """`b` always loses UDP. `tcp` peers never had it, `plain` peers did not enable QMux."""

    def __init__(self, about, peers="abc", tcp="", plain=""):
        self.about, self.peers, self.tcp, self.plain = about, peers, tcp, plain

    def path(self, pair, cut):
        """The direct path a pair should use, or None when it can have none."""
        udp = not set(pair) & set(self.tcp + ("b" if cut else ""))
        if udp:
            return QUIC
        return None if set(pair) & set(self.plain) else QMUX

    def pairs(self):
        return ["".join(pair) for pair in combinations(self.peers, 2)]


SCENARIOS = {
    "all-quic": Scenario("every link starts on ICE+QUIC"),
    "mixed": Scenario("c never had UDP, so its links are on QMux from the start", tcp="c"),
    "mixed4": Scenario("the same with a fourth peer; a-d stays on ICE+QUIC", peers="abcd", tcp="c"),
    "c-without-qmux": Scenario("c did not enable QMux, so b-c cannot reconnect", plain="c"),
    "no-qmux": Scenario("control: nobody enabled QMux", plain="abc"),
}


class RoomPeer(NativePeer):
    """NativePeer that hears every other peer of the room."""

    def __init__(self, path, room):
        super().__init__(path, room, "")

    def on_event(self, kind, room, room_len, other, other_len, data, data_len):
        stamp = time.monotonic()
        if kind in (0, CONNECTED, DISCONNECTED) and C.string_at(room, room_len) == self.room:
            self.events.put((kind, stamp, C.string_at(other, other_len).decode(),
                             C.string_at(data, data_len) if kind == 0 else b""))

    def paths(self):
        room = self.room.decode()
        return {row["id"]: [row.get("state"), row.get("path"), row.get("directState")]
                for row in self.read("get_stats").get("peerRoutes", []) if row.get("room") == room}

    def post(self, other, seq):
        node, data = other.encode(), HEADER.pack(MAGIC, 0, PING, seq)
        self.send_ff(*self.send_scope, node, len(node), data, len(data), RELIABLE)


def peer_main(lib):
    spec = json.loads(input())
    names = {node: name for name, node in spec["ids"].items()}
    me = spec["name"]
    others = [name for name in spec["ids"] if name != me]
    peer = RoomPeer(lib, spec["room"])
    node, config = spec["ids"][me].encode(), json.dumps(spec["config"]).encode()
    if not peer.lib.init_with_config(node, len(node), config, len(config)):
        raise ValueError("init_with_config rejected the config")
    events, received = [], {name: [] for name in others}

    def take(timeout):
        event = peer.event(timeout)
        if not event:
            return
        kind, stamp, sender, data = event
        name = names.get(sender)
        if kind != 0:
            events.append([stamp, "connected" if kind == CONNECTED else "disconnected", name])
        elif name and len(data) == HEADER.size and data.startswith(MAGIC):
            received[name].append([HEADER.unpack(data)[3], stamp])

    emit({"ready": True, "build": peer.read("get_build_info")})
    joined = time.monotonic()
    peer.lib.join_room(peer.room, len(peer.room))
    while (len({name for _, kind, name in events if kind == "connected"}) < len(others)
           and time.monotonic() < joined + CONNECT_TIMEOUT):
        take(0.25)
    seen = {name for _, kind, name in events if kind == "connected"}
    emit({"meshed": len(seen) == len(others), "mesh_ms": (time.monotonic() - joined) * 1000})

    plan = json.loads(input())
    sent, routes = {name: [] for name in others}, []
    due, next_route, cut = plan["start"], plan["start"], None
    while (now := time.monotonic()) < plan["stop"] + DRAIN:
        if plan["cut"] and me == "b" and cut is None and now >= plan["cut"]:
            cut = time.monotonic()
            checked(["nft", "-f", "-"], data=udp_drop(plan["drop"]))
        if now >= next_route:
            paths = {names.get(ident, ident): row for ident, row in peer.paths().items()}
            if not routes or routes[-1][1] != paths:
                routes.append([now, paths])
            next_route = now + 0.1
        if due <= now < plan["stop"]:
            for name in others:
                sent[name].append(time.monotonic())
                peer.post(spec["ids"][name], len(sent[name]) - 1)
            due += INTERVAL
        take(min(0.01, max(0, due - time.monotonic())))
    emit({"done": True, "cut": cut, "sent": sent, "received": received, "events": events,
          "routes": routes})
    # Stay in the room until every peer has reported.
    sys.stdin.readline()
    os._exit(0)


def stream(sent, received, periods):
    """What became of the messages of one direction, by the period they were sent in.

    `periods` maps a name to its half-open [from, to) range of send times.
    """
    counts, highest = Counter(), -1
    delays = {name: [] for name in periods}
    bad = {name: Counter() for name in periods}

    def period(seq):
        return next((name for name, (start, end) in periods.items() if start <= sent[seq] < end), None)

    for seq, stamp in received:
        counts[seq] += 1
        name = period(seq)
        delays[name].append((stamp - sent[seq]) * 1000)
        if counts[seq] > 1:
            bad[name]["duplicates"] += 1
        elif seq < highest:
            bad[name]["out_of_order"] += 1
        highest = max(highest, seq)
    result = {}
    for name in periods:
        ids = [seq for seq in range(len(sent)) if period(seq) == name]
        result[name] = {"sent": len(ids), "missing": sum(not counts[seq] for seq in ids),
                        "duplicates": bad[name]["duplicates"], "out_of_order": bad[name]["out_of_order"],
                        "max_delay_ms": max(delays[name], default=None)}
    return result


def last_path(peer, other, before=float("inf")):
    rows = [paths.get(other) for stamp, paths in peer["routes"] if stamp < before]
    return rows[-1][1] if rows and rows[-1] else None


def shown(peer, other, start):
    """Every [ms after start, state, path, directState] get_stats went through."""
    rows = []
    for stamp, paths in peer["routes"]:
        row = paths.get(other, [None] * 3)
        if stamp < start:
            rows = [[0, *row]]
        elif not rows or rows[-1][1:] != row:
            rows.append([round((stamp - start) * 1000), *row])
    return rows


def analyze(scenario, peers):
    """Per pair: the links, then delivery. `peers` maps a name to its report."""
    cut, never = peers["b"]["cut"], float("inf")
    pairs, streams = {}, {}
    for pair in scenario.pairs():
        x, y = pair
        ends = ((x, y), (y, x))
        before, after = scenario.path(pair, False), scenario.path(pair, True)
        events = {me + other: [[(stamp - cut) * 1000, kind] for stamp, kind, name in peers[me]["events"]
                               if name == other and stamp >= cut] for me, other in ends}
        row = pairs[pair] = {
            "expected": [before, after],
            "path_before": [last_path(peers[me], other, cut) for me, other in ends],
            "path_after": [last_path(peers[me], other) for me, other in ends],
            "events": events,
            "affected": before != after,
            "shown": {me + other: shown(peers[me], other, cut) for me, other in ends},
        }
        back = never
        if row["affected"]:
            lost = [next((at for at, kind in seen if kind == "disconnected"), None) for seen in events.values()]
            again = [next((at for at, kind in seen if kind == "connected"), None) for seen in events.values()]
            noticed = never
            if None not in lost:
                row["detected_ms"] = max(lost)
                noticed = cut + max(lost) / 1000
            if None not in again:
                row["reconnected_ms"] = max(again)
                back = cut + max(again) / 1000
            # Exactly one of each: a link that flaps is not a clean recovery.
            wanted = ["disconnected"] + ["connected"] * (after is not None)
            row["link_ok"] = (row["path_before"] == [before] * 2 and row["path_after"] == [after] * 2
                              and all([kind for _, kind in seen] == wanted for seen in events.values()))
            noticed = min(noticed, back)
            periods = {"before": (0, cut), "unnoticed": (cut, noticed), "reconnecting": (noticed, back),
                       "after": (back, never)}
        else:
            # Nothing about this pair changed, so there is nothing to report either.
            row["link_ok"] = (row["path_before"] == row["path_after"] == [before] * 2
                              and not any(events.values()))
            periods = {"before": (0, cut), "after": (cut, never)}
        for me, other in ends:
            streams[me + other] = stream(peers[me]["sent"][other], peers[other]["received"][me], periods)
        after_rows = [streams[me + other]["after"] for me, other in ends]
        clean = all(not (r["missing"] or r["duplicates"] or r["out_of_order"]) for r in after_rows)
        if row["affected"]:
            # Without a link again there is no period to judge.
            row["delivery_ok"] = clean and all(r["sent"] for r in after_rows) if back < never else None
        else:
            row["delivery_ok"] = clean and not any(
                streams[me + other]["before"][key] for me, other in ends
                for key in ("missing", "duplicates", "out_of_order"))
    return {"pairs": pairs, "streams": streams}


def run_trial(name, repeat, args, run_dir, prefix):
    scenario, result = SCENARIOS[name], {"scenario": name, "trial": repeat}
    tag = f"{prefix}{name}-{repeat}-"
    directory = run_dir / tag
    directory.mkdir()
    trial, records = DockerTrial(tag, directory), [{} for _ in scenario.peers]
    started = time.monotonic()
    try:
        if STOP.is_set():
            raise RuntimeError("interrupted")
        network, subnet = trial.network("net")
        relay_ip = str(subnet[2])
        mounts = [(ROOT, "/repo")]
        relay = trial.container("relay", network, relay_ip, [PYTHON, SCRIPT, "relay", relay_ip, "7777"],
                                host_tools=True, mounts=mounts)
        wait_for_listener(trial, relay, relay_ip, 7777)
        # The lower NodeId makes the offer, so every peer gets each position.
        letters = list(permutations("agmt"[:len(scenario.peers)]))
        order = letters[(repeat - 1) * (5 if len(scenario.peers) == 4 else 1) % len(letters)]
        room = tag + "room"
        ids = {peer: f"{letter}-{room}" for peer, letter in zip(scenario.peers, order)}
        result["order"] = "<".join(sorted(ids, key=ids.get))
        for side, peer in enumerate(scenario.peers):
            address = str(subnet[4 + side])
            container = trial.container(f"peer-{peer}", network, address, ["/usr/bin/sleep", "infinity"],
                                        host_tools=True, mounts=[*mounts, (args.lib, "/native.so")])
            if peer in scenario.tcp:
                trial.exec(container, "nft", "-f", "-", data=udp_drop(args.drop))
            arm = "quic" if peer in scenario.plain else "qmux"
            config = {"iceServers": [], "aoiRange": 100, "signaling": {"mode": "nostr", "nostr": {
                "relays": [f"ws://{relay_ip}:7777"], "inviteSalt": "qmux-room", "inviteCode": room}},
                **arm_config(arm, address, "")}
            trial.launch_peer(side, container, ROOM_SCRIPT)
            trial.send({"name": peer, "ids": ids, "room": room, "config": config}, side)
        trial.collect("ready", time.monotonic() + 8, records)
        result["build"] = records[0]["build"]
        trial.collect("meshed", time.monotonic() + CONNECT_TIMEOUT + 2, records)
        result["mesh_ms"] = max(record["mesh_ms"] for record in records)
        if not all(record["meshed"] for record in records):
            raise TimeoutError("the room did not connect completely")
        start = time.monotonic() + SETTLE
        cut = start + BEFORE
        plan = {"start": start, "cut": cut, "stop": cut + args.after, "drop": args.drop}
        trial.send(plan)
        trial.collect("done", plan["stop"] + DRAIN + 5, records)
        result.update(analyze(scenario, dict(zip(scenario.peers, records))))
        result["routes"] = {peer: [[(stamp - records[scenario.peers.index("b")]["cut"]) * 1000, paths]
                                   for stamp, paths in record["routes"]]
                            for peer, record in zip(scenario.peers, records)}
        result["links_ok"] = all(row["link_ok"] for row in result["pairs"].values())
        result["delivery_ok"] = all(row["delivery_ok"] is not False for row in result["pairs"].values())
    except Exception as error:
        result["error"] = str(error) or type(error).__name__
    finally:
        if errors := trial.cleanup():
            result["cleanup_errors"] = errors
        result["wall_s"] = time.monotonic() - started
    return result


def ok(trial):
    return bool(not trial.get("error") and not trial.get("cleanup_errors")
                and trial["links_ok"] and trial["delivery_ok"])


def spread(values):
    values = sorted(value for value in values if value is not None)
    return f"{values[0]:.0f}–{values[-1]:.0f}" if values else "—"


def markdown(trials):
    links = ["| Scenario | Pair | Path before → after | Links ok | Loss noticed ms | Reconnected ms |",
             "| --- | --- | --- | ---: | ---: | ---: |"]
    delivery = ["| Scenario | Pair | Sent | Messages | Missing | Duplicates | Out of order | Max delay ms |",
                "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |"]
    errors = []
    for name in dict.fromkeys(trial["scenario"] for trial in trials):
        rows = [trial for trial in trials if trial["scenario"] == name]
        errors += [f"- {name} #{t['trial']}: {t['error']}" for t in rows if t.get("error")]
        rows = [trial for trial in rows if not trial.get("error")]
        for pair in SCENARIOS[name].pairs() if rows else ():
            seen = [trial["pairs"][pair] for trial in rows]
            paths = sorted({" → ".join("/".join(sorted({str(p) for p in row[key]}))
                                       for key in ("path_before", "path_after")) for row in seen})
            links.append(f"| {name} | {pair[0]}-{pair[1]} | {'; '.join(paths)} |"
                         f" {sum(row['link_ok'] for row in seen)}/{len(rows)} |"
                         f" {spread(row.get('detected_ms') for row in seen)} |"
                         f" {spread(row.get('reconnected_ms') for row in seen)} |")
            for period in ("before", "unnoticed", "reconnecting", "after"):
                total, slowest = Counter(), None
                for trial in rows:
                    for direction in (pair, pair[::-1]):
                        part = dict(trial["streams"][direction].get(period, {}))
                        if (delay := part.pop("max_delay_ms", None)) is not None:
                            slowest = max(delay, slowest or 0)
                        total.update(part)
                if total["sent"]:
                    delivery.append(f"| {name} | {pair[0]}-{pair[1]} | {period} | {total['sent']} |"
                                    f" {total['missing']} | {total['duplicates']} | {total['out_of_order']} |"
                                    f" {'—' if slowest is None else format(slowest, '.1f')} |")
    return "\n".join([*links, "", *delivery, *([""] + errors if errors else [])])


def run(args):
    args.lib = args.lib.resolve(strict=True)
    names = [name.strip() for name in args.scenarios.split(",")]
    if unknown := set(names) - set(SCENARIOS):
        raise ValueError(f"unknown scenario: {', '.join(sorted(unknown))}")
    args.out.parent.mkdir(exist_ok=True, parents=True)
    prefix = f"mistqmux-{os.getpid()}-{secrets.token_hex(3)}-"
    jobs = [(name, repeat) for repeat in range(1, args.trials + 1) for name in names]
    with tempfile.TemporaryDirectory(prefix=prefix, dir=os.environ.get("TMPDIR")) as temp:
        with ThreadPoolExecutor(max_workers=args.parallel) as executor:
            trials = list(executor.map(lambda job: run_trial(*job, args, Path(temp), prefix), jobs))
    report = {"schema": 1, "library_sha256": hashlib.sha256(args.lib.read_bytes()).hexdigest(),
              "interval_ms": INTERVAL * 1000, "after_s": args.after, "drop": args.drop, "trials": trials}
    args.out.write_text(json.dumps(report))
    print(markdown(trials))
    return 0 if all(map(ok, trials)) else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    room = commands.add_parser("run", help="run the scenarios; fails when a required link or message is missing")
    room.add_argument("--lib", type=Path, required=True)
    room.add_argument("--scenarios", default=",".join(SCENARIOS), help="comma-separated: " + ", ".join(SCENARIOS))
    room.add_argument("--trials", type=positive, default=6)
    room.add_argument("--parallel", type=positive, default=6)
    room.add_argument("--after", type=positive, default=22, help="seconds of sending after the cut")
    room.add_argument("--drop", choices=("error", "silent"), default="silent",
                      help="whether the sender's system reports the dropped UDP packets")
    room.add_argument("--out", type=Path, required=True)
    commands.add_parser("report", help="print the tables of a result").add_argument("file", type=Path)
    commands.add_parser("peer").add_argument("lib")
    args = parser.parse_args()
    if args.command == "peer":
        return peer_main(args.lib)
    if args.command == "report":
        return print(markdown(json.loads(args.file.read_text())["trials"]))
    for name in (signal.SIGINT, signal.SIGTERM):
        signal.signal(name, lambda *_: STOP.set())
    return run(args)


if __name__ == "__main__":
    sys.exit(main())

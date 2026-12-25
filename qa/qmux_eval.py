#!/usr/bin/env python3
"""Evaluate native peers in disposable Docker networks. Run with --help for options."""

import argparse
import asyncio
import base64
from collections import defaultdict, deque
from concurrent.futures import ThreadPoolExecutor, as_completed
import csv
import ctypes as C
from datetime import datetime, timezone
import hashlib
import io
from ipaddress import ip_network
from itertools import product
import json
import math
import os
from pathlib import Path
import queue
import resource
import secrets
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time

from native import generated_bytes

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = "/repo/qa/qmux_eval.py"
PYTHON = "/usr/bin/python3"
ARMS = ("webrtc", "quic", "qmux")
CONDITIONS = ("open", "udp-blocked", "tcp443", "nat", "nat-tcp", "loss", "loss5", "bw",
              "loss-tcp", "loss5-tcp", "bw-tcp", "udp-cut")
# "peer" is no TURN server but a public native peer with peerRelay.serve.
TURN = ("none", "udp", "tcp", "tls", "peer")
TURN_IMAGE = "coturn/coturn:4.7.0"
# Example name and dummy login of the throwaway TURN container, not a real server.
TURN_HOST = "turn.example.com"
TURN_USER, TURN_PASSWORD = "dummy-user", "dummy-password"
CONNECT_TIMEOUT = 40
RATE = 20
DRAIN = 1
RELIABLE, UNRELIABLE = 0, 2
PHASES = ("unreliable", "reliable", "bulk_unreliable", "bulk_reliable",
          "recovery_unreliable", "recovery_reliable")
METHODS = (UNRELIABLE, RELIABLE, UNRELIABLE, RELIABLE, UNRELIABLE, RELIABLE)
HEADER = struct.Struct("!4sBBI")
MAGIC = b"QEV1"
PING, ECHO, BULK, ACK = range(4)
BULK_SIZE = 16 * 1024
BULK_WINDOW = 32
STOP = threading.Event()


def selections(value, choices):
    items = [item.strip() for item in value.split(",")]
    if any(item not in choices for item in items) or len(items) != len(set(items)):
        raise ValueError(f"choose distinct comma-separated values from {', '.join(choices)}")
    return items


def trial_matrix(arms, conditions, turns, trials):
    if trials < 1:
        raise ValueError("--trials must be positive")
    return list(product(selections(arms, ARMS), selections(conditions, CONDITIONS),
                        selections(turns, TURN), range(1, trials + 1)))


def percentiles(samples):
    """Median and nearest-rank tail percentiles. Empty samples stay null."""
    ordered = sorted(samples)
    if not ordered:
        return {"p50": None, "p95": None, "p99": None}
    n = len(ordered)
    return {"p50": (ordered[(n - 1) // 2] + ordered[n // 2]) / 2,
            **{f"p{p}": ordered[math.ceil(n * p / 100) - 1] for p in (95, 99)}}


def arm_config(arm, address, condition):
    # The flat C ABI keys map to webrtc.iceQuic, qmux, qmuxPort and qmuxAddresses.
    if arm == "webrtc":
        return {"webrtcIceQuic": False}
    if arm == "qmux":
        port = 443 if condition == "tcp443" else 4443
        return {"webrtcQmux": True, "webrtcQmuxPort": port,
                "webrtcQmuxAddresses": [f"{address}:{port}"]}
    return {}


def bind(source, target):
    spec = io.StringIO()
    csv.writer(spec, lineterminator="\n").writerow(("type=bind", f"source={source}",
                                                      f"target={target}", "readonly"))
    return ["--mount", spec.getvalue().removesuffix("\n")]


def container_command(name, network, address, command, *, image="alpine:3",
                      host_tools=False, mounts=(), options=(), detached=True):
    args = ["docker", "run", "--rm"]
    if detached:
        args.append("--detach")
    args.extend(["--name", name, "--cap-add", "NET_ADMIN", "--network", network])
    if address is not None:
        args.extend(["--ip", address])
    if host_tools:
        for path in ("/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc/alternatives"):
            args.extend(bind(path, path))
        args.extend(["--pull", "never", "--workdir", "/run", "--env", "TMPDIR=/run", "--env", "NO_PROXY=*",
                     "--env", "no_proxy=*"])
        for env in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
            args.extend(["--env", f"{env}=", "--env", f"{env.lower()}="])
    for source, target in mounts:
        args.extend(bind(source, target))
    return [*args, *options, image, *command]


def checked(command, *, data=None, timeout=12):
    proc = subprocess.run(command, input=data, capture_output=True, text=True, timeout=timeout)
    if proc.returncode:
        raise RuntimeError(f"{' '.join(command[:5])}: {proc.stderr.strip() or proc.stdout.strip()}")
    return proc.stdout.strip()


class DockerTrial:
    def __init__(self, prefix, directory):
        self.prefix = prefix
        self.directory = directory
        self.containers = []
        self.networks = []
        self.clients = []
        self.events = queue.Queue()

    def network(self, suffix):
        name = self.prefix + suffix
        # Docker allocates subnets without conflicting with networks already on the host.
        ident = checked(["docker", "network", "create", "--internal", name])
        self.networks.append(ident)
        subnet = checked(["docker", "network", "inspect", "--format",
                          "{{(index .IPAM.Config 0).Subnet}}", name])
        return name, ip_network(subnet)

    def container(self, suffix, network, address, command, **kwargs):
        name = self.prefix + suffix
        cidfile = self.directory / (suffix + ".cid")
        options = [*kwargs.pop("options", ()), "--cidfile", str(cidfile)]
        try:
            checked(container_command(name, network, address, command, options=options, **kwargs),
                    timeout=90 if kwargs.get("image") == TURN_IMAGE else 12)
        finally:
            if cidfile.exists() and (ident := cidfile.read_text().strip()):
                self.containers.append(ident)
        return name

    def exec(self, name, *args, data=None):
        return checked(["docker", "exec", "-i", name, *args], data=data)

    def launch_peer(self, side, name, script=SCRIPT):
        log = self.directory / f"{side}.stderr"
        with log.open("w") as stderr:
            proc = subprocess.Popen(["docker", "exec", "-i", name, PYTHON, script,
                                     "peer", "/native.so"], stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=stderr, text=True)
        self.clients.append(proc)

        def read():
            try:
                for line in proc.stdout:
                    try:
                        self.events.put((side, json.loads(line)))
                    except ValueError:
                        self.events.put((side, {"error": f"invalid peer output: {line[:300]}"}))
            finally:
                proc.stdout.close()
                self.events.put((side, {"eof": True}))

        threading.Thread(target=read, daemon=True).start()

    def send(self, value, side=None):
        for client in self.clients if side is None else [self.clients[side]]:
            print(json.dumps(value), file=client.stdin, flush=True)

    def receive(self, deadline):
        while not STOP.is_set():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("trial deadline expired")
            try:
                side, event = self.events.get(timeout=min(remaining, 0.25))
            except queue.Empty:
                continue
            if event.get("eof"):
                raise RuntimeError(f"peer {side} exited before completing")
            if error := event.get("error"):
                raise RuntimeError(f"peer {side}: {error}")
            return side, event
        raise RuntimeError("evaluation interrupted")

    def collect(self, key, deadline, records):
        pending = set(range(len(records)))
        while pending:
            side, event = self.receive(deadline)
            records[side].update(event)
            if key in event:
                pending.discard(side)

    def cleanup(self):
        errors = []
        for command, ids in ((["docker", "rm", "-f"], self.containers[::-1]),
                             (["docker", "network", "rm"], self.networks[::-1])):
            for ident in ids:
                try:
                    checked([*command, ident])
                except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
                    # An --rm container whose process already exited is already clean.
                    if not any(message in str(error) for message in
                               ("No such container", "network " + ident + " not found")):
                        errors.append(str(error))
        for client in self.clients:
            try:
                client.stdin.close()
            except BrokenPipeError:
                pass
            try:
                client.wait(timeout=2)
            except subprocess.TimeoutExpired:
                client.kill()
                client.wait()
        return errors


def relay_matches(event, filt):
    return (all(key not in filt or event[field] in filt[key]
                for key, field in (("kinds", "kind"), ("authors", "pubkey"), ("ids", "id")))
            and filt.get("since", 0) <= event["created_at"] <= filt.get("until", math.inf)
            and all(any(len(tag) >= 2 and tag[0] == key[1:] and tag[1] in values
                        for tag in event["tags"])
                    for key, values in filt.items() if key.startswith("#")))


async def relay(host, port):
    """Small isolated Nostr fixture following qa/relay.mjs over WebSocket."""
    subscribers = {}
    retained = deque(maxlen=256)

    def frame(writer, opcode, payload):
        size = len(payload)
        if size < 126:
            header = bytes((size,))
        elif size < 65536:
            header = b"\x7e" + struct.pack("!H", size)
        else:
            header = b"\x7f" + struct.pack("!Q", size)
        writer.write(bytes((0x80 | opcode,)) + header + payload)

    def send(writer, value):
        frame(writer, 1, json.dumps(value, separators=(",", ":")).encode())

    async def handle(reader, writer):
        try:
            headers = await reader.readuntil(b"\r\n\r\n")
            key = next((line.split(b":", 1)[1].strip() for line in headers.splitlines()
                        if line.lower().startswith(b"sec-websocket-key:")), None)
            if not key:
                return
            accept = base64.b64encode(hashlib.sha1(
                key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
            writer.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
            subscriptions = subscribers[writer] = {}
            while True:
                first, second = await reader.readexactly(2)
                size = second & 127
                if size >= 126:
                    size = int.from_bytes(await reader.readexactly(2 if size == 126 else 8), "big")
                if size > 1024 * 1024 or not (first & 128 and second & 128):
                    return
                mask = await reader.readexactly(4)
                data = bytes(value ^ mask[i % 4] for i, value in enumerate(
                    await reader.readexactly(size)))
                opcode = first & 15
                if opcode == 8:
                    frame(writer, 8, data)
                    await writer.drain()
                    return
                if opcode == 9:
                    frame(writer, 10, data)
                if opcode != 1:
                    continue
                command, arg, *rest = json.loads(data)
                if command == "REQ":
                    subscriptions[arg] = rest
                    for event in retained:
                        if any(relay_matches(event, filt) for filt in rest):
                            send(writer, ["EVENT", arg, event])
                    send(writer, ["EOSE", arg])
                elif command == "CLOSE":
                    subscriptions.pop(arg, None)
                elif command == "EVENT":
                    if not 20000 <= arg["kind"] < 30000:
                        retained.append(arg)
                    send(writer, ["OK", arg["id"], True, ""])
                    for peer, subs in subscribers.items():
                        for sub, filters in subs.items():
                            if any(relay_matches(arg, filt) for filt in filters):
                                send(peer, ["EVENT", sub, arg])
                await writer.drain()
        except (EOFError, OSError, ValueError, KeyError, TypeError, asyncio.LimitOverrunError):
            pass
        finally:
            subscribers.pop(writer, None)
            writer.close()

    async with await asyncio.start_server(handle, host, port) as server:
        await server.serve_forever()


class NativePeer:
    """Room-scoped ctypes ABI from qa/native.py, with a callback timestamp and send method."""

    def __init__(self, path, room, other):
        self.room, self.other = room.encode(), other.encode()
        self.events = queue.Queue()
        self.lib = C.CDLL(path)
        pointer, size, string = C.c_void_p, C.c_size_t, C.c_char_p
        callback = C.CFUNCTYPE(None, C.c_uint32, pointer, size, pointer, size, pointer, size)
        self.callback = callback(self.on_event)
        signatures = {
            "register_event_callback_v2": ([callback], None),
            "init_with_config": ([string, size, string, size], C.c_bool),
            "join_room": ([string, size], None),
            "send_message_in_room": ([string, size, string, size, string, size, C.c_uint32], None),
            "send_message": ([string, size, string, size, C.c_uint32], None),
            "get_stats": ([pointer, size], C.c_uint32),
            "get_build_info": ([pointer, size], C.c_uint32),
            "get_config": ([pointer, size], C.c_uint32),
        }
        for name, (args, result) in signatures.items():
            fn = getattr(self.lib, name, None)
            if fn is not None:
                fn.argtypes, fn.restype = args, result
        self.lib.register_event_callback_v2(self.callback)
        self.send_ff = getattr(self.lib, "send_message_in_room", None)
        self.send_scope = (self.room, len(self.room))
        if self.send_ff is None:
            self.send_ff = self.lib.send_message
            self.send_scope = ()

    def on_event(self, kind, room, room_len, other, other_len, data, data_len):
        stamp = time.monotonic()
        if (kind in (0, 2) and C.string_at(room, room_len) == self.room
                and C.string_at(other, other_len) == self.other):
            self.events.put((kind, stamp, C.string_at(data, data_len) if kind == 0 else b""))

    def read(self, name):
        fn = getattr(self.lib, name, None)
        if fn is None:
            return {}
        buffer = C.create_string_buffer(1024 * 1024)
        size = fn(buffer, len(buffer))
        return json.loads(buffer.raw[:size]) if 0 < size <= len(buffer) else {}

    def routes(self):
        room, other = self.room.decode(), self.other.decode()
        return [row for row in self.read("get_stats").get("peerRoutes", [])
                if row.get("room") == room and row.get("id") == other]

    def send(self, phase, kind, seq, payload=b""):
        data = HEADER.pack(MAGIC, phase, kind, seq) + payload
        self.send_ff(*self.send_scope, self.other, len(self.other), data, len(data), METHODS[phase])

    def event(self, timeout):
        try:
            return self.events.get(timeout=max(0, timeout))
        except queue.Empty:
            return None


class Received:
    def __init__(self):
        self.ids = {}
        self.duplicates = 0
        self.reordered = 0
        self.highest = -1

    def add(self, seq, stamp):
        if seq in self.ids:
            self.duplicates += 1
            return False
        self.ids[seq] = stamp
        self.reordered += seq < self.highest
        self.highest = max(seq, self.highest)
        return True


def counters():
    return {iface.name: {direction: int((iface / "statistics" / f"{direction}_bytes").read_text())
                         for direction in ("tx", "rx")}
            for iface in Path("/sys/class/net").iterdir()}


def usage():
    current = resource.getrusage(resource.RUSAGE_SELF)
    return time.monotonic(), current.ru_utime + current.ru_stime, current.ru_maxrss, counters()


def usage_delta(start):
    wall, cpu, rss, interfaces = usage()
    return {"wall_s": wall - start[0], "cpu_s": cpu - start[1],
            "cpu_percent": 100 * (cpu - start[1]) / (wall - start[0]), "peak_rss_kib": rss,
            "interface_bytes": {
                iface: {key: count - start[3].get(iface, {}).get(key, 0)
                        for key, count in directions.items()}
                for iface, directions in interfaces.items()}}


def emit(value):
    print(json.dumps(value), flush=True)


def measure(peer, plan, side):
    windows = plan["windows"]
    bulk_start, bulk_end = windows[2][0], windows[3][1]
    sent = [{} for _ in windows]
    requests, echoes = [Received() for _ in windows], [Received() for _ in windows]
    bulk = Received()
    inflight = {}
    bulk_sent = 0
    next_ping = [start for start, _ in windows]
    probe_padding = bytes(64 - HEADER.size)
    bulk_padding = generated_bytes(1234, BULK_SIZE - HEADER.size)
    end = windows[-1][1] + DRAIN
    cut = None
    route_history = []
    next_route = windows[0][0]

    while (now := time.monotonic()) < end:
        if plan.get("cut_at") and cut is None and now >= plan["cut_at"]:
            checked(["nft", "-f", "-"], data=firewall("udp-blocked"))
            cut = time.monotonic()
        if now >= next_route:
            snapshot = peer.routes()
            if not route_history or snapshot != route_history[-1]["routes"]:
                route_history.append({"elapsed_ms": (now - windows[0][0]) * 1000, "routes": snapshot})
            next_route = now + 0.5
        wake = min(end, now + 0.01)
        for phase, ((_, stop), due) in enumerate(zip(windows, next_ping)):
            if due <= now < stop:
                seq = len(sent[phase])
                sent[phase][seq] = time.monotonic()
                peer.send(phase, PING, seq, probe_padding)
                next_ping[phase] = due + (math.floor((now - due) * RATE) + 1) / RATE

        if side == 0 and bulk_start <= now < bulk_end:
            # Bound outstanding data and release slots after stalled acknowledgements.
            while inflight and now - next(iter(inflight.values())) >= 2:
                del inflight[next(iter(inflight))]
            for _ in range(min(4, BULK_WINDOW - len(inflight))):
                inflight[bulk_sent] = now
                peer.send(3, BULK, bulk_sent, bulk_padding)
                bulk_sent += 1
            if len(inflight) < BULK_WINDOW:
                wake = now

        event = peer.event(wake - time.monotonic())
        if not event:
            continue
        kind, stamp, data = event
        if kind != 0 or len(data) < HEADER.size:
            continue
        magic, phase, kind, seq = HEADER.unpack_from(data)
        if magic != MAGIC or phase >= len(windows):
            continue
        if kind == PING and len(data) == 64:
            requests[phase].add(seq, stamp)
            peer.send(phase, ECHO, seq, data[HEADER.size:])
        elif kind == ECHO and seq in sent[phase] and len(data) == 64:
            echoes[phase].add(seq, stamp)
        elif kind == BULK and len(data) == BULK_SIZE:
            bulk.add(seq, stamp)
            peer.send(phase, ACK, seq)
        elif kind == ACK:
            inflight.pop(seq, None)

    phases = {}
    for i, (request, echo, outgoing) in enumerate(zip(requests, echoes, sent)):
        ordered = METHODS[i] == RELIABLE
        phases[PHASES[i]] = {
            "scheduled": round((windows[i][1] - windows[i][0]) * RATE),
            "sent": len(outgoing), "received": len(request.ids), "echoed": len(echo.ids),
            "echo_delivery_ratio": len(echo.ids) / len(outgoing) if outgoing else None,
            "rtt_ms": percentiles((stamp - outgoing[seq]) * 1000 for seq, stamp in echo.ids.items()),
            "request_duplicates": request.duplicates, "echo_duplicates": echo.duplicates,
            "request_order_violations": request.reordered if ordered else None,
            "echo_order_violations": echo.reordered if ordered else None,
        }
    result = {"phases": phases, "route_history": route_history, "routes_after": peer.routes(),
              "bulk": {"sent_messages": bulk_sent, "received_messages": len(bulk.ids),
                       "duplicates": bulk.duplicates, "order_violations": bulk.reordered,
                       "mbit_s": sum(bulk_start <= t < bulk_end for t in bulk.ids.values())
                       * BULK_SIZE * 8 / ((bulk_end - bulk_start) * 1e6)}}
    if cut is not None:
        result["cut_at"] = cut
        result["recovery_echoes"] = {
            PHASES[i]: [(sent[i][seq], stamp) for seq, stamp in echoes[i].ids.items()
                        if stamp <= windows[i][1]]
            for i in range(4, len(windows))
        }
    return result


def peer_main(lib):
    spec = json.loads(input())
    start = usage()
    peer = NativePeer(lib, spec["room"], spec["other"])
    node, config = spec["node"].encode(), json.dumps(spec["config"]).encode()
    if not peer.lib.init_with_config(node, len(node), config, len(config)):
        raise ValueError(f"init_with_config rejected {spec['arm']} config")
    ready = {"build": peer.read("get_build_info"), "ready": True}
    if spec["arm"] == "qmux":
        actual = peer.read("get_config")
        ready["qmux_config_enabled"] = actual.get("webrtcQmux", actual.get("webrtc", {}).get("qmux"))
    emit(ready)
    join = json.loads(input())["join"]
    time.sleep(max(0, join - time.monotonic()))
    joined = time.monotonic()
    peer.lib.join_room(peer.room, len(peer.room))
    connected = None
    while (remaining := joined + CONNECT_TIMEOUT - time.monotonic()) > 0:
        event = peer.event(remaining)
        if event and event[0] == 2:
            connected = (event[1] - joined) * 1000
            break
    emit({"connect_ms": connected, "routes_at_connect": peer.routes(), "usage": usage_delta(start)})
    if connected is not None:
        result = measure(peer, json.loads(input()), spec["side"])
        emit({**result, "usage": usage_delta(start), "done": True})
    # Keep the library and callback alive until the other peer finishes taking stats.
    sys.stdin.readline()
    os._exit(0)


def plan_measurement(seconds, condition, recovery_seconds):
    now = time.monotonic() + 0.3
    step = seconds + DRAIN
    windows = [(now + i * step, now + i * step + seconds) for i in range(4)]
    plan = {"windows": windows}
    if condition == "udp-cut":
        start = windows[-1][1] + DRAIN
        plan["cut_at"] = start + 1
        window = (start, plan["cut_at"] + recovery_seconds)
        windows.extend((window, window))
    return plan


def serve_main(lib, node, room, config):
    peer = NativePeer(lib, room, node)
    node, config = node.encode(), config.encode()
    if not peer.lib.init_with_config(node, len(node), config, len(config)):
        raise ValueError("init_with_config rejected the relay peer's config")
    peer.lib.join_room(peer.room, len(peer.room))
    while True:
        peer.event(60)


def run_trial(job, index, args, run_dir, prefix):
    arm, condition, turn, repeat = job
    started = time.monotonic()
    result = {"schema": 1, "matrix_index": index, "arm": arm, "condition": condition, "turn": turn,
              "trial": repeat, "connected": False, "success": False,
              "started_at": datetime.now(timezone.utc).isoformat(),
              "settings": {"probe_hz": RATE, "probe_bytes": 64, "seconds": args.seconds,
                           "bulk_chunk_bytes": BULK_SIZE, "bulk_window_chunks": BULK_WINDOW,
                           "connect_timeout_s": CONNECT_TIMEOUT, "parallel": args.parallel,
                           "arm_b": args.arm_b or arm,
                           "recovery_seconds": args.recovery_seconds},
              "peers": [{}, {}], "libraries": args.artifacts}
    directory = run_dir / str(index)
    directory.mkdir()
    trial = DockerTrial(f"{prefix}{index}-", directory)
    records = result["peers"]
    try:
        if STOP.is_set():
            raise RuntimeError("evaluation interrupted")
        specs = setup_trial(trial, job, args)
        for side, (name, spec) in enumerate(specs):
            records[side].update(config=spec["config"], netem_seed=spec["netem_seed"])
            trial.launch_peer(side, name)
            trial.send(spec, side)
        trial.collect("ready", time.monotonic() + 5, records)
        join = time.monotonic() + 0.25
        trial.send({"join": join})
        trial.collect("connect_ms", join + CONNECT_TIMEOUT + 1, records)
        result["connected"] = all(peer["connect_ms"] is not None for peer in records)
        if not result["connected"]:
            raise TimeoutError("PeerConnected not observed on both sides within 40 s")
        plan = plan_measurement(args.seconds, condition, args.recovery_seconds)
        trial.send(plan)
        trial.collect("done", plan["windows"][-1][1] + DRAIN + 3, records)
        finish_result(result)
    except Exception as error:
        result["error"] = str(error) or type(error).__name__
    finally:
        cleanup_errors = trial.cleanup()
        for peer in records:
            peer.setdefault("path", observed_path(peer))
        if cleanup_errors:
            result["cleanup_errors"] = cleanup_errors
            result["success"] = False
        logs = {}
        for log in directory.glob("*.stderr"):
            with log.open("rb") as stream:
                stream.seek(max(0, log.stat().st_size - 4000))
                tail = stream.read().decode(errors="replace").strip()
            if tail:
                logs[log.stem] = tail
        if logs:
            result["peer_stderr"] = logs
        result["wall_s"] = time.monotonic() - started
    return result


def observed_path(peer):
    during = [sample["routes"] for sample in peer.get("route_history", [])]
    snapshots = [peer.get("routes_at_connect", []), *during, peer.get("routes_after", [])]
    return next((route["path"] for rows in snapshots for route in rows if route.get("path")), None)


def finish_result(result):
    peers = result["peers"]
    for peer, other in (peers, peers[::-1]):
        peer["path"] = observed_path(peer)
        for name, phase in peer["phases"].items():
            sent = other["phases"][name]["sent"]
            phase["delivery_ratio"] = phase["received"] / sent if sent else None
    result["success"] = all(all(p["phases"][name]["echoed"] for name in PHASES[:4]) for p in peers)
    if not result["success"]:
        result["error"] = "no probe echoes in one or more phases"
    elif not peers[1]["bulk"]["received_messages"]:
        result["success"] = False
        result["error"] = "no reliable bulk messages received"
    elif result["arm"] == "qmux" and not any(
            peer.get("qmux_config_enabled") or peer["path"] == "qmux" for peer in peers):
        result["success"] = False
        result["error"] = "neither peer confirmed QMUX configuration or path"
    if result["condition"] == "udp-cut":
        cut = max(peer["cut_at"] for peer in peers)
        recovery = []
        for peer in peers:
            times = {}
            for name, echoes in peer.pop("recovery_echoes").items():
                first = min((stamp for sent, stamp in echoes if sent >= cut), default=None)
                times[name] = (first - cut) * 1000 if first is not None else None
            peer["recovery_by_method_ms"] = times
            peer["recovery_ms"] = min((ms for ms in times.values() if ms is not None), default=None)
            recovery.append(peer["recovery_ms"])
        result["recovery_ms"] = max(recovery) if all(ms is not None for ms in recovery) else None
        if result["recovery_ms"] is None:
            result["success"] = False
            result["error"] = "no post-cut probe echo on both peers before the deadline"


def firewall(condition):
    if condition == "udp-blocked":
        return """table inet qmux_eval {
    chain input { type filter hook input priority filter; policy accept; meta l4proto udp drop; }
    chain output { type filter hook output priority filter; policy accept; meta l4proto udp drop; }
}
"""
    if condition == "tcp443":
        return """table inet qmux_eval {
    chain input { type filter hook input priority filter; policy drop;
        meta l4proto tcp ct state established accept
        tcp dport 443 accept
    }
    chain output { type filter hook output priority filter; policy drop;
        meta l4proto tcp ct state established accept
        tcp dport 443 accept
    }
}
"""
    raise ValueError(f"no firewall for {condition}")


def shape(trial, peer, condition, relay_ip, seed):
    if condition in ("udp-blocked", "tcp443"):
        trial.exec(peer, "nft", "-f", "-", data=firewall(condition))
        return
    # "loss-tcp" and the like: the same path, with UDP blocked as well.
    path = condition.removesuffix("-tcp")
    if path in ("loss", "loss5", "bw"):
        if path != condition:
            trial.exec(peer, "nft", "-f", "-", data=firewall("udp-blocked"))
        route = json.loads(trial.exec(peer, "ip", "-j", "route", "get", relay_ip))
        dev = route[0]["dev"]
        root = ("tc", "qdisc", "replace", "dev", dev, "root")
        if path == "bw":
            trial.exec(peer, *root, "handle", "1:", "tbf",
                       "rate", "5mbit", "burst", "16kb", "latency", "100ms")
            trial.exec(peer, "tc", "qdisc", "replace", "dev", dev, "parent", "1:1",
                       "netem", "delay", "20ms", "limit", "64")
        else:
            effects = ("40ms", "10ms", "loss", "1%") if path == "loss" else ("75ms", "loss", "5%")
            trial.exec(peer, *root, "netem", "delay", *effects, "seed", str(seed))


def nat_router(trial, side, wan, address, services, tcp_only):
    lan, subnet = trial.network(f"lan-{side}")
    gateway = str(subnet[2])
    router = trial.container(f"router-{side}", wan, address, ["/usr/bin/sleep", "infinity"],
                             host_tools=True, options=["--sysctl", "net.ipv4.ip_forward=1"])
    checked(["docker", "network", "connect", "--ip", gateway, lan, router])
    interfaces = json.loads(trial.exec(router, "ip", "-j", "-4", "address", "show"))
    by_ip = {addr["local"]: iface["ifname"] for iface in interfaces for addr in iface["addr_info"]}
    inside, outside = by_ip[gateway], by_ip[address]
    allowed = ", ".join(services)
    protocol = "meta l4proto tcp" if tcp_only else ""
    trial.exec(router, "nft", "-f", "-", data=f"""table ip qmux_eval {{
    chain input {{ type filter hook input priority filter; policy accept;
        iifname "{outside}" ct state established,related accept
        iifname "{outside}" drop
    }}
    chain forward {{ type filter hook forward priority filter; policy drop;
        iifname "{inside}" oifname "{outside}" ip daddr {{ {allowed} }} {protocol} accept
        iifname "{outside}" oifname "{inside}" ct state established,related accept
    }}
    chain postrouting {{ type nat hook postrouting priority srcnat; policy accept;
        oifname "{outside}" ip saddr {subnet} masquerade
    }}
}}
""")
    return lan, str(subnet[3]), gateway


def certificates(directory):
    ca, ca_key = directory / "ca.pem", directory / "ca.key"
    cert, key = directory / "turn.pem", directory / "turn.key"
    csr, extensions = directory / "turn.csr", directory / "turn.ext"
    extensions.write_text(f"subjectAltName=DNS:{TURN_HOST}\nextendedKeyUsage=serverAuth\n")
    checked(["openssl", "req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
             "-subj", "/CN=QMUX evaluation CA", "-addext", "basicConstraints=critical,CA:TRUE",
             "-keyout", str(ca_key), "-out", str(ca)])
    checked(["openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes",
             "-subj", f"/CN={TURN_HOST}", "-keyout", str(key), "-out", str(csr)])
    checked(["openssl", "x509", "-req", "-in", str(csr), "-CA", str(ca), "-CAkey", str(ca_key),
             "-set_serial", "1", "-days", "1", "-extfile", str(extensions), "-out", str(cert)])
    return ca, cert, key


def start_turn(trial, network, ip, transport, condition):
    tls = transport == "tls"
    port = 443 if condition == "tcp443" else (5349 if tls else 3478)
    host = TURN_HOST if tls else ip
    ca = None
    mounts = []
    command = [f"--listening-ip={ip}", f"--relay-ip={ip}", "--realm=example.com",
               f"--user={TURN_USER}:{TURN_PASSWORD}", "--lt-cred-mech", "--fingerprint",
               "--no-cli", "--no-multicast-peers", "--no-dtls", "--log-file=stdout",
               "--min-port=49160", "--max-port=49200", "--relay-threads=2"]
    if tls:
        ca, cert, key = certificates(trial.directory)
        mounts = [(cert, "/run/turn.pem"), (key, "/run/turn.key")]
        command += [f"--tls-listening-port={port}", "--cert=/run/turn.pem", "--pkey=/run/turn.key"]
    else:
        command += [f"--listening-port={port}", "--no-tls"]
    name = trial.container("turn", network, ip, command, image=TURN_IMAGE, mounts=mounts,
                           options=["--user", "0:0", "--entrypoint", "turnserver"])
    scheme, wire = ("turns", "tcp") if tls else ("turn", transport)
    server = {"urls": [f"{scheme}:{host}:{port}?transport={wire}"],
              "username": TURN_USER, "credential": TURN_PASSWORD}
    return name, server, ca, port


def wait_for_listener(trial, container, ip, port):
    # Run the readiness check inside the isolated network, before shaping peer traffic.
    probe = """import socket, sys, time
for _ in range(30):
    try:
        with socket.create_connection((sys.argv[1], int(sys.argv[2])), 0.2):
            break
    except OSError:
        time.sleep(0.1)
else:
    sys.exit('listener did not open on ' + ':'.join(sys.argv[1:]))
"""
    trial.exec(container, PYTHON, "-c", probe, ip, str(port))


def setup_trial(trial, job, args):
    arm, condition, turn, repeat = job
    wan, subnet = trial.network("wan")
    relay_ip = str(subnet[2])
    port = 443 if condition == "tcp443" else 7777
    relay_url = f"ws://{relay_ip}:{port}"
    relay_name = trial.container("relay", wan, relay_ip, [PYTHON, SCRIPT, "relay", relay_ip, str(port)],
                                 host_tools=True, mounts=[(ROOT, "/repo")])
    wait_for_listener(trial, relay_name, relay_ip, port)
    services = [relay_ip]
    ice_servers, tls_mounts, tls_options = [], [], []
    turn_name = None
    turn_ip = str(subnet[3])
    if turn == "peer":
        services.append(turn_ip)
    elif turn != "none":
        turn_name, server, ca, turn_port = start_turn(trial, wan, turn_ip, turn, condition)
        wait_for_listener(trial, relay_name, turn_ip, turn_port)
        services.append(turn_ip)
        ice_servers.append(server)
        if ca:
            tls_mounts = [(ca, "/run/qmux-ca.pem")]
            tls_options = ["--add-host", f"{TURN_HOST}:{turn_ip}",
                           "--env", "SSL_CERT_FILE=/run/qmux-ca.pem"]
    room = trial.prefix + "room"
    ids = [f"{letter}-{room}" for letter in ("az" if repeat % 2 else "za")]
    specs = []

    def peer_config(arm, address):
        return {"iceServers": ice_servers, "aoiRange": 100, "signaling": {"mode": "nostr", "nostr": {
            "relays": [relay_url], "inviteSalt": "qmux-eval", "inviteCode": room}},
            **arm_config(arm, address, condition)}

    if turn == "peer":
        config = {**peer_config(arm, turn_ip), "peerRelay": {"serve": True}}
        trial.container("relay-peer", wan, turn_ip,
                        [PYTHON, SCRIPT, "serve", "/native.so", f"m-{room}", room, json.dumps(config)],
                        host_tools=True, mounts=[(ROOT, "/repo"), (args.lib, "/native.so")])
    for side, lib in enumerate((args.lib, args.lib_b)):
        side_arm = args.arm_b if side and args.arm_b else arm
        wan_ip = address = str(subnet[4 + side])
        network, gateway = wan, None
        if condition in ("nat", "nat-tcp"):
            network, address, gateway = nat_router(trial, side, wan, wan_ip, services,
                                                   condition == "nat-tcp")
            if turn_name:
                # Let the router silently drop TURN probes to private candidates.
                # With no route, coturn can close the allocation on ENETUNREACH.
                trial.container(f"turn-route-{side}", f"container:{turn_name}", None,
                                ["/usr/sbin/ip", "route", "replace", f"{address}/32", "via", wan_ip],
                                host_tools=True, detached=False)
        name = trial.container(f"peer-{side}", network, address, ["/usr/bin/sleep", "infinity"],
                               host_tools=True, mounts=[(ROOT, "/repo"), (lib, "/native.so"), *tls_mounts],
                               options=tls_options)
        if gateway:
            trial.exec(name, "ip", "route", "replace", "default", "via", gateway)
        seed = (2 * repeat + side) % 2**32
        shape(trial, name, condition, relay_ip, seed)
        config = peer_config(side_arm, address)
        specs.append((name, {"arm": side_arm, "node": ids[side], "other": ids[1 - side],
                             "room": room, "side": side, "config": config,
                             "netem_seed": seed if condition.startswith("loss") else None}))
    return specs


def markdown(records):
    groups = defaultdict(list)
    for row in sorted(records, key=lambda record: record.get("matrix_index", 0)):
        groups[row["arm"], row["condition"], row["turn"]].append(row)
    lines = [
        "| Arm | Condition | TURN | n | Connected | Success | Join ms median / p95 |"
        " Unreliable RTT ms median / p95 | Ordered RTT ms median / p95 |"
        " Loaded unreliable RTT ms median / p95 | Loaded ordered RTT ms median / p95 |"
        " Bulk Mbit/s median / p95 | Recovery ms median / p95 |",
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    def pair(values):
        summary = percentiles(value for value in values if value is not None)
        return "—" if summary["p50"] is None else f'{summary["p50"]:.2f} / {summary["p95"]:.2f}'

    def worst(values):
        highest = max((value for value in values if value is not None), default=None)
        return "—" if highest is None else f"{highest:.2f}"

    def overhead(row):
        delivered = row["peers"][1]["bulk"]["received_messages"] * BULK_SIZE
        sent = sum(count["tx"] for name, count in row["peers"][0]["usage"]["interface_bytes"].items()
                   if name != "lo")
        return sent / delivered if delivered else None

    for (arm, condition, turn), rows in groups.items():
        n = len(rows)
        joined = [max(p["connect_ms"] for p in r["peers"]) for r in rows if r["connected"]]
        complete = [r for r in rows if all("phases" in p for p in r["peers"])]
        def trial_rtt(row, phase):
            values = [p["phases"][phase]["rtt_ms"]["p50"] for p in row["peers"]]
            return max((value for value in values if value is not None), default=None)

        rtts = [pair(trial_rtt(row, phase) for row in complete) for phase in PHASES[:4]]
        cells = [arm, condition, turn, str(n), f"{len(joined) / n:.0%}",
                 f'{sum(r["success"] for r in rows) / n:.0%}', pair(joined), *rtts,
                 pair(r["peers"][1]["bulk"]["mbit_s"] for r in complete),
                 pair(r.get("recovery_ms") for r in rows)]
        lines.append("| " + " | ".join(cells) + " |")
    lines += ["", "| Arm | Condition | TURN | Path | Unreliable RTT ms p99 | Ordered RTT ms p99 |"
              " Loaded unreliable RTT ms p99 | Loaded ordered RTT ms p99 |"
              " CPU s median / p95 | Peak RSS MiB median / p95 | Sent MB per bulk MB median / p95 |",
              "| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"]
    for (arm, condition, turn), rows in groups.items():
        complete = [r for r in rows if all("phases" in p and "usage" in p for p in r["peers"])]
        paths = sorted({p.get("path") or "—" for r in rows for p in r["peers"]})
        tails = [worst(p["phases"][phase]["rtt_ms"]["p99"] for r in complete for p in r["peers"])
                 for phase in PHASES[:4]]
        cells = [arm, condition, turn, ", ".join(paths), *tails,
                 pair(max(p["usage"]["cpu_s"] for p in r["peers"]) for r in complete),
                 pair(max(p["usage"]["peak_rss_kib"] for p in r["peers"]) / 1024 for r in complete),
                 pair(overhead(r) for r in complete)]
        lines.append("| " + " | ".join(cells) + " |")
    lines.append("\nRTT p99 is the highest per-peer p99 of all trials. CPU and RSS are of the busier "
                 "peer, including the Python probe. Sent bytes are what the bulk sender put on its "
                 "interface in the whole trial, divided by the bulk bytes delivered.")
    lines.append("\nJoin uses the slower peer's join-to-PeerConnected time. RTT columns use the "
                 "higher peer median per trial. Success requires echoes from both peers in each "
                 "phase and a bulk delivery. For udp-cut it also requires recovery on both peers.")
    return "\n".join(lines)


def run(args):
    matrix = trial_matrix(args.arms, args.conditions, args.turn, args.trials)
    args.lib = args.lib.resolve(strict=True)
    args.lib_b = args.lib_b.resolve(strict=True) if args.lib_b else args.lib
    for path in (args.lib, args.lib_b):
        if not path.is_file():
            raise ValueError(f"not a library file: {path}")
        if args.out.exists() and args.out.samefile(path):
            raise ValueError("--out must differ from the input libraries")
    artifacts = {}
    for path in dict.fromkeys((args.lib, args.lib_b)):
        digest = hashlib.sha256()
        with path.open("rb") as library:
            for chunk in iter(lambda: library.read(1024 * 1024), b""):
                digest.update(chunk)
        artifacts[path] = {"file": path.name, "sha256": digest.hexdigest()}
    args.artifacts = [artifacts[path] for path in (args.lib, args.lib_b)]
    prefix = f"mistqmux-{os.getpid()}-{secrets.token_hex(3)}-"
    args.out.parent.mkdir(exist_ok=True, parents=True)
    results = {}
    temp_root = os.environ.get("TMPDIR") or args.out.parent.resolve()
    with tempfile.TemporaryDirectory(prefix=prefix, dir=temp_root) as temp, args.out.open("w") as output:
        with ThreadPoolExecutor(max_workers=args.parallel) as executor:
            futures = {executor.submit(run_trial, job, i, args, Path(temp), prefix): i
                       for i, job in enumerate(matrix)}
            for future in as_completed(futures):
                row = results[futures[future]] = future.result()
                print(json.dumps(row, allow_nan=False), file=output, flush=True)
                status = "ok" if row["success"] else row.get("error", "cleanup failed")
                print(f'{row["arm"]}/{row["condition"]}/{row["turn"]} #{row["trial"]}: {status}',
                      file=sys.stderr, flush=True)
    print(markdown(results[i] for i in sorted(results)))


def positive(value):
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return number


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    evaluate = commands.add_parser("run", help="run a matrix and write one JSON object per trial")
    evaluate.add_argument("--lib", type=Path, required=True)
    evaluate.add_argument("--lib-b", type=Path)
    evaluate.add_argument("--arm-b", choices=ARMS, help="arm of peer B when it differs, as for an old --lib-b")
    evaluate.add_argument("--arms", default="webrtc,quic,qmux", help="comma-separated: " + ", ".join(ARMS))
    evaluate.add_argument("--conditions", default="open", help="comma-separated: " + ", ".join(CONDITIONS))
    evaluate.add_argument("--turn", default="none", help="comma-separated: " + ", ".join(TURN))
    evaluate.add_argument("--trials", type=positive, default=1)
    evaluate.add_argument("--parallel", type=positive, default=1)
    evaluate.add_argument("--seconds", type=positive, default=2, help="seconds per RTT phase at 20 Hz")
    evaluate.add_argument("--recovery-seconds", type=positive, default=8)
    evaluate.add_argument("--out", type=Path, required=True)
    report = commands.add_parser("report", help="summarize a JSONL matrix")
    report.add_argument("file", type=Path)
    commands.add_parser("peer").add_argument("lib")
    serve = commands.add_parser("serve")
    for name in ("lib", "node", "room", "config"):
        serve.add_argument(name)
    relay_cmd = commands.add_parser("relay")
    relay_cmd.add_argument("host")
    relay_cmd.add_argument("port", type=int)
    args = parser.parse_args()
    if args.command == "serve":
        serve_main(args.lib, args.node, args.room, args.config)
    elif args.command == "peer":
        try:
            peer_main(args.lib)
        except (OSError, ValueError, RuntimeError, EOFError) as error:
            emit({"error": str(error)})
            os._exit(1)
    elif args.command == "relay":
        asyncio.run(relay(args.host, args.port))
    else:
        try:
            if args.command == "run":
                for sig in (signal.SIGINT, signal.SIGTERM):
                    signal.signal(sig, lambda *_: STOP.set())
                run(args)
            else:
                with args.file.open() as source:
                    print(markdown(json.loads(line) for line in source if line.strip()))
        except (OSError, ValueError) as error:
            parser.error(str(error))


if __name__ == "__main__":
    main()

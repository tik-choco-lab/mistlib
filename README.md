<div align="center">

# mistlib

**Peer-to-peer communication for browsers and native apps.**

[![npm](https://img.shields.io/npm/v/@tik-choco/mistlib?logo=npm&logoColor=white&label=npm&color=cb3837)](https://www.npmjs.com/package/@tik-choco/mistlib)
[![release](https://img.shields.io/github/v/release/tik-choco-lab/mistlib?label=release&color=2f6feb)](https://github.com/tik-choco-lab/mistlib/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/tik-choco-lab/mistlib/ci.yml?branch=main&label=CI)](https://github.com/tik-choco-lab/mistlib/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

English · [日本語](README.ja.md) · [简体中文](README.zh.md)

</div>

## Quick start

Pick the row that matches what you are building. Every path runs the same engine, so browser, Unity and native peers can share a room when they pin the same version and discovery settings.

The shortest path is read, try, then build: the article [How to build a P2P multiplayer browser game](https://tik-choco.com/en/p2p-multiplayer-game/), the hosted [five-minute tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) and [game demo](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/), then [Install](#install).

| You want to | Start here |
| --- | --- |
| See two peers exchange a message, with no install | The hosted [five-minute tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/): open the room link in a second tab or on another device and send a message. Then try the [shared board game demo](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/) for up to four players |
| Prototype a small multiplayer game in the browser | The [multiplayer guide](https://tik-choco-lab.github.io/mistlib-examples/examples/web/p2p-multiplayer.html) and the [P2P multiplayer games](#p2p-multiplayer-games) example below |
| Add MistLib to a web app | [Install](#install) from npm or a pinned CDN URL |
| Build with Unity | To message a browser, the [mistlib-examples Unity wrapper](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser) (`MistEngine`, engine 0.8.0-beta.6). For Unity-only projects, the experimental [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity#readme) package (`MistClient`, engine 0.7.1). They load different engines and are not supported together; see [Unity packages](COMPATIBILITY.md#unity-packages) |
| Use Python, C/C++ or another engine | A native library from [Releases](https://github.com/tik-choco-lab/mistlib/releases/latest) and the wrappers and samples in [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme) |
| See finished apps that use MistLib | [Built with mistlib](#built-with-mistlib) |

Using an AI coding agent? Point it at [llms.txt](llms.txt), or install the [agent skills](skills/README.md). They cover version pinning, the two Unity paths, and how to verify a first message exchange.

Coming from [MistNet](https://github.com/tik-choco-lab/mistnet)? MistNet is the earlier Unity-only library. MistLib is the newer library and also covers browsers and native apps, so start new projects here.

MistLib is a Rust library for building P2P applications with messaging, shared storage, and media. It ships as WebAssembly for browsers and as a native library for engines and desktop apps. Peers discover each other through Nostr relays without a dedicated signaling server.

## Features

|  |  |
| --- | --- |
| **Transport** | WebRTC in browsers. Native peers can also negotiate ICE+QUIC |
| **Messaging** | Send to individual peers or broadcast with reliable and unreliable delivery modes |
| **Multiple rooms** | Join several independent rooms in one process |
| **Shared storage** | Replicate content-addressed blobs between peers and persist browser data in the Origin Private File System (OPFS) |
| **Media** | Send audio and video tracks over WebRTC |
| **Scalable 3D overlay** | Area of interest (AOI) prioritizes nearby peers. A configurable cap of 30 connections per node by default and overlay relaying support large shared spaces |

## Use cases

### P2P multiplayer games

MistLib suits small-group matches and co-op games without a dedicated game server. Players join a room and exchange state with other peers. Use `Delivery.UnreliableOrdered` for replaceable position snapshots and `Delivery.Reliable` for events that need ordered delivery, such as ready-up messages.

- Large matches where every player needs frequent updates from every other player can hit bandwidth and connection limits. The area-of-interest overlay can prioritize nearby peers. Test capacity at your target player count and update rate.
- Competitive games requiring server-authoritative simulation or strong anti-cheat are a poor fit for a peer-only design. The game owns simulation, state validation, and authority.
- The example requires a common reachable Nostr relay for discovery. Default STUN helps establish direct links. Restrictive NAT or firewalls can require a reachable TURN relay you configure. See [Troubleshooting direct peer connections](#troubleshooting-direct-peer-connections).

Save this as `index.html` and serve it as in the [single-file example](#single-file-example). Open it in two tabs with different player IDs and a fresh shared invite code. Use the left and right arrow keys to change your position and see it update in the other tab. For public game demos, see [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme).

```html
<!doctype html>
<meta charset="utf-8">
<pre id="players"></pre>
<script type="module">
import init, {
  init_with_config, join_room_async, register_event_callback,
  send_message_in_room, Delivery, MistEvent,
} from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js";

const id = prompt("Your player ID")?.trim();
const inviteCode = prompt("Shared invite code")?.trim();
if (!id || !inviteCode) throw new Error("Player ID and invite code are required.");

const room = "game";
const players = new Map();
const encoder = new TextEncoder();
const decoder = new TextDecoder();
let x = 0;

await init();
if (!init_with_config(id, JSON.stringify({
  signaling: { mode: "nostr", nostr: { inviteSalt: "mistlib-game-example", inviteCode } },
}))) throw new Error("Invalid MistLib configuration.");

register_event_callback((event, fromId, payload, roomId) => {
  if (roomId !== room) return;
  if (event === MistEvent.PeerDisconnected) players.delete(fromId);
  if (event !== MistEvent.Raw) return;
  const remoteX = Number(decoder.decode(payload));
  if (Number.isFinite(remoteX)) players.set(fromId, remoteX);
});

await join_room_async(room);
addEventListener("keydown", ({ key }) => {
  if (key === "ArrowLeft") x -= 1;
  if (key === "ArrowRight") x += 1;
});
setInterval(() => {
  send_message_in_room(room, "", encoder.encode(String(x)), Delivery.UnreliableOrdered);
  document.querySelector("#players").textContent = JSON.stringify([[id, x], ...players]);
}, 100);
</script>
```

## Single-file example

<a id="five-minute-tutorial"></a>
The hosted [five-minute tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) needs only a browser. This section is the same idea as one HTML file you save and serve yourself, for when you want to read or change the code. It uses its own invite salt and room (`lobby`), so it does not meet the hosted tutorial or the demos.

1. On each device, save the code below as `index.html` in its own directory. In that directory, run `python3 -m http.server 8000 --bind 127.0.0.1` and open `http://localhost:8000` in a modern browser. Start with two tabs on one device if that's easier.
2. Enter `alice` on one device and `bob` on the other. Pick a fresh shared invite code and enter it on both. Both peers join `lobby` and use the default Nostr relay list.
3. Check the page on both devices. Each should show a connection followed by a message, such as `Received from bob: hello` on Alice's device.

The page uses the beta build from the CDN. Both devices need internet access to load it and reach a common Nostr relay. If a peer stays at `Joining lobby…`, check access to the relay list and relays. If both join and keep waiting, check the invite codes, try the same network, and see [Troubleshooting direct peer connections](#troubleshooting-direct-peer-connections) for restrictive networks.

```html
<!doctype html>
<meta charset="utf-8">
<title>MistLib quickstart</title>
<pre id="log"></pre>
<script type="module">
const output = document.querySelector("#log");
const log = (message) => { output.textContent += message + "\n"; };
const encoder = new TextEncoder();
const decoder = new TextDecoder();

try {
  const nodeId = prompt("Peer ID (alice or bob)")?.trim();
  const inviteCode = prompt("Shared invite code")?.trim();
  if (!nodeId || !inviteCode) throw new Error("Enter a peer ID and invite code.");

  const {
    default: init, init_with_config, join_room_async, send_message_in_room,
    register_event_callback, MistEvent, Delivery,
  } = await import("https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js");
  await init();
  const ready = init_with_config(nodeId, JSON.stringify({
    signaling: { mode: "nostr", nostr: { inviteSalt: "mistlib-quickstart", inviteCode } },
  }));
  if (!ready) throw new Error("Invalid MistLib configuration.");

  const room = "lobby";
  register_event_callback((event, fromId, payload, roomId) => {
    if (roomId !== room) return;
    if (event === MistEvent.PeerConnected) {
      log(`Connected to ${fromId}. Sending hello…`);
      try {
        send_message_in_room(room, fromId, encoder.encode("hello"), Delivery.Reliable);
      } catch (error) {
        log(`Send failed: ${error}`);
      }
    } else if (event === MistEvent.Raw) {
      log(`Received from ${fromId}: ${decoder.decode(payload)}`);
    }
  });

  log(`Joining ${room}…`);
  await join_room_async(room);
  log(`Joined ${room}. Waiting for a peer…`);
} catch (error) {
  log(`MistLib error: ${error}`);
}
</script>
```

## Install

Pick the version by which peers you need to reach. Every peer in a room must run the same version.

| Channel | Version | Use it when |
| --- | --- | --- |
| `beta` | `0.8.0-beta.6` | Start here. Your app must talk to the hosted tutorial, the game demo, or the mistlib-examples Web, Python or Unity wrappers. The Web wrapper pair is `@tik-choco/mistlib-web@0.3.1-beta.7` |
| `latest` | `0.7.3` | Every peer is your own app and you prefer the stable channel. It does not connect to the tutorial or the demos |

```sh
npm install --save-exact @tik-choco/mistlib@0.8.0-beta.6
# Stable channel, does not connect to the tutorial or the demos
npm install --save-exact @tik-choco/mistlib@0.7.3
```

CDN import for a browser module, on the same version as the tutorial.

```js
import init, { init_with_config } from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js";
```

For engines and desktop apps, grab a native build from
[Releases](https://github.com/tik-choco-lab/mistlib/releases/latest):

| Platform | Asset | Library |
| --- | --- | --- |
| Linux | `mistlib-native-linux-x86_64-v<version>.zip` | `libmistlib.so` |
| Windows | `mistlib-native-windows-x86_64-v<version>.zip` | `mistlib.dll` |
| macOS | `mistlib-native-macos-aarch64-v<version>.zip` | `libmistlib.dylib` |
| Web | `mistlib-wasm-v<version>.zip` | `pkg/` — the same wasm build, to vendor |

> [!IMPORTANT]
> Pin a version. The overlay wire protocol may change between releases, and every peer in a
> deployment must run the same one.

[COMPATIBILITY.md](COMPATIBILITY.md) lists which published npm, release, Unity and example versions
can talk to each other, and the Unity Editor Play Mode constraints.

Unity, Python and JavaScript wrappers with runnable samples live in
[**mistlib-examples**](https://github.com/tik-choco-lab/mistlib-examples).

### Verified so far

On one Linux PC (loopback, a local Nostr relay, no STUN or TURN), browser and native peers on the
released 0.8.0-beta.6 connected and exchanged messages in every trial: 10 trials for each of four
browser and native pairs here, and 100 per pair with the published Web wrapper in
mistlib-examples. Rejoining or restarting under the same node ID delays the first messages by about
8 seconds in every released version, so use a new node ID each time you join. A fix is on
`develop` and not released yet.

Not evaluated yet: two devices, real networks and NAT, public relays, TURN, the Unity Editor,
Windows, macOS, and browsers other than Chromium. Details and how to rerun the checks are in
[CONNECTIVITY.md](CONNECTIVITY.md) and [COMPATIBILITY.md](COMPATIBILITY.md).

## API

| Call | Does |
| --- | --- |
| `init_with_config(id, json)` | Create the node. Returns `false` if the config is invalid |
| `join_room_async(id)` / `leave_room(id)` (Wasm), `join_room(ptr,len)` / `leave_room_id(ptr,len)` (native) | Enter or leave one room |
| `leave_all_rooms()` | Leave every room |
| `update_position(x, y, z)` | Report where you are |
| `send_message(target, bytes, delivery)` | Send to one peer, or to the room with `""` |
| `get_neighbors()` / `get_all_nodes()` | Current view of the room, as JSON |
| `storage_add(name, bytes)` / `storage_get(cid)` | Content-addressed storage |
| `register_event_callback(fn)` | Peer, area-of-interest and room events |
| `get_version()` / `get_build_info()` | Get the release version and the exact loaded build |

In WASM, `leave_room_id(id)` is a deprecated alias; `leave_room()` without an ID still leaves all rooms and warns once. Native preserves the deprecated `void leave_room(void)` (all rooms) and `void leave_room_id(const uint8_t*, size_t)` symbols.

`get_build_info()` returns a JSON string containing `version`, `commit`, `dirty`, `profile`, and
`target`. It identifies the source commit and whether tracked local changes were present.

Without an explicit room, these act across every room you have joined: `send_message("", …)`
broadcasts to all of them and `get_neighbors()` merges their views. Multi-room applications
should use the `*_in_room` variants, which take a room id.

The native library uses a C ABI with `(pointer, length)` pairs. Neighbor and node lists
arrive as events. See [the native API](mistlib-native/src/ffi.rs) for room-scoped calls.

Native `register_event_callback`, `register_event_callback_v2` and `register_log_callback` accept
`NULL` to unregister (unreleased, after 0.8.0-beta.6). When the call returns, the previous callback
is not running and will not be called again, so a host such as the Unity Editor can free it before
a domain reload.

Native `get_version` / `get_build_info` write into caller-owned buffers. If a buffer is too small,
they copy nothing and return the required byte length, so a zero-length call can query the size.

**Delivery modes** — `Delivery.Reliable` (`0`) arrives in order; `Delivery.UnreliableOrdered`
(`1`) may drop but never reorders; `Delivery.Unreliable` (`2`) may drop or reorder, for the
lowest latency. Event ids come from the `MistEvent` enum the same way.

`Delivery.ReliableUnordered` (`3`) is fully reliable without an ordering guarantee; it falls back to reliable ordered when the optional channel is unavailable.

## Configuration

A JSON object passed to `init_with_config`, or to `set_config` later. Anything you omit keeps its
default, and `get_config()` dumps the configuration currently in effect, which is the quickest way
to see every key and what it is set to.

| Key | Default | Meaning |
| --- | --- | --- |
| `signaling.mode` | `"nostr_auto"` | `"nostr_auto"` prefers local relays; `"nostr"` connects to all relays; `"websocket"` uses WebSocket signaling |
| `signaling.nostr.relays` | *(empty)* | Relays used for peer discovery. Left empty, mistlib fetches a relay list over the network at startup — set this to keep discovery under your control |
| `signaling.nostr.inviteSalt` / `inviteCode` | placeholders | Shared secret scoping discovery to your app |
| `aoiRange` | `10.0` | Radius, in world units, that counts as near |
| `maxConnectionCount` | `30` | Upper bound on simultaneous peer connections |
| `hopCount` | `2` | Maximum relay hops for a message |
| `maxMessageBytes` | `65536` | Rejection threshold for a single message |
| `storageMaxCapacityMb` | `8192` | Local budget for content-addressed storage |
| `iceServers` | 3 public STUN servers | WebRTC ICE servers. Replace to add your own TURN |

### Troubleshooting direct peer connections

The default `iceServers` list has three public STUN servers and no TURN server. STUN helps peers establish direct connections. A TURN server relays traffic when a mobile network, carrier-grade NAT (CGNAT), or firewall prevents a direct connection.

1. Confirm that both peers joined the same room with the same invite code. Try the same peers on a network where they can connect. If that works but a peer keeps waiting on tethering or a corporate network, try TURN.
2. On both peers, add the example’s `iceServers` array to the JSON passed to `init_with_config`. This replaces the default list, so include any STUN servers you want to keep. Replace the TURN URL, `username`, and `credential` with values from a TURN server both peers can reach. If UDP is blocked, browser peers can use a TCP TURN endpoint such as `turn:turn.example.com:3478?transport=tcp` if the server offers it. Native peers currently require UDP to reach TURN.
3. Restart both peers, rejoin the room, and check that a message sent by one peer arrives at the other.

```json
{
  "iceServers": [
    { "urls": ["stun:stun.l.google.com:19302"] },
    { "urls": ["turn:turn.example.com:3478"], "username": "user", "credential": "pass" }
  ]
}
```

## Building from source

The toolchain version is pinned in `rust-toolchain.toml`, so `rustup` picks it up for you.

```sh
cargo build --release -p mistlib-native                        # .so / .dll / .dylib
cd mistlib-wasm && wasm-pack build --target web --release      # pkg/
```

## Built with mistlib

A family of browser apps shares state peer-to-peer using mistlib — [TC Space](https://tik-choco.github.io/tc-vrsns2/), [TC Town](https://tik-choco.github.io/tc-town/), [TC Chat](https://tik-choco.github.io/tc-chat/), [TC Storage](https://tik-choco.github.io/tc-storage/) and more. Browse them from [TC Home](https://tik-choco.github.io/tc-home/).

## Status

Under active development; the API is not yet stable. Releases are tagged, and the wire protocol
may change between them.

## License

[Mozilla Public License 2.0](LICENSE)

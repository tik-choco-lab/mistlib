<div align="center">

# mistlib

**Peer-to-peer communication for browsers and native apps.**

[![npm](https://img.shields.io/npm/v/@tik-choco/mistlib?logo=npm&logoColor=white&label=npm&color=cb3837)](https://www.npmjs.com/package/@tik-choco/mistlib)
[![release](https://img.shields.io/github/v/release/tik-choco-lab/mistlib?label=release&color=2f6feb)](https://github.com/tik-choco-lab/mistlib/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/tik-choco-lab/mistlib/ci.yml?branch=main&label=CI)](https://github.com/tik-choco-lab/mistlib/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

English · [日本語](README.ja.md) · [简体中文](README.zh.md)

</div>

MistLib is a Rust library for building P2P applications with messaging, shared storage, and media. It ships as WebAssembly for browsers and as a native library for engines and desktop apps. Peers discover each other through Nostr relays without a dedicated signaling server.

This README covers **mistlib v0.8.0-beta.10**.

## Quick start

Pick the row that matches what you are building.

| You want to | Start here |
| --- | --- |
| Try MistLib now, with nothing to install | [Hosted five-minute tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/): open it, select **Room link** to open a second tab or device, and exchange messages |
| Run the same idea from your own HTML file | [Five-minute tutorial](#five-minute-tutorial): save one HTML file, serve it locally, and open it in two browser tabs. No build step or account |
| Add P2P to a web page or web app | Load the WebAssembly package from the CDN or npm. See [Install](#install) and [Usage](#usage) |
| Prototype a small P2P game | Play the hosted [shared board game](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/) with a friend, then start from [P2P multiplayer games](#p2p-multiplayer-games) |
| Use Unity, Python, or the JavaScript wrapper | [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme): wrappers, runnable demos, and a Unity-to-browser walkthrough. [Unity](#unity) explains which Unity package to use |
| Embed the native library in C, C++, or another engine | Download a native build in [Install](#install) and call the [Native C ABI](#native-c-abi) |
| See finished apps built on MistLib | [Built with mistlib](#built-with-mistlib) |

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

For background on how P2P games connect players, where they fit, and their trade-offs compared with server-based games, see [What is a P2P game?](https://tik-choco.com/en/p2p-multiplayer-game/) on tik-choco.com.

- Large matches where every player needs frequent updates from every other player can hit bandwidth and connection limits. The area-of-interest overlay can prioritize nearby peers. Test capacity at your target player count and update rate.
- Competitive games requiring server-authoritative simulation or strong anti-cheat are a poor fit for a peer-only design. The game owns simulation, state validation, and authority.
- The example requires a common reachable Nostr relay for discovery. Default STUN helps establish direct links. Restrictive NAT or firewalls can require a reachable TURN relay you configure. See [Troubleshooting direct peer connections](#troubleshooting-direct-peer-connections).

Save this as `index.html` and serve it as in the [five-minute tutorial](#five-minute-tutorial). Open it in two tabs with different player IDs and a fresh shared invite code. Use the left and right arrow keys to change your position and see it update in the other tab. For hosted demos, see the [MistLib demo list](https://tik-choco-lab.github.io/mistlib-examples/examples/web/demos.html).

```html
<!doctype html>
<meta charset="utf-8">
<pre id="players"></pre>
<script type="module">
import init, {
  init_with_config, join_room_async, register_event_callback,
  send_message_in_room, Delivery, MistEvent,
} from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js";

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

## Five-minute tutorial

To try MistLib before writing any code, open the [hosted tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) instead. The steps below build the same kind of page yourself. The hosted tutorial and demos still load
engine 0.8.0-beta.6, so they do not meet a page built from these steps. See
[COMPATIBILITY.md](COMPATIBILITY.md) for which versions meet.

1. On each device, save the code below as `index.html` in its own directory. In that directory, run `python3 -m http.server 8000 --bind 127.0.0.1` and open `http://localhost:8000` in a modern browser. Start with two tabs on one device if that's easier.
2. Enter `alice` on one device and `bob` on the other. Pick a fresh shared invite code and enter it on both. Both peers join `lobby` and use the default Nostr relay list.
3. Check the page on both devices. Each should show a connection followed by a message, such as `Received from bob: hello` on Alice's device.

The page loads the version this README covers from the CDN. Both devices need internet access to load it and reach a common Nostr relay. If a peer stays at `Joining lobby…`, check access to the relay list and relays. If both join and keep waiting, check the invite codes, try the same network, and see [Troubleshooting direct peer connections](#troubleshooting-direct-peer-connections) for restrictive networks.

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
  } = await import("https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js");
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

Install the exact version used in the examples. The npm dist-tags track their respective channels.

```sh
npm install --save-exact @tik-choco/mistlib@0.8.0-beta.10  # the version this README describes
npm install @tik-choco/mistlib@beta                       # latest beta
npm install @tik-choco/mistlib                            # latest stable (latest)
```

You can import the same pinned version directly from a CDN.

```js
import init, { init_with_config } from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js";
```

For engines and desktop apps, download the native build of the same version from the
[release for this version](https://github.com/tik-choco-lab/mistlib/releases/tag/v0.8.0-beta.10).
Open prereleases by tag because `releases/latest` lists stable releases only.

| Platform | Asset | Library |
| --- | --- | --- |
| Linux | `mistlib-native-linux-x86_64-v<version>.zip` | `libmistlib.so` |
| Windows | `mistlib-native-windows-x86_64-v<version>.zip` | `mistlib.dll` |
| macOS | `mistlib-native-macos-aarch64-v<version>.zip` | `libmistlib.dylib` |
| Web | `mistlib-wasm-v<version>.zip` | `pkg/` — the same wasm build, to vendor |

> [!IMPORTANT]
> Pin one version for every peer — browser and native alike — and upgrade them together.
> Peers running different versions may fail to connect or to understand each other's messages.

[COMPATIBILITY.md](COMPATIBILITY.md) lists which published npm, release, Unity and example versions
can talk to each other, and the Unity Editor Play Mode constraints. The hosted tutorial, the demos
and the mistlib-examples wrappers can load an older engine than this README; check it there before
connecting your app to them.

Unity, Python and JavaScript wrappers with runnable samples live in
[**mistlib-examples**](https://github.com/tik-choco-lab/mistlib-examples).

### Unity

There are two Unity packages. Pick one by the peers your app must meet.

| Your Unity app talks to | Use |
| --- | --- |
| Browsers, the hosted demos, Python, or other Unity apps. **Recommended for new projects** | The Unity wrapper in mistlib-examples (C# API `MistLib.MistEngine`). Start with [Exchange messages between Unity and a browser](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser) |
| Only Unity or native peers on the engine that mistlib-unity bundles | [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity) (C# API `TikChoco.MistLib.MistClient`), installed from a Git URL |

Both packages are named `com.tik-choco.mistlib` and have different C# APIs, so install only one
per project. The engine each one loads, and the peers it can meet, are listed in
[COMPATIBILITY.md](COMPATIBILITY.md). Check the first message exchange with a browser and repeated
Play Mode sessions in one Editor as two separate steps; the
[Unity steps](skills/mistlib/references/unity.md) describe both.

### AI coding agents

The [`mistlib` agent skill](skills/mistlib/SKILL.md) tells a coding agent which package to choose,
which version to pin, and how to check a Unity integration. It follows COMPATIBILITY.md and this
README. Install it with `npx skills add tik-choco-lab/mistlib`, or copy the `skills/mistlib`
directory into the skills directory your agent reads, such as `.claude/skills/` for Claude Code.

### Verified so far

On one Linux PC (loopback, a local Nostr relay, no STUN or TURN), browser and native peers on the
released 0.8.0-beta.6 connected and exchanged messages in every trial: 10 trials for each of four
browser and native pairs, and 100 per pair with the published Web wrapper in mistlib-examples.
Rejoining or restarting under the same node ID delays the first messages by about 8 seconds in
0.8.0-beta.6 and earlier, so use a new node ID each time you join with those versions.
0.8.0-beta.7 includes the fix. Its published npm package and Linux native library were measured the
same way: native and Chromium peers, 10 trials each, delivered within 100 ms after a rejoin or
restart. The hosted demos, the published Web wrapper and mistlib-examples still load 0.8.0-beta.6.

Not evaluated yet: two devices, real networks and NAT, public relays, TURN, the Unity Editor,
Windows, macOS, and browsers other than Chromium. Details and how to rerun the checks are in
[CONNECTIVITY.md](CONNECTIVITY.md) and [COMPATIBILITY.md](COMPATIBILITY.md).

## Usage

```js
import init, {
  init_with_config, join_room_async, update_position, send_message,
  register_event_callback, get_version, get_build_info, MistEvent, Delivery,
} from "@tik-choco/mistlib";

await init();
console.log("MistLib", get_version(), JSON.parse(get_build_info()));

init_with_config("alice", JSON.stringify({
  signaling: {
    mode: "nostr_auto", // the default: tries local relays first, others only if none connects
    nostr: {
      relays: ["wss://relay.example.com"],
      inviteSalt: "my-app-2026",     // peers sharing a salt and code find each other
      inviteCode: "a-shared-secret", // pick your own — the built-in values are placeholders
    },
  },
  aoiRange: 20.0,
}));

register_event_callback((eventType, fromId, payload, roomId) => {
  if (eventType === MistEvent.PeerConnected) console.log("peer joined:", fromId);
});

await join_room_async("lobby");
update_position(0.0, 1.5, 0.0);
send_message("", new TextEncoder().encode("hello"), Delivery.Reliable); // "" = broadcast
```

Call `update_position` as your avatar moves — it is what drives topology and area of interest.

## API

The tables list the main entry points. For the full WASM API, see the package's
`mistlib_wasm.d.ts`, [core exports](mistlib-wasm/src/ffi.rs), and [storage exports](mistlib-wasm/src/storage.rs).
See the [native exports](mistlib-native/src/ffi.rs) for the full C ABI.

An empty target broadcasts to every joined room, and the WASM `get_neighbors()`
merges their views. Use the `*_in_room` functions to scope a call to one room.

### WASM (JavaScript)

| Function | Behavior |
| --- | --- |
| `init_with_config(id: string, config: string): boolean` | Create the node. Returns `false` if the config is invalid |
| `set_config(data: string): boolean` / `get_config(): string` | Change or read the configuration (JSON) |
| `join_room(room_id: string): void` | Join a room. Call again with other ids to be in several rooms |
| `join_room_async(room_id: string): Promise<any>` | Same, resolving once the room is usable |
| `leave_room(room_id?: string \| null): void` | Leave the specified room or cancel its pending join. Throws if neither exists |
| `leave_room_async(room_id: string): Promise<any>` | Leave the specified room and wait for cleanup before rejoining |
| `leave_all_rooms(): void` | Leave every room and cancel pending joins |
| `update_position(x: number, y: number, z: number): void` | Report where you are, in every joined room |
| `update_position_in_room(room_id: string, x: number, y: number, z: number): void` | Same, in one room. Throws if it is not joined |
| `send_message(target_id: string, data: Uint8Array, method: number): void` | Send to one peer, or broadcast with `""` |
| `send_message_in_room(room_id: string, target_id: string, data: Uint8Array, method: number): void` | Send through one room. Throws if it is not joined |
| `get_neighbors(): string` / `get_all_nodes(): string` | Current view as JSON |
| `get_neighbors_in_room(room_id: string): string` / `get_all_nodes_in_room(room_id: string): string` | One room's view as JSON. Throws if the room is missing |
| `set_node_identity(publicKey: Uint8Array, sign: Function): string` / `clear_node_identity(): void` | Before joining, set the Ed25519 key behind the node ID it returns. `sign(message)` returns the signature or a `Promise` of it. Other members cannot use that ID, and peers receive your direct messages with `senderAuth` = `1` |
| `node_id_for_public_key(publicKey: Uint8Array): string` | The node ID that belongs to an Ed25519 public key |
| `register_event_callback(callback: Function): void` | `callback(eventType, fromId, payload, roomId, via, senderAuth)` for peer, area-of-interest and room events. Do not authorize anything with `fromId` unless `senderAuth` is `1` |
| `storage_add(name: string, data: Uint8Array): Promise<string>` | Copy `data` at call time, store it, and resolve to its content ID (CID) |
| `storage_add_owned(name: string, data: Uint8Array): Promise<string>` | Store `data` by taking ownership of its buffer instead of copying it at call time. See the note below |
| `storage_add_pinned_owned(name: string, data: Uint8Array): Promise<string>` | `storage_add_owned`, pinning the blob against eviction as part of the add |
| `storage_get(root_cid: string): Promise<Uint8Array>` | Fetch a blob by CID |
| `get_version(): string` / `get_build_info(): string` | Release version, and JSON describing the loaded build |

Use `storage_add` by default: it copies `data` before returning, so you can reuse the buffer
immediately. For large data, the `_owned` forms avoid that extra full copy (data is still copied
into Wasm memory). Do not swap them in without checking who else uses the buffer:

- On acceptance, they synchronously detach the **entire** backing `ArrayBuffer`, even when `data`
  is a partial view. Every view of that buffer becomes unusable, but only the bytes in `data` are stored.
- Once accepted, ownership is not returned, even if the write later fails. To retry, read the
  source again or keep your own copy.
- If the buffer cannot be transferred (for example, a `SharedArrayBuffer`, an already detached
  buffer, or a runtime without transfer support), the Promise rejects. They never fall back to copying.

#### Deprecated WASM forms

| Function | Behavior | Use instead |
| --- | --- | --- |
| `leave_room()` with the ID omitted, `null`, or `undefined` | Leaves every room and logs a warning once | `leave_all_rooms()` |
| `leave_room_id(room_id: string): void` | Alias of `leave_room(room_id)` | `leave_room(room_id)` |
| `leave_room_id_async(room_id: string): Promise<any>` | Alias of `leave_room_async(room_id)` | `leave_room_async(room_id)` |

### Native C ABI

Pass strings as UTF-8 and binary payloads as raw bytes. Both use `(pointer, length)` pairs
with no trailing NUL. Use events to receive neighbor and node information.

| Symbol | Behavior |
| --- | --- |
| `bool init_with_config(const uint8_t* id_ptr, size_t id_len, const uint8_t* config_ptr, size_t config_len)` | Create the node. Returns `false` if the config is invalid |
| `void set_config(const uint8_t* data, size_t len)` | Change the configuration (JSON) |
| `void join_room(const uint8_t* room_ptr, size_t room_len)` | Join a room |
| `void leave_room_id(const uint8_t* room_ptr, size_t room_len)` | Deprecated name for leaving one room or canceling its pending join. A missing room is a no-op |
| `void leave_all_rooms(void)` | Leave every room and cancel pending joins |
| `void leave_room(void)` | Deprecated. Leaves **every** room, like `leave_all_rooms` |
| `void update_position(float x, float y, float z)` | Report where you are, in every joined room |
| `void update_position_in_room(const uint8_t* room_ptr, size_t room_len, float x, float y, float z)` | Same, in one room |
| `void send_message(const uint8_t* target_ptr, size_t target_len, const uint8_t* data_ptr, size_t data_len, uint32_t method)` | Send to one peer, or broadcast with an empty target |
| `void send_message_in_room(const uint8_t* room_ptr, size_t room_len, const uint8_t* target_ptr, size_t target_len, const uint8_t* data_ptr, size_t data_len, uint32_t method)` | Send through one room. If the room is missing, the library logs and drops the message |
| `void register_event_callback(EventCallback cb)` | `void cb(uint32_t type, const uint8_t* from, size_t from_len, const uint8_t* data, size_t data_len)`. Pass `NULL` to unregister (0.8.0-beta.7 and later); when the call returns, the previous callback is not running and is never called again |
| `void register_event_callback_v2(EventCallbackV2 cb)` | `void cb(uint32_t type, const uint8_t* room, size_t room_len, const uint8_t* from, size_t from_len, const uint8_t* data, size_t data_len)`. Both fire if both are registered. `NULL` unregisters it the same way |
| `uint32_t storage_add(const uint8_t* name_ptr, size_t name_len, const uint8_t* data_ptr, size_t data_len, uint8_t* cid_buffer, size_t cid_buffer_len)` | Store a blob and write its CID. Returns the CID length, or `0` on failure or if the buffer is too small |
| `uint32_t storage_get(const uint8_t* cid_ptr, size_t cid_len, uint8_t* buffer, size_t buffer_len)` | Fetch a blob. Returns the bytes written, the required length if the buffer is too small, or `0` on failure |
| `uint32_t get_config(uint8_t* buffer, size_t buffer_len)` | Write the configuration JSON. Returns its length, or `0` if the buffer is too small |
| `uint32_t get_version(uint8_t* buffer, size_t buffer_len)` / `uint32_t get_build_info(uint8_t* buffer, size_t buffer_len)` | Write the version or build JSON. If the buffer is too small, copy nothing and return the required length |

A per-room native `leave_room(const uint8_t*, size_t)` is planned for a future release.
Use `leave_room_id` to leave one room and `leave_all_rooms` to leave them all.

`get_build_info()` returns a JSON string containing `version`, `commit`, `dirty`, `profile`, and
`target`. It identifies the source commit and whether tracked local changes were present.

**Delivery modes** — These describe retransmission and ordering while a connection stays up.
`Delivery.Reliable` (`0`) retransmits lost data and keeps order; `Delivery.UnreliableOrdered`
(`1`) may drop but never reorders; `Delivery.Unreliable` (`2`) may drop or reorder, for the
lowest latency. `Delivery.ReliableUnordered` (`3`) retransmits lost data without an ordering
guarantee; it falls back to reliable ordered when the optional channel is unavailable.
Event ids come from the `MistEvent` enum the same way.

No mode guarantees delivery across a disconnect or reconnect, or tells you that the receiving app
has processed a message. If your app needs that, design message IDs, acknowledgments, resends, and
deduplication at the application layer.

## Configuration

A JSON object passed to `init_with_config`, or to `set_config` later. Anything you omit keeps its
default, and `get_config()` dumps the configuration currently in effect, which is the quickest way
to see every key and what it is set to.

| Key | Default | Meaning |
| --- | --- | --- |
| `signaling.mode` | `"nostr_auto"` | `"nostr_auto"` tries loopback relays first and falls back to other relays if none connects. `"nostr"` connects to all relays. `"websocket"` uses WebSocket signaling |
| `signaling.nostr.relays` | *(empty)* | Relays used for peer discovery. Left empty, mistlib fetches a relay list over the network at startup — set this to keep discovery under your control |
| `signaling.nostr.inviteSalt` / `inviteCode` | placeholders | Shared secret scoping discovery to your app. The placeholders are public, so with them mistlib connects only to loopback relays. Set your own values, with a long random `inviteCode` |
| `aoiRange` | `10.0` | Radius, in world units, that counts as near |
| `maxConnectionCount` | `30` | Upper bound on simultaneous peer connections |
| `hopCount` | `2` | Maximum relay hops for a message |
| `maxMessageBytes` | `65536` | Rejection threshold for a single message |
| `storageMaxCapacityMb` | `8192` | Local budget for content-addressed storage |
| `iceServers` | 3 public STUN servers | WebRTC ICE servers. Replace to add your own TURN |

### Troubleshooting direct peer connections

The default `iceServers` list has three public STUN servers and no TURN server. STUN helps peers establish direct connections. A TURN server relays traffic when a mobile network, carrier-grade NAT (CGNAT), or firewall prevents a direct connection.

1. Confirm that both peers joined the same room with the same invite code. Try the same peers on a network where they can connect. If that works but a peer keeps waiting on tethering or a corporate network, try TURN.
2. On both peers, add the example’s `iceServers` array to the JSON passed to `init_with_config`. This replaces the default list, so include any STUN servers you want to keep. Replace the TURN URL, `username`, and `credential` with values from a TURN server both peers can reach. If UDP is blocked, use a TCP or TLS endpoint that the server offers, such as `turns:turn.example.com:443`. On a network that requires a proxy, also set `HTTPS_PROXY` for native peers. Native peers need 0.8.0-beta.10 or later for both. See [Networks that block UDP or require a proxy](CONNECTIVITY.md#networks-that-block-udp-or-require-a-proxy).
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

A family of browser apps shares state peer-to-peer using mistlib — [TC Space](https://tik-choco.github.io/tc-space/), [TC Town](https://tik-choco.github.io/tc-town/), [TC Chat](https://tik-choco.github.io/tc-chat/), [TC Storage](https://tik-choco.github.io/tc-storage/) and more. Browse them from [TC Home](https://tik-choco.github.io/tc-home/).

## Status

Under active development; the API is not yet stable. Releases are tagged, and the wire protocol
may change between them.

## License

[Mozilla Public License 2.0](LICENSE)

---
name: mistlib
description: Add MistLib peer-to-peer networking (WebRTC with Nostr relay discovery) to a browser page, a Unity project or a native app by starting from the official samples. Use when the user mentions MistLib, mistlib-unity, mistlib-examples, @tik-choco/mistlib, MistEngine or MistClient, or wants Unity and browser peers to exchange messages. Covers choosing the package, pinning one engine version on every peer, matching discovery settings, and checking the first message exchange and repeated Unity Play Mode sessions as separate steps.
---

# MistLib

MistLib connects browsers, Unity and native apps peer to peer. Peers find each other through
Nostr relays, so there is no signaling or game server to run. This skill describes the release
documented in this repository, **mistlib v0.8.0-beta.10**. The facts below come from
[COMPATIBILITY.md](../../COMPATIBILITY.md); when they disagree with something you remember, trust
that file, and tell the user which file you used.

## Rule 1: one engine version on every peer

Only peers that load the same engine version are supported. Mixed versions are not guaranteed to
connect, even if a particular pair has connected before, so do not rely on them.
Before you debug discovery, NAT or your own code, have every peer print the loaded version:

| Runtime | Version query |
| --- | --- |
| Browser (Wasm) or native C ABI | `get_version()` |
| Web wrapper `@tik-choco/mistlib-web` | `getVersion()` |
| Unity, mistlib-examples wrapper | `MistEngine.I.GetVersion()` |
| Python wrapper | `get_version()` |

Install exact versions. `npm install @tik-choco/mistlib` without a version installs the `latest`
stable line, which does not talk to the tutorial or the demos.

## Rule 2: choose the path before writing code

| The user wants to | Use | Engine |
| --- | --- | --- |
| Try MistLib, or start a browser app | The [five-minute tutorial](../../README.md#five-minute-tutorial), then `npm install --save-exact @tik-choco/mistlib@0.8.0-beta.10` or the jsDelivr URL `https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js` | This release |
| Use the JavaScript wrapper | `@tik-choco/mistlib-web@0.3.1-beta.7`, installed with `--save-exact` together with the engine version that COMPATIBILITY.md lists for it | 0.8.0-beta.6 |
| **Use Unity (recommended Unity path)**, including any app that talks to browsers, the hosted demos or Python | The Unity wrapper in [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples) (`wrappers/unity`, C# API `MistLib.MistEngine`), with the engine from `just fetch 0.8.0-beta.6`. Follow [references/unity.md](references/unity.md) | 0.8.0-beta.6 |
| Ship a Unity desktop app where **every** peer is Unity or native 0.7.1, installed from a Git URL with the engine bundled | [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity) `0.7.1` (UPM tag `v0.7.1`, C# API `TikChoco.MistLib.MistClient` and `MistRuntimeHost`) | 0.7.1 |
| Embed MistLib in C, C++ or another engine | The native libraries of the [release for this version](https://github.com/tik-choco-lab/mistlib/releases/tag/v0.8.0-beta.10) and the [Native C ABI](../../README.md#native-c-abi) | This release |

Unity rules:

- Both Unity packages are named `com.tik-choco.mistlib` but have different C# APIs. Install only
  one per project. Before adding either, read `Packages/manifest.json` and remove the other.
- Do not mix the two APIs in code. `MistEngine` (mistlib-examples) and `MistClient`
  (mistlib-unity) are not interchangeable, and samples written for one do not compile with the other.
- mistlib-unity `0.7.1` cannot meet the hosted tutorial or the hosted demos, which load
  0.8.0-beta.6. A browser peer for mistlib-unity needs `@tik-choco/mistlib-web@0.3.0` with
  `@tik-choco/mistlib` 0.7.1.
- The mistlib-examples Unity wrapper loads 0.8.0-beta.6, so it does not meet a browser app on
  this release (the README tutorial). A browser peer for it needs
  `@tik-choco/mistlib` version 0.8.0-beta.6, installed with `--save-exact` (see COMPATIBILITY.md).
- Unity 6 (6000.0) or later, on Windows x86_64, Linux x86_64 or macOS on Apple silicon. Android,
  iOS and WebGL players are not supported.
- MistNet is an earlier Unity-only library, not a MistLib wrapper. Do not use it for new MistLib work.

## Rule 3: both peers need the same discovery settings

A matching version is not enough. Both peers need the same room, the same `inviteSalt` and
`inviteCode`, and at least one Nostr relay that both can reach.

- The browser uses the engine's public relay list. The Unity and Python wrappers in
  mistlib-examples default to a local relay at `ws://127.0.0.1:7777`. To meet a browser, give
  Unity `"relays": []`, which selects the same public list.
- `nostr_auto` uses a reachable local relay and then skips the public relays. Stop any local relay
  on either machine when the other side uses public relays.
- Restrictive NAT, corporate or mobile networks may need a TURN server in `iceServers`. MistLib
  ships none.

## Rule 4: send after `PeerConnected`

Send to a peer only after `PeerConnected` arrives for it. `update_position` only moves the
overlay's area of interest; send game state as messages. Use `ReliableOrdered` for events that must arrive in order, and
`Unreliable` or `UnreliableOrdered` for snapshots that the next one replaces.

## Verify in two separate steps

Do not report a Unity integration as working until the user has passed both checks in
[references/unity.md](references/unity.md), and report each one separately:

1. **First exchange.** A clean Unity project joins the browser tutorial and a message makes a
   round trip.
2. **Repeated Play Mode.** Without restarting the Editor, at least five Play Mode sessions each
   connect, exchange a message, and leave without errors.

A first exchange that passes says nothing about repeated Play Mode, and the reverse is also true.
If you cannot run Unity yourself, say that the checks were not run, give the user the steps, and
ask for the Console and browser output.

## Known limits of the published engines

These apply to engine 0.8.0-beta.6 and earlier, which is what the mistlib-examples Unity wrapper,
`@tik-choco/mistlib-web@0.3.1-beta.7`, the hosted demos and mistlib-unity 0.7.1 load. Engine
0.8.0-beta.7 (npm `beta` tag and the v0.8.0-beta.7 release) fixes the callback, rejoin delay and
discovery limits below; the crash-detection time is unchanged. Do not tell users that a wrapper has
the fixes until it loads 0.8.0-beta.7.

- The native engine cannot be unloaded and callbacks cannot be unregistered. The Unity wrapper
  leaves all rooms when Play Mode ends. Do not let scripts recompile while playing.
- Leave **Custom Node Id** empty in Unity, and create a new node ID for each session in other
  runtimes. Rejoining with the same node ID delays the first `ReliableOrdered` messages by about
  8 seconds.
- After several quick restarts under new node IDs, a later session may wait up to about
  5 minutes for discovery. Reload the browser tab or restart the other peers.
- A peer that crashes or closes without leaving is reported as `PeerDisconnected` after about
  10–15 seconds.

## What has not been verified

As of the date in COMPATIBILITY.md, nobody has run either Unity package inside a Unity Editor or
player. Play Mode behavior was replayed through the native library. Windows, macOS, Safari,
phones, two real networks, NAT traversal and TURN were not covered. Tell the user when a result
they rely on falls in this list.

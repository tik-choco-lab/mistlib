---
name: mistlib-getting-started
description: Add the MistLib peer-to-peer library to a browser, web app or native project and get two peers to exchange a first message. Use when asked to install MistLib, pick an npm or release version, connect two tabs or devices, or debug why MistLib peers do not find each other. For Unity projects use the mistlib-unity skill instead.
---

# MistLib: getting started

MistLib connects peers over WebRTC (browsers) or WebRTC / ICE+QUIC (native). Peers find each
other through Nostr relays, so no signaling server is needed. Every peer in a room must load the
same engine version.

## 1. Pick the path and pin the version

Version facts as of 2026-12-10. The source of truth is
[COMPATIBILITY.md](../../COMPATIBILITY.md); re-read it if this repository is newer.

| Building | Use | Engine |
| --- | --- | --- |
| First message between two browser tabs, nothing to install | The hosted [five-minute tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/). To hand over code, the README single-file example: one HTML file importing `https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js` | 0.8.0-beta.6 |
| Web app that must talk to the browser demos or the Unity wrapper in mistlib-examples | `npm install --save-exact @tik-choco/mistlib@0.8.0-beta.6` | 0.8.0-beta.6 |
| Web app on the stable channel only | `npm install --save-exact @tik-choco/mistlib@0.7.3` | 0.7.3 |
| Native app, C/C++, Python, another engine | The release zip for the same tag from [Releases](https://github.com/tik-choco-lab/mistlib/releases), or the Python wrapper in mistlib-examples (`just fetch 0.8.0-beta.6`) | same as the tag |
| Unity | Stop here and use the [mistlib-unity skill](../mistlib-unity/SKILL.md) | — |

Rules:

- Always pin an exact version (`--save-exact`, a versioned CDN URL, a release tag). Never use
  `@latest`, `@beta` or an unversioned CDN URL in code you hand over.
- 0.7.x and 0.8.x peers are not supported together. If the app must talk to the browser demos,
  pick 0.8.0-beta.6 everywhere.
- `npm i @tik-choco/mistlib-web` without a version installs a wrapper that needs engine 0.7.1.
  Install the pinned pair from the mistlib-examples COMPATIBILITY page instead.

## 2. Start from an existing sample

Copy a sample rather than writing the setup from scratch:

- Browser, two tabs: the README [single-file example](../../README.md#single-file-example). Invite salt
  `mistlib-quickstart`, room `lobby`.
- Browser game loop: the [P2P multiplayer games](../../README.md#p2p-multiplayer-games) example.
  Invite salt `mistlib-game-example`, room `game`.
- Web wrapper, Python and more demos: [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme).
  Its hosted [five-minute tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) uses invite salt `mistlib-text-tutorial` and room
  `text-chat`. It does not meet the README single-file example, because the salt and room differ.
  The hosted [game demo](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/) and [multiplayer guide](https://tik-choco-lab.github.io/mistlib-examples/examples/web/p2p-multiplayer.html) use the mistlib-examples Web wrapper;
  the guide installs `@tik-choco/mistlib-web@0.3.1-beta.7` on engine 0.8.0-beta.6.

Keep these properties of the samples when you adapt them:

- `init_with_config(id, json)` returns `false` for an invalid config. Check it.
- Give each peer a distinct node ID. A fresh random ID per run is safest: with released engines,
  a peer that rejoins under the same ID gets its first messages about 8 s late.
- Register the event callback before joining. Filter on `roomId`.
- Send to a peer only after `PeerConnected` for it. Earlier `Reliable` sends can hold back later
  ones for about 8 s.
- Peers meet only with the same room, `inviteSalt`, `inviteCode`, and at least one Nostr relay
  both can reach. Use a fresh invite code per test.
- Serve pages from `http://localhost` or `https://`. A plain HTTP LAN address is not a secure
  context and the tutorial will not run there.

## 3. Verify the first exchange

Done means a message went both ways, not that the page loaded.

1. Serve the page: `python3 -m http.server 8000 --bind 127.0.0.1`, open `http://localhost:8000`
   in two tabs.
2. Enter different peer IDs and the same fresh invite code.
3. Pass: each tab logs `Connected to <other>` and then `Received from <other>: hello`.
4. Check the loaded version on both peers with `get_version()` and include it in your report.

For an automated check of the same engine without a browser UI, the repository's loopback
benchmark runs native and headless Chromium peers against a local relay. See
[CONNECTIVITY.md](../../CONNECTIVITY.md) for how to rerun it.

## 4. When peers do not connect

Check in this order and stop at the first mismatch:

1. Same `get_version()` on both peers.
2. Same room, invite salt and invite code. Watch for whitespace in pasted codes.
3. Both peers reach a common relay. If you run a local relay, `nostr_auto` uses it and skips the
   public relays, so a remote peer never meets you.
4. Same network first. If that works and another network does not, the network needs TURN: see
   [Troubleshooting direct peer connections](../../README.md#troubleshooting-direct-peer-connections).

## 5. Report honestly

State which of these you actually ran, and say "not run" for the rest:

- Engine version and commit each peer loaded (`get_build_info()`).
- Same machine, or two devices; which networks.
- Public relays or a local relay.
- Whether a message went both ways, and how long the first connection took.

Do not describe loopback or single-machine results as real-network results. COMPATIBILITY.md
lists what the project itself has and has not verified.

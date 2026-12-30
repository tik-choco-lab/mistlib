# Compatibility

Which MistLib packages work together, and what each combination was checked against. Last
reviewed on 2026-12-24.

## The rule

Only peers that load the **same engine version** are supported. The Unity wrappers require an
exact engine version, and the wire protocol may change between releases. Mixed versions, such as
0.7.x with 0.8.x, are outside the supported scope: some combinations have connected in individual
checks, but no mixed combination is guaranteed to connect or to stay compatible. Such checks are
recorded separately, per combination, by the project that ran them (for example the
[mistlib-examples compatibility record](https://github.com/tik-choco-lab/mistlib-examples/blob/develop/COMPATIBILITY.md)),
and are not part of the supported scope.

Check the loaded engine with `get_version()` (Wasm, native C ABI), or with your wrapper's version
query, on every peer before you debug discovery or NAT.

## Published packages

| Package | Version | Engine it loads | Where |
| --- | --- | --- | --- |
| npm `@tik-choco/mistlib`, `latest` tag | `0.7.3` | 0.7.3 | [npm](https://www.npmjs.com/package/@tik-choco/mistlib) |
| npm `@tik-choco/mistlib`, `beta` tag | `0.8.0-beta.7` | 0.8.0-beta.7 | npm, and the jsDelivr CDN URLs in the [README](README.md) |
| npm `@tik-choco/mistlib`, previous beta (no tag) | `0.8.0-beta.6` | 0.8.0-beta.6 | npm and jsDelivr. The hosted tutorial and demos, `@tik-choco/mistlib-web` `beta` and mistlib-examples still load it |
| Native libraries and Wasm bundle | `v0.7.3` (latest stable), `v0.8.0-beta.7` (prerelease, commit `8ec9705`), `v0.8.0-beta.6` | same as the tag | [Releases](https://github.com/tik-choco-lab/mistlib/releases): Linux x86_64, Windows x86_64, macOS arm64, Wasm |
| [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity) UPM package `com.tik-choco.mistlib` | `0.7.1` | 0.7.1 (bundled) | Git URL, tag `v0.7.1`. Unity 6000.0 or later |
| npm `@tik-choco/mistlib-web` (JavaScript wrapper from mistlib-examples), `latest` / `beta` tags | `0.3.0` / `0.3.1-beta.7` | exactly 0.7.1 / exactly 0.8.0-beta.6 (peer dependency on `@tik-choco/mistlib`) | [npm](https://www.npmjs.com/package/@tik-choco/mistlib-web) |
| [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples) wrappers (Web, Python, Unity `com.tik-choco.mistlib` 0.2.0) | follows `develop` | 0.8.0-beta.6 (`just fetch 0.8.0-beta.6`) | repository checkout |

`@tik-choco/mistlib-web@latest` (0.3.0) requires `@tik-choco/mistlib` 0.7.1, not the `latest` 0.7.3.
A project that already pins `@tik-choco/mistlib@0.7.3` fails to add it with npm `ERESOLVE`.
`@tik-choco/mistlib-web@beta` (0.3.1-beta.7) requires exactly 0.8.0-beta.6, not the `beta` tag
0.8.0-beta.7, so installing both packages from the `beta` tag also fails with `ERESOLVE`. Pin
`@tik-choco/mistlib-web@0.3.1-beta.7` with `@tik-choco/mistlib@0.8.0-beta.6`, or let npm pick the
0.7.1 engine. No `@tik-choco/mistlib-web` release requires 0.8.0-beta.7 yet.

### Next beta: 0.8.0-beta.10

The next beta is `0.8.0-beta.10`. `0.8.0-beta.8` and `0.8.0-beta.9` were development versions and
were never published, so the published betas go from `0.8.0-beta.7` to `0.8.0-beta.10`. Until
`npm view @tik-choco/mistlib@0.8.0-beta.10 version` prints it, it is a release candidate: npm and
jsDelivr pins and release links that name it do not resolve yet. Compared with 0.8.0-beta.7 it
falls back to the last good relay list when fetching the list fails, and warns about ICE server
URLs that native peers cannot use.

These changes since 0.8.0-beta.7 do not cover the same builds. "Native" is the native libraries,
which Unity and Python wrappers load once they move to this version. "Wasm" is the npm package, the
CDN files and the Wasm bundle.

| Change in 0.8.0-beta.10 | Native | Wasm |
| --- | --- | --- |
| Recovery when no Nostr relay can be reached at first, for example because the relay starts later | Yes. After `RoomJoinFailed` the engine keeps retrying in the background, at most about 36 seconds apart, and reports `RoomJoined` when it succeeds. Leave the room to stop it. Configuration errors are not retried | **No.** The join fails as before. The app has to call `join_room` or `join_room_async` again |
| Synchronizing stored blocks and metadata to disk before a write reports success | Yes. On Linux and macOS the file and its directory entry are synchronized. On Windows only the file contents are; the rename is not waited for | **No.** A write succeeds when the browser closes the file in the Origin Private File System. Whether it survives a power cut depends on the browser |
| Detecting a damaged local block and fetching it again | Yes | Yes |
| Announcing the library version and wire generation in discovery, and refusing an incompatible peer with a reason in `get_stats()` | Yes | Yes |
| Rooms with a chosen number of coordinates (`ndRooms`, experimental, off unless configured) | Yes, `update_position_nd_in_room` | Yes, `update_position_nd_in_room` |
| `peerRoutes` in `get_stats()`: per room and peer, whether it is reachable (`state`) and what carries it (`path`: `webrtc`, `iceQuic`, `qmux`, `localLink` or `peerRelay`). `nodes` is unchanged | Yes | Yes. `iceQuic` and `qmux` never appear |
| `memoryAvailable` in `get_stats()`, which tells a measured `memoryMb` from one that is not available | Yes. `true` on Linux, `false` on Windows and macOS | Yes. Always `false`: browsers do not report it, and `memoryMb` is `0` |
| `get_stats()` in Wasm also has the native fields `memoryMb`, `droppedReceiveEvents`, `droppedFfiEvents`, `diagPeers`, `diagConnectionStates`, `diagPendingCandidates` and `nodes[].connectionState` | Unchanged | Yes. They are absent in 0.8.0-beta.7 |

A damaged block is one whose bytes do not match its content ID (CID). It is never returned as
content. The engine fetches it from a peer that has it and replaces the local copy; if no peer can
provide it, the read fails. Storing data reports success for this node only and does not mean that
another peer has a copy.

Every peer in an `ndRooms` room has to run 0.8.0-beta.10 or later and use the same number of
dimensions, unit, range and message size limit for that room. Peers with other settings are refused.
Rooms that are not listed in `ndRooms` keep the three-axis position API. The Unity, Python and
JavaScript wrappers do not expose the new function yet.

No `@tik-choco/mistlib-web` release requires 0.8.0-beta.10 yet. The wrapper requires an exact engine
version, so check `npm view @tik-choco/mistlib-web@beta peerDependencies` before you install the two
together.

Both Unity options use the same package name, `com.tik-choco.mistlib`. Install only one of them in
a project.

## Which Unity package to use

| | mistlib-examples Unity wrapper (**recommended**) | mistlib-unity |
| --- | --- | --- |
| Use it when | Unity talks to browsers, the hosted demos, Python, or native `v0.8.0-beta.6`. This is the default for new Unity work | Every peer is Unity or native on engine 0.7.1, and you want a Git URL install with the engine bundled |
| C# API | `MistLib.MistEngine` | `TikChoco.MistLib.MistClient`, `MistRuntimeHost` |
| Engine | 0.8.0-beta.6, installed by `just fetch 0.8.0-beta.6` | 0.7.1, bundled |
| Install | Clone mistlib-examples, run `just fetch 0.8.0-beta.6`, then **Install package from disk** with `wrappers/unity/MistLib/package.json` | UPM Git URL, tag `v0.7.1` |
| Meets the browser tutorial | Yes | No |

The two APIs are not interchangeable. Code written for `MistEngine` does not compile against
`MistClient`, and the reverse is also true.

The [`mistlib` agent skill](skills/mistlib/SKILL.md) follows this table. Its
[Unity steps](skills/mistlib/references/unity.md) check two things separately: the first message
exchange between a clean Unity project and the browser tutorial, and repeated Play Mode sessions
in one Editor. Neither check has been run in a Unity Editor yet (see [Not checked](#not-checked)).

## Which combinations can talk to each other

| You run | Peer on the same engine version (supported) | Peer on another engine version (not supported) |
| --- | --- | --- |
| [Hosted tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) and [demos](https://tik-choco-lab.github.io/mistlib-examples/examples/web/demos.html) (CDN `0.8.0-beta.6`) | Another tab or device running them; the mistlib-examples Unity or Python wrapper after `just fetch 0.8.0-beta.6`; `@tik-choco/mistlib-web@0.3.1-beta.7` with `@tik-choco/mistlib@0.8.0-beta.6` | The README tutorial (`0.8.0-beta.10`) and npm `beta` (`0.8.0-beta.7`); npm `latest` (`0.7.3`); the mistlib-unity package (`0.7.1`) |
| npm `beta` (`0.8.0-beta.7`) | Another peer on npm `0.8.0-beta.7`; native `v0.8.0-beta.7` release libraries | The README tutorial in this checkout (`0.8.0-beta.10`); the hosted tutorial, demos and mistlib-examples (`0.8.0-beta.6`); npm `latest` (`0.7.3`); mistlib-unity (`0.7.1`) |
| README [five-minute tutorial](README.md#five-minute-tutorial) (`0.8.0-beta.10`, once published) | Another tab or device running the README tutorial; native `v0.8.0-beta.10` release libraries | npm `0.8.0-beta.7`; the hosted tutorial, demos and mistlib-examples (`0.8.0-beta.6`); npm `latest` (`0.7.3`); mistlib-unity (`0.7.1`) |
| npm `latest` (`0.7.3`) | Native `v0.7.3` release libraries | Everything on `0.8.0-beta.6` or later; mistlib-unity (`0.7.1`) |
| mistlib-unity `0.7.1` | Another Unity project on mistlib-unity `0.7.1`; native `v0.7.1` release libraries; a web app on `@tik-choco/mistlib-web@0.3.0` with `@tik-choco/mistlib` 0.7.1 | Everything on `0.8.0-beta.6` or later; npm `latest` (`0.7.3`) |

"Not supported" means a different engine version. A connection between such peers may succeed in a
particular check, but it is not guaranteed. The release checks cover only the published builds
pinned in `qa/compat/baselines.json`, on Linux with Chromium (see
[the 2026-12-18 measurement](#measured-on-2026-12-18-published-releases-against-the-development-build)
and [Not checked](#not-checked)).

To message a browser from Unity today, use the
[mistlib-examples Unity wrapper](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser),
which pins the same `0.8.0-beta.6` engine as the hosted tutorial and demos.

### A restarted peer in a room with older versions

In a room of three or more, when a peer on `0.8.0-beta.10` or later restarts while two or more peers
run `0.8.0-beta.6` or earlier, its direct connections may not come back. One such older peer can be
enough. **Run the same version on every peer.** This is a limit of mixing versions, and the newer
versions will not work around it.

Without the direct connection, `PeerConnected` does not arrive for that peer. Messages may still
arrive through a third peer, but do not rely on it. Waiting may not help: in one local check with
`v0.7.3`, 5 of 6 restarted peers were still without it after 8 minutes.

Trials in which the restarted peer had direct connections to both others again within 45 seconds,
measured on 2026-12-24 with three native peers on one Linux x86_64 machine and a loopback relay:

| Published release | Development build restarts, two published peers | Development build restarts, one published peer | Published peer restarts, two development peers |
| --- | ---: | ---: | ---: |
| `v0.7.3` | 2 / 6 | 2 / 6 | 6 / 6 |
| `v0.8.0-beta.6` | 2 / 6 | 4 / 6 | 6 / 6 |
| `v0.8.0-beta.7` | 6 / 6 | 6 / 6 | 6 / 6 |

With the development build on all three peers it was 6 / 6. A restarting native development build next
to two `0.8.0-beta.6` browser peers also reached 2 / 6. Of the releases up to `0.8.0-beta.6`, only the
two in the table were measured. With `v0.7.3` and `v0.8.0-beta.6`, a room of two reconnected in every
local trial.

Matching versions is not enough. Both peers also need the same discovery settings: the same room,
`inviteSalt` and `inviteCode`, and at least one Nostr relay that both peers can reach.

## Unity Editor: repeated Play Mode sessions

The Unity Editor keeps a native plug-in loaded until the Editor quits. A second Play Mode session
therefore calls into an engine that is already initialized. With domain reload enabled (the
default), Unity also frees the callbacks that the previous session registered.

| Behavior | Up to and including `0.8.0-beta.6` | `0.8.0-beta.7` and later |
| --- | --- | --- |
| Clearing a callback | Not possible. `register_*_callback(NULL)` is undefined behavior | Passing `NULL` unregisters the callback |
| Late events after leaving Play Mode | A room-left or peer-disconnected event can still call the previous session's freed callback. That can crash the Editor | After `register_*_callback` returns, including with `NULL`, the previous callback is not running and is never called again |
| `init_with_config` with a new node ID while a room is joined or still joining | Rooms keep announcing the previous ID. A pending join started under the previous ID completes under that ID | Rooms joined under the previous ID are left first. A pending join is rebuilt under the new ID |
| `init_with_config` with the same node ID | Joined rooms are kept. `join_room` reports `RoomJoined` again | Unchanged |
| Rejoining under a new node ID within about 10 minutes, after several earlier sessions | Identities that left keep occupying the two discovery-responder slots on the other peers, so a live peer may not answer. The new session can wait up to about 5 minutes, until a peer re-announces | Peers drop identities whose connection ended from the responder slots, so a live peer answers. Only the peers already in the room need the new version |

On engines up to and including 0.8.0-beta.6, which today includes the mistlib-examples Unity wrapper
(`just fetch 0.8.0-beta.6`) and mistlib-unity 0.7.1, host wrappers can reduce the risk:

- Call `leave_all_rooms()` when Play Mode ends, then wait for `RoomLeft` before the domain unloads.
- Keep the managed callback delegates alive across reloads, for example with Enter Play Mode
  Options and domain reload disabled.
- Use a fresh node ID per Play Mode session, or a fixed node ID with no room left joined.
- If a new session does not connect after several quick restarts, wait for the peers to re-announce
  (about 5 minutes) or restart the other peers.

On 0.8.0-beta.7 or later, register `NULL` for each callback from
`AssemblyReloadEvents.beforeAssemblyReload` and `EditorApplication.playModeStateChanged`
(`ExitingPlayMode`), after `leave_all_rooms()`.

## Messages right after a peer reconnects

| Behavior | Up to and including `0.8.0-beta.6` (and mistlib-unity `0.7.1`) | `0.8.0-beta.7` and later |
| --- | --- | --- |
| A peer leaves and rejoins a room, or restarts under the same node ID | `PeerConnected` arrives within about a second, but `ReliableOrdered` messages to that peer are held for about 8 seconds, then delivered together in order | Delivered as soon as they arrive (tens of milliseconds on one machine) |

On 0.8.0-beta.6 and earlier, expect the first `ReliableOrdered` messages after a reconnect to
arrive about 8 seconds late. Messages sent with `Unreliable` or `ReliableUnordered` are not held.

### Messages sent before `PeerConnected` to `v0.7.3` and `v0.6.6`

In a room of three or more, a peer that rejoins or restarts and immediately sends `ReliableOrdered`
messages can have some of them lost or delivered out of order by a `v0.7.3` or `v0.6.6` receiver. The
first messages wait for the direct connection while later ones are forwarded by a third peer and
arrive first. It also happens when every peer runs `v0.7.3`.

- Send to a peer only after `PeerConnected` for it. This avoided the problem in 40 of 40 local trials
  from a `0.8.0-beta.8` development build to `v0.7.3`, native only. It is not tested with `v0.6.6` or
  in browsers.
- Or update the receiving peer to `0.8.0-beta.7` or later. The problem did not occur with those
  receivers in the same local tests, native only.

### Messages sent after `PeerConnected` in a room of three

Measured on 2026-12-24. In rooms that included `v0.7.3`, some `ReliableOrdered` messages did not
arrive even though they were sent after the direct connections were back.

**Setup.** Three native peers ran on one Linux x86_64 machine, in a container without external network
access and with a loopback relay. Each peer sent a numbered `ReliableOrdered` message to each of the
others about every 40 ms, before, during and after the restart. One peer was killed and started again
under the same node ID. Counting began once the restarted peer and both others had reported
`PeerConnected` for each other. Sending then went on for at least about 2.5 seconds, and messages in
all six directions were counted. The development build was `0.8.0-beta.9`, which was never published.

| Room | Trials | Trials with direct connections back within 45 seconds | Of those, trials with a loss | Messages lost / sent after that |
| --- | ---: | ---: | ---: | ---: |
| Development build only | 30 | 30 | 0 | 0 / 11,268 |
| Development build and `v0.8.0-beta.7` | 54 | 54 | 0 | 0 / 20,242 |
| Development build and `v0.8.0-beta.6` | 18 | 15 | 0 | 0 / 16,404 |
| Development build and `v0.7.3` | 18 | 9 | 5 | 94 / 11,690 |

Each mixed row adds up three rooms with equally many trials: two published peers or one published peer
with a restarting development build, and a restarting published peer with two development peers. This
was a separate run from
[the reconnection results above](#a-restarted-peer-in-a-room-with-older-versions), so its counts differ.

**What was observed with `v0.7.3`.** All 94 lost messages came from the restarted peer. In each affected
direction, one run of 10 to 13 consecutive messages was missing, about the first half second after the
connections were back, and later messages arrived. It happened in 4 of the 6 trials in which
`v0.7.3` restarted, and in 1 of the 3 in which the development build restarted and reconnected.

**What this does not show.** The cause has not been investigated. The counts are not a loss rate to
expect in an application or on a real network: no application, browser, second machine, NAT, public
relay or packet loss was part of the test. Zero losses means that none were seen in these trials.
Messages sent before the direct connections were back are not in the table; some of them were lost in
every kind of room.

These observations do not change what is supported. That is set by [the rule](#the-rule) alone.

These tests delayed the direct connection on purpose, on one machine with a local relay. How often
this happens in normal use has not been measured.

### Measured on 2026-12-10

`qa/connect_eval.mjs` in this repository repeats first connection, message exchange, and
reconnection, and records success rate and timing. Run it against the files you downloaded:

```bash
node qa/connect_eval.mjs --a chromium --b native --native ./libmistlib.so \
  --package ./tik-choco-mistlib-0.8.0-beta.6.tgz --trials 10 --out result.json
```

Setup: one Linux x86_64 machine, a Nostr relay on loopback started per trial, no STUN or TURN,
10 trials per pair, 32 `ReliableOrdered` messages each way. Headless Chromium and Firefox 159.
The Unity row loads the plug-in bundled in mistlib-unity `0.7.1` directly, without Unity.

Every step passed in every trial (10/10) for all pairs below. Times are median / 90th percentile
in milliseconds.

| Pair | Engine | First connection | Rejoin: connected | Rejoin: messages delivered | Restart: crash detected | Restart: connected | Restart: messages delivered |
| --- | --- | --- | --- | --- | --- | --- | --- |
| native–native | 0.7.1 (mistlib-unity) | 451 / 851 | 151 / 3006 | 8226 / 8777 | 11781 / 13879 | 251 / 2907 | 8120 / 8819 |
| native–native | 0.8.0-beta.6 | 401 / 651 | 300 / 450 | 8518 / 8870 | 8220 / 8367 | 50 / 50 | 8373 / 8425 |
| Chromium–Chromium | 0.8.0-beta.6 | 924 / 1134 | 239 / 352 | 8463 / 8614 | 11708 / 11815 | 270 / 343 | 8615 / 8706 |
| Chromium–native | 0.8.0-beta.6 | 1052 / 1851 | 403 / 1279 | 8597 / 8794 | 11803 / 13798 | 329 / 1252 | 8692 / 8702 |
| Firefox–Firefox | 0.8.0-beta.6 | 724 / 1034 | 353 / 365 | 8497 / 8590 | 11665 / 13615 | 351 / 471 | 8634 / 8728 |
| Firefox–native | 0.8.0-beta.6 | 1054 / 1804 | 462 / 1302 | 8547 / 8753 | 11662 / 13694 | 277 / 1336 | 8552 / 8701 |
| native–native | `develop` with the fix | 351 / 652 | 150 / 401 | 54 / 55 | 8181 / 9073 | 50 / 51 | 55 / 56 |
| Chromium–native | `develop` with the fix | 1201 / 1736 | 397 / 1282 | 38 / 46 | 10446 / 10683 | 323 / 1257 | 44 / 49 |

Not measured: Unity Editor or player, Windows, macOS, Safari, mobile devices, two physical
machines, NAT traversal, public relays, mixed engine versions, and the mistlib-examples wrappers.

### Measured on 2026-12-11: published 0.8.0-beta.7

The same command, run against the published files: `npm pack @tik-choco/mistlib@0.8.0-beta.7`
(identical to `tik-choco-mistlib-0.8.0-beta.7.tgz` on the release) and
`mistlib-native-linux-x86_64-v0.8.0-beta.7.zip` from the `v0.8.0-beta.7` release. Every peer
reported version `0.8.0-beta.7`, commit `8ec9705`. Same setup as above, headless Chromium 159.

Every step passed in every trial (10/10) for both pairs. Times are median / 90th percentile in
milliseconds.

| Pair | Engine | First connection | Rejoin: connected | Rejoin: messages delivered | Restart: crash detected | Restart: connected | Restart: messages delivered |
| --- | --- | --- | --- | --- | --- | --- | --- |
| native–native | 0.8.0-beta.7 | 352 / 601 | 50 / 350 | 54 / 55 | 8417 / 9371 | 50 / 51 | 54 / 55 |
| Chromium–native | 0.8.0-beta.7 | 1150 / 1940 | 508 / 1313 | 37 / 41 | 10236 / 11953 | 390 / 1264 | 44 / 49 |

The slowest delivery after a rejoin or restart was 83 ms, so the released version no longer holds
messages for about 8 seconds. Crash detection still takes 8–12 seconds. The same limits as above
apply: one machine, loopback relay, no Firefox, Unity, Windows or macOS run.

### Measured on 2026-12-18: published releases against the development build

`qa/compat_matrix.mjs` starts a published release and the development build (`0.8.0-beta.8`)
side by side and runs first connection, messages both ways, rejoin, restart, signaling recovery,
broadcast and a 256 KiB storage transfer each way. Published builds are pinned by tag, commit and
SHA-256 in `qa/compat/baselines.json`. Same setup as above: one Linux x86_64 machine, a loopback
relay, no STUN or TURN, headless Chromium 159, one trial per pair.

Every step passed for native–native, Wasm–Wasm and both native–Wasm directions against
`v0.7.3`, `v0.8.0-beta.7` and `v0.6.6`. Against `v0.7.3` and `v0.6.6`, `ReliableOrdered`
messages after a rejoin still arrive about 8–9 seconds late, because the older peer keeps the
previous sequence numbers (fixed in 0.8.0-beta.7).

Since then, a development build that leaves and rejoins a room in the same process continues
receiving such a peer's messages where the previous session stopped. It does so only when the peer
keeps the same signaling identity and its first message carries exactly the next number, so no
message is skipped. Otherwise, and after a restart or a signaling recovery, the development build
still holds the messages for about 8 seconds. A `v0.7.3` native peer that renewed its signaling
identity while the other peer was away falls into this case.

This does not widen [the rule](#the-rule): mixed versions remain unsupported. From now on, the
release workflow (`compat.yml`) blocks a release when the candidate fails a pair marked `pass` in
`qa/compat/expectations.json`. Today those are the pairs with the newest published build,
`v0.8.0-beta.7`. Pairs with `v0.7.3` and `v0.6.6` are recorded only, because a gate would fail on the
8–9 second delay above. That delay is recorded per trial, apart from the pass counts. A separate job
restarts one of three native peers: rooms with the development build only and with `v0.8.0-beta.7`
must pass, and rooms with `v0.7.3` and `v0.8.0-beta.6` are recorded only (see
[the results](#a-restarted-peer-in-a-room-with-older-versions)).

Peers on `0.8.0-beta.10` and later announce their library version and wire generation in discovery.
`get_stats()` reports them under `protocol`, together with any peer that was refused and why.
Peers that announce nothing, which includes every published release, are treated as the current
wire generation 4.

## What was checked

On 2026-12-10, on Linux x86_64 with Rust 1.94.0 (`rust-toolchain.toml`), at `develop` (engine
version `0.8.0-beta.6`, plus the fixes above; the fix commits `158e5aa` and `703dad1` are part of
`0.8.0-beta.7`):

- The local checks of the development repository: fmt, clippy for core and native, and the core and
  native tests (including `mistlib-native/tests/ffi_callback_reload.rs`, which replays Play Mode
  sessions through the C ABI and unregisters with `NULL`).
- Unit tests for the discovery responder change in `mistlib-core/src/signaling/nostr/identity.rs`.
- The built `libmistlib.so` loaded through Python `ctypes` against a loopback Nostr relay, with a
  second process staying in the room as the peer. One process ran repeated sessions: register
  callbacks → `init_with_config` with a new node ID → `join_room` → wait for `PeerConnected` →
  `leave_all_rooms` → register `NULL`, plus sessions that leave about 50 ms after joining.
  - Without the discovery change, a later session failed to reach the peer within 60 seconds in
    8 of 9 runs that had three or more earlier sessions.
  - With it, every session connected in 10 runs (up to 9 connecting sessions per run).
  - Without `NULL` unregistration, `RoomLeft` and other events reached the previous session's
    callbacks after `leave_all_rooms` returned. With it, none arrived during the 3 seconds after
    the `NULL` registration returned.
- Published versions: npm dist-tags (`latest` 0.7.3, `beta` 0.8.0-beta.6), the `v0.7.3` and
  `v0.8.0-beta.6` releases, and the mistlib-unity package version (0.7.1, release `v0.7.1`).
- npm resolution of `@tik-choco/mistlib-web`: alone or with an unpinned `@tik-choco/mistlib` it
  resolves the 0.7.1 engine; with `@tik-choco/mistlib` pinned to 0.7.3 it fails with `ERESOLVE`.
- Connecting, exchanging messages, and reconnecting between two peers of the same version, on one
  machine with a local relay: npm and native releases `0.8.0-beta.6` and `0.7.3`, the native `v0.7.1`
  engine that mistlib-unity bundles, and `develop`. Native and headless Chromium peers, 10 trials
  each. Every step passed, but every published version delays messages by 8–9 s after a peer
  rejoins or restarts. Results, fixes, and how to rerun are in [CONNECTIVITY.md](CONNECTIVITY.md).

On 2026-12-11, the published versions again:

- npm dist-tags: `@tik-choco/mistlib` `latest` 0.7.3 and `beta` 0.8.0-beta.7;
  `@tik-choco/mistlib-web` `latest` 0.3.0 (requires 0.7.1) and `beta` 0.3.1-beta.7 (requires
  exactly 0.8.0-beta.6). Installing both packages from `beta` fails with `ERESOLVE`; pinning
  `@tik-choco/mistlib@0.8.0-beta.6` resolves.
- Releases: `v0.8.0-beta.7` is a prerelease at commit `8ec9705` with Linux, Windows and macOS
  native zips, the Wasm zip and the npm tarball. `releases/latest` is `v0.7.3`. mistlib-unity
  `releases/latest` is `v0.7.1`.
- jsDelivr serves `@tik-choco/mistlib@0.8.0-beta.7/mistlib_wasm.js`.
- The hosted tutorial and game demo import `@tik-choco/mistlib@0.8.0-beta.6` from jsDelivr.
  mistlib-examples `develop` still runs `just fetch 0.8.0-beta.6` by default.

## Not checked

- Running inside the Unity Editor. No Unity installation was available. Editor behavior on
  domain reload is inferred from the C ABI replay above.
- Windows and macOS native libraries. Only the Linux build was run.
- The tutorial page and the examples in a browser. The discovery change also applies to Wasm; the
  engine was run in headless Chromium for the connection checks in [CONNECTIVITY.md](CONNECTIVITY.md).
- Two peers connecting over public Nostr relays. Mixed engine versions on Windows, macOS, Firefox,
  WebKit or two machines (the 2026-12-18 run above is Linux and Chromium only).

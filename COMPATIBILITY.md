# Compatibility

Which MistLib packages work together, and what each combination was checked against. Last
reviewed on 2026-12-12.

## The rule

Every peer in a room must load the **same engine version**. The Unity wrappers require an exact
engine version, and the wire protocol may change between releases. Mixing versions, such as 0.7.x
with 0.8.x, has not been tested and is not supported.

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

### Next beta: 0.8.0-beta.8

`0.8.0-beta.8` is the version the crates, the READMEs and the agent skill in this checkout name.
Until `npm view @tik-choco/mistlib@0.8.0-beta.8 version` prints it, it is a release candidate: the npm
and jsDelivr pins and the release link in those files do not resolve yet. Compared with
0.8.0-beta.7 it falls back to the last good relay list when fetching the list fails, and warns about
ICE server URLs that native peers cannot use.

It is planned together with `@tik-choco/mistlib-web@0.3.1-beta.8`, which has to require exactly
`@tik-choco/mistlib` 0.8.0-beta.8. Check it with
`npm view @tik-choco/mistlib-web@0.3.1-beta.8 peerDependencies` before you install the two together.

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

| You run | Peer that matches | Peer that does not match |
| --- | --- | --- |
| [Hosted tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) and [demos](https://tik-choco-lab.github.io/mistlib-examples/examples/web/demos.html) (CDN `0.8.0-beta.6`) | Another tab or device running them; the mistlib-examples Unity or Python wrapper after `just fetch 0.8.0-beta.6`; `@tik-choco/mistlib-web@0.3.1-beta.7` with `@tik-choco/mistlib@0.8.0-beta.6` | The README tutorial (`0.8.0-beta.8`) and npm `beta` (`0.8.0-beta.7`); npm `latest` (`0.7.3`); the mistlib-unity package (`0.7.1`) |
| npm `beta` (`0.8.0-beta.7`) | Another peer on npm `0.8.0-beta.7`; native `v0.8.0-beta.7` release libraries | The README tutorial in this checkout (`0.8.0-beta.8`); the hosted tutorial, demos and mistlib-examples (`0.8.0-beta.6`); npm `latest` (`0.7.3`); mistlib-unity (`0.7.1`) |
| README [five-minute tutorial](README.md#five-minute-tutorial) (`0.8.0-beta.8`, once published) | Another tab or device running the README tutorial; native `v0.8.0-beta.8` release libraries | npm `0.8.0-beta.7`; the hosted tutorial, demos and mistlib-examples (`0.8.0-beta.6`); npm `latest` (`0.7.3`); mistlib-unity (`0.7.1`) |
| npm `latest` (`0.7.3`) | Native `v0.7.3` release libraries | Everything on `0.8.0-beta.6` or later; mistlib-unity (`0.7.1`) |
| mistlib-unity `0.7.1` | Another Unity project on mistlib-unity `0.7.1`; native `v0.7.1` release libraries; a web app on `@tik-choco/mistlib-web@0.3.0` with `@tik-choco/mistlib` 0.7.1 | Everything on `0.8.0-beta.6` or later; npm `latest` (`0.7.3`) |

"Does not match" means a different engine version. Connections between different versions have not
been tested (see [Not checked](#not-checked)), so treat them as unsupported.

To message a browser from Unity today, use the
[mistlib-examples Unity wrapper](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser),
which pins the same `0.8.0-beta.6` engine as the hosted tutorial and demos.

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
- Two peers connecting over public Nostr relays, and connections between different engine versions.

# Compatibility

Which MistLib packages work together, and what each combination was checked against. Last
reviewed on 2026-12-10.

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
| npm `@tik-choco/mistlib`, `beta` tag | `0.8.0-beta.6` | 0.8.0-beta.6 | npm, and the jsDelivr CDN URLs in the [README](README.md) |
| Native libraries and Wasm bundle | `v0.7.3`, `v0.8.0-beta.6` | same as the tag | [Releases](https://github.com/tik-choco-lab/mistlib/releases): Linux x86_64, Windows x86_64, macOS arm64, Wasm |
| [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity) UPM package `com.tik-choco.mistlib` | `0.7.1` | 0.7.1 (bundled) | Git URL, tag `v0.7.1`. Unity 6000.0 or later |
| [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples) wrappers (Web, Python, Unity `com.tik-choco.mistlib` 0.2.0) | follows `develop` | 0.8.0-beta.6 (`just fetch 0.8.0-beta.6`) | repository checkout |

Both Unity options use the same package name, `com.tik-choco.mistlib`. Install only one of them in
a project.

## Which combinations can talk to each other

| You run | Peer that matches | Peer that does not match |
| --- | --- | --- |
| Browser [five-minute tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) or the README [single-file example](README.md#single-file-example) (CDN `0.8.0-beta.6`) | Another tab or device running the same page (the two pages use different rooms and do not meet each other); the mistlib-examples web demos; the mistlib-examples Unity or Python wrapper after `just fetch 0.8.0-beta.6` | npm `latest` (`0.7.3`); the mistlib-unity package (`0.7.1`) |
| npm `latest` (`0.7.3`) | Native `v0.7.3` release libraries | The tutorial and mistlib-examples (`0.8.0-beta.6`); mistlib-unity (`0.7.1`) |
| mistlib-unity `0.7.1` | Another Unity project on mistlib-unity `0.7.1`; native `v0.7.1` release libraries | Every current browser path (`0.7.3`, `0.8.0-beta.6`) |

To message a browser from Unity today, use the
[mistlib-examples Unity wrapper](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser),
which pins the same `0.8.0-beta.6` engine as the browser tutorial.

Matching versions is not enough. Both peers also need the same discovery settings: the same room,
`inviteSalt` and `inviteCode`, and at least one Nostr relay that both peers can reach.

## Unity packages

Two Unity packages exist. They share the package name `com.tik-choco.mistlib`, have different C#
APIs, and load different engines. Install only one per project.

| | mistlib-examples Unity wrapper | mistlib-unity |
| --- | --- | --- |
| Recommended for | Unity that talks to a browser, the tutorials, the web demos or Python. **The default** | Unity-only projects that want a Git URL install with a released engine bundled |
| Package version | `0.2.0` | `0.7.1` |
| Engine | `0.8.0-beta.6`, from `just fetch 0.8.0-beta.6` | `0.7.1`, bundled |
| C# API | `MistLib.MistEngine` component (`MistEngine.I`) | `TikChoco.MistLib.MistClient`, `MistRuntimeHost` |
| Install | Checkout of the `develop` branch, **Install package from disk**, `wrappers/unity/MistLib/package.json` | Git URL `https://github.com/tik-choco-lab/mistlib-unity.git?path=Packages/com.tik-choco.mistlib#v0.7.1` |
| Play Mode exit handling | On `develop`: leaves every room, then waits up to 5 s for a late `RoomJoinFailed` | `0.7.1`: `MistClient` leaves every room before a script reload. Disposing a client still initialized when Play Mode ends is unreleased |

Use the wrapper's `develop` branch: its Play Mode exit handling is not on `main` yet.

The [mistlib-unity skill](skills/mistlib-unity/SKILL.md) gives an agent the same choice and two
separate acceptance checks. Neither has been run in a Unity Editor by the project yet:

| Check | What it shows | Status |
| --- | --- | --- |
| A. Clean Unity project → browser, first exchange | Install, engine load, discovery and a message round trip with the mistlib-examples text tutorial | Not run |
| B. Repeated Play Mode | Three sessions with domain reload and three without, each reconnecting and completing a round trip, with no crash or late callback after exit | Not run. The call order was replayed through the C ABI (see [What was checked](#what-was-checked)) |

## Unity Editor: repeated Play Mode sessions

The Unity Editor keeps a native plug-in loaded until the Editor quits. A second Play Mode session
therefore calls into an engine that is already initialized. With domain reload enabled (the
default), Unity also frees the callbacks that the previous session registered.

| Behavior | Up to and including `0.8.0-beta.6` | After `0.8.0-beta.6` (unreleased, on `develop`) |
| --- | --- | --- |
| Clearing a callback | Not possible. `register_*_callback(NULL)` is undefined behavior | Passing `NULL` unregisters the callback |
| Late events after leaving Play Mode | A room-left or peer-disconnected event can still call the previous session's freed callback. That can crash the Editor | After `register_*_callback` returns, including with `NULL`, the previous callback is not running and is never called again |
| `init_with_config` with a new node ID while a room is joined or still joining | Rooms keep announcing the previous ID. A pending join started under the previous ID completes under that ID | Rooms joined under the previous ID are left first. A pending join is rebuilt under the new ID |
| `init_with_config` with the same node ID | Joined rooms are kept. `join_room` reports `RoomJoined` again | Unchanged |

Until a release contains these fixes, host wrappers can reduce the risk:

- Call `leave_all_rooms()` when Play Mode ends, then wait for `RoomLeft` before the domain unloads.
- Keep the managed callback delegates alive across reloads, for example with Enter Play Mode
  Options and domain reload disabled.
- Use a fresh node ID per Play Mode session, or a fixed node ID with no room left joined.

After upgrading to a release with the fixes, register `NULL` for each callback from
`AssemblyReloadEvents.beforeAssemblyReload` and `EditorApplication.playModeStateChanged`
(`ExitingPlayMode`), after `leave_all_rooms()`.

## What was checked

On 2026-12-10, on Linux x86_64 with Rust 1.94.0 (`rust-toolchain.toml`), at `develop` (engine
version `0.8.0-beta.6`, plus the fixes above):

- `cargo build --workspace --locked` and `cargo test --workspace --locked`.
- `mistlib-native/tests/ffi_callback_reload.rs` replays three Play Mode sessions through the C
  ABI. Each session registers callbacks, queues events, leaves while events are in flight, and
  unregisters with `NULL`. The test fails when unregistering does not wait for in-flight callbacks.
- Unit tests in `mistlib-native/src/layers/native_l0/room.rs` cover re-initialization with a new
  node ID, both for joined rooms and for joins still in progress.
- Loading the built `libmistlib.so` through Python `ctypes`: three sessions of register →
  `init_with_config` with a new ID → `leave_all_rooms` → register `NULL`.
- Published versions: npm dist-tags (`latest` 0.7.3, `beta` 0.8.0-beta.6), release assets for
  `v0.7.3` and `v0.8.0-beta.6`, and the mistlib-unity `main` package version (0.7.1).
- Connecting, exchanging messages, and reconnecting between two peers of the same version, on one
  machine with a local relay: npm and native releases `0.8.0-beta.6` and `0.7.3`, the native `v0.7.1`
  engine that mistlib-unity bundles, and `develop`. Native and headless Chromium peers, 10 trials
  each. Every step passed, but every published version delays messages by 8–9 s after a peer
  rejoins or restarts. Results, fixes, and how to rerun are in [CONNECTIVITY.md](CONNECTIVITY.md).

## Not checked

- Running inside the Unity Editor, including checks A and B in [Unity packages](#unity-packages).
  No Unity installation was available. Editor behavior on domain reload is inferred from the C ABI
  replay above.
- Windows and macOS native libraries. Only the Linux build was run.
- Two peers connecting over public Nostr relays (needs two networked hosts), and connections
  between different engine versions.
- The tutorial page and the examples in a browser. The engine itself was run in headless Chromium,
  see [CONNECTIVITY.md](CONNECTIVITY.md).

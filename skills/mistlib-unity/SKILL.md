---
name: mistlib-unity
description: Add MistLib peer-to-peer networking to a Unity project, choose between the mistlib-unity package (MistClient, engine 0.7.1) and the mistlib-examples Unity wrapper (MistEngine, engine 0.8.0-beta.6), connect Unity to a browser, and check repeated Play Mode sessions. Use for any Unity + MistLib task, including "connect Unity to the browser tutorial" and "Play Mode stops working the second time".
---

# MistLib in Unity

Two Unity packages exist. They share the package name `com.tik-choco.mistlib` but have different
C# APIs and different engines. Install exactly one per project.

## 1. Choose the package

Version facts as of 2026-12-10. The source of truth is
[COMPATIBILITY.md](../../COMPATIBILITY.md); re-read it if this repository is newer.

| | mistlib-examples Unity wrapper | mistlib-unity |
| --- | --- | --- |
| Pick it when | Unity must talk to a browser, the browser tutorial, the web demos or the Python wrapper | Unity peers talk only to other Unity peers on the same package, and you want a Git URL install with the engine bundled |
| Package version | `0.2.0` | `0.7.1` |
| Engine | `0.8.0-beta.6`, fetched with `just fetch 0.8.0-beta.6` | `0.7.1`, bundled |
| C# API | `MistLib.MistEngine` component, `MistEngine.I` | `TikChoco.MistLib.MistClient`, `MistRuntimeHost` |
| Install | Clone [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples), `develop` branch, then **Install package from disk** → `wrappers/unity/MistLib/package.json` | `"com.tik-choco.mistlib": "https://github.com/tik-choco-lab/mistlib-unity.git?path=Packages/com.tik-choco.mistlib#v0.7.1"` |
| Talks to the browser tutorial | Yes, same engine | No. Engine 0.7.1 is not supported with any current browser path |
| Unity Editor run by the project | Not yet | Not yet |

**Default: the mistlib-examples wrapper.** It is the only path that reaches a browser, and its
`develop` branch carries the Play Mode exit handling that check B relies on. Choose mistlib-unity
only when the project is Unity-only and the user prefers the released, bundled engine.

Both need Unity 6000.0 or later on Windows x86_64, Linux x86_64 or macOS on Apple silicon.
Android, iOS and WebGL are not supported.

Do not port code between the two APIs by renaming. `MistEngine` is a scene component with
**Room Id** and **Config Json** in the Inspector and events through `OnRoomEvent`;
`MistClient` is a plain object you `Initialize`, pump with `PumpCallbacks()` and `Dispose()`.

## 2. Check A: clean Unity project → browser, first exchange

Run this before anything else. It proves install, engine load, discovery and messaging, once.

Preconditions:

- A new project from Unity Hub (any 3D template), Unity 6000.0 or later. `Packages/manifest.json`
  has no `com.tik-choco.mistlib` entry.
- A checkout of mistlib-examples on `develop`, with `just`, `curl` and `unzip` available for
  `just fetch 0.8.0-beta.6`.
- A browser on another device, or on the same machine, with internet access.

Steps (from the mistlib-examples README section
[Exchange messages between Unity and a browser](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser)):

1. Browser: open the [text tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)
   and select **Copy**. The invite code is the text after `#` in the copied link.
2. In mistlib-examples run `just fetch 0.8.0-beta.6`, then in Unity **Package Manager** →
   **Install package from disk** → `wrappers/unity/MistLib/package.json`.
3. Add an empty GameObject with the **Mist Engine** component. Set **Room Id** to `text-chat`. Leave
   **Custom Node Id** empty. Config Json, with the invite code pasted in:

   ```json
   {"signaling":{"mode":"nostr_auto","nostr":{"relays":[],"discoveryKind":25049,"messageKind":25050,"ttlSeconds":600,"maxClockSkewSeconds":300,"inviteSalt":"mistlib-text-tutorial","inviteCode":"PASTE-CODE-HERE"}}}
   ```

4. Add the `TutorialChat` script from that README section to the same GameObject. It logs the
   connected peer and replies to each message.
5. Enter Play Mode.

Pass when all of these happen, in order:

| Step | Unity Console | Browser |
| --- | --- | --- |
| Engine loaded | `MistLib 0.8.0-beta.6 initialized` | — |
| Room joined | `Joined room: text-chat` | — |
| Peer found | `Connected to <peer-id>` | `Connected!` |
| Round trip | `Received: …` after you send from the browser | `Round trip complete! You sent and received a message.` |

Record the time from entering Play Mode to `Connected to`. If a step does not happen within
30 s, stop and diagnose that step: engine and room (invalid Config Json, empty invite code),
relays (`"relays": []`, and no local relay running on either side), then discovery (salt, code,
room, engine version on both sides). Do not use the mistlib README five-minute tutorial for this
check; it uses a different salt and room.

## 3. Check B: repeated Play Mode sessions

Run only after check A passed in the same project. It answers a different question: does a second
and third session in the same Editor still work, without restarting the Editor? The Editor keeps
the native engine loaded between sessions, and engine 0.8.0-beta.6 cannot unregister callbacks, so
this is where crashes and silent nodes show up.

Setup: keep the browser tab from check A open. Leave **Custom Node Id** empty. Set
**Preferences > General > Script Changes While Playing** to **Recompile After Finished Playing**.

Run the loop below three times with domain reload enabled (the default), then three times with
**Enter Play Mode Settings** set to skip the domain reload:

1. Enter Play Mode. Expect `MistLib 0.8.0-beta.6 initialized`, `Joined room: text-chat`, and
   `Connected to <new peer-id>`. The browser keeps or regains `Connected!`.
2. Send a message from the browser. Expect `Received: …` in Unity and the reply in the browser.
3. Exit Play Mode. Wait 10 s.

Pass when, in all six sessions, steps 1 and 2 complete, the Editor does not crash or hang, and no
MistLib log or callback error appears after exiting Play Mode. Record per session: the time to
`Connected to`, the time from sending to the reply, and any warning.

Known limits to record, not to work around silently:

- With a fixed **Custom Node Id**, engine 0.8.0-beta.6 delays the first messages after rejoining by
  about 8 s. That is a known engine issue, fixed on mistlib `develop` but not released. Check B uses
  a new ID per session on purpose.
- The browser keeps the previous Unity peer until it times out (about 10–15 s) when Unity did not
  leave cleanly. That alone is not a failure.

For mistlib-unity, run the same loop with two Unity processes (Editor plus a standalone build of
the Capsule Sync sample) instead of a browser. Always `Dispose()` the client, or use
`MistRuntimeHost`.

## 4. Report

Report checks A and B separately, each as passed, failed at a named step, or not run. Include:
Unity version, OS, package and commit, the engine version from the Console, domain reload setting,
same machine or two devices, public relays or local, and the recorded times.

What the project has verified so far, from COMPATIBILITY.md: the engines behind both packages
connect, exchange messages and reconnect on one Linux machine over loopback, and the Play Mode call
order was replayed through the native C ABI. Neither check A nor check B has been run in a Unity
Editor by the project. Do not claim either passed unless you ran it.

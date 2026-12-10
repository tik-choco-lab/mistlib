# Unity: first exchange with a browser, then repeated Play Mode

This is the recommended Unity path: the Unity wrapper in
[mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples) (`wrappers/unity`, C# API
`MistLib.MistEngine`) with engine 0.8.0-beta.6. Its README section
[Exchange messages between Unity and a browser](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser)
is the source for the steps below. If the two differ, follow that README and tell the user.

Run the two checks in order and report them separately. Check 2 starts only after check 1 passed.

## Before you start

- Unity 6 (6000.0) or later on Windows x86_64, Linux x86_64 or macOS on Apple silicon.
- A copy of mistlib-examples, with `just`, `curl` and `unzip`. Run `just fetch 0.8.0-beta.6` at its
  root. This places the native plug-ins in `wrappers/unity/MistLib/Runtime/Plugins/`.
- No local Nostr relay running on either machine.
- Record the Unity version, the OS, and whether the browser runs on the same computer, the same
  network, or another network.

## Check 1: clean Unity project to browser, first exchange

1. Create a new Unity project from a standard template. Open `Packages/manifest.json` and confirm
   that `com.tik-choco.mistlib` is not listed. If it is (for example mistlib-unity 0.7.1), remove
   it first; both packages share that name.
2. **Browser:** open the hosted
   [text tutorial](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) and
   select **Copy**. The invite code is the text after `#` in the copied link. Keep this tab open
   for both checks.
3. **Unity:** in **Package Manager**, choose **Install package from disk** and select
   `wrappers/unity/MistLib/package.json` from the mistlib-examples copy.
4. Add an empty GameObject with the **Mist Engine** component. Set **Room Id** to `text-chat`,
   leave **Custom Node Id** empty, and paste this into **Config Json**, replacing
   `PASTE-CODE-HERE` with the invite code:

   ```json
   {"signaling":{"mode":"nostr_auto","nostr":{"relays":[],"discoveryKind":25049,"messageKind":25050,"ttlSeconds":600,"maxClockSkewSeconds":300,"inviteSalt":"mistlib-text-tutorial","inviteCode":"PASTE-CODE-HERE"}}}
   ```

5. Add the `TutorialChat` script from the mistlib-examples README to the same GameObject. It logs
   `Connected to <peer-id>` on `PeerConnected` and answers each `Raw` message with
   `Unity got: <text>`, sent with `ReliableOrdered` in room `text-chat`. It subscribes to
   `MistEngine.I.OnRoomEvent` in `Start` and unsubscribes in `OnDestroy`.
6. Set **Preferences > General > Script Changes While Playing** to
   **Recompile After Finished Playing** or **Stop Playing And Recompile**.
7. Enter Play Mode and send a message from the browser.

Pass when all of these appear, in this order:

| Where | Expected |
| --- | --- |
| Unity Console | `MistLib 0.8.0-beta.6 initialized; joining room: text-chat` |
| Unity Console | `Joined room: text-chat` |
| Unity Console | `Connected to <peer-id>` |
| Browser | `Connected!` |
| Unity Console, after the browser sends | `Received: <text>` |
| Browser | `RAW Unity got: <text>` in the event log, and `Round trip complete!` |

If it stops, report the last line that appeared and check:

| Stopped after | Check |
| --- | --- |
| `DllNotFoundException` or `EntryPointNotFoundException` | Run `just fetch 0.8.0-beta.6` again; the plug-in for this OS must be in `Runtime/Plugins/` |
| `the engine rejected the signaling configuration` or `MistLib was not initialized` | **Config Json** is valid JSON and the invite code is not empty |
| `Room join failed` | The message after it; then the same as above |
| `Joined room` but no `Connected to` within 30 seconds | Room, invite salt and invite code match exactly; `"relays": []`; no local relay; both sides report 0.8.0-beta.6. Corporate or mobile networks may need TURN |
| `Connected to` but no `Received:` | The script is on the same GameObject and subscribed; the browser sent after `Connected!` |

Stop here if check 1 fails. Do not start check 2.

## Check 2: repeated Play Mode in one Editor

The Editor keeps the native engine loaded until it quits, and engine 0.8.0-beta.6 cannot
unregister callbacks. Each Play Mode session therefore initializes the same loaded engine again.
This check covers that, and nothing in check 1 does.

Keep the Editor and the browser tab from check 1 open. Leave **Custom Node Id** empty so that each
session gets a new node ID. Then repeat five times:

1. Enter Play Mode. Wait for `Connected to <peer-id>` in the Console and a new `PEER_CONNECTED` in
   the browser event log.
2. Send a message from the browser. Wait for `Received:` in Unity and `RAW Unity got:` in the browser.
3. Exit Play Mode. The browser should log `PEER_DISCONNECTED` within a few seconds.

Then run the same five sessions again with **Enter Play Mode Settings** set to skip the domain
reload, if the project uses that setting.

Pass when every session connects and completes the round trip, the Console shows no exceptions
after Play Mode ends, and the Editor does not crash or freeze. Report the number of sessions that
passed, the session that failed first, and its last log line.

If a later session does not connect:

- Within about 30 seconds: compare the Console of the failing session with session 1.
- After several quick restarts: engine 0.8.0-beta.6 may wait up to about 5 minutes for discovery.
  Reload the browser tab (which creates a new browser peer) and retry that session. Report it as a
  known engine limit, not as a pass.
- An exception or crash after exiting Play Mode: record the stack trace and whether domain reload
  was on. Restart the Editor before continuing.

## Reporting

Report check 1 and check 2 separately, each with pass or fail, Unity version, OS, network
placement and the engine version that `MistEngine.I.GetVersion()` returned. If you could not run
Unity yourself, say so and do not describe either check as passed.

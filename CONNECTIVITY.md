# Connection checks

How quickly two MistLib peers connect, exchange messages, and reconnect, measured on one machine
with a local Nostr relay. Last run on 2026-12-10. For which packages work together, see
[COMPATIBILITY.md](COMPATIBILITY.md).

This is a record of that run. "Not yet released" and "`develop`" below describe the state on that
day; the fixes were released in 0.8.0-beta.7 (commit `8ec9705`, 2026-12-10). The published
0.8.0-beta.7 files were checked on 2026-12-11; see
[COMPATIBILITY.md](COMPATIBILITY.md#measured-on-2026-12-11-published-080-beta7).

## Summary

- Every attempted step passed for every version and pair: 910 of 910 steps, none skipped.
  Reconnects worked, but slowly.
- In every published version (0.7.1, 0.7.3, 0.8.0-beta.6), after a peer leaves and rejoins a room,
  or its process restarts, the first messages to it arrive **8 to 9 seconds late**. `PeerConnected`
  fires first, so an app that sends on `PeerConnected` sees this delay.
- On `develop` the same case breaks message order: the first message arrives last, about 8 s late.
- Fixes on `develop`, not yet released, bring post-reconnect delivery down to 3–50 ms. They also
  shorten restart and rejoin for native peers. See [Fixes](#fixes-not-yet-released).
- A peer that crashes and does not come back is reported as `PeerDisconnected` after 8–14 s. This
  run did not change that.

## Versions checked

| Version | Web (npm `@tik-choco/mistlib`) | Native (release zip, Linux x86_64) | Unity |
| --- | --- | --- | --- |
| `0.8.0-beta.6` (`beta` tag) | `0.8.0-beta.6`, commit `fdf974c` | `v0.8.0-beta.6`, commit `fdf974c` | Same engine as the mistlib-examples Unity wrapper (`just fetch 0.8.0-beta.6`). Unity itself not run |
| `0.7.3` (`latest` tag) | `0.7.3`, commit `3e90090` | `v0.7.3`, commit `3e90090` | No Unity package ships 0.7.3 |
| `0.7.1` | not tested | `v0.7.1`, commit `ec586ec` | Engine bundled by mistlib-unity `0.7.1`. Unity itself not run |
| `develop` + fixes | Built from `develop` at `158e5aa` plus the fixes below | Same | Not run |

Each peer reported the version and commit it loaded through `get_build_info()`. Unity was not
installed. Native peers loaded `libmistlib.so` through Python `ctypes` ([qa/native.py](qa/native.py)),
which calls the same C ABI as the Unity wrappers. The results describe the engine, not Unity's
Editor or Player.

## Environment

- One Linux x86_64 machine: kernel 7.0, Node.js 22.22.1, Python 3.14, headless Chromium 159.0.8154.6
  from Playwright 1.65.2.
- Signaling: the loopback Nostr relay fixture [qa/relay.mjs](qa/relay.mjs) on `127.0.0.1`. No public
  relay was contacted.
- `iceServers: []`: no STUN or TURN. ICE paired the machine's own interface addresses, so no packet
  left the machine.
- Each trial used a new relay, new random node IDs, room, and invite code, and new processes. Each
  browser peer ran in its own browser process.
- 10 trials for each version and pair. Each exchange sent 16 messages in each direction.

These are best-case numbers for the library itself. Real networks add relay latency, NAT traversal,
and loss. The field procedure in tc-docs (`drafts/kr2.2-reconnect-test-spec.md`, conditions C1–C4)
was not run.

## What each trial does

[qa/connect_bench.mjs](qa/connect_bench.mjs) runs these steps in order. If a step fails, the
trial's remaining steps are recorded as not run, not as failures.

| Step | What happens | Time measured |
| --- | --- | --- |
| First connect | Both peers call `join_room` | From the joins until both peers report `PeerConnected` |
| Exchange | 16 messages each way | From the last send until both peers hold every message. Bytes, sender, room, and per-sender order must match exactly, with no duplicates |
| Rejoin | Peer 1 leaves the room. Once peer 0 reports `PeerDisconnected`, peer 1 joins again | From the join until both report `PeerConnected` |
| Delivery after rejoin | Exchange again | As for Exchange |
| Restart | Peer 1's process is killed and immediately started again under the same node ID, then joins | From the new join until both report `PeerConnected` |
| Delivery after restart | Exchange again | As for Exchange |
| Crash detected | Peer 1's process is killed and not restarted | Until peer 0 reports `PeerDisconnected` |

Peer 0 has the lower node ID. A pair named `native-browser` has a native peer 0 and a browser
peer 1. The lower ID makes the WebRTC offer, so `native-browser` and `browser-native` exercise
different code paths.

## Results

Success rate: every step attempted passed. That is 70 of 70 steps for each version and pair, with
no step skipped.

Times are in milliseconds, p50 / p95 over 10 trials. Delivery covers 32 messages. Delivery times
near 50 ms mostly reflect the harness's 50 ms polling interval.

| Version | Pair | Steps passed | First connect | Rejoin | Delivery after rejoin | Restart | Delivery after restart | Crash detected |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 0.8.0-beta.6 | native-native | 70 / 70 | 451 / 753 | 501 / 952 | **8264 / 8519** | **10977 / 11075** | **8169 / 8969** | 8518 / 9476 |
| 0.8.0-beta.6 | browser-browser | 70 / 70 | 624 / 1037 | 560 / 1181 | **8341 / 8692** | 300 / 357 | **8578 / 8690** | 13038 / 14021 |
| 0.8.0-beta.6 | browser-native | 70 / 70 | 561 / 1101 | 500 / 754 | **8463 / 8871** | 298 / 369 | **8166 / 8717** | 13113 / 14086 |
| 0.8.0-beta.6 | native-browser | 70 / 70 | 1603 / 2050 | **4169 / 4250** | **8743 / 8898** | **4306 / 5122** | **8587 / 8760** | 13831 / 14134 |
| 0.7.3 | native-native | 70 / 70 | 450 / 1102 | **3004 / 3160** | **8515 / 9019** | **3258 / 4111** | **8668 / 8873** | 14084 / 14187 |
| 0.7.3 | browser-browser | 70 / 70 | 1030 / 1234 | 340 / 659 | **8522 / 8706** | 210 / 354 | **8687 / 8822** | 13052 / 13210 |
| 0.7.3 | browser-native | 70 / 70 | 801 / 1101 | 382 / 703 | **8471 / 8866** | 263 / 412 | **8666 / 8766** | 13033 / 14092 |
| 0.7.3 | native-browser | 70 / 70 | 1802 / 2054 | **4163 / 4239** | **8261 / 8951** | **4310 / 4807** | **8495 / 8769** | 13927 / 15085 |
| 0.7.1 | native-native | 70 / 70 | 501 / 953 | **3005 / 3007** | **8315 / 9019** | **3055 / 3306** | **8866 / 8978** | 14076 / 14131 |
| develop + fixes | native-native | 70 / 70 | 350 / 552 | 500 / 853 | 50 / 50 | 250 / 601 | 50 / 51 | 8167 / 9317 |
| develop + fixes | browser-browser | 70 / 70 | 821 / 1234 | 556 / 1160 | 11 / 14 | 359 / 691 | 10 / 14 | 11722 / 11984 |
| develop + fixes | browser-native | 70 / 70 | 617 / 1057 | 550 / 756 | 5 / 6 | 344 / 836 | 7 / 8 | 10467 / 11920 |
| develop + fixes | native-browser | 70 / 70 | 1804 / 2105 | 1253 / 1303 | 5 / 7 | 1353 / 1438 | 3 / 3 | 13422 / 13828 |

To estimate when an app can talk again after a reconnect, add the reconnect time to the delivery
time. For 0.8.0-beta.6 native-native after a restart, that is about 11.0 s + 8.2 s.

`develop` at `158e5aa` without the fixes was also tried. Delivery after rejoin failed its order
check in 3 of 3 native-native trials: peer 0's first message arrived after the other 15, about 8 s
late. The same happened with the unfixed `develop` Wasm build in browser-browser and browser-native
(1 of 1 trial each).

## Fixes (not yet released)

1. **Messages wait 8 s after a rejoin or restart. Affects all versions.** Ordered messages carry a
   per-peer sequence number. When a peer leaves and rejoins, it starts a fresh session that expects
   sequence 1. The other peer resets its counter only when its 1-second overlay tick sees the link
   drop. The link returns within one tick, and the transport's own disconnect handler had already
   removed the peer from the routing table, so the tick never saw the drop. The next message
   carried the old sequence number and waited for the 8 s reorder gap timeout. The counter is now
   reset when the transport reports the teardown (`OverlayRouter::on_direct_link_ended`, called from
   the native and Wasm disconnect handlers).
2. **A restarted native peer waits about 11 s. Affects 0.8.0-beta.6 native-native.** A killed
   process never closes its ICE+QUIC connection, so the other peer kept it as connected until the
   idle timeout, and ignored the restarted peer's connect request. The ICE+QUIC link is now torn
   down when signaling reports that the peer restarted (`SignalingType::Rejoin`), as WebRTC already
   did.
3. **The 3 s reconnect cooldown also applies to a peer that restarted or rejoined. Affects a native
   peer making the WebRTC offer: native-browser in all versions.** The 3.0 s rejoin in 0.7.x
   native-native matches the same cooldown, but that was not traced. The cooldown
   damps a flapping link within one session. A rejoined or restarted peer is a new session, so the
   cooldown is now cleared when signaling reports the rebind. A restart also no longer counts as a
   failed pair in the retry backoff.

After the fixes, native-browser rejoin and restart still take about 1.3 s. The native WebRTC
handshake to Chromium takes about 1.2 s here, compared with about 0.3 s from Chromium to native. In
the debug log, the native side learns Chromium's mDNS-hidden host candidates only as peer-reflexive
candidates, and its checks run at 200 ms intervals across several local interfaces. Whether this
also happens across real networks was not measured.

## Not run

- Unity Editor and Player. No Unity installation was available.
- Windows and macOS. Only Linux x86_64 was run.
- Firefox, Safari, and mobile browsers. Only Chromium was run.
- Two machines, real NAT, STUN or TURN, public Nostr relays, and the field conditions C1–C4.
- Peers on different engine versions. These are outside the supported scope, see
  [COMPATIBILITY.md](COMPATIBILITY.md).
- The `0.7.1` Wasm build in a browser. It is not on a current npm tag.
- Relay outages, packet loss, and long-running sessions in this harness. The release suite
  ([qa/suite.mjs](qa/suite.mjs)) covers some of these for one build at a time.

## TURN from native peers

Last run on 2026-12-12, on `develop`. This is separate from the run above.

The bundled ICE code of native peers can only reach a TURN server over UDP. `turn:` over TCP and
`turns:` are accepted in `iceServers` but provide no relay. Browsers use their own TURN support,
which MistLib does not change: it passes the URLs through. That was not measured here.

| `iceServers` URL | To the TURN server | Native peer | Measured on loopback |
| --- | --- | --- | --- |
| `turn:host:3478`, `?transport=udp` | UDP | Supported, IPv4 servers only | Two peers limited to relay candidates connected and passed a data channel message |
| `turn:host:3478?transport=tcp` | TCP | Not supported | No relay candidate. No TCP connection was attempted |
| `turns:host:5349`, `?transport=tcp` | TLS over TCP | Not supported | No relay candidate. No TCP connection was attempted |
| `turns:host:5349?transport=udp` | DTLS over UDP | Not supported | No relay candidate |

From 0.8.0-beta.9 on, `init_with_config` and `set_config` report each URL in the unsupported rows, a
TURN server given as an IPv6 address, and an invalid URL as a warning to the log callback, even when
`RUST_LOG` is not set. The configuration is still accepted, because the same list may be shared with
browser peers. Rust hosts can call `mistlib::config::ice_url_problems` before they apply a
configuration.

To repeat the measurement:

```sh
cargo test -p mistlib-native --locked --lib -- turn_over --nocapture
```

It starts a TURN server on `127.0.0.1`. Real networks, a network that blocks UDP, and third-party
TURN servers were not tested.

### Native peers on networks that block UDP

There is no supported way to connect them yet. `peerRelay` does not help: it forwards through
another room member, and reaching that member also needs UDP.

The proposed way is to add TCP and TLS between the native peer and the TURN server, the standard
transports in [RFC 8656](https://www.rfc-editor.org/rfc/rfc8656) that browsers already use. Only the
connection to the server changes. The server still relays over UDP, so the other peer, signaling and
the `iceServers` format stay the same. Before it is marked as supported, it needs:

- Framing of STUN and ChannelData messages on the stream, and reconnect or failure when the stream
  closes.
- TLS that verifies the certificate against the host name in the URL, with no option to skip it.
- A test on a network where UDP is dropped, for TCP and TLS separately, against a TURN server that
  the operator has permission to use.
- A measurement of delay under packet loss. TCP delivers in order, so one lost packet holds back
  everything behind it, including unreliable messages.

## Measurements by apps built on MistLib

Apps that embed MistLib measure their own layers. Those numbers are not MistLib SDK results and are
not repeated here as such.

- MISTL (`tik-choco/mistl` `ec15d20`, `docs/connect-eval.md`) runs two daemons on one machine over
  loopback, with mistlib Rust crates pinned at `develop` `17cdb6a`. That pin predates the fixes
  above. MISTL's reconnect improvement (direct-message delivery after a graceful restart, median
  28.68 s to 0.11 s over 10 trials, and after network off/on, 24.17 s to 0.11 s) came from changes
  in MISTL's own authentication and acknowledgement handling. Its remaining delay after `kill -9`
  (about 11 s) matches fix 2 and should be rechecked once MISTL moves its pin past it. Web, Unity,
  and real networks were not run there either.

## Run it yourself

You need Linux x86_64, Node.js 22, Python 3, the [GitHub CLI](https://cli.github.com/), and this
repository. Nothing is published or sent outside your machine except the downloads.

```sh
cd qa && npm ci --ignore-scripts && npx playwright install chromium && cd ..
mkdir -p /tmp/mistlib-check && cd /tmp/mistlib-check
npm pack @tik-choco/mistlib@0.8.0-beta.6
gh release download v0.8.0-beta.6 -R tik-choco-lab/mistlib -p 'mistlib-native-linux-x86_64-*'
unzip -o mistlib-native-linux-x86_64-v0.8.0-beta.6.zip -d native
cd -
node qa/connect_bench.mjs \
  --native /tmp/mistlib-check/native/libmistlib.so \
  --package /tmp/mistlib-check/tik-choco-mistlib-0.8.0-beta.6.tgz \
  --trials 10 --out qa/results/connect-0.8.0-beta.6.json
```

The script prints a table like the one above. It writes the per-trial JSON to `--out` and the table
next to it as `.md`. Use `--pairs native-native` to skip the browser, and `QA_RUST_LOG=debug` to
save native engine logs in the `-logs` directory.

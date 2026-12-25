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

Last run on 2026-12-24, on `develop`. This is separate from the run above. TURN over TCP and TLS and
proxy support need 0.8.0-beta.10 or later.

Browsers use their own TURN and proxy support, which MistLib does not change. That was not measured
here.

| `iceServers` URL | To the TURN server | Native peer |
| --- | --- | --- |
| `turn:host:3478`, `?transport=udp` | UDP | Supported, IPv4 servers only |
| `turn:host:3478?transport=tcp` | TCP | Supported |
| `turns:host:5349`, `?transport=tcp` | TLS over TCP | Supported. The certificate must be trusted by the operating system and match the host name |
| `turns:host:5349?transport=udp` | DTLS over UDP | Not supported, provides no relay |

`init_with_config` and `set_config` report each URL that native peers cannot use, and an invalid URL,
as a warning to the log callback, even when `RUST_LOG` is not set. The configuration is still
accepted, because the same list may be shared with browser peers. Rust hosts can call
`mistlib::config::ice_url_problems` before they apply a configuration.

### Networks that block UDP or require a proxy

Add a TURN server that accepts TCP or TLS to `iceServers`. Port 443 with `turns:` is the most likely
to be allowed. MistLib ships no TURN server.

```json
{ "urls": ["turns:turn.example.com:443"], "username": "user", "credential": "pass" }
```

Only the connection to the TURN server changes. The server still relays over UDP, so the other peer
needs no special setup. TCP delivers in order, so one lost packet holds back everything behind it,
including unreliable messages.

If TCP also has to go through a proxy, set the usual environment variables before the process starts.
Native peers then use the proxy for Nostr and WebSocket signaling, the relay list, and TURN over TCP
and TLS:

| Variable | Used for |
| --- | --- |
| `HTTPS_PROXY` | `wss:`, `https:`, TURN over TCP and TLS |
| `HTTP_PROXY` | `ws:`, `http:` |
| `ALL_PROXY` | Any of these without its own variable |
| `NO_PROXY` | Comma-separated hosts, domains and IP ranges to reach directly |

- `http://`, `socks5://` and `socks5h://` proxies work, with `user:password@` if needed. `https://`
  proxies are not supported.
- An HTTP proxy must allow `CONNECT` to the host and port.
- The proxy resolves host names, so the peer does not need working DNS.
- Loopback addresses are always reached directly.
- UDP never goes through the proxy. Without a TURN server over TCP or TLS, a peer that cannot use
  UDP finds other peers but does not connect, unless QMux reaches them (next section).

### Without a TURN server: QMux over TCP (experimental)

Needs 0.8.0-beta.10 or later, and is off by default. When both native peers set `webrtcQmux`, they
also try a direct TCP connection with TLS 1.3 while ICE+QUIC connects. UDP is still preferred. If it
does not work, the peers use TCP, and `peerRoutes` in `get_stats()` shows `"path": "qmux"`.

```json
{
  "webrtcQmux": true,
  "webrtcQmuxPort": 443,
  "webrtcQmuxAddresses": ["203.0.113.10:443"]
}
```

- At least one of the two peers must accept incoming TCP connections. Leave out the port and the
  addresses on the other peer. On a peer behind a forwarded port, `webrtcQmuxAddresses` is the
  public side of that port.
- Two peers that both cannot accept connections still need TURN, or a native peer with a public TCP
  port, `webrtcQmux` and `"peerRelay": { "serve": true }`. That peer forwards encrypted traffic.
- Each peer checks the certificate fingerprint of the other, as for ICE+QUIC.
- If UDP stops working later, the peers reconnect over TCP. They do not move back to UDP until the
  next connection.
- Messages sent between the loss of UDP and `PeerConnected` are mostly lost, `ReliableOrdered` ones
  too, and sending them reports no error. Have the application confirm and resend what it cannot lose.
- A lost packet delays everything behind it. Unreliable messages that have waited 200 ms are dropped
  before they are sent. During a large transfer on a slow connection, unreliable messages take longer
  than over QUIC.
- A library built from source with `--no-default-features` leaves out QMux and its dependencies. It
  ignores these settings, reports a warning to the log callback, and keeps using ICE+QUIC and WebRTC.
- Browsers ignore these settings and keep using WebRTC. Older native versions keep using ICE+QUIC.

The protocol is an IETF draft (`draft-ietf-quic-qmux-02`) and may change. Tests ran in Linux
containers on one machine only, not on real networks, Windows or macOS.

### What was measured

Two native peers ran in Linux x86_64 containers whose firewall dropped everything except TCP to one
HTTP proxy with a password. Only the proxy could resolve the Nostr relay (`wss:`) and the TURN server
(coturn 4.19.2). Each peer sent 300 ordered messages of 1 KB. This was one run for each row, on one
machine.

| TURN URL | Peer link | Connected after | Messages received |
| --- | --- | --- | --- |
| `turns:` on port 443 | ICE+QUIC | 2.3 s | 300 of 300, both ways |
| `turns:` on port 443 | WebRTC | 2.6 s | 300 of 300, both ways |
| `turn:` with `transport=tcp` | ICE+QUIC | 2.7 s | 300 of 300, both ways |
| `turns:` on port 443, no proxy set | ICE+QUIC | No connection in 35 s | None |

Real networks, commercial TURN services, delay under packet loss, Windows and macOS were not tested.
The SOCKS5 handshake is covered by a unit test only.

To repeat the loopback tests:

```sh
cargo test -p mistlib-native --locked --lib -- turn_ proxy:: --nocapture
```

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

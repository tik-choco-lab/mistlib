# Cross-version compatibility QA

Run from the repository root with Node, Python and the QA npm dependencies installed. Install the Playwright browser you plan to use. Each trial starts new peers and a local Nostr relay on loopback, with an empty ICE-server list.

```sh
python3 qa/compat_fetch.py --baselines qa/compat/baselines.json --out target/compat/artifacts
node qa/compat_matrix.mjs --baselines qa/compat/baselines.json \
  --artifacts target/compat/artifacts \
  --dev-native target/compat/artifacts/dev/native/libmistlib.so \
  --dev-package target/compat/artifacts/dev/"tik-choco-mistlib-$(python3 qa/package.py version).tgz" \
  --browser chromium --trials 3 --out qa/results/compat/2026-12-18
```

The fetcher checks cached files against the pins and downloads missing files from GitHub Releases. Set `GITHUB_TOKEN` to authenticate the initial GitHub request if needed. A checksum mismatch stops the fetch with exit code 1. After investigating a damaged cache file, move it aside to let the fetcher download or extract it again. The matrix checks the package tarballs and extracted native binaries it will load against the pins.

## Slots and pairs

- `latest-stable` tracks the newest stable release.
- `previous-release` tracks the newest published release, including prereleases.
- `previous-minor` tracks the last release in the minor line immediately preceding the latest stable line.

`baselines.json` records the selection reason, published tag, commit and artifact hashes for each slot. Use `{"tag": null, "reason": "..."}` when a slot has no release. The matrix records the reason and skips the slot. Linux x86-64 is the pinned native platform. On other platforms the matrix records pairs requiring a published native artifact as skipped.

Each published slot runs `native-native`, `wasm-wasm`, `native-wasm` and `wasm-native`. The published build is peer A and the development build is peer B. The three dev-dev references use development builds on both sides for `native-native`, `wasm-wasm` and `native-wasm`. Trials alternate which peer initiates the connection.

Use `--slots` and `--pairs` with comma-separated names to select rows. Use `--steps` to select steps, including the required `first` step. The default runs initial connection, ordered messages, rejoin, restart, signaling recovery, broadcast and bidirectional transfer. Set `--transfer-bytes` to change the default 262144-byte payload per direction. Broadcast checks that both peers receive the expected bytes exactly once. Transfer fetches each sender's CID from the other peer and checks size and SHA-256. A failed step blocks subsequent steps in the trial.

Add `--quick` for one trial of `first,messages,broadcast` on native-native pairs. Quick mode overrides the pair, trial and step selections and needs only the development native artifact.

## Restart in a room of three

`compat_restart.mjs` kills one of three native peers and starts it again under the same node ID. A trial passes when that peer has direct links to both others again within the deadline and no message arrives out of order or twice. Lost messages are recorded only. Two-peer pairs cannot show this, because the links can depend on what the third peer forwards.

```sh
just qa compat-restart
just qa compat-restart --slots latest-stable,deployed-release
```

For each release it covers two published peers with a restarting development build, one published peer with a restarting development build, and a restarting published peer with two development peers. `restart` in `expectations.json` lists the slots; `dev-dev` and `previous-release` must pass. `restartSlots` in `baselines.json` pins releases used only here. `--out` receives `RESTART.md`, `restart.json` and the client logs, and the exit codes are those of the matrix. The library must be built with `MISTLIB_BUILD_COMMIT` set to the commit passed as `--commit`.

## Results and expectations

`--out` is a directory such as `qa/results/compat/<date>/` or a dated directory under `docs/investigation/`. It receives `MATRIX.md`, `matrix.json`, and the individual `connect_eval` reports and client logs. The JSON includes the loaded build identities, artifact hashes, timings, shims used, and failure and skip reasons.

In `expectations.json`, `measure` records the result and `pass` requires every selected step to pass in every trial for the applicable pair. An empty slot or an unpinned platform is recorded as a skip. Exit code 0 means the required pairs passed, exit code 1 lists unmet expectations, and exit code 2 indicates a harness error. Each entry carries a `reason`. Promoting a pair to `pass` makes the release gate (`qa/gate.py compat`) block a release when that pair fails.

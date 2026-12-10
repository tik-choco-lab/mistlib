# AGENTS.md

Instructions for coding agents that work **in this repository**. To add MistLib to another
project, read [llms.txt](llms.txt) and the [agent skills](skills/README.md) instead.

## Where the facts live

- Versions and which packages talk to each other: [COMPATIBILITY.md](COMPATIBILITY.md). It wins
  when another document disagrees.
- What was measured, and how to rerun it: [CONNECTIVITY.md](CONNECTIVITY.md).
- API, configuration and build: [README.md](README.md). `README.ja.md` and `README.zh.md` are
  translations with the same headings, code blocks and links.
- Agent-facing summaries: [llms.txt](llms.txt) and [skills/](skills/README.md).

Do not restate these facts in new files. Link to them.

## Build and test

The toolchain is pinned in `rust-toolchain.toml`.

```sh
cargo build --workspace --locked
cargo test --workspace --locked
cargo fmt --all -- --check
cargo clippy -p mistlib-core -p mistlib-native --all-targets --locked -- -D warnings
node .github/pages/check-parity.mjs
python -m unittest discover -s qa -p 'test_*.py'
```

`cargo test` includes the documentation checks: `readme_parity` keeps the translations in step
with `README.md`, and `agent_skills` checks that version pins in the READMEs, `llms.txt`,
`skills/`, `CONNECTIVITY.md` and this file match COMPATIBILITY.md and the crate versions.

## Check two peers without a UI

These run real peers against a loopback Nostr relay ([qa/relay.mjs](qa/relay.mjs)) and need no
browser window or manual step. They need Node.js 22 and Python 3 on Linux x86_64, Windows x86_64
or macOS arm64.

```sh
python qa/local.py native                      # build, package and run the native peers
python qa/local.py browser --browser chromium  # adds the Wasm package (needs wasm-pack) in headless Chromium
```

Results are written to `qa/results/`. To measure a released version instead of the working tree,
follow [Run it yourself](CONNECTIVITY.md#run-it-yourself). Loopback results do not
show behavior on real networks, behind NAT or in the Unity Editor. Do not report them as such.

## Changing versions or public documents

This repository is synced from a private development repository. The sync replaces the
documents, `skills/`, `.github/` and `qa/`. A change made only here is reported by the next sync,
and the maintainers carry it upstream before they release. Keep such changes small and say so in
the pull request.

When a version changes, update COMPATIBILITY.md, the three READMEs, `llms.txt` and `skills/` in
the same commit, then run `cargo test -p mistlib-core --test agent_skills`.

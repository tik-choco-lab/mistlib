# Cargo build and test at bf9887b10216

Run on 2027-01-01 (UTC) on Linux x86_64 with rustc 1.94.0, from a clean checkout and an empty
target directory. No source was changed before or during the run.

- Commit: `bf9887b10216a6fd331c6cfa67be114b5bf0e7e3`
- Tree: `7bd5a7eca18478b01aa92195de5f67a076295cc3`

| Command | Exit code | Result | Log |
| --- | --- | --- | --- |
| `cargo build --workspace --locked` | 0 | Finished in 52.84s | [build.log](build.log) |
| `cargo test --workspace --locked` | 0 | 1464 passed, 0 failed, 12 ignored | [test.log](test.log) |

Lines starting with `# ` at the top of each log were written by the script that ran the command:
commit, tree, number of modified files, start and end time, exit code. The rest is the complete
output. Only local paths were replaced: the checkout with `<repo>`, the target directory with
`target`.

## Check it

```sh
git rev-parse 'bf9887b10216^{tree}'
grep '^# ' qa/evidence/cargo-bf9887b10216/*.log
awk '/^test result/{p+=$4;f+=$6;i+=$8}END{print p,f,i}' qa/evidence/cargo-bf9887b10216/test.log
```

To repeat the run, check out the commit and run the two commands.

## What this does not cover

- The 12 ignored tests need a live Nostr relay (8) or real UDP ICE connectivity (4).
- `stats_json_reads_back_as_engine_stats_with_its_values`, added by this commit, runs only on
  wasm32, so `cargo test` on the host does not run it. `qa/wasm_tests.mjs` does, and it passed in the CI run
  below (`wasm-app.log` in the `wasm-regression-results` artifact, kept until 2027-03-30).
- [CI run 52817287196](https://github.com/tik-choco-lab/mistlib/actions/runs/52817287196) is a
  separate record for the same commit, and its overall result is success. It uses other commands (`cargo nextest`
  with the `sim` feature, and `qa/wasm_tests.mjs`), so its counts differ.

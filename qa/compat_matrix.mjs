// Run the same connection evaluation on pinned releases and local candidates.
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { cpus, release } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';
import { STEPS, summarize } from './connect_eval_summary.mjs';

const exec = promisify(execFile);
const PAIRS = ['native-native', 'wasm-wasm', 'native-wasm', 'wasm-native'];
const REFERENCES = PAIRS.slice(0, 3);
const EVAL = fileURLToPath(new URL('./connect_eval.mjs', import.meta.url));
const EXPECTATIONS = new URL('./compat/expectations.json', import.meta.url);
const PLATFORMS = { x64: 'x86_64', arm64: 'aarch64' };
const nativePlatform = `${process.platform}-${PLATFORMS[process.arch] ?? process.arch}`;
const readJson = async file => JSON.parse(await readFile(file, 'utf8'));
const errorText = error => String(error.message || error);

function selection(value, choices, option) {
  const names = value === undefined ? choices : [...new Set(value.split(',').map(name => name.trim()))];
  for (const name of names) {
    if (!choices.includes(name)) throw new Error(`unknown --${option} value ${JSON.stringify(name)}`);
  }
  return names;
}

function positiveInteger(value, option) {
  const number = Number(value);
  if (!Number.isSafeInteger(number) || number < 1) throw new Error(`--${option} must be a positive integer`);
  return number;
}

function component(value) {
  if (typeof value !== 'string' || !/^[A-Za-z0-9][A-Za-z0-9._+-]*$/.test(value)) {
    throw new Error(`invalid path component: ${JSON.stringify(value)}`);
  }
  return value;
}

async function artifact(file, expected) {
  if (!file) throw new Error('required development artifact path is missing');
  const path = resolve(file);
  const sha256 = createHash('sha256').update(await readFile(path)).digest('hex');
  if (expected !== undefined && sha256 !== expected) {
    throw new Error(`SHA-256 mismatch for ${path}: expected ${expected}, got ${sha256}`);
  }
  return { path, sha256 };
}

async function pinnedArtifact(root, baseline, kind) {
  const dir = join(root, component(baseline.tag));
  if (kind === 'native') {
    const pin = baseline.assets.native[nativePlatform];
    if (!pin.binarySha256) throw new Error(`missing native binary SHA-256 for ${baseline.tag}`);
    return artifact(join(dir, 'native', 'libmistlib.so'), pin.binarySha256);
  }
  const pin = baseline.assets.package;
  if (!pin.sha256) throw new Error(`missing package SHA-256 for ${baseline.tag}`);
  return artifact(join(dir, component(pin.name)), pin.sha256);
}

// Peers up to and including 0.7.3 hold ReliableOrdered messages for about 8 s after a rejoin.
// The step still passes inside its deadline, so the delay is recorded apart from pass counts.
export const REJOIN_DELAY_MS = 5000;

// The same hold follows a restart and a signaling recovery (the old peer keeps its sequence).
export const RECONNECT_STEPS = ['rejoin', 'restart', 'signaling-recovery'];

export function rejoinDelay(trials, thresholdMs = REJOIN_DELAY_MS, step = 'rejoin') {
  const samples = trials.map(trial => trial.steps?.[step]).filter(step => step?.status === 'passed' &&
    typeof step.deliveryMs === 'number').map(step => Math.round(step.deliveryMs));
  return { thresholdMs, samples, delayed: samples.filter(ms => ms >= thresholdMs).length,
    maxMs: samples.length ? Math.max(...samples) : null };
}

export function pairResult(trials, steps, count, expect, skipped) {
  const outcomes = summarize(trials, steps);
  const reasons = {};
  for (const step of steps) {
    const outcome = outcomes[step];
    outcome.notRun = count - outcome.attempted;
    reasons[step] = trials.flatMap(trial => {
      const result = trial.steps[step];
      if (result?.status === 'passed') return [];
      return [{ trial: trial.index, status: result?.status ?? 'not-run',
        reason: result?.error ?? result?.reason ?? 'trial report incomplete' }];
    });
  }
  return {
    outcomes, reasons, rejoinDelay: rejoinDelay(trials),
    reconnectDelays: Object.fromEntries(RECONNECT_STEPS.map(step => [step, rejoinDelay(trials, REJOIN_DELAY_MS, step)])),
    gateFailed: !skipped && expect === 'pass' && steps.some(step => outcomes[step].passed !== count),
  };
}

export function formatMatrix(report) {
  const { steps } = report.config;
  const browser = Object.entries(report.browserVersions).map(([kind, version]) => `${kind} ${version}`).join(', ');
  const lines = ['# Compatibility matrix', '',
    `Development commit ${report.dev.commit ?? 'unavailable'}`,
    `Host ${report.host.platform}/${report.host.arch} (${report.host.osRelease})`,
    `Browser ${browser || (report.config.browser ? 'version unavailable' : 'unused')}`,
    `Trials per pair ${report.config.trials}`, '',
    '| Slot | Published tag | Published commit |', '| --- | --- | --- |',
    ...Object.entries(report.slots).map(([slot, pin]) => `| ${slot} | ${pin.tag ?? '—'} | ${pin.commit ?? '—'} |`), '',
    'Step counts show **passed / failed / not run**. Side A uses the published release for a baseline slot. Both sides use development builds for a dev-dev reference.', '',
    `| Slot | Pair (A → B) | Expect | ${steps.join(' | ')} |`,
    `| --- | --- | --- | ${steps.map(() => '---:').join(' | ')} |`];
  for (const pair of report.pairs) {
    const results = steps.map(step => {
      const { passed, failed, notRun } = pair.outcomes[step];
      return `${passed} / ${failed} / ${notRun}`;
    });
    lines.push(`| ${pair.slot} | ${pair.pair} | ${pair.expect} | ${results.join(' | ')} |`);
  }
  const delays = report.pairs.filter(pair => pair.rejoinDelay?.samples.length);
  if (delays.length) {
    lines.push('', '## Delivery after a rejoin (recorded apart from pass counts)', '',
      `A trial counts as delayed when the messages sent after a rejoin took at least ${REJOIN_DELAY_MS} ms. It still passes if they arrived before the delivery deadline.`, '',
      '| Slot | Pair (A → B) | Delayed trials | Delivery ms per trial | Slowest ms |', '| --- | --- | ---: | --- | ---: |',
      ...delays.map(({ slot, pair, rejoinDelay: d }) =>
        `| ${slot} | ${pair} | ${d.delayed} / ${d.samples.length} | ${d.samples.join(', ')} | ${d.maxMs} |`));
    lines.push('', 'The same count for the messages sent after a restart and after a signaling recovery:', '',
      '| Slot | Pair (A → B) | Restart: delayed | Restart: slowest ms | Signaling recovery: delayed | Signaling recovery: slowest ms |',
      '| --- | --- | ---: | ---: | ---: | ---: |',
      ...delays.map(({ slot, pair, reconnectDelays: r = {} }) => {
        const cell = d => d?.samples.length ? [`${d.delayed} / ${d.samples.length}`, d.maxMs] : ['—', '—'];
        return `| ${slot} | ${pair} | ${[...cell(r.restart), ...cell(r['signaling-recovery'])].join(' | ')} |`;
      }));
  }
  const details = [];
  for (const pair of report.pairs) {
    const name = `${pair.slot} / ${pair.pair}`;
    if (pair.skipped) details.push(`- ${name} skipped — ${pair.skipped}`);
    for (const step of steps) {
      for (const { trial, reason, status } of pair.reasons[step]) {
        if (status !== 'failed') continue;
        details.push(`- ${name}, trial ${trial + 1}, ${step}\n\n  \`\`\`text\n  ${reason.replaceAll('\n', '\n  ')}\n  \`\`\``);
      }
    }
    for (const client of pair.shims) details.push(`- ${name}, side ${client.side.toUpperCase()} (${client.version}) used \`${client.shim}\``);
  }
  if (details.length) lines.push('', '## Trial details', '', ...details);
  if (report.gateFailures.length) lines.push('', '## Failed expectations', '', ...report.gateFailures.map(pair => `- ${pair}`));
  if (report.harnessErrors.length) lines.push('', '## Harness errors', '',
    ...report.harnessErrors.map(error => `- ${error.replaceAll('\n', '\n  ')}`));
  return lines.join('\n') + '\n';
}

async function runPair(directory, pair, files, config) {
  const reportPath = join(directory, 'connect_eval.json');
  await mkdir(directory, { recursive: true });
  await rm(reportPath, { force: true });
  const kinds = pair.split('-');
  const args = [EVAL, '--a', kinds[0] === 'native' ? 'native' : config.browser,
    '--b', kinds[1] === 'native' ? 'native' : config.browser,
    '--out', reportPath, '--trials', String(config.trials), '--steps', config.steps.join(','),
    '--transfer-bytes', String(config.transferBytes)];
  if (kinds[0] === 'native') args.push('--native', files.a.path);
  if (kinds[0] === 'wasm') args.push('--package', files.a.path);
  if (kinds[1] === 'native') args.push(kinds[0] === 'native' ? '--native-b' : '--native', files.b.path);
  if (kinds[1] === 'wasm') args.push('--package-b', files.b.path);

  let harnessError = null;
  let output;
  try {
    output = await exec(process.execPath, args, { maxBuffer: 4 * 1024 * 1024 });
  } catch (error) {
    output = error;
    harnessError = `connect_eval exited with ${error.code ?? error.signal ?? errorText(error)}`;
  }
  await writeFile(join(directory, 'connect_eval.stdout.log'), output.stdout ?? '');
  await writeFile(join(directory, 'connect_eval.stderr.log'), output.stderr ?? '');
  try {
    const report = await readJson(reportPath);
    return { report, harnessError: report.harnessError ?? harnessError };
  } catch (error) {
    const reason = output.stderr?.trim() || errorText(error);
    return { report: null, harnessError: `${harnessError ?? 'connect_eval'}: ${reason}` };
  }
}

async function main() {
  const { values: args } = parseArgs({ options: {
    baselines: { type: 'string' }, artifacts: { type: 'string' }, out: { type: 'string' },
    'dev-native': { type: 'string' }, 'dev-package': { type: 'string' },
    slots: { type: 'string' }, pairs: { type: 'string' }, browser: { type: 'string', default: 'chromium' },
    trials: { type: 'string', default: '3' }, steps: { type: 'string' }, quick: { type: 'boolean' },
    'transfer-bytes': { type: 'string', default: '262144' },
  } });
  for (const required of ['baselines', 'artifacts', 'out']) {
    if (!args[required]) throw new Error(`--${required} is required`);
  }
  const [manifest, expectations] = await Promise.all([readJson(args.baselines), readJson(EXPECTATIONS)]);
  if (manifest.schema !== 1 || expectations.schema !== 1) throw new Error('expected baselines and expectations schema 1');
  const slots = selection(args.slots, Object.keys(manifest.slots), 'slots');
  const pairs = args.quick ? ['native-native'] : selection(args.pairs, PAIRS, 'pairs');
  const selected = args.quick ? ['first', 'messages', 'broadcast'] : selection(args.steps, STEPS, 'steps');
  const steps = STEPS.filter(step => selected.includes(step));
  if (!steps.includes('first')) throw new Error('--steps must include first');
  const browser = pairs.some(pair => pair.includes('wasm')) ? args.browser : null;
  if (browser && !['chromium', 'firefox', 'webkit'].includes(browser)) throw new Error(`unknown browser ${browser}`);
  const config = { steps, trials: args.quick ? 1 : positiveInteger(args.trials, 'trials'), browser,
    transferBytes: positiveInteger(args['transfer-bytes'], 'transfer-bytes'), relay: 'loopback', iceServers: [] };
  const out = resolve(args.out);
  const report = {
    schema: 1, startedAt: new Date().toISOString(), repo: manifest.repo, config,
    host: { platform: process.platform, arch: process.arch, osRelease: release(), cpus: cpus().length, node: process.version },
    browserVersions: {}, slots: Object.fromEntries(slots.map(slot => [slot, manifest.slots[slot]])),
    dev: { commit: null, artifacts: {} }, pairs: [], harnessErrors: [], gateFailures: [],
  };
  await mkdir(out, { recursive: true });
  const devCommits = new Set();
  const devFiles = {};
  const devFile = kind => devFiles[kind] ??= artifact(kind === 'native' ? args['dev-native'] : args['dev-package'])
    .then(file => report.dev.artifacts[kind] = file);
  for (const slot of [...slots, 'dev-dev']) {
    const baseline = report.slots[slot];
    const skipSlot = baseline?.tag === null ? baseline.reason : null;
    for (const pair of pairs.filter(pair => baseline || REFERENCES.includes(pair))) {
      const expect = expectations[slot]?.[pair]?.expect;
      if (!['pass', 'measure'].includes(expect)) throw new Error(`missing or invalid expectation for ${slot} / ${pair}`);
      const [a, b] = pair.split('-');
      const skipNative = baseline && a === 'native' && baseline.tag && !baseline.assets.native[nativePlatform]
        ? `native not pinned for ${nativePlatform}` : null;
      const skipped = skipSlot ?? skipNative;
      const entry = { slot, pair, expect, skipped, trials: [], shims: [], harnessError: null };
      report.pairs.push(entry);
      const started = performance.now();
      const label = `${slot} / ${pair}`;
      if (!skipped) {
        try {
          const files = { a: baseline ? await pinnedArtifact(args.artifacts, baseline, a) : await devFile(a), b: await devFile(b) };
          entry.artifacts = files;
          const directory = join(out, component(slot), pair);
          console.log(label);
          const run = await runPair(directory, pair, files, config);
          entry.harnessError = run.harnessError;
          if (run.report) {
            entry.report = join(slot, pair, 'connect_eval.json');
            entry.trials = run.report.trials;
            Object.assign(report.browserVersions, run.report.browserVersions);
            const seenShims = new Map();
            for (const trial of entry.trials) {
              if (trial.error) entry.harnessError ??= trial.error;
              for (const { side, version, commit, shims } of trial.clients) {
                if (baseline && side === 'a') {
                  if (commit !== baseline.commit || `v${version}` !== baseline.tag) {
                    entry.harnessError ??= `loaded ${version} (${commit}), expected ${baseline.tag} (${baseline.commit})`;
                  }
                } else if (commit) devCommits.add(commit);
                else entry.harnessError ??= `development client on side ${side} did not report its commit`;
                for (const shim of shims) seenShims.set(`${side}:${version}:${shim}`, { side, version, shim });
              }
            }
            entry.shims = [...seenShims.values()];
            if (entry.trials.length !== config.trials) entry.harnessError ??= 'incomplete trial report';
          }
        } catch (error) { entry.harnessError = errorText(error); }
      }
      entry.elapsedMs = Math.round(performance.now() - started);
      const results = pairResult(entry.trials, steps, config.trials, expect, skipped);
      Object.assign(entry, results);
      if (entry.harnessError) report.harnessErrors.push(`${label}: ${entry.harnessError}`);
      if (results.gateFailed) {
        report.gateFailures.push(`${label}: ${steps.filter(step => entry.outcomes[step].passed !== config.trials).join(', ')}`);
      }
    }
  }
  if (devCommits.size === 1) report.dev.commit = [...devCommits][0];
  else if (devCommits.size > 1) report.harnessErrors.push(`development artifacts report different commits: ${[...devCommits].join(', ')}`);
  report.finishedAt = new Date().toISOString();
  await writeFile(join(out, 'matrix.json'), JSON.stringify(report, null, 2) + '\n');
  await writeFile(join(out, 'MATRIX.md'), formatMatrix(report));
  for (const error of [...report.harnessErrors, ...report.gateFailures]) console.error(error);
  console.log(join(out, 'MATRIX.md'));
  return report.harnessErrors.length ? 2 : report.gateFailures.length ? 1 : 0;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { process.exitCode = await main(); }
  catch (error) { console.error(`compat matrix: ${errorText(error)}`); process.exitCode = 2; }
}

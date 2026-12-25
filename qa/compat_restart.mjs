// Three native peers per room: one restarts under the same NodeId and has to get direct links to both
// others back. Two-peer pairs (compat_matrix.mjs) cannot show links that depend on a third peer.
// Exit codes match compat_matrix.mjs: 0 required cases passed, 1 a required case failed, 2 harness error.
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';

const exec = promisify(execFile);
const ROOM_ORDER = fileURLToPath(new URL('./room_order.mjs', import.meta.url));
const EXPECTATIONS = new URL('./compat/expectations.json', import.meta.url);
// Who loads the published release; everyone else loads the development build. b restarts.
export const ROOMS = {
  'dev restarts, two published peers': ['a', 'c'],
  'dev restarts, one published peer': ['a'],
  'published restarts, two dev peers': ['b'],
};
const readJson = async file => JSON.parse(await readFile(file, 'utf8'));
const errorText = error => String(error.message || error);

// Losses are recorded only: published builds lose messages sent while a peer restarts.
export function trialFailure(trial) {
  if (trial.error) return trial.error;
  if (typeof trial.abConnectedMs !== 'number' || typeof trial.bcConnectedMs !== 'number') return 'no reconnection time';
  const streams = Object.entries(trial.streams ?? {});
  if (streams.length !== 6) return 'incomplete stream report';
  const bad = streams.filter(([, stream]) => stream.outOfOrder || stream.duplicates || !stream.received);
  return bad.length ? `out of order, duplicated or nothing received: ${bad.map(([name]) => name).join(', ')}` : null;
}

export function buildMismatch(trial, published, pin, commit) {
  for (const name of ['a', 'b', 'c', 'b-restarted']) {
    const build = trial.builds?.[name];
    if (!build) {
      // A trial can fail before the restart; that is a failed trial, not a wrong build.
      if (trial.error && name === 'b-restarted') continue;
      return `${name} did not report its build`;
    }
    const old = published.includes(name[0]);
    if (old ? build.commit !== pin.commit || `v${build.version}` !== pin.tag : build.commit !== commit) {
      return `${name} loaded ${build.version} (${build.commit})`;
    }
  }
  return null;
}

export function caseResult(trials, count, expect) {
  const failures = trials.flatMap(trial => {
    const reason = trialFailure(trial);
    return reason ? [{ trial: trial.index, reason }] : [];
  });
  const passed = trials.length - failures.length;
  const reconnectMs = trials.filter(trial => !trialFailure(trial))
    .map(trial => Math.max(trial.abConnectedMs, trial.bcConnectedMs));
  return { passed, failures, reconnectMs, gateFailed: expect === 'pass' && passed !== count };
}

export function formatRestart(report) {
  const lines = ['# Three-peer restart', '', `Development commit ${report.commit}`, '',
    'One peer is killed and starts again under the same node ID. A trial passes when it has direct links to both',
    'other peers again within the deadline and nothing arrives out of order or twice.', '',
    '| Slot | Published tag | Room | Expect | Passed | Reconnected after ms |', '| --- | --- | --- | --- | ---: | --- |',
    ...report.cases.map(c => `| ${c.slot} | ${c.tag ?? '—'} | ${c.room} | ${c.expect} | ${c.passed} / ${report.trials} | ${c.reconnectMs.join(', ') || '—'} |`)];
  const details = report.cases.flatMap(c => [
    ...(c.harnessError ? [`- ${c.slot}, ${c.room}: harness error: ${c.harnessError}`] : []),
    ...c.failures.map(f => `- ${c.slot}, ${c.room}, trial ${f.trial + 1}: ${f.reason}`)]);
  if (details.length) lines.push('', '## Failed trials', '', ...details);
  return lines.join('\n') + '\n';
}

async function library(file, expected) {
  const path = resolve(file);
  const sha256 = createHash('sha256').update(await readFile(path)).digest('hex');
  if (expected !== undefined && sha256 !== expected) throw new Error(`SHA-256 mismatch for ${path}: expected ${expected}, got ${sha256}`);
  return { path, sha256 };
}

async function main() {
  const { values: args } = parseArgs({ options: {
    baselines: { type: 'string' }, artifacts: { type: 'string' }, out: { type: 'string' },
    'dev-native': { type: 'string' }, commit: { type: 'string' }, slots: { type: 'string' },
    // Six trials cover every order of the three node IDs, which decides who offers.
    trials: { type: 'string', default: '6' }, jobs: { type: 'string', default: '3' },
  } });
  for (const required of ['baselines', 'artifacts', 'out', 'dev-native', 'commit']) {
    if (!args[required]) throw new Error(`--${required} is required`);
  }
  const trials = Number(args.trials);
  if (!Number.isSafeInteger(trials) || trials < 1) throw new Error('--trials must be a positive integer');
  const [manifest, expectations] = await Promise.all([readJson(args.baselines), readJson(EXPECTATIONS)]);
  const pins = { ...manifest.slots, ...manifest.restartSlots };
  const names = args.slots ? args.slots.split(',') : Object.keys(expectations.restart);
  const dev = await library(args['dev-native']);
  const out = resolve(args.out);
  await mkdir(out, { recursive: true });
  const report = { schema: 1, startedAt: new Date().toISOString(), commit: args.commit, native: dev, trials, cases: [] };
  for (const slot of names) {
    const expect = expectations.restart[slot]?.expect;
    if (!['pass', 'measure'].includes(expect)) throw new Error(`missing or invalid restart expectation for ${slot}`);
    const pin = slot === 'dev-dev' ? null : pins[slot];
    if (pin === undefined) throw new Error(`no pinned release for ${slot}`);
    if (pin?.tag === null) throw new Error(`${slot} has no release: ${pin.reason}`);
    const old = pin && await library(join(args.artifacts, pin.tag, 'native', 'libmistlib.so'),
      pin.assets.native['linux-x86_64'].binarySha256);
    for (const [room, published] of Object.entries(pin ? ROOMS : { 'all dev': [] })) {
      const directory = join(out, slot, published.join('') || 'none'), file = join(directory, 'room_order.json');
      await rm(file, { force: true });
      const peer = name => ['--' + name, `native:${(published.includes(name) ? old : dev).path}`];
      let harnessError = null, runs = [];
      try {
        await exec(process.execPath, [ROOM_ORDER, ...peer('a'), ...peer('b'), ...peer('c'), '--scenario', 'restart',
          '--trials', args.trials, '--jobs', args.jobs, '--out', file], { maxBuffer: 16 * 1024 * 1024 });
        runs = (await readJson(file)).trials;
        if (runs.length !== trials) harnessError = 'incomplete trial report';
        for (const trial of runs) harnessError ??= buildMismatch(trial, published, pin, args.commit);
      } catch (error) { harnessError = errorText(error); }
      const result = { slot, tag: pin?.tag, room, expect, harnessError, ...caseResult(runs, trials, expect), runs };
      report.cases.push(result);
      console.log(`${slot}, ${room}: ${result.passed} / ${trials} (${expect})${harnessError ? ` HARNESS ERROR ${harnessError}` : ''}`);
    }
  }
  report.finishedAt = new Date().toISOString();
  await writeFile(join(out, 'restart.json'), JSON.stringify(report, null, 2) + '\n');
  await writeFile(join(out, 'RESTART.md'), formatRestart(report));
  console.log(join(out, 'RESTART.md'));
  return report.cases.some(c => c.harnessError) ? 2 : report.cases.some(c => c.gateFailed) ? 1 : 0;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { process.exitCode = await main(); }
  catch (error) { console.error(`compat restart: ${errorText(error)}`); process.exitCode = 2; }
}

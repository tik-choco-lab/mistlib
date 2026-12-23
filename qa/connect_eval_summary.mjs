// Pure aggregation for connect_eval.mjs: success rates and timing percentiles per step.
export const STEPS = ['first', 'messages', 'rejoin', 'restart', 'signaling-recovery', 'broadcast', 'transfer'];

// Nearest-rank percentile on a sorted copy; null for no samples.
export function percentile(values, p) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.max(0, Math.ceil(p / 100 * sorted.length) - 1))];
}

export function distribution(values) {
  if (!values.length) return { n: 0, min: null, p50: null, p90: null, max: null, mean: null };
  const round = value => Math.round(value * 10) / 10;
  return {
    n: values.length, min: round(Math.min(...values)), p50: round(percentile(values, 50)),
    p90: round(percentile(values, 90)), max: round(Math.max(...values)),
    mean: round(values.reduce((sum, value) => sum + value, 0) / values.length),
  };
}

// Timings come from passed steps only: a timed-out attempt is a failure, not a slow sample.
// "attempted" excludes not-run steps, so successRate never counts a step that was skipped.
export function summarize(trials, steps = STEPS) {
  const summary = {};
  for (const step of steps) {
    const results = trials.map(trial => trial.steps[step]).filter(Boolean);
    const passed = results.filter(result => result.status === 'passed');
    const failed = results.filter(result => result.status === 'failed');
    const notRun = results.filter(result => result.status === 'not-run');
    const metrics = new Set(passed.flatMap(result => Object.keys(result)
      .filter(key => key.endsWith('Ms') && typeof result[key] === 'number')));
    const attempted = passed.length + failed.length;
    summary[step] = {
      attempted, passed: passed.length, failed: failed.length, notRun: notRun.length,
      successRate: attempted ? passed.length / attempted : null,
      ms: Object.fromEntries([...metrics].sort().map(key =>
        [key, distribution(passed.map(result => result[key]).filter(value => typeof value === 'number'))])),
    };
  }
  return summary;
}

export function formatSummary(summary) {
  const lines = ['step                 passed/attempted  not-run  timings (ms: p50 / p90 / max)'];
  for (const [step, value] of Object.entries(summary)) {
    const timings = Object.entries(value.ms).map(([key, d]) => `${key} ${d.p50}/${d.p90}/${d.max}`).join(', ');
    lines.push(`${step.padEnd(20)} ${`${value.passed}/${value.attempted}`.padEnd(17)} ${String(value.notRun).padEnd(8)} ${timings || '-'}`);
  }
  return lines.join('\n');
}

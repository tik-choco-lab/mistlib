import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import assert from 'node:assert/strict';
import { createWriteStream } from 'node:fs';
import { probeCapabilities } from './capabilities.mjs';

// Traces grow with soak length; killing the browser mid-save truncates them and crashes Playwright.
const TRACE_SAVE_DEADLINE_MS = 60000;

export async function bounded(promise, timeout, description) {
  let timer;
  try {
    return await Promise.race([promise, new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`deadline exceeded: ${description}`)), timeout);
    })]);
  } finally { clearTimeout(timer); }
}

export async function until(read, predicate, timeout, description) {
  const end = performance.now() + timeout;
  while (performance.now() < end) {
    const value = await read();
    if (predicate(value)) return value;
    await delay(50);
  }
  throw new Error(`deadline exceeded: ${description}`);
}

export async function nativeClient(binary, directory, name, { logEvents = true } = {}) {
  const cwd = await mkdtemp(join(tmpdir(), 'mistlib-native-qa-'));
  const child = spawn(process.env.QA_PYTHON || (process.platform === 'win32' ? 'python' : 'python3'),
    [fileURLToPath(new URL('./native.py', import.meta.url)), binary],
    // The native library keeps blocks under the OS temp dir, so point it at this
    // process's own directory; a shared block store would make cross-peer gets local.
    { cwd, env: { ...process.env, RUST_LOG: process.env.QA_RUST_LOG || 'off', TMPDIR: cwd, TMP: cwd, TEMP: cwd },
      stdio: ['pipe', 'pipe', 'pipe'] });
  const events = [], output = [], pending = new Map(), shims = new Set();
  let serial = 0, buildInfo, startupError, dead;
  child.stderr.on('data', bytes => output.push(bytes.toString()));
  child.on('error', error => { dead = error; });
  child.on('exit', (code, signal) => {
    dead = new Error(`${name} exited: code=${code}, signal=${signal}`);
    for (const { reject } of pending.values()) reject(dead);
    pending.clear();
  });
  createInterface({ input: child.stdout }).on('line', line => {
    // Large population runs validate each callback inline. Avoid retaining a
    // second full copy of every coordinate array in their diagnostic logs.
    if (logEvents || !line.startsWith('{"event":')) output.push(line + '\n');
    let value;
    try { value = JSON.parse(line); } catch { return; }
    if (value.ready) buildInfo = value.ready;
    if (value.startupError) startupError = new Error(value.startupError);
    if (value.shim) shims.add(value.shim);
    if (value.event) events.push(value.event);
    const request = pending.get(value.id);
    if (request) {
      pending.delete(value.id);
      if (value.error) request.reject(new Error(value.error));
      else request.resolve(value.value);
    }
  });
  const client = {
    name,
    pid: child.pid,
    async info() {
      await until(() => {
        if (!buildInfo && (startupError || dead)) throw startupError || dead;
        return buildInfo;
      }, Boolean, 15000, `${name} startup`);
      return { ...buildInfo, shims: [...shims].sort() };
    },
    async command(command, timeout = 30000) {
      if (dead) throw dead;
      const id = ++serial;
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(new Error(`${name} command timed out: ${command.op}`));
        }, timeout);
        pending.set(id, {
          resolve: value => { clearTimeout(timer); resolve(value); },
          reject: error => { clearTimeout(timer); reject(error); },
        });
        child.stdin.write(JSON.stringify({ ...command, id }) + '\n');
      });
    },
    async events() { if (dead) throw dead; return events; },
    async drain() { if (dead) throw dead; return events.splice(0); },
    async close() {
      if (child.pid && child.exitCode === null && !child.signalCode) {
        const exited = new Promise(resolve => child.once('exit', resolve));
        child.kill('SIGKILL');
        await bounded(exited, 5000, `${name} process termination`);
      }
      await writeFile(join(directory, `${name}.log`), output.join(''));
      await rm(cwd, { recursive: true, force: true });
    },
  };
  return client;
}

// Chromium-only switches (SCTP logging, QA_CHROMIUM_ARGS) must never reach Firefox/WebKit.
export function browserLaunchArgs(browserName, name, env = process.env) {
  const chromium = browserName === 'chromium';
  // "1" logs both endpoints; an exact client name logs only that endpoint.
  const sctpLogging = chromium && ['1', name].includes(env.QA_CHROME_SCTP_LOG);
  const customArgs = chromium ? JSON.parse(env.QA_CHROMIUM_ARGS || '[]') : [];
  assert(Array.isArray(customArgs) && customArgs.every(arg => typeof arg === 'string'), 'QA_CHROMIUM_ARGS must be a JSON string array');
  const args = [];
  if (sctpLogging) {
    args.push('--enable-logging=stderr', '--v=0', '--vmodule=*dcsctp*=2,*sctp*=2,*/dcsctp/*=2');
  }
  // Explicit diagnostic args can override the default logging verbosity.
  args.push(...customArgs);
  return { args, sctpLogging };
}

// Launches a throwaway page on the hosted package to record which browser APIs exist.
export async function probeBrowser(browserType, url) {
  const browser = await browserType.launch({ headless: true });
  try {
    const page = await (await browser.newContext()).newPage();
    await page.goto(url);
    return { browserVersion: browser.version(), capabilities: await page.evaluate(probeCapabilities) };
  } finally { await browser.close(); }
}

export async function browserClient(browserType, url, directory, name, { trace = true, initScript } = {}) {
  // A separate browser process makes kill/restart a real process fault, rather
  // than relying on a tab close to release the browser's shared RTC resources.
  const { args: extraArgs, sctpLogging } = browserLaunchArgs(browserType.name?.(), name);
  const server = await browserType.launchServer({ headless: true, args: extraArgs });
  const chromeLog = sctpLogging
    ? createWriteStream(join(directory, `${name}-sctp.log`)) : null;
  const recordStderr = bytes => chromeLog.write(bytes);
  if (chromeLog) server.process().stderr.on('data', recordStderr);
  const stopServer = async () => {
    await server.kill();
    if (chromeLog) {
      server.process().stderr.off('data', recordStderr);
      await new Promise(resolve => chromeLog.end(resolve));
    }
  };
  try {
    const browser = await browserType.connect(server.wsEndpoint());
    const context = await browser.newContext();
    if (trace) await context.tracing.start({ screenshots: true, snapshots: true, sources: true });
    if (initScript) await context.addInitScript(initScript);
    const page = await context.newPage();
    const errors = [], consoleLog = [], history = [];
    page.on('pageerror', error => errors.push(String(error)));
    page.on('console', message => consoleLog.push({ type: message.type(), text: message.text() }));
    await page.goto(url);
    await page.evaluate(async diagnostics => {
      // Keep PC discovery and RTC stats in the page, alongside the wasm client.
      const pcs = new Set();
      const channels = new Map();
      const observeChannel = channel => {
        if (!diagnostics || channels.has(channel)) return;
        const counters = { receivedBytes: 0, receivedMessages: 0 };
        channels.set(channel, counters);
        channel.addEventListener('message', ({ data }) => {
          counters.receivedBytes += typeof data === 'string' ? new TextEncoder().encode(data).length
            : (data.byteLength ?? data.size ?? 0);
          counters.receivedMessages++;
        });
      };
      const PeerConnection = window.RTCPeerConnection;
      // A build without WebRTC (record-only browsers) must reach the capability record, not throw here.
      if (typeof PeerConnection === 'function') window.RTCPeerConnection = class extends PeerConnection {
        constructor(...args) {
          super(...args); pcs.add(this);
          this.addEventListener('datachannel', ({ channel }) => observeChannel(channel));
        }
        createDataChannel(...args) {
          const channel = super.createDataChannel(...args);
          observeChannel(channel);
          return channel;
        }
      };
      const module = await import('/node_modules/@tik-choco/mistlib/mistlib_wasm.js');
      await module.default();
      if (typeof module.get_version !== 'function') throw new Error('unsupported by unknown version: get_version');
      const version = module.get_version();
      const shims = new Set(), rooms = new Set();
      const ffi = (name, fallback) => {
        if (typeof module[name] === 'function') return module[name];
        if (fallback && typeof module[fallback] === 'function') {
          shims.add(`${name} -> ${fallback}`);
          return module[fallback];
        }
        throw new Error(`unsupported by ${version}: ${name}`);
      };
      const inRoom = (name, room, ...args) => {
        if (typeof module[name] !== 'function' && rooms.size === 1 && rooms.has(room)) {
          return ffi(name, name.replace(/_in_room$/, ''))(...args);
        }
        return ffi(name)(room, ...args);
      };
      const info = JSON.parse(ffi('get_build_info')());
      if (module.Delivery.Reliable !== 0 || module.MistEvent.Raw !== 0 || version !== info.version) {
        throw new Error('documented JS exports/version are inconsistent');
      }
      window.qa = { module, events: [], info, shims, rooms, ffi, inRoom };
      // Opt-in benchmark probes: callbacks and timers stay live during async get.
      const control = window.qa.control = {
        config: null, pending: new Map(), samples: [], timeouts: 0, censored: 0, serial: 0,
        send(text) {
          const c = this.config;
          inRoom('send_message_in_room', c.room, c.target, new TextEncoder().encode(text), 0);
        },
        receive(room, sender, data) {
          const c = this.config;
          if (!c || room !== c.room || sender !== c.target) return false;
          const prefix = `mistlib-storage-control:${c.token}:`;
          const text = new TextDecoder().decode(data);
          if (!text.startsWith(prefix)) return false;
          const message = text.slice(prefix.length);
          if (message.startsWith('ping:')) this.send(prefix + 'pong:' + message.slice(5));
          else if (message.startsWith('pong:')) {
            const id = message.slice(5), started = this.pending.get(id);
            if (started !== undefined) {
              this.samples.push(performance.now() - started);
              this.pending.delete(id);
            }
          }
          return true;
        },
        start() {
          if (!this.config) throw new Error('control probe is not configured');
          this.pending.clear(); this.samples = []; this.timeouts = this.censored = 0;
          const ping = () => {
            const now = performance.now();
            for (const [id, started] of this.pending) {
              if (now - started >= 10000) { this.pending.delete(id); this.timeouts++; }
            }
            const id = String(++this.serial);
            this.pending.set(id, now);
            this.send(`mistlib-storage-control:${this.config.token}:ping:${id}`);
          };
          ping(); this.timer = setInterval(ping, 1000);
        },
        stop() {
          if (this.timer) {
            clearInterval(this.timer); this.timer = null;
            this.censored = this.pending.size; this.timeouts += this.censored; this.pending.clear();
          }
          const samples = [...this.samples].sort((a, b) => a - b);
          const percentile = p => samples.length ? samples[Math.ceil(p * samples.length) - 1] : null;
          return { controlSamples: samples.length, controlTimeouts: this.timeouts,
            controlCensored: this.censored, controlRttP50Ms: percentile(0.5), controlRttP95Ms: percentile(0.95) };
        },
      };
      const telemetry = window.qa.telemetry = {
        series: [], timer: null, pending: null,
        async sample() {
          const t = Date.now();
          try {
            const stats = JSON.parse(ffi('get_stats')());
            const rtc = [];
            this.series.push({ t, ...stats, rtc, ...(diagnostics ? { channels: [...channels].map(([c, counters]) =>
              ({ label: c.label, id: c.id, ordered: c.ordered, maxRetransmits: c.maxRetransmits,
                readyState: c.readyState, bufferedAmount: c.bufferedAmount, ...counters })) } : {}) });
            for (const pc of pcs) {
              if (pc.connectionState === 'closed') { pcs.delete(pc); continue; }
              try {
                let timer;
                const report = await Promise.race([pc.getStats(), new Promise((_, reject) => {
                  timer = setTimeout(() => reject(new Error('RTC stats timeout')), 500);
                })]).finally(() => clearTimeout(timer));
                // Retain selected pairs (transport reference is authoritative),
                // with nominated/succeeded as a fallback for browser variants.
                const selected = new Set([...report.values()].filter(s => s.type === 'transport')
                  .map(s => s.selectedCandidatePairId).filter(Boolean));
                for (const stat of report.values()) {
                  if (stat.type === 'transport' || (stat.type === 'candidate-pair' &&
                      (selected.has(stat.id) || (!selected.size && stat.nominated && stat.state === 'succeeded')))) {
                    const value = { id: stat.id, type: stat.type };
                    for (const key of ['selectedCandidatePairId', 'currentRoundTripTime', 'bytesSent',
                      'bytesReceived', 'availableOutgoingBitrate']) {
                      if (stat[key] !== undefined) value[key] = stat[key];
                    }
                    rtc.push(value);
                  }
                }
              } catch (error) { rtc.push({ error: String(error) }); }
            }
          } catch (error) { this.series.push({ t, error: String(error) }); }
        },
        async start() {
          this.series = [];
          await this.sample();
          this.timer = setInterval(() => {
            if (!this.pending) this.pending = this.sample().finally(() => { this.pending = null; });
          }, 1000);
        },
        async stop() {
          clearInterval(this.timer); this.timer = null;
          // Capture final counters before waiting for an in-flight RTC query.
          const final = this.sample();
          await this.pending;
          await final;
          return this.series;
        },
      };
      ffi('register_event_callback')((kind, sender, data, room) => {
        if (kind === module.MistEvent.Raw && control.receive(room, sender, data)) return;
        window.qa.events.push({ kind: ({ [module.MistEvent.Raw]: 'raw', [module.MistEvent.PeerConnected]: 'connected',
          [module.MistEvent.PeerDisconnected]: 'disconnected', [module.MistEvent.AoiNodes]: 'aoi' })[kind] || String(kind),
          sender, room, data: Array.from(data) });
      });
    }, process.env.QA_RTC_DIAGNOSTICS === '1' || Boolean(process.env.QA_CHROME_SCTP_LOG));
    return {
      name, page, browserVersion: browser.version(),
      async info() {
        return bounded(page.evaluate(() => ({ ...window.qa.info, shims: [...window.qa.shims].sort() })),
          5000, `${name} build identity`);
      },
      async events() {
        assert.deepEqual(errors, [], `${name} browser errors`);
        return bounded(page.evaluate(() => window.qa.events), 5000, `${name} event inspection`);
      },
      async drain({ serialized = false } = {}) {
        assert.deepEqual(errors, [], `${name} browser errors`);
        // For large snapshots send one string across the automation boundary
        // instead of a protocol object per byte. Keep the full original data.
        const batch = await bounded(page.evaluate(encode => {
          const events = window.qa.events.splice(0);
          return encode ? JSON.stringify(events) : events;
        }, serialized), 5000, `${name} event drain`);
        const events = serialized ? JSON.parse(batch) : batch;
        history.push(...events);
        return events;
      },
      async command(command, timeout = 30000) {
        assert.deepEqual(errors, [], `${name} browser errors`);
        return bounded(page.evaluate(async c => {
          const { ffi, inRoom, rooms } = window.qa;
          const digest = async data => ({
            sha256: Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', data)),
              byte => byte.toString(16).padStart(2, '0')).join(''),
            size: data.length,
          });
          switch (c.op) {
            case 'init':
              if (c.wasmLogLevel && !ffi('set_log_level')(c.wasmLogLevel)) throw new Error('WASM log level rejected (set before first init)');
              if (!ffi('init_with_config')(c.node, JSON.stringify(c.config))) throw new Error('init rejected');
              break;
            case 'join': await ffi('join_room_async')(c.room); rooms.add(c.room); break;
            case 'configure':
              if (ffi('set_config')(JSON.stringify(c.config)) === !!c.expectRejected) {
                throw new Error(c.expectRejected ? 'configuration accepted' : 'configuration rejected');
              }
              return JSON.parse(ffi('get_config')());
            case 'leave':
              await ffi('leave_room_async', 'leave_room_id_async')(c.room);
              rooms.delete(c.room);
              break;
            case 'leave-all': ffi('leave_all_rooms', 'leave_room')(); rooms.clear(); break;
            case 'position': inRoom('update_position_in_room', c.room, ...c.position); break;
            case 'position-all': ffi('update_position')(...c.position); break;
            case 'nodes': return JSON.parse(c.room ? ffi('get_all_nodes_in_room')(c.room) : ffi('get_all_nodes')());
            case 'neighbors': return JSON.parse(c.room ? ffi('get_neighbors_in_room')(c.room) : ffi('get_neighbors')());
            case 'position-nd': ffi('update_position_nd_in_room')(c.room, new Float32Array(c.position)); break;
            case 'send': inRoom('send_message_in_room', c.room, c.target, new Uint8Array(c.data), 0); break;
            case 'send-auto': ffi('send_message')(c.target, new Uint8Array(c.data), 0); break;
            case 'stats': return JSON.parse(ffi('get_stats')());
            case 'telemetry-start': await window.qa.telemetry.start(); break;
            case 'telemetry-stop': return window.qa.telemetry.stop();
            case 'store': return ffi('storage_add')('qa.bin', new Uint8Array(c.data));
            case 'get': return Array.from(await ffi('storage_get')(c.cid));
            case 'store-generated': {
              const data = new Uint8Array(c.size);
              // xorshift32: the high byte avoids a short repeating block pattern.
              let state = c.seed >>> 0;
              for (let i = 0; i < data.length; i++) {
                state ^= state << 13; state ^= state >>> 17; state ^= state << 5;
                data[i] = state >>> 24;
              }
              const cid = await ffi('storage_add')('qa.bin', data);
              return { cid, ...await digest(data) };
            }
            case 'get-digest': return digest(await ffi('storage_get')(c.cid));
            case 'control-config': window.qa.control.config = c; break;
            case 'control-stop': return window.qa.control.stop();
            case 'get-bench': {
              const started = performance.now();
              window.qa.control.start();
              try {
                const data = await ffi('storage_get')(c.cid), fetched = performance.now();
                const result = await digest(data);
                if (result.size !== c.expected.size || result.sha256 !== c.expected.sha256) {
                  throw new Error(`size/SHA-256 mismatch: ${JSON.stringify(result)}`);
                }
                const finished = performance.now();
                return { ...result, getMs: fetched - started, verifyMs: finished - fetched,
                  completionMs: finished - started, ...window.qa.control.stop() };
              } finally { window.qa.control.stop(); }
            }
            default: throw new Error(`unknown command ${c.op}`);
          }
        }, command.op === 'init' && process.env.QA_WASM_LOG
          ? { ...command, wasmLogLevel: process.env.QA_WASM_LOG } : command), timeout, `${name} command ${command.op}`);
      },
      async close() {
        try {
          const remaining = await bounded(page.evaluate(() => window.qa?.events || []), 1000, 'final events').catch(() => []);
          await writeFile(join(directory, `${name}.log`), JSON.stringify({ errors, consoleLog, events: [...history, ...remaining] }));
          if (trace) await bounded(context.tracing.stop({ path: join(directory, `${name}-trace.zip`) }), TRACE_SAVE_DEADLINE_MS, 'save trace');
        } finally { await stopServer(); }
      },
    };
  } catch (error) { await stopServer(); throw error; }
}

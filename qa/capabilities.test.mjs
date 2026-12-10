import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { notApplicable, probeCapabilities } from './capabilities.mjs';

const full = { webrtc: true, opfsWritable: true, webCrypto: true, worker: true };

test('a browser with every API has no excluded phase', () => {
  for (const phase of ['delivery', 'aoi', 'storage', 'storage-wan', 'mixed-room', 'soak']) {
    assert.equal(notApplicable(phase, full), null, phase);
  }
});

test('missing WebRTC excludes every phase, each with a reason', () => {
  const capabilities = { ...full, webrtc: false };
  for (const phase of ['delivery', 'aoi', 'multi-room', 'leave-rejoin', 'relay-outage', 'peer-restart',
    'storage', 'storage-wan', 'soak', 'mixed-room']) {
    assert.match(notApplicable(phase, capabilities), /RTCPeerConnection/, phase);
  }
});

test('missing writable OPFS excludes only the phases that store blocks', () => {
  const capabilities = { ...full, opfsWritable: false };
  for (const phase of ['storage', 'storage-wan', 'mixed-room']) {
    assert.match(notApplicable(phase, capabilities), /OPFS/, phase);
  }
  for (const phase of ['delivery', 'aoi', 'multi-room', 'leave-rejoin', 'relay-outage', 'peer-restart', 'soak']) {
    assert.equal(notApplicable(phase, capabilities), null, phase);
  }
});

test('unknown capability data never excuses a phase', () => {
  for (const value of [undefined, null, 'x', [], {}, { webrtc: undefined, opfsWritable: 0 }]) {
    assert.equal(notApplicable('storage', value), null, JSON.stringify(value));
  }
});

test('the probe reports false, not an exception, where APIs are missing', () => {
  const saved = Object.getOwnPropertyDescriptors(globalThis);
  try {
    for (const name of ['RTCPeerConnection', 'RTCDataChannel', 'FileSystemFileHandle', 'Worker']) delete globalThis[name];
    const result = probeCapabilities();
    assert.equal(result.webrtc, false);
    assert.equal(result.opfsWritable, false);
    assert.equal(result.worker, false);
    assert.equal(typeof result.webCrypto, 'boolean');
  } finally {
    for (const name of ['RTCPeerConnection', 'RTCDataChannel', 'FileSystemFileHandle', 'Worker']) {
      if (saved[name]) Object.defineProperty(globalThis, name, saved[name]);
    }
  }
});

test('WebKit is record-only in the release policy', async () => {
  const policy = JSON.parse(await readFile(new URL('./policy.json', import.meta.url)));
  assert.deepEqual(policy.browsers, ['chromium', 'firefox']);
  assert.deepEqual(policy.advisoryBrowsers, ['webkit']);
});

// Browser capability probe and "not applicable" rules for record-only (advisory) browsers.
//
// A required browser can never be excused: a missing API there is a failure. For an
// advisory browser (policy.advisoryBrowsers) a phase whose API is absent in the tested
// build is recorded as notApplicable together with the reason, rather than skipped silently.

// Runs inside the page via page.evaluate, so it must be self-contained.
export function probeCapabilities() {
  const has = (value, type) => typeof value === type;
  const fileHandle = typeof FileSystemFileHandle === 'undefined' ? null : FileSystemFileHandle.prototype;
  return {
    webrtc: has(globalThis.RTCPeerConnection, 'function') && has(globalThis.RTCDataChannel, 'function'),
    // The WASM block store opens an OPFS directory and writes through createWritable.
    opfsWritable: has(globalThis.navigator?.storage?.getDirectory, 'function') &&
      Boolean(fileHandle) && has(fileHandle.createWritable, 'function'),
    webCrypto: has(globalThis.crypto?.subtle?.digest, 'function'),
    worker: has(globalThis.Worker, 'function'),
  };
}

const REASONS = {
  webrtc: 'RTCPeerConnection/RTCDataChannel are not available in this browser build',
  opfsWritable: 'OPFS (navigator.storage.getDirectory + FileSystemFileHandle.createWritable) is not available in this browser build; the WASM block store requires it',
};

// Phases that need more than WebRTC. mixed-room includes cross-peer storage transfers.
const EXTRA_REQUIREMENTS = { storage: ['opfsWritable'], 'storage-wan': ['opfsWritable'], 'mixed-room': ['opfsWritable'] };

// Returns the recorded reason when `phase` cannot run on a browser with these
// capabilities, otherwise null. Unknown/missing capability data never excuses a phase.
export function notApplicable(phase, capabilities) {
  if (!capabilities || typeof capabilities !== 'object') return null;
  for (const need of ['webrtc', ...(EXTRA_REQUIREMENTS[phase] || [])]) {
    if (capabilities[need] === false) return REASONS[need];
  }
  return null;
}

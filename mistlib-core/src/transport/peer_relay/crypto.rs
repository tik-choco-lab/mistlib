//! Circuit handshake tags, directional keys, sealing and replay protection.
use crate::types::NodeId;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;

pub(super) type Secret = [u8; 32];
pub(super) type HandshakeNonce = [u8; 32];

fn derive(secret: &Secret, salt: &[u8], info: &[u8]) -> Aes256Gcm {
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(Some(salt), secret)
        .expand(info, &mut key)
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key))
}

fn handshake_aad(label: &[u8], circuit: u64, initiator: &NodeId, responder: &NodeId) -> Vec<u8> {
    let mut aad = Vec::with_capacity(label.len() + 10 + initiator.0.len() + responder.0.len());
    aad.extend_from_slice(label);
    aad.extend_from_slice(&circuit.to_le_bytes());
    aad.extend_from_slice(initiator.0.as_bytes());
    aad.push(0);
    aad.extend_from_slice(responder.0.as_bytes());
    aad
}

// Each handshake key is unique per nonce, so a fixed GCM nonce is safe here.
fn tag(cipher: &Aes256Gcm, aad: &[u8]) -> [u8; 16] {
    let out = cipher
        .encrypt(Nonce::from_slice(&[0u8; 12]), Payload { msg: &[], aad })
        .expect("empty-message GCM cannot fail");
    out.try_into().expect("GCM tag is 16 bytes")
}

fn verify(cipher: &Aes256Gcm, aad: &[u8], tag: &[u8; 16]) -> bool {
    cipher
        .decrypt(Nonce::from_slice(&[0u8; 12]), Payload { msg: tag, aad })
        .is_ok()
}

pub(super) struct Handshake<'a> {
    pub secret: &'a Secret,
    pub circuit: u64,
    pub initiator: &'a NodeId,
    pub responder: &'a NodeId,
}

impl Handshake<'_> {
    fn open_parts(&self, nonce_a: &HandshakeNonce) -> (Aes256Gcm, Vec<u8>) {
        let cipher = derive(self.secret, nonce_a, b"mist-peer-relay:open:v1");
        let aad = handshake_aad(b"open\0", self.circuit, self.initiator, self.responder);
        (cipher, aad)
    }

    fn accept_parts(&self, a: &HandshakeNonce, b: &HandshakeNonce) -> (Aes256Gcm, Vec<u8>) {
        let cipher = derive(
            self.secret,
            &[&a[..], &b[..]].concat(),
            b"mist-peer-relay:accept:v1",
        );
        let aad = handshake_aad(b"accept\0", self.circuit, self.initiator, self.responder);
        (cipher, aad)
    }

    pub fn open_tag(&self, nonce_a: &HandshakeNonce) -> [u8; 16] {
        let (cipher, aad) = self.open_parts(nonce_a);
        tag(&cipher, &aad)
    }

    pub fn verify_open(&self, nonce_a: &HandshakeNonce, t: &[u8; 16]) -> bool {
        let (cipher, aad) = self.open_parts(nonce_a);
        verify(&cipher, &aad, t)
    }

    pub fn accept_tag(&self, a: &HandshakeNonce, b: &HandshakeNonce) -> [u8; 16] {
        let (cipher, aad) = self.accept_parts(a, b);
        tag(&cipher, &aad)
    }

    pub fn verify_accept(&self, a: &HandshakeNonce, b: &HandshakeNonce, t: &[u8; 16]) -> bool {
        let (cipher, aad) = self.accept_parts(a, b);
        verify(&cipher, &aad, t)
    }
}

pub(super) struct CircuitKeys {
    send: Aes256Gcm,
    recv: Aes256Gcm,
}

fn data_nonce(method: u8, counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[0] = method;
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

fn data_aad(circuit: u64, method: u8, counter: u64) -> [u8; 32] {
    let mut aad = [0u8; 32];
    aad[..15].copy_from_slice(b"mist-pr-data:v1");
    aad[15..23].copy_from_slice(&circuit.to_le_bytes());
    aad[23] = method;
    aad[24..].copy_from_slice(&counter.to_le_bytes());
    aad
}

impl CircuitKeys {
    pub fn derive(
        secret: &Secret,
        a: &HandshakeNonce,
        b: &HandshakeNonce,
        initiator: bool,
    ) -> Self {
        let salt = [&a[..], &b[..]].concat();
        let i2r = derive(secret, &salt, b"mist-peer-relay:i2r:v1");
        let r2i = derive(secret, &salt, b"mist-peer-relay:r2i:v1");
        if initiator {
            Self {
                send: i2r,
                recv: r2i,
            }
        } else {
            Self {
                send: r2i,
                recv: i2r,
            }
        }
    }

    pub fn seal(&self, circuit: u64, method: u8, counter: u64, plain: &[u8]) -> Vec<u8> {
        let aad = data_aad(circuit, method, counter);
        self.send
            .encrypt(
                Nonce::from_slice(&data_nonce(method, counter)),
                Payload {
                    msg: plain,
                    aad: &aad,
                },
            )
            .expect("GCM sealing cannot fail")
    }

    pub fn open(&self, circuit: u64, method: u8, counter: u64, sealed: &[u8]) -> Option<Vec<u8>> {
        let aad = data_aad(circuit, method, counter);
        self.recv
            .decrypt(
                Nonce::from_slice(&data_nonce(method, counter)),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .ok()
    }
}

/// Larger than any number of frames the flow-control window can have in
/// flight, so reliable frames survive arbitrary reordering inside it.
pub(super) const REPLAY_WINDOW_BITS: u64 = 32_768;

/// Sliding-window replay filter; the bitmap is allocated on first use.
#[derive(Default)]
pub(super) struct ReplayWindow {
    top: u64,
    bits: Vec<u64>,
}

impl ReplayWindow {
    fn bit(&self, counter: u64) -> bool {
        let i = counter % REPLAY_WINDOW_BITS;
        self.bits[(i / 64) as usize] & (1 << (i % 64)) != 0
    }

    fn assign(&mut self, counter: u64, value: bool) {
        let i = counter % REPLAY_WINDOW_BITS;
        let word = &mut self.bits[(i / 64) as usize];
        if value {
            *word |= 1 << (i % 64);
        } else {
            *word &= !(1 << (i % 64));
        }
    }

    pub fn accepts(&self, counter: u64) -> bool {
        if counter == 0 {
            return false;
        }
        if counter > self.top || self.bits.is_empty() {
            return true;
        }
        self.top - counter < REPLAY_WINDOW_BITS && !self.bit(counter)
    }

    /// Call only after `accepts` and successful authentication.
    pub fn insert(&mut self, counter: u64) {
        if self.bits.is_empty() {
            self.bits = vec![0; (REPLAY_WINDOW_BITS / 64) as usize];
        }
        if counter > self.top {
            if counter - self.top >= REPLAY_WINDOW_BITS {
                self.bits.iter_mut().for_each(|w| *w = 0);
            } else {
                for c in self.top + 1..counter {
                    self.assign(c, false);
                }
            }
            self.top = counter;
        }
        self.assign(counter, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_tags_bind_secret_nonces_circuit_and_identities() {
        let (a, b) = (NodeId("a".into()), NodeId("b".into()));
        let hs = Handshake {
            secret: &[1; 32],
            circuit: 9,
            initiator: &a,
            responder: &b,
        };
        let tag = hs.open_tag(&[2; 32]);
        assert!(hs.verify_open(&[2; 32], &tag));
        assert!(!hs.verify_open(&[3; 32], &tag));
        let swapped = Handshake {
            initiator: &b,
            responder: &a,
            ..hs
        };
        assert!(!swapped.verify_open(&[2; 32], &tag));
        let other = Handshake { circuit: 10, ..hs };
        assert!(!other.verify_open(&[2; 32], &tag));
        let wrong = Handshake {
            secret: &[9; 32],
            ..hs
        };
        assert!(!wrong.verify_open(&[2; 32], &tag));
        let accept = hs.accept_tag(&[2; 32], &[4; 32]);
        assert!(hs.verify_accept(&[2; 32], &[4; 32], &accept));
        assert!(!hs.verify_accept(&[2; 32], &[5; 32], &accept));
        assert_ne!(accept, tag);
    }

    #[test]
    fn directional_keys_seal_with_authenticated_header() {
        let i = CircuitKeys::derive(&[1; 32], &[2; 32], &[3; 32], true);
        let r = CircuitKeys::derive(&[1; 32], &[2; 32], &[3; 32], false);
        let sealed = i.seal(5, 0, 1, b"hello");
        assert_eq!(r.open(5, 0, 1, &sealed).as_deref(), Some(&b"hello"[..]));
        assert!(i.open(5, 0, 1, &sealed).is_none(), "keys are directional");
        assert!(r.open(6, 0, 1, &sealed).is_none());
        assert!(r.open(5, 2, 1, &sealed).is_none());
        assert!(r.open(5, 0, 2, &sealed).is_none());
        let mut tampered = sealed.clone();
        tampered[0] ^= 1;
        assert!(r.open(5, 0, 1, &tampered).is_none());
    }

    #[test]
    fn replay_window_rejects_duplicates_and_tolerates_reordering() {
        let mut w = ReplayWindow::default();
        assert!(w.bits.is_empty());
        assert!(!w.accepts(0));
        for c in [3, 1, 2, 10_000, 5] {
            assert!(w.accepts(c), "{c}");
            w.insert(c);
            assert!(!w.accepts(c), "{c}");
        }
        assert!(w.accepts(4));
        w.insert(10_000 + REPLAY_WINDOW_BITS - 1);
        assert!(!w.accepts(9_999), "fell out of the window");
        assert!(w.accepts(10_001));
        w.insert(1_000_000);
        assert!(w.accepts(1_000_000 - REPLAY_WINDOW_BITS + 1));
        assert!(!w.accepts(1_000_000 - REPLAY_WINDOW_BITS));
    }
}

//! Encryption and authentication of datagrams with a key both ends share.
//!
//! ```text
//! data:      [0x10, 0, 3, 0x04][counter: u64][ciphertext][tag: 16 bytes]
//! handshake: [0x10, 0, 7, 0x05][nonce: 24 bytes][ciphertext][tag: 16 bytes]
//! ```
//!
//! The handshake packets carry the [`HelloPacket`], 16 random bytes ("salt") of
//! the end that sends it and those it got from the other end.  Each direction of
//! a session has a key of its own, derived with HKDF-SHA256 from the shared key
//! and both salts, so a counter that starts at 0 never repeats under one key, and
//! nothing recorded from an earlier session is accepted.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use chacha20poly1305::aead::rand_core::RngCore;
use chacha20poly1305::aead::{Aead, AeadInPlace, KeyInit, OsRng, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Tag, XChaCha20Poly1305};
use hkdf::Hkdf;
use sha2::Sha256;

use crate::wire::HelloPacket;

use super::handshake::{Hello, Salt};

const DATA: [u8; 4] = [0x10, 0, 3, 0x04];
const HELLO: [u8; 4] = [0x10, 0, 7, 0x05];
pub(super) const DATA_HEADER: usize = 12;
const HELLO_HEADER: usize = 28;
const TAG: usize = 16;
/// Bytes that sealing adds to a datagram.
pub(super) const OVERHEAD: usize = DATA_HEADER + TAG;

/// Whether the datagram claims to be the handshake of an end that has a key.
pub(super) fn is_hello(raw: &[u8]) -> bool {
    raw.starts_with(&HELLO)
}

pub(super) fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

pub(super) fn random_salt() -> Salt {
    random()
}

/// What the shared key is used for.
#[derive(Clone)]
pub(super) struct SharedKey {
    derive: Hkdf<Sha256>,
    hello: XChaCha20Poly1305,
}

impl SharedKey {
    pub(super) fn new(key: &[u8; 32]) -> Self {
        let derive = Hkdf::new(None, key);
        let hello = XChaCha20Poly1305::new(&expand(&derive, &[b"delp hello"]).into());
        Self { derive, hello }
    }

    pub(super) fn seal_hello(&self, hello: &Hello) -> Vec<u8> {
        let nonce: [u8; 24] = random();
        let mut msg = hello.packet.serialise();
        msg.extend_from_slice(&hello.salt);
        msg.extend_from_slice(&hello.peer_salt);
        let sealed = self
            .hello
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: &msg,
                    aad: &HELLO,
                },
            )
            .expect("a handshake packet is short");
        [&HELLO[..], &nonce, &sealed].concat()
    }

    /// `None` if it was not made with this key.
    pub(super) fn open_hello(&self, raw: &[u8]) -> Option<crate::Result<Hello>> {
        if !is_hello(raw) {
            return None;
        }
        let nonce: [u8; 24] = raw.get(HELLO.len()..HELLO_HEADER)?.try_into().ok()?;
        let payload = Payload {
            msg: &raw[HELLO_HEADER..],
            aad: &HELLO,
        };
        let plain = self.hello.decrypt(&nonce.into(), payload).ok()?;
        let (salts, _) = plain.get(HelloPacket::SIZE..)?.split_at_checked(32)?;
        Some(HelloPacket::parse(&plain).map(|packet| Hello {
            packet,
            salt: salts[..16].try_into().unwrap(),
            peer_salt: salts[16..].try_into().unwrap(),
        }))
    }

    /// The keys of the session between two ends with these salts.
    pub(super) fn session(&self, ours: &Salt, theirs: &Salt) -> SessionKeys {
        let cipher = |from: &Salt, to: &Salt| {
            ChaCha20Poly1305::new(&expand(&self.derive, &[b"delp data", from, to]).into())
        };
        SessionKeys {
            sealing: cipher(ours, theirs),
            opening: cipher(theirs, ours),
            counter: AtomicU64::new(0),
            seen: Mutex::new(Seen::default()),
            rejected: AtomicU64::new(0),
        }
    }
}

fn expand(derive: &Hkdf<Sha256>, info: &[&[u8]]) -> [u8; 32] {
    let mut key = [0; 32];
    derive
        .expand_multi_info(info, &mut key)
        .expect("32 bytes are not too many");
    key
}

/// Seals and opens the datagrams of one session.  Shared by its two halves.
pub(super) struct SessionKeys {
    sealing: ChaCha20Poly1305,
    opening: ChaCha20Poly1305,
    /// Of the next datagram.
    counter: AtomicU64,
    seen: Mutex<Seen>,
    rejected: AtomicU64,
}

impl SessionKeys {
    pub(super) fn seal(&self, raw: &[u8]) -> Vec<u8> {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut out = Vec::with_capacity(raw.len() + OVERHEAD);
        out.extend_from_slice(&DATA);
        out.extend_from_slice(&counter.to_be_bytes());
        out.extend_from_slice(raw);
        let (header, body) = out.split_at_mut(DATA_HEADER);
        let tag = self
            .sealing
            .encrypt_in_place_detached(&nonce(counter), header, body)
            .expect("a datagram is short");
        out.extend_from_slice(&tag);
        out
    }

    /// Returns what the other end sealed, unless the datagram is forged, damaged
    /// or a repetition.
    pub(super) fn open<'a>(&self, raw: &'a mut [u8]) -> Option<&'a [u8]> {
        let opened = self.try_open(raw);
        if opened.is_none() {
            self.rejected.fetch_add(1, Ordering::Relaxed);
        }
        opened
    }

    fn try_open<'a>(&self, raw: &'a mut [u8]) -> Option<&'a [u8]> {
        if raw.len() < OVERHEAD || !raw.starts_with(&DATA) {
            return None;
        }
        let (header, rest) = raw.split_at_mut(DATA_HEADER);
        let (body, tag) = rest.split_at_mut(rest.len() - TAG);
        let counter = u64::from_be_bytes(header[DATA.len()..].try_into().unwrap());
        self.opening
            .decrypt_in_place_detached(&nonce(counter), header, body, Tag::from_slice(tag))
            .ok()?;
        // Only now is the counter known to be genuine.
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(counter)
            .then_some(body)
    }

    pub(super) fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }
}

fn nonce(counter: u64) -> chacha20poly1305::Nonce {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    nonce.into()
}

/// Which counters have been seen, for the latest ones (as in RFC 6479).
#[derive(Default)]
struct Seen {
    /// A ring of bitmaps, of which `top` is the number of the latest.
    words: [u64; Self::WORDS as usize],
    top: u64,
}

impl Seen {
    /// Datagrams that arrive more than about 2000 late are taken for repeated.
    const WORDS: u64 = 32;

    /// Returns `false` if it was there, or is too old to tell.
    fn insert(&mut self, counter: u64) -> bool {
        let word = counter / 64;
        if word > self.top {
            for w in (self.top + 1..=word).take(Self::WORDS as usize) {
                self.words[(w % Self::WORDS) as usize] = 0;
            }
            self.top = word;
        } else if self.top - word >= Self::WORDS {
            return false;
        }
        let bits = &mut self.words[(word % Self::WORDS) as usize];
        let bit = 1 << (counter % 64);
        let new = *bits & bit == 0;
        *bits |= bit;
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn pair() -> (SessionKeys, SessionKeys) {
        let shared = SharedKey::new(&[7; 32]);
        let (a, b) = (random_salt(), random_salt());
        (shared.session(&a, &b), shared.session(&b, &a))
    }

    #[test]
    fn opens_only_what_the_other_end_sealed() {
        let (a, b) = pair();
        let plain = b"some packet";
        let sealed = a.seal(plain);
        assert_eq!(sealed.len(), plain.len() + OVERHEAD);
        assert!(!sealed.windows(4).any(|w| w == &plain[..4]));

        // Any change, any truncation, one's own, and another session's.
        for i in 0..sealed.len() * 8 {
            let mut bad = sealed.clone();
            bad[i / 8] ^= 1 << (i % 8);
            assert!(b.open(&mut bad).is_none(), "bit {i}");
        }
        for n in 0..sealed.len() {
            assert!(b.open(&mut sealed[..n].to_vec()).is_none(), "{n} bytes");
        }
        assert!(a.open(&mut sealed.clone()).is_none());
        assert!(pair().1.open(&mut sealed.clone()).is_none());

        // None of these attempts spoils the genuine one, which counts once.
        assert_eq!(b.open(&mut sealed.clone()).unwrap(), plain);
        assert!(b.open(&mut sealed.clone()).is_none());
        assert_eq!(b.rejected(), (sealed.len() * 9 + 1) as u64);
    }

    /// Compares with a set of everything seen.
    #[test]
    fn recognises_repetitions_in_any_order() {
        let mut seen = Seen::default();
        let mut all = HashSet::new();
        let (mut rng, mut newest, mut fresh) = (1u64, 0u64, 0);
        for i in 0..200_000 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let r = rng >> 33;
            newest += r % 3;
            if i % 10_000 == 0 {
                newest += r % 10_000;
            }
            let counter = newest.saturating_sub((r >> 8) % 1900);
            let new = seen.insert(counter);
            assert_eq!(new, all.insert(counter), "{counter} of {newest}");
            fresh += u64::from(new);
        }
        assert!(fresh > 100_000);
        assert!(!seen.insert(newest - 2100));
        assert!(seen.insert(u64::MAX));
        assert!(!seen.insert(u64::MAX));
        assert!(!seen.insert(newest + 1));
    }

    #[test]
    fn hello_needs_the_same_key() {
        let key = SharedKey::new(&[7; 32]);
        let hello = Hello {
            packet: HelloPacket {
                nonce: 1,
                peer_nonce: 2,
                symbol_size: 100,
                window: 10,
                field: crate::Field::Gf2_8,
                confirmed: false,
            },
            salt: random_salt(),
            peer_salt: random_salt(),
        };
        let raw = key.seal_hello(&hello);
        assert_eq!(key.open_hello(&raw).unwrap().unwrap(), hello);
        assert!(SharedKey::new(&[8; 32]).open_hello(&raw).is_none());
        for i in 0..raw.len() {
            assert!(key.open_hello(&raw[..i]).is_none(), "{i} bytes");
            let mut bad = raw.clone();
            bad[i] ^= 1;
            assert!(key.open_hello(&bad).is_none(), "byte {i}");
        }
    }
}

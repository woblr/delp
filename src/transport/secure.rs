//! Encryption and authentication of datagrams with a key both ends share.
//!
//! ```text
//! data:      [0x10, 0, 3, 0x04][counter: u64][ciphertext][tag: 16 bytes]
//! handshake: [0x10, 0, 7, 0x05][nonce: 24 bytes][ciphertext][tag: 16 bytes]
//! ```
//!
//! The handshake packets carry the [`HelloPacket`], a fresh X25519 public key of
//! the end that sends it and the one it got from the other end.  They are sealed
//! with the shared key, which is what authenticates the public keys.
//!
//! Each direction of a session has a key of its own, derived with HKDF-SHA256 from
//! the shared key, the X25519 secret and both public keys.  So a counter that
//! starts at 0 never repeats under one key, nothing recorded from an earlier
//! session is accepted, and the shared key alone does not decrypt a recording: that
//! takes an [`Ephemeral`], which is gone once the handshake is over.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use chacha20poly1305::aead::rand_core::RngCore;
use chacha20poly1305::aead::{Aead, AeadInPlace, KeyInit, OsRng, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Tag, XChaCha20Poly1305};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::ReusableSecret;

use crate::wire::HelloPacket;

use super::handshake::{Hello, PublicKey};

const DATA: [u8; 4] = [0x10, 0, 3, 0x04];
const HELLO: [u8; 4] = [0x10, 0, 7, 0x05];
const DATA_HEADER: usize = 12;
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

/// Our secret of one handshake.  Overwritten when dropped.
pub(super) struct Ephemeral(ReusableSecret);

impl Ephemeral {
    pub(super) fn new() -> Self {
        Self(ReusableSecret::random())
    }

    pub(super) fn public(&self) -> PublicKey {
        x25519_dalek::PublicKey::from(&self.0).to_bytes()
    }
}

/// What the shared key is used for.
#[derive(Clone)]
pub(super) struct SharedKey {
    /// Goes into the keys of each session.
    data: [u8; 32],
    hello: XChaCha20Poly1305,
}

impl SharedKey {
    pub(super) fn new(key: &[u8; 32]) -> Self {
        let derive = Hkdf::new(None, key);
        // Another name than in the version without X25519, whose handshake packets
        // look the same from outside.
        let hello = expand(&derive, &[b"delp hello x25519"]);
        Self {
            data: expand(&derive, &[b"delp data x25519"]),
            hello: XChaCha20Poly1305::new(&hello.into()),
        }
    }

    pub(super) fn seal_hello(&self, hello: &Hello) -> Vec<u8> {
        let nonce: [u8; 24] = random();
        let mut msg = hello.packet.serialise();
        msg.extend_from_slice(&hello.key);
        msg.extend_from_slice(&hello.peer_key);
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
        let (keys, _) = plain.get(HelloPacket::SIZE..)?.split_at_checked(64)?;
        Some(HelloPacket::parse(&plain).map(|packet| Hello {
            packet,
            key: keys[..32].try_into().unwrap(),
            peer_key: keys[32..].try_into().unwrap(),
        }))
    }

    /// The keys of the session with the end that has this public key.  `None` if
    /// that is one of the few for which everybody knows the X25519 secret.
    pub(super) fn session(&self, ours: &Ephemeral, theirs: &PublicKey) -> Option<SessionKeys> {
        let secret = ours.0.diffie_hellman(&(*theirs).into());
        if !secret.was_contributory() {
            return None;
        }
        let derive = Hkdf::new(Some(&self.data), secret.as_bytes());
        let cipher = |from: &PublicKey, to: &PublicKey| {
            ChaCha20Poly1305::new(&expand(&derive, &[b"delp data", from, to]).into())
        };
        let ours = ours.public();
        Some(SessionKeys {
            sealing: cipher(&ours, theirs),
            opening: cipher(theirs, &ours),
            counter: AtomicU64::new(0),
            seen: Mutex::new(Seen::default()),
            rejected: AtomicU64::new(0),
        })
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

    /// Returns what the other end sealed and its counter, unless the datagram is
    /// forged, damaged or a repetition.
    pub(super) fn open<'a>(&self, raw: &'a mut [u8]) -> Option<(&'a [u8], u64)> {
        let opened = self.try_open(raw);
        if opened.is_none() {
            self.rejected.fetch_add(1, Ordering::Relaxed);
        }
        opened
    }

    /// Like [`Self::open`], but failure does not count as a rejected datagram.
    pub(super) fn try_open<'a>(&self, raw: &'a mut [u8]) -> Option<(&'a [u8], u64)> {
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
            .then_some((&*body, counter))
    }

    /// How far the counter of a datagram is from the latest one seen here, `None`
    /// if it is out of reach.  Tells at little cost which session a datagram may
    /// belong to, but anybody can write any counter.
    pub(super) fn distance(&self, raw: &[u8]) -> Option<u64> {
        /// More than are lost while a peer moves to another network.
        const MAX_AHEAD: u64 = 1 << 17;
        let counter = raw.strip_prefix(&DATA)?.first_chunk()?;
        let counter = u64::from_be_bytes(*counter);
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let latest = seen.top * 64;
        let most = if counter >= latest {
            MAX_AHEAD
        } else {
            Seen::WORDS * 64
        };
        Some(counter.abs_diff(latest)).filter(|&d| d <= most)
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
        let (a, b) = (Ephemeral::new(), Ephemeral::new());
        (
            shared.session(&a, &b.public()).unwrap(),
            shared.session(&b, &a.public()).unwrap(),
        )
    }

    /// Neither the shared key with all that was sent, nor the X25519 secrets are
    /// enough to read a session.
    #[test]
    fn keys_depend_on_both_secrets() {
        let shared = SharedKey::new(&[7; 32]);
        let (a, b) = (Ephemeral::new(), Ephemeral::new());
        let sealed = shared.session(&a, &b.public()).unwrap().seal(b"packet");
        let opens = |mut keys: SessionKeys| {
            // The public keys are known, so only the secrets may matter.
            let forwards = keys.open(&mut sealed.clone()).is_some();
            std::mem::swap(&mut keys.sealing, &mut keys.opening);
            forwards || keys.open(&mut sealed.clone()).is_some()
        };
        assert!(opens(shared.session(&b, &a.public()).unwrap()));

        let other = SharedKey::new(&[8; 32]);
        assert!(!opens(other.session(&b, &a.public()).unwrap()));

        // As `session` would do it with a guess for the X25519 secret.
        let with_secret = |secret: &[u8; 32]| {
            let derive = Hkdf::new(Some(&shared.data), secret);
            let info: [&[u8]; 3] = [b"delp data", &a.public(), &b.public()];
            let mut keys = pair().0;
            keys.opening = ChaCha20Poly1305::new(&expand(&derive, &info).into());
            keys
        };
        let secret = a.0.diffie_hellman(&b.public().into()).to_bytes();
        assert!(opens(with_secret(&secret)));
        for guess in [[0; 32], [7; 32], shared.data, a.public(), b.public()] {
            assert!(!opens(with_secret(&guess)));
        }
    }

    #[test]
    fn refuses_public_keys_that_give_no_secret() {
        let shared = SharedKey::new(&[7; 32]);
        let mut one = [0; 32];
        one[0] = 1;
        for bad in [[0; 32], one] {
            assert!(shared.session(&Ephemeral::new(), &bad).is_none());
        }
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
        assert_eq!(b.open(&mut sealed.clone()).unwrap(), (&plain[..], 0));
        assert!(b.open(&mut sealed.clone()).is_none());
        assert_eq!(b.rejected(), (sealed.len() * 9 + 1) as u64);
    }

    #[test]
    fn distance_tells_sessions_apart() {
        let (a, b) = pair();
        for _ in 0..100_000 {
            a.counter.fetch_add(1, Ordering::Relaxed);
        }
        let early = a.seal(b"early");
        assert!(b.distance(&early).unwrap() >= 100_000);
        b.open(&mut early.clone()).unwrap();
        assert!(b.distance(&a.seal(b"next")).unwrap() < 100);
        // A session that has only just begun, and one far ahead.
        assert_eq!(b.distance(&pair().0.seal(b"other")), None);
        a.counter.fetch_add(1 << 20, Ordering::Relaxed);
        assert_eq!(b.distance(&a.seal(b"far")), None);
        for bad in [&b""[..], &DATA, &HELLO, &early[..11]] {
            assert_eq!(b.distance(bad), None);
        }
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
                takes_trimmed: true,
                takes_shared: true,
                takes_links: true,
            },
            key: random(),
            peer_key: random(),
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

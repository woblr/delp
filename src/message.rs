//! Messages of any length on top of symbols of a fixed size.
//!
//! [`split`] turns a message into symbols and a [`Reassembler`] puts them
//! together again.  Every symbol starts with two bytes:
//!
//! ```text
//! [first: 1 bit][last: 1 bit][length: 14 bits][data][zeros up to symbol_size]
//! ```
//!
//! A message starts in a symbol of its own.  So if symbols are lost for good,
//! only the messages they belong to are lost with them.
//!
//! `FecSender::send_message` and `FecReceiver::recv_message` use this by
//! themselves.

use alloc::vec::Vec;

use bytes::Bytes;

use crate::error::{DelpError, Result};
use crate::policy::SourceSymbolId;

/// Bytes at the start of each symbol that are not part of the message.
pub const OVERHEAD: usize = 2;
/// Largest symbol size that can carry messages.
pub const MAX_SYMBOL_SIZE: usize = OVERHEAD + LENGTH as usize;

const FIRST: u16 = 1 << 15;
const LAST: u16 = 1 << 14;
const LENGTH: u16 = LAST - 1;

/// Split a message into symbols of `symbol_size` bytes, at least one.
///
/// Fails if `symbol_size` leaves no room for data or is larger than
/// [`MAX_SYMBOL_SIZE`].
pub fn split(message: &[u8], symbol_size: usize) -> Result<impl Iterator<Item = Bytes> + '_> {
    if symbol_size <= OVERHEAD || symbol_size > MAX_SYMBOL_SIZE {
        return Err(DelpError::InvalidSymbolSize(symbol_size));
    }
    let room = symbol_size - OVERHEAD;
    let count = message.len().div_ceil(room).max(1);
    Ok((0..count).map(move |i| {
        let start = i * room;
        let data = &message[start..message.len().min(start + room)];
        let mut head = data.len() as u16;
        if i == 0 {
            head |= FIRST;
        }
        if i + 1 == count {
            head |= LAST;
        }
        let mut symbol = Vec::with_capacity(symbol_size);
        symbol.extend_from_slice(&head.to_be_bytes());
        symbol.extend_from_slice(data);
        symbol.resize(symbol_size, 0);
        Bytes::from(symbol)
    }))
}

/// Puts messages together from the symbols a decoder delivers.
#[derive(Debug)]
pub struct Reassembler {
    /// The message under way, and the ID of the next symbol it needs.
    partial: Option<(Vec<u8>, SourceSymbolId)>,
    max_len: usize,
    dropped: u64,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_LEN)
    }
}

impl Reassembler {
    pub const DEFAULT_MAX_LEN: usize = 16 << 20;

    /// Messages longer than `max_len` bytes are dropped, so that the other end
    /// cannot make this one use up its memory.
    pub fn new(max_len: usize) -> Self {
        Self {
            partial: None,
            max_len,
            dropped: 0,
        }
    }

    /// Take the next symbol, in the order in which the decoder delivers them.
    /// Returns the message if it completes one.
    pub fn push(&mut self, id: SourceSymbolId, symbol: &Bytes) -> Option<Bytes> {
        let partial = self.partial.take();
        let head = match symbol.get(..OVERHEAD) {
            Some(head) => u16::from_be_bytes([head[0], head[1]]),
            None => 0,
        };
        let len = usize::from(head & LENGTH);
        let Some(data) = symbol.get(OVERHEAD..OVERHEAD + len) else {
            // Not from `split`.
            self.dropped += u64::from(partial.is_some());
            return None;
        };

        let mut message = if head & FIRST != 0 {
            self.dropped += u64::from(partial.is_some());
            Vec::new()
        } else {
            match partial {
                Some((message, next)) if next == id => message,
                // The rest of a message whose start or middle is lost.  If the
                // start was, there is no telling how many are.
                Some(_) => {
                    self.dropped += 1;
                    return None;
                }
                None => return None,
            }
        };
        if message.len() + len > self.max_len {
            self.dropped += 1;
            return None;
        }
        if head & LAST != 0 && message.is_empty() {
            return Some(symbol.slice(OVERHEAD..OVERHEAD + len));
        }
        message.extend_from_slice(data);
        if head & LAST != 0 {
            return Some(message.into());
        }
        self.partial = Some((message, id.wrapping_add(1)));
        None
    }

    /// Messages of which a part arrived that had to be dropped, because the rest
    /// was lost or they were too long.  Those lost entirely are not included.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn message(len: usize, seed: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 + seed) as u8).collect()
    }

    #[test]
    fn round_trip_of_all_lengths() {
        for symbol_size in [3, 4, 10, 100] {
            let mut r = Reassembler::default();
            let mut id = 0;
            for len in 0..220 {
                let sent = message(len, len);
                let symbols: Vec<_> = split(&sent, symbol_size).unwrap().collect();
                assert_eq!(symbols.len(), len.div_ceil(symbol_size - 2).max(1));
                for (i, symbol) in symbols.iter().enumerate() {
                    assert_eq!(symbol.len(), symbol_size);
                    let got = r.push(id, symbol);
                    id += 1;
                    assert_eq!(got.is_some(), i + 1 == symbols.len());
                    if let Some(got) = got {
                        assert_eq!(got, sent);
                    }
                }
            }
            assert_eq!(r.dropped(), 0);
        }
    }

    #[test]
    fn largest_symbol() {
        let sent = message(3 * MAX_SYMBOL_SIZE, 0);
        let mut r = Reassembler::default();
        let mut got = None;
        for (id, symbol) in split(&sent, MAX_SYMBOL_SIZE).unwrap().enumerate() {
            got = r.push(id as u32, &symbol);
        }
        assert_eq!(got.unwrap(), sent);
        for bad in [0, 1, 2, MAX_SYMBOL_SIZE + 1] {
            assert!(split(&sent, bad).is_err(), "{bad}");
        }
    }

    /// Whatever symbols are lost, exactly the messages that need them are.
    #[test]
    fn a_lost_symbol_costs_only_its_message() {
        let messages: Vec<_> = [25, 3, 0, 40, 10].map(|n| message(n, n)).to_vec();
        let mut symbols = Vec::new();
        for (i, m) in messages.iter().enumerate() {
            symbols.extend(split(m, 12).unwrap().map(|s| (i, s)));
        }
        assert_eq!(symbols.len(), 10);
        for lost in 0..1u32 << symbols.len() {
            let mut r = Reassembler::default();
            let mut got = Vec::new();
            let mut intact = vec![true; messages.len()];
            for (id, (i, symbol)) in symbols.iter().enumerate() {
                if lost >> id & 1 == 1 {
                    intact[*i] = false;
                } else {
                    got.extend(r.push(id as u32, symbol));
                }
            }
            let expected = messages.iter().zip(&intact).filter(|(_, &ok)| ok);
            assert!(got.iter().eq(expected.map(|(m, _)| m)), "{lost:b}");
        }
    }

    #[test]
    fn drops_what_is_too_long_and_goes_on() {
        let mut r = Reassembler::new(20);
        let mut id = 0;
        let mut push = |r: &mut Reassembler, m: &[u8]| {
            let mut got = None;
            for symbol in split(m, 12).unwrap() {
                got = r.push(id, &symbol);
                id += 1;
            }
            got
        };
        assert!(push(&mut r, &message(20, 0)).is_some());
        assert!(push(&mut r, &message(45, 0)).is_none());
        assert_eq!(r.dropped(), 1);
        assert!(push(&mut r, &message(5, 0)).is_some());
    }

    #[test]
    fn survives_symbols_that_are_not_messages() {
        let mut r = Reassembler::default();
        for (id, raw) in [&[][..], &[0xff], &[0xff, 0xff, 1], &[0x00, 0x01, 5]]
            .into_iter()
            .enumerate()
        {
            assert_eq!(r.push(id as u32, &Bytes::copy_from_slice(raw)), None);
        }
        let symbol = split(b"hi", 8).unwrap().next().unwrap();
        assert_eq!(r.push(4, &symbol).unwrap(), &b"hi"[..]);
    }
}

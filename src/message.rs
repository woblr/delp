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
//! [`split_all`] lets short messages that are sent at the same time share a
//! symbol instead.  Behind a message that is complete in its symbol, others may
//! follow, each with two such bytes and complete, too:
//!
//! ```text
//! [1][1][length][data][1][1][length][data]...[zeros up to symbol_size]
//! ```
//!
//! Versions that predate this only see the first of them.
//!
//! `FecSender::send_message`, `FecSender::send_messages` and
//! `FecReceiver::recv_message` use this by themselves.

use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};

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
    check(symbol_size)?;
    Ok(symbols(message, symbol_size))
}

/// Turn several messages into symbols of `symbol_size` bytes, in order.  As many
/// as fit into one symbol share it; those that are longer are [`split`].
///
/// If a symbol is lost for good, all messages in it are.
pub fn split_all<M: AsRef<[u8]>>(
    messages: &[M],
    symbol_size: usize,
) -> Result<impl Iterator<Item = Bytes> + '_> {
    check(symbol_size)?;
    let mut rest = messages;
    let groups = core::iter::from_fn(move || {
        let mut len = 0;
        let fitting = rest.iter().take_while(|message| {
            len += OVERHEAD + message.as_ref().len();
            len <= symbol_size
        });
        let count = fitting.count().max(1).min(rest.len());
        let (group, others) = rest.split_at(count);
        rest = others;
        (!group.is_empty()).then_some(group)
    });
    Ok(groups.flat_map(move |group| {
        // Either several in one symbol or one in any number of them.
        let (alone, shared) = match group {
            [message] => (Some(symbols(message.as_ref(), symbol_size)), None),
            _ => (None, Some(share(group, symbol_size))),
        };
        alone.into_iter().flatten().chain(shared)
    }))
}

fn check(symbol_size: usize) -> Result<()> {
    if symbol_size <= OVERHEAD || symbol_size > MAX_SYMBOL_SIZE {
        return Err(DelpError::InvalidSymbolSize(symbol_size));
    }
    Ok(())
}

/// One symbol with all of `messages`, which have to fit.
fn share<M: AsRef<[u8]>>(messages: &[M], symbol_size: usize) -> Bytes {
    let mut symbol = Vec::with_capacity(symbol_size);
    for message in messages {
        let message = message.as_ref();
        let head = FIRST | LAST | message.len() as u16;
        symbol.extend_from_slice(&head.to_be_bytes());
        symbol.extend_from_slice(message);
    }
    symbol.resize(symbol_size, 0);
    symbol.into()
}

fn symbols(message: &[u8], symbol_size: usize) -> impl Iterator<Item = Bytes> + '_ {
    let room = symbol_size - OVERHEAD;
    let count = message.len().div_ceil(room).max(1);
    (0..count).map(move |i| {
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
    })
}

fn head(symbol: &[u8]) -> u16 {
    match symbol.get(..OVERHEAD) {
        Some(head) => u16::from_be_bytes([head[0], head[1]]),
        None => 0,
    }
}

/// The first symbol with `flag` in `symbols`, whose IDs start at `id`.  `None` if
/// one before it is missing (they differ by `step`, modulo 2³²) or was used
/// already.
fn run_end<'a>(
    symbols: impl Iterator<Item = (&'a SourceSymbolId, &'a Option<Bytes>)>,
    mut id: SourceSymbolId,
    step: u32,
    flag: u16,
) -> Option<SourceSymbolId> {
    for (&key, symbol) in symbols {
        let symbol = symbol.as_ref().filter(|_| key == id)?;
        if head(symbol) & flag != 0 {
            return Some(id);
        }
        id = id.wrapping_add(step);
    }
    None
}

/// Puts messages together from the symbols a decoder delivers.
#[derive(Debug)]
pub struct Reassembler {
    /// The message under way, and the ID of the next symbol it needs.
    partial: Option<(Vec<u8>, SourceSymbolId)>,
    /// Complete ones that shared a symbol with one that was returned.
    others: VecDeque<Bytes>,
    max_len: usize,
    dropped: u64,
    /// Only if symbols come in any order.
    ahead: Option<Ahead>,
}

/// Symbols that arrived before an earlier one.
#[derive(Debug, Default)]
struct Ahead {
    /// The first symbol that is still missing.
    next: SourceSymbolId,
    /// Later ones.  `None` if the message they belong to is complete.
    symbols: BTreeMap<SourceSymbolId, Option<Bytes>>,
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
            others: VecDeque::new(),
            max_len,
            dropped: 0,
            ahead: None,
        }
    }

    /// For a decoder with
    /// [`unordered`](crate::config::DecoderConfigBuilder::unordered) delivery:
    /// return each message as soon as all of its symbols are there, whatever is
    /// missing before it.
    ///
    /// Call [`Self::settle`] too, or symbols that are lost for good make this
    /// keep all that follow.
    pub fn unordered(max_len: usize) -> Self {
        Self {
            ahead: Some(Ahead::default()),
            ..Self::new(max_len)
        }
    }

    /// Take the next symbol, in the order in which the decoder delivers them.
    /// Returns the message if it completes one.  If that shared the symbol with
    /// others, [`Self::pop`] returns those: call it until there are none left.
    pub fn push(&mut self, id: SourceSymbolId, symbol: &Bytes) -> Option<Bytes> {
        let Some(ahead) = &mut self.ahead else {
            return self.append(id, symbol);
        };
        if id < ahead.next {
            return None;
        }
        ahead.symbols.entry(id).or_insert(Some(symbol.clone()));
        let early = self.complete_ahead(id);
        // At most one of them is a message: it has to contain this symbol.
        let in_order = self.advance();
        early.or(in_order)
    }

    /// The next message that came in the same symbol as the one that
    /// [`Self::push`] returned.
    pub fn pop(&mut self) -> Option<Bytes> {
        self.others.pop_front()
    }

    /// With [`Self::unordered`]: no symbol before `next` will come any more.
    /// Give up on the messages that need one.
    ///
    /// `next` is the decoder's
    /// [`next_delivery_id`](crate::codec::Decoder::next_delivery_id), once
    /// everything it has delivered was passed to [`Self::push`].
    pub fn settle(&mut self, next: SourceSymbolId) {
        while let Some(ahead) = self.ahead.as_mut().filter(|ahead| ahead.next < next) {
            let first = ahead.symbols.first_key_value();
            ahead.next = first.map_or(next, |(&id, _)| id.min(next));
            // The rest of it is lost.
            self.dropped += u64::from(self.partial.take().is_some());
            // Whatever is complete has been returned already.
            self.advance();
        }
    }

    /// Return the message that symbol `id` belongs to, if all of it is there and
    /// no symbol before it is needed.
    fn complete_ahead(&mut self, id: SourceSymbolId) -> Option<Bytes> {
        let symbols = &mut self.ahead.as_mut()?.symbols;
        // Forwards first: new symbols mostly arrive in order, so for all but the
        // last of a message this ends at once.
        let last = run_end(symbols.range(id..), id, 1, LAST)?;
        let first = run_end(symbols.range(..=id).rev(), id, u32::MAX, FIRST)?;

        let mut message = Self::new(self.max_len);
        let mut complete = None;
        for (&id, symbol) in symbols.range_mut(first..=last) {
            complete = message.append(id, &symbol.take()?);
        }
        self.dropped += message.dropped;
        self.others.append(&mut message.others);
        complete
    }

    /// Process the symbols up to the first missing one in order.
    fn advance(&mut self) -> Option<Bytes> {
        let mut message = None;
        while let Some(ahead) = &mut self.ahead {
            let Some(entry) = ahead.symbols.first_entry() else {
                break;
            };
            let id = *entry.key();
            if id != ahead.next {
                break;
            }
            let symbol = entry.remove();
            ahead.next = id.saturating_add(1);
            if let Some(symbol) = symbol {
                message = message.or(self.append(id, &symbol));
            }
        }
        message
    }

    /// Take the next symbol in order.
    fn append(&mut self, id: SourceSymbolId, symbol: &Bytes) -> Option<Bytes> {
        let partial = self.partial.take();
        let head = head(symbol);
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
        if head & FIRST != 0 && head & LAST != 0 {
            return self.complete_in(symbol);
        }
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

    /// Take the messages from a symbol that contains nothing else.  Returns the
    /// first.
    fn complete_in(&mut self, symbol: &Bytes) -> Option<Bytes> {
        let mut first = None;
        let mut rest = symbol.clone();
        while head(&rest) & (FIRST | LAST) == FIRST | LAST {
            let end = OVERHEAD + usize::from(head(&rest) & LENGTH);
            if end > rest.len() {
                break;
            }
            let message = rest.split_to(end).slice(OVERHEAD..);
            if message.len() > self.max_len {
                self.dropped += 1;
            } else if first.is_none() {
                first = Some(message);
            } else {
                self.others.push_back(message);
            }
        }
        first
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

    /// All sequences of a few lengths: in order, together where they fit, and in
    /// no more symbols than necessary for that.
    #[test]
    fn short_messages_share_symbols() {
        const LENGTHS: [usize; 6] = [0, 1, 4, 8, 10, 25];
        for n in 0..6usize.pow(5) {
            let sent: Vec<_> = (0..5)
                .map(|i| message(LENGTHS[n / 6usize.pow(i) % 6], i as usize))
                .collect();
            let (mut expected, mut left) = (0, 0);
            for m in &sent {
                if m.len() + 2 > left {
                    expected += m.len().div_ceil(10).max(1);
                    // What is behind the end of a long one stays empty.
                    left = 12usize.saturating_sub(m.len() + 2);
                } else {
                    left -= m.len() + 2;
                }
            }
            for mut r in [Reassembler::default(), Reassembler::unordered(100)] {
                let mut got = Vec::new();
                let mut count = 0;
                for (id, symbol) in split_all(&sent, 12).unwrap().enumerate() {
                    assert_eq!(symbol.len(), 12);
                    got.extend(r.push(id as u32, &symbol));
                    got.extend(core::iter::from_fn(|| r.pop()));
                    count += 1;
                }
                assert_eq!(
                    (&got, count),
                    (&sent.iter().map(|m| m.clone().into()).collect(), expected)
                );
            }
        }
        assert!(split_all(&[b"a"], 2).is_err());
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

    /// Every order in which a few symbols can arrive, and every subset of them
    /// lost: each intact message is returned once, by its last symbol, and
    /// nothing is kept.
    #[test]
    fn unordered_messages_come_as_soon_as_they_are_complete() {
        let messages: Vec<_> = [25, 0, 14].map(|n| message(n, n)).to_vec();
        let mut symbols = Vec::new();
        for (i, m) in messages.iter().enumerate() {
            symbols.extend(split(m, 12).unwrap().map(|s| (i, s)));
        }
        let n = symbols.len();
        assert_eq!(n, 6);
        let mut order: Vec<usize> = (0..n).collect();
        // Heap's algorithm.
        let mut counters = vec![0; n];
        let mut k = 0;
        loop {
            for arriving in 0..=n {
                let mut missing: Vec<_> = (0..messages.len())
                    .map(|i| symbols.iter().filter(|s| s.0 == i).count())
                    .collect();
                let mut r = Reassembler::unordered(100);
                for &id in &order[..arriving] {
                    let (i, symbol) = &symbols[id];
                    missing[*i] -= 1;
                    let expected = (missing[*i] == 0).then(|| &messages[*i][..]);
                    assert_eq!(r.push(id as u32, symbol).as_deref(), expected, "{order:?}");
                    // A repeated one is ignored.
                    assert_eq!(r.push(id as u32, symbol), None, "{order:?}");
                }
                r.settle(n as u32);
                assert!(r.ahead.as_ref().unwrap().symbols.is_empty());
                // What follows is not affected.
                let next = split(b"next", 12).unwrap().next().unwrap();
                assert_eq!(r.push(n as u32, &next).unwrap(), &b"next"[..]);
                assert!(r.partial.is_none());
            }
            while k < n && counters[k] >= k {
                counters[k] = 0;
                k += 1;
            }
            if k == n {
                break;
            }
            order.swap(if k % 2 == 0 { 0 } else { counters[k] }, k);
            counters[k] += 1;
            k = 0;
        }
    }

    #[test]
    fn unordered_messages_that_are_too_long_are_dropped() {
        let long = split(&message(45, 0), 12).unwrap().collect::<Vec<_>>();
        assert_eq!(long.len(), 5);
        let short = split(b"hi", 12).unwrap().next().unwrap();
        for first in 0..5 {
            let mut r = Reassembler::unordered(20);
            for i in (first..5).chain(0..first) {
                assert_eq!(r.push(i as u32, &long[i]), None);
            }
            assert_eq!(r.dropped(), 1, "{first}");
            assert_eq!(r.push(5, &short).unwrap(), &b"hi"[..]);
        }
    }

    /// Whatever the symbols contain, nothing below the first missing one stays.
    #[test]
    fn unordered_survives_symbols_that_are_not_messages() {
        let mut rng = 1u64;
        let mut next = || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            (rng >> 33) as u32
        };
        for _ in 0..2000 {
            let mut r = Reassembler::unordered(30);
            for _ in 0..40 {
                let id = next() % 32;
                let len = next() % 12;
                let head = (next() as u16 & (FIRST | LAST)) | len as u16;
                let mut symbol = head.to_be_bytes().to_vec();
                symbol.resize(next() as usize % 12, 7);
                if let Some(message) = r.push(id, &symbol.into()) {
                    assert!(message.len() <= 30);
                }
            }
            r.settle(32);
            assert!(r.ahead.as_ref().unwrap().symbols.is_empty());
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

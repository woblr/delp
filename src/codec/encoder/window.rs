use alloc::{borrow::Cow, collections::VecDeque, vec::Vec};

use crate::policy::SourceSymbolId;
use bytes::Bytes;

/// One entry in the encoding window.
#[derive(Debug, Clone)]
pub struct WindowSymbol {
    pub id: SourceSymbolId,
    pub data: Bytes,
    /// Length without the zeros at the end.
    pub(crate) used: usize,
}

/// Length of `data` without the zeros at its end.
pub(crate) fn used_len(data: &[u8]) -> usize {
    let blocks = data.rchunks_exact(16);
    let zeros = blocks.take_while(|block| **block == [0; 16]).count() * 16;
    let rest = &data[..data.len() - zeros];
    rest.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1)
}

/// Elastic sliding window of source symbols held by the encoder.
///
/// Internally a `VecDeque` for O(1) front/back operations.
/// The window tracks whether it is *contiguous* so the encoder can select
/// the bandwidth-optimal `IdStorageFormat::None` wire encoding.
#[derive(Debug)]
pub struct EncodingWindow {
    symbols: VecDeque<WindowSymbol>,
    capacity: usize,
    /// ID that will be assigned to the next submitted symbol.
    pub(crate) next_id: SourceSymbolId,
    /// True when all IDs in the window form a contiguous range.
    pub(crate) is_contiguous: bool,
}

impl EncodingWindow {
    pub fn new(capacity: usize) -> Self {
        Self {
            symbols: VecDeque::with_capacity(capacity.min(256)),
            capacity,
            next_id: 0,
            is_contiguous: true,
        }
    }

    // ── Accessors ────────────────────────────────────────────────────────

    pub fn len(&self) -> usize {
        self.symbols.len()
    }
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }
    pub fn is_full(&self) -> bool {
        self.symbols.len() >= self.capacity
    }

    pub fn first_id(&self) -> Option<SourceSymbolId> {
        self.symbols.front().map(|s| s.id)
    }

    pub fn last_id(&self) -> Option<SourceSymbolId> {
        self.symbols.back().map(|s| s.id)
    }

    /// Return a slice of all (id, data) pairs — used for coded-packet generation.
    pub fn symbols(&self) -> &VecDeque<WindowSymbol> {
        &self.symbols
    }

    /// Return a sorted `Vec` of all current source IDs — used by policy callbacks.
    pub fn id_slice(&self) -> Vec<SourceSymbolId> {
        self.symbols.iter().map(|s| s.id).collect()
    }

    // ── Mutation ─────────────────────────────────────────────────────────

    /// Push a new symbol and return its assigned ID.
    ///
    /// Panics if the window is full (caller must check `is_full()` first).
    pub fn push(&mut self, data: Bytes) -> SourceSymbolId {
        debug_assert!(!self.is_full());
        let id = self.next_id;
        // Check if we would break contiguity (only possible on wrapping, unlikely
        // in practice but we track it for correctness).
        if let Some(last) = self.last_id() {
            if id != last.wrapping_add(1) {
                self.is_contiguous = false;
            }
        }
        let used = used_len(&data);
        self.symbols.push_back(WindowSymbol { id, data, used });
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    /// Evict the oldest symbol from the front of the window.
    pub fn evict_oldest(&mut self) {
        self.symbols.pop_front();
        // After eviction the window is contiguous again iff it was before
        // (we only ever push to the back, evict from the front).
    }

    /// Remove specific source IDs from the window (mid-window removal for SACK).
    ///
    /// After removal the window may no longer be contiguous.
    pub fn remove_ids(&mut self, ids: &[SourceSymbolId]) {
        if ids.is_empty() {
            return;
        }

        let mut ids = Cow::Borrowed(ids);
        if !ids.is_sorted() {
            ids.to_mut().sort_unstable();
        }
        // Both are in ascending order.
        let mut ids = ids.iter().copied().peekable();
        self.symbols.retain(|symbol| {
            while ids.next_if(|&id| id < symbol.id).is_some() {}
            ids.peek() != Some(&symbol.id)
        });
        self.is_contiguous = match (self.first_id(), self.last_id()) {
            (Some(first), Some(last)) => (last - first) as usize + 1 == self.len(),
            _ => true,
        };
    }

    /// The symbols with this ID or a higher one, in ascending order.
    pub(crate) fn iter_from(&self, id: SourceSymbolId) -> impl Iterator<Item = &WindowSymbol> {
        self.symbols
            .range(self.symbols.partition_point(|s| s.id < id)..)
    }

    /// Return the payload for a specific source ID, if it is still in the window.
    ///
    /// O(1) if the window is contiguous (index by offset from front ID);
    /// binary search otherwise (IDs are always ascending).
    pub fn get(&self, id: SourceSymbolId) -> Option<&Bytes> {
        if self.is_empty() {
            return None;
        }

        if self.is_contiguous {
            let front = self.symbols.front().unwrap().id;
            if id < front {
                return None;
            }
            let idx = (id - front) as usize;
            self.symbols.get(idx).map(|s| &s.data)
        } else {
            let idx = self.symbols.binary_search_by_key(&id, |s| s.id).ok()?;
            Some(&self.symbols[idx].data)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_bytes(v: u8) -> Bytes {
        Bytes::from(vec![v; 8])
    }

    #[test]
    fn push_and_get() {
        let mut w = EncodingWindow::new(8);
        let id0 = w.push(make_bytes(0));
        let id1 = w.push(make_bytes(1));
        assert_eq!(id0, 0);
        assert_eq!(id1, 1);
        assert_eq!(w.get(0).unwrap()[0], 0);
        assert_eq!(w.get(1).unwrap()[0], 1);
    }

    #[test]
    fn contiguous_flag_cleared_on_mid_removal() {
        let mut w = EncodingWindow::new(8);
        for i in 0..6u8 {
            w.push(make_bytes(i));
        }
        assert!(w.is_contiguous);
        w.remove_ids(&[2, 4]);
        assert!(!w.is_contiguous);
    }

    #[test]
    fn removes_ids_in_any_order() {
        let mut w = EncodingWindow::new(8);
        for i in 0..8u8 {
            w.push(make_bytes(i));
        }
        w.remove_ids(&[6, 99, 1, 0, 6, 3]);
        assert_eq!(w.id_slice(), [2, 4, 5, 7]);
        assert!(!w.is_contiguous);
        w.remove_ids(&[0, 2, 7]);
        assert_eq!(w.id_slice(), [4, 5]);
        assert!(w.is_contiguous);
        w.remove_ids(&[4, 5]);
        assert!(w.is_empty() && w.is_contiguous);
    }

    #[test]
    fn evict_oldest_maintains_contiguity() {
        let mut w = EncodingWindow::new(4);
        for i in 0..4u8 {
            w.push(make_bytes(i));
        }
        w.evict_oldest();
        assert!(w.is_contiguous);
        assert_eq!(w.first_id(), Some(1));
    }

    #[test]
    fn iter_from_skips_older_symbols_and_gaps() {
        let mut w = EncodingWindow::new(8);
        for i in 0..8u8 {
            w.push(make_bytes(i));
        }
        w.remove_ids(&[0, 3, 5]);
        let ids = |from| w.iter_from(from).map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(0), [1, 2, 4, 6, 7]);
        assert_eq!(ids(3), [4, 6, 7]);
        assert_eq!(ids(4), [4, 6, 7]);
        assert!(ids(8).is_empty());
    }

    #[test]
    fn capacity_enforcement() {
        let mut w = EncodingWindow::new(3);
        for i in 0..3u8 {
            w.push(make_bytes(i));
        }
        assert!(w.is_full());
    }
}

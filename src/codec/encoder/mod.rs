pub mod window;

use alloc::{vec, vec::Vec};

use bytes::Bytes;
use smallvec::SmallVec;
use tracing::{debug, trace};

use crate::config::MatrixStrategy;
use crate::config::{BackpressureMode, EncoderConfig, Field};
use crate::error::{DelpError, Result};
use crate::gf::simd::ops::{mul_acc_many_gf2_4, mul_acc_many_gf2_8};
use crate::policy::{
    CongestionControl, EncoderState, FecRateController, ReceiverAckState, ReceiverId,
    SourceSymbolId, WindowPolicy,
};
use crate::wire::{
    coded::CodedPacket,
    common::CommonHeader,
    ev::{
        coef_gen::{cauchy_batch_gf2_4, cauchy_batch_gf2_8, seeded_batch_gf2_4, vandermonde_batch},
        EncodingVector, MAX_ID_SPAN,
    },
    feedback::FeedbackPacket,
    source::SourcePacket,
};
use window::{used_len, EncodingWindow};

// ── Output types ─────────────────────────────────────────────────────────

/// One unit of output from the encoder — either a source packet or a
/// coded (FEC) packet, both ready to transmit as-is.
#[derive(Debug, Clone)]
pub enum EncoderOutput {
    Source(Vec<u8>),
    Coded(Vec<u8>),
}

// ── Encoder ───────────────────────────────────────────────────────────────

/// RFC 9407 Delp encoder state machine.
///
/// Generic over three pluggable policy traits:
/// - `W`: [`WindowPolicy`]       — controls window eviction after ACKs
/// - `C`: [`CongestionControl`]  — provides CCI and pacing
/// - `F`: [`FecRateController`]  — decides how many coded packets to emit
///
/// The encoder is a pure state machine: it has no I/O, no threads, no async.
/// All methods take `&mut self` and return data synchronously.
///
/// # Example
/// ```ignore
/// let cfg = EncoderConfig::builder(1024).fec_rate(1, 4).build().unwrap();
/// let mut enc = Encoder::new(cfg, AnyAckPolicy, NoCongestionControl, ConstantFecRate::new(1,4));
/// let output = enc.submit_source(Bytes::from(vec![0u8; 1024])).unwrap();
/// ```
pub struct Encoder<W, C, F>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    config: EncoderConfig,
    window: EncodingWindow,
    /// Next coded ID to assign.  Wraps within the strategy+field range:
    /// Vandermonde 1..=254 (GF(2⁸)) / 1..=`u32::MAX` (GF(2⁴)),
    /// Cauchy 0..=127 (GF(2⁸)) / 0..=6 (GF(2⁴)).
    next_coded_id: u32,
    /// Total coded packets generated this session — informational counter.
    coded_ids_used: u64,
    /// Cauchy generation counter — increments each time `coded_id` wraps,
    /// rotating the y-point assignment so successive cycles produce
    /// linearly-independent rows.  Vandermonde always uses generation 0.
    generation: u8,
    /// Highest loss rate that a receiver has reported last.
    loss_rate: f64,
    /// Highest source ID covered by the latest feedback packet.
    receiver_high_id: SourceSymbolId,
    ack_state: ReceiverAckState,
    /// See [`Self::expect_receivers`].  0 once that many have been heard from.
    expected: usize,
    window_policy: W,
    cc: C,
    fec: F,
    /// Reusable buffer for coded-packet payload generation (avoids per-call alloc).
    scratch: Vec<u8>,
}

impl<W, C, F> Encoder<W, C, F>
where
    W: WindowPolicy,
    C: CongestionControl,
    F: FecRateController,
{
    // ── Construction ─────────────────────────────────────────────────────

    pub fn new(config: EncoderConfig, window_policy: W, cc: C, fec: F) -> Self {
        let scratch = vec![0u8; config.symbol_size];
        let cap = config.window_capacity;
        let first_id = match config.matrix_strategy {
            MatrixStrategy::Cauchy => 0,      // Cauchy uses 0..=127
            MatrixStrategy::Vandermonde => 1, // Vandermonde: 0 is degenerate
        };
        Self {
            config,
            window: EncodingWindow::new(cap),
            next_coded_id: first_id,
            coded_ids_used: 0,
            generation: 0,
            loss_rate: 0.0,
            receiver_high_id: 0,
            ack_state: ReceiverAckState::default(),
            expected: 0,
            window_policy,
            cc,
            fec,
            scratch,
        }
    }

    // ── Public API ────────────────────────────────────────────────────────

    /// Submit one source symbol.
    ///
    /// Returns a `Vec` of serialised packets ready to send: always at least
    /// one `Source` packet, followed by zero or more `Coded` packets as
    /// determined by the [`FecRateController`].
    pub fn submit_source(&mut self, data: Bytes) -> Result<Vec<EncoderOutput>> {
        if data.len() != self.config.symbol_size {
            return Err(DelpError::SymbolSizeMismatch {
                expected: self.config.symbol_size,
                actual: data.len(),
            });
        }

        // The last ID is never handed out, so `next_id` cannot wrap to 0 and
        // make the receiver mistake new symbols for old ones.
        if self.window.next_id == SourceSymbolId::MAX {
            return Err(DelpError::SourceIdExhausted);
        }

        // Backpressure
        if self.window.is_full() {
            match self.config.backpressure {
                BackpressureMode::Reject => {
                    return Err(DelpError::WindowFull {
                        capacity: self.config.window_capacity,
                    });
                }
                BackpressureMode::EvictOldest => {
                    self.window.evict_oldest();
                }
            }
        }

        let source_id = self.window.push(data.clone());
        trace!(source_id, "submitted source symbol");

        let cci = self.cc.generate_cci().to_vec();
        let payload = self.trimmed(&data);
        let mut src_pkt = SourcePacket::serialise(source_id, payload, &cci, None);
        if payload.len() < data.len() {
            CommonHeader::mark_trimmed(&mut src_pkt);
        }
        self.cc.on_send(src_pkt.len());

        let ids = self.window.id_slice();
        let state = make_state(
            &self.config,
            &self.window,
            &ids,
            self.next_coded_id,
            self.receiver_high_id,
            self.loss_rate,
        );
        let n_coded = self.fec.coded_packets_to_generate(state);
        let mut out = Vec::with_capacity(1 + n_coded);
        out.push(EncoderOutput::Source(src_pkt));

        for _ in 0..n_coded {
            match self.generate_coded()? {
                Some(coded) => out.push(coded),
                None => break, // window became empty
            }
        }
        Ok(out)
    }

    /// The coded packets that the [`FecRateController`] wants to send without
    /// waiting for the next source symbol.
    ///
    /// Call this after [`handle_feedback`](Self::handle_feedback).  Otherwise the
    /// repair goes along with the next source symbol, which is late if those are
    /// far apart.
    pub fn generate_repair(&mut self) -> Result<Vec<EncoderOutput>> {
        let mut out = Vec::new();
        if self.window.is_empty() {
            return Ok(out);
        }
        let ids = self.window.id_slice();
        let state = make_state(
            &self.config,
            &self.window,
            &ids,
            self.next_coded_id,
            self.receiver_high_id,
            self.loss_rate,
        );
        for _ in 0..self.fec.repair_packets_to_generate(state) {
            out.extend(self.generate_coded()?);
        }
        Ok(out)
    }

    /// Per-generation coded-ID cycle length for the active strategy/field.
    ///
    /// Each generation cycles through this many distinct coded IDs before
    /// wrapping; the encoder rotates the [`generation`] counter on wrap.
    ///
    /// | Strategy    | Field  | Cycle |
    /// |-------------|--------|-------|
    /// | Vandermonde | GF(2⁸) |  254  |
    /// | Vandermonde | GF(2⁴) | `u32::MAX` (seeded coefficients) |
    /// | Cauchy      | GF(2⁸) |  128  |
    /// | Cauchy      | GF(2⁴) |    7  |
    ///
    /// [`generation`]: Self::generation
    pub fn coded_id_cycle(&self) -> u32 {
        match self.config.matrix_strategy {
            MatrixStrategy::Cauchy => match self.config.field {
                Field::Gf2_8 => 128,
                Field::Gf2_4 => 7,
            },
            MatrixStrategy::Vandermonde => match self.config.field {
                Field::Gf2_8 => 254,
                Field::Gf2_4 => u32::MAX,
            },
        }
    }

    /// Backwards-compatible alias for [`coded_id_cycle`](Self::coded_id_cycle).
    #[deprecated(note = "use coded_id_cycle(); the per-session limit was removed")]
    pub fn coded_id_limit(&self) -> u32 {
        self.coded_id_cycle()
    }

    /// Total coded packets generated in this session (informational).
    pub fn coded_ids_used(&self) -> u64 {
        self.coded_ids_used
    }

    /// Current generation counter.  Cauchy uses this to rotate the y-point
    /// set for unlimited session length; Vandermonde keeps it at 0 and
    /// relies on the sliding window to keep wrapped coded IDs distinct.
    pub fn generation(&self) -> u8 {
        self.generation
    }

    /// Always returns `false` — delp's encoder no longer caps the session
    /// length.  Retained as a no-op for API compatibility.
    #[deprecated(note = "the per-session coded-id cap has been removed")]
    pub fn coded_id_exhausted(&self) -> bool {
        false
    }

    /// Generate one additional coded packet covering the **entire** window, or
    /// alternately its oldest and newest part if it spans more than 255 IDs.
    ///
    /// Returns:
    /// - `Ok(Some(pkt))` — a coded packet ready to transmit
    /// - `Ok(None)` — window is empty, nothing to encode
    ///
    /// For targeted coding (smaller EV, less wasted redundancy on already-
    /// acknowledged symbols), use [`generate_coded_targeted`],
    /// [`generate_coded_recent`], or [`generate_coded_for_receiver`].
    ///
    /// [`generate_coded_targeted`]: Self::generate_coded_targeted
    /// [`generate_coded_recent`]:   Self::generate_coded_recent
    /// [`generate_coded_for_receiver`]: Self::generate_coded_for_receiver
    pub fn generate_coded(&mut self) -> Result<Option<EncoderOutput>> {
        if self.window.is_empty() {
            return Ok(None);
        }
        let cover: SmallVec<[u32; 64]> = self.window.symbols().iter().map(|s| s.id).collect();
        self.generate_coded_inner(cover)
    }

    /// **ALTC** — Generate a coded packet covering only the symbols in
    /// `cover_ids` (must be a subset of the current window).
    ///
    /// IDs may be given in any order; duplicates and IDs not in the window
    /// are filtered out.  When the resulting
    /// cover set is empty, returns `Ok(None)`.
    ///
    /// **Why this matters:** the standard coding rule covers every symbol
    /// in the window even if most have already been delivered.  Targeting
    /// only the symbols a specific receiver still needs reduces the EV's
    /// wire size, the encoder's GF-multiplication cost, and the decoder's
    /// matrix row weight.  See [`generate_coded_for_receiver`] and
    /// [`generate_coded_recent`] for built-in selection strategies.
    ///
    /// [`generate_coded_for_receiver`]: Self::generate_coded_for_receiver
    /// [`generate_coded_recent`]:       Self::generate_coded_recent
    pub fn generate_coded_targeted(
        &mut self,
        cover_ids: &[SourceSymbolId],
    ) -> Result<Option<EncoderOutput>> {
        if self.window.is_empty() {
            return Ok(None);
        }
        let mut cover: SmallVec<[u32; 64]> = cover_ids
            .iter()
            .copied()
            .filter(|&id| self.window.get(id).is_some())
            .collect();
        cover.sort_unstable();
        cover.dedup();
        if cover.is_empty() {
            return Ok(None);
        }
        self.generate_coded_inner(cover)
    }

    /// **ALTC** — Generate a coded packet covering only the `n` most-recent
    /// symbols in the window.  Useful for prioritising recovery of in-flight
    /// losses where retransmission is most likely to help.
    pub fn generate_coded_recent(&mut self, n: usize) -> Result<Option<EncoderOutput>> {
        if self.window.is_empty() || n == 0 {
            return Ok(None);
        }
        let syms = self.window.symbols();
        let take = n.min(syms.len());
        let cover: SmallVec<[u32; 64]> =
            syms.iter().skip(syms.len() - take).map(|s| s.id).collect();
        self.generate_coded_inner(cover)
    }

    /// **ALTC** — Generate a coded packet for a *specific receiver*: covers
    /// only window symbols that have **not yet been acknowledged** by
    /// `receiver_id` (per [`ReceiverAckState`]).
    ///
    /// If the receiver has no recorded acks the cover set falls back to the
    /// full window.  If every windowed symbol is already acknowledged,
    /// returns `Ok(None)` (no coding needed).
    pub fn generate_coded_for_receiver(
        &mut self,
        receiver_id: ReceiverId,
    ) -> Result<Option<EncoderOutput>> {
        if self.window.is_empty() {
            return Ok(None);
        }
        let cover: SmallVec<[u32; 64]> = self
            .window
            .symbols()
            .iter()
            .map(|s| s.id)
            .filter(|id| !self.ack_state.is_acked(receiver_id, *id))
            .collect();
        if cover.is_empty() {
            return Ok(None);
        }
        self.generate_coded_inner(cover)
    }

    /// Core coded-packet generator.  `cover` lists the source IDs to
    /// include — must be non-empty, ascending, and a subset of the window.
    fn generate_coded_inner(
        &mut self,
        mut cover: SmallVec<[u32; 64]>,
    ) -> Result<Option<EncoderOutput>> {
        debug_assert!(!cover.is_empty());

        // Selective ACKs can leave stragglers far behind the rest of the
        // window.  Leave out those too old to share a packet with the newest.
        let newest = cover[cover.len() - 1];
        cover.retain(|id| newest - *id < MAX_ID_SPAN);
        if self.config.matrix_strategy == MatrixStrategy::Vandermonde
            && self.config.field == Field::Gf2_8
        {
            // Alternate, so that both fresh losses and old ones that hold up
            // the window are covered.
            // Swap the order after each cycle of coded IDs: either part has to
            // see all of them to get enough independent equations.
            let used = self.coded_ids_used;
            let newest_first = (used + used / u64::from(self.coded_id_cycle())) % 2 == 1;
            cover = separable_cover(&cover, newest_first);
        }
        let targeted = self.window.first_id() != cover.first().copied();

        let coded_id = self.next_coded_id;
        let generation = self.generation;

        // Advance the coded-id counter and rotate the generation on wrap
        // (Cauchy only).  See the docs on `coded_id_cycle()` for the math.
        self.coded_ids_used += 1;
        let cycle = self.coded_id_cycle();
        match self.config.matrix_strategy {
            MatrixStrategy::Vandermonde => {
                self.next_coded_id = if coded_id == cycle { 1 } else { coded_id + 1 };
            }
            MatrixStrategy::Cauchy => {
                self.next_coded_id += 1;
                if self.next_coded_id >= cycle {
                    self.next_coded_id = 0;
                    self.generation = self.generation.wrapping_add(1);
                }
            }
        }

        let (coefs, mut ev) = match self.config.matrix_strategy {
            MatrixStrategy::Vandermonde => match self.config.field {
                Field::Gf2_8 => (
                    vandermonde_batch(Field::Gf2_8, &cover, coded_id),
                    EncodingVector::vandermonde(Field::Gf2_8, coded_id, cover.clone()),
                ),
                Field::Gf2_4 => (
                    seeded_batch_gf2_4(&cover, coded_id),
                    EncodingVector::seeded(coded_id, cover.clone()),
                ),
            },
            MatrixStrategy::Cauchy => {
                debug_assert!(
                    coded_id < self.coded_id_cycle(),
                    "coded_id {coded_id} out of Cauchy cycle range"
                );
                let c = match self.config.field {
                    Field::Gf2_8 => cauchy_batch_gf2_8(&cover, coded_id, generation),
                    Field::Gf2_4 => cauchy_batch_gf2_4(&cover, coded_id, generation),
                };
                let e = EncodingVector::explicit(
                    self.config.field,
                    coded_id,
                    cover.clone(),
                    c.iter().copied().collect(),
                )
                .with_generation(generation);
                (c, e)
            }
        };

        // Lists with many gaps would make the packet much longer than the symbols.
        // Gaps come from acknowledgements, so there was feedback if there are any.
        // Receivers that have not been heard from may not know the short form.
        if self.expected == 0 && self.ack_state.all_know_compact_ids() {
            ev = ev.with_compact_ids();
        }

        self.compute_coded_payload_targeted(&cover, &coefs);

        let cci = self.cc.generate_cci().to_vec();
        let payload = self.trimmed(&self.scratch);
        let mut pkt = CodedPacket::serialise(coded_id, &ev, payload, &cci, None);
        if payload.len() < self.config.symbol_size {
            CommonHeader::mark_trimmed(&mut pkt);
        }
        if targeted {
            CodedPacket::mark_targeted(&mut pkt);
        }
        self.cc.on_send(pkt.len());

        debug!(coded_id, cover_size = cover.len(),
            strategy = ?self.config.matrix_strategy, "generated coded packet");
        Ok(Some(EncoderOutput::Coded(pkt)))
    }

    /// Process a received feedback (window update) packet from a decoder.
    ///
    /// If several receivers get the same packets, `receiver_id` tells them apart.
    /// One that stays silent while others report is forgotten after a while, as by
    /// [`Self::remove_receiver`]: once as many symbols were sent as fit into four
    /// windows, and at least 256.  Its next feedback brings it back.
    pub fn handle_feedback(&mut self, receiver_id: ReceiverId, pkt: &FeedbackPacket) {
        let loss = FeedbackPacket::decode_plr(pkt.plr_raw);
        let next = self.window.next_id;
        self.ack_state.update(receiver_id, pkt);
        self.ack_state.on_heard(receiver_id, loss, next);
        for silent in self.ack_state.silent_since(self.silence_limit()) {
            self.forget(silent);
        }
        self.remove_acknowledged();

        let nb_miss = pkt.nb_missing_src;
        let nb_unused = pkt.nb_not_used_coded;

        self.loss_rate = self.ack_state.max_loss_rate();
        self.receiver_high_id = pkt
            .acked_ids()
            .last()
            .unwrap_or(pkt.first_src_id.saturating_sub(1));
        let ids = self.window.id_slice();
        let state = make_state(
            &self.config,
            &self.window,
            &ids,
            self.next_coded_id,
            self.receiver_high_id,
            loss,
        );
        self.fec
            .on_feedback_from(receiver_id, state, loss, nb_miss, nb_unused);
        if !pkt.cci.is_empty() {
            self.cc.process_cci(&pkt.cci);
        }
        self.cc.on_feedback(state, loss, nb_miss, nb_unused);
    }

    /// Keep all symbols in the window until feedback has come from `count`
    /// different receivers (default: 0, for not waiting).
    ///
    /// The encoder only knows of a receiver once it has heard from it.  Without
    /// this, symbols at the beginning are dropped as soon as all receivers known by
    /// then have them, and one that missed them because it was a little later, or
    /// lost the first packets, never gets them.
    ///
    /// Call this before the first symbol.  With [`BackpressureMode::EvictOldest`]
    /// the window still moves on when it is full.  With [`BackpressureMode::Reject`]
    /// it stays full until enough receivers have reported; if some will not come
    /// after all, call this again with a lower number.  Receivers that leave or join
    /// later are not waited for again.
    pub fn expect_receivers(&mut self, count: usize) {
        self.expected = count;
        self.remove_acknowledged();
    }

    /// How many receivers [`Self::expect_receivers`] is still waiting for, including those
    /// that have reported.  0 once that many have.
    pub fn expected_receivers(&self) -> usize {
        self.expected
    }

    /// Symbols in the window that this receiver has not acknowledged.
    pub fn unacknowledged_by(&self, receiver_id: ReceiverId) -> usize {
        let symbols = self.window.symbols().iter();
        symbols
            .filter(|s| !self.ack_state.is_acked(receiver_id, s.id))
            .count()
    }

    /// Take a receiver out of account that has left: symbols no longer wait for its
    /// acknowledgement, and repair and redundancy no longer allow for its losses.
    ///
    /// Needed with several receivers if the window can fill up, that is with
    /// [`AllAckPolicy`](crate::policy::AllAckPolicy) and
    /// [`BackpressureMode::Reject`]: then nothing more is sent, and a receiver that
    /// has left is never found out by its silence.
    /// `FecSender::forget_silent_after` does this for it.  If it was not gone after
    /// all, its next feedback brings it back.
    ///
    /// Returns `false` if nothing was heard from such a receiver.
    pub fn remove_receiver(&mut self, receiver_id: ReceiverId) -> bool {
        let known = self.forget(receiver_id);
        if known {
            self.loss_rate = self.ack_state.max_loss_rate();
            self.remove_acknowledged();
        }
        known
    }

    fn forget(&mut self, receiver_id: ReceiverId) -> bool {
        let known = self.ack_state.remove(receiver_id);
        if known {
            debug!(receiver_id, "forgetting a receiver");
            self.fec.on_receiver_removed(receiver_id);
        }
        known
    }

    /// A receiver last heard from before this was the next source ID may be gone.
    fn silence_limit(&self) -> SourceSymbolId {
        let symbols = self.config.window_capacity.saturating_mul(4).max(256);
        let symbols = SourceSymbolId::try_from(symbols).unwrap_or(SourceSymbolId::MAX);
        self.window.next_id.saturating_sub(symbols)
    }

    fn remove_acknowledged(&mut self) {
        if self.ack_state.num_receivers() < self.expected {
            return;
        }
        self.expected = 0;
        let ids = self.window.id_slice();
        let to_rm = self.window_policy.symbols_to_remove(&self.ack_state, &ids);
        if !to_rm.is_empty() {
            debug!(?to_rm, "evicting ACK'd symbols from window");
            self.window.remove_ids(&to_rm);
        }
    }

    /// Receivers that feedback has come from, except those that were removed.
    pub fn receiver_ids(&self) -> impl Iterator<Item = ReceiverId> + '_ {
        self.ack_state.receiver_ids()
    }

    /// Whether the congestion controller currently permits sending.
    ///
    /// The encoder itself does not enforce this; the transport is expected to
    /// check before submitting (`FecSender` does).
    pub fn can_send(&self) -> bool {
        self.cc.can_send()
    }

    // ── Accessors ─────────────────────────────────────────────────────────

    pub fn window_size(&self) -> usize {
        self.window.len()
    }
    pub fn window_capacity(&self) -> usize {
        self.config.window_capacity
    }
    pub fn next_source_id(&self) -> u32 {
        self.window.next_id
    }
    /// Loss rate the receiver reported last (0.0..=1.0), or the highest of several
    /// receivers.
    pub fn loss_rate(&self) -> f64 {
        self.loss_rate
    }
    pub fn config(&self) -> &EncoderConfig {
        &self.config
    }

    // ── Internals ─────────────────────────────────────────────────────────

    /// The part of a payload that goes into the packet.
    fn trimmed<'a>(&self, payload: &'a [u8]) -> &'a [u8] {
        if self.config.trim {
            &payload[..used_len(payload)]
        } else {
            payload
        }
    }

    /// Compute the coded payload over a targeted cover set, into `scratch`.
    ///
    /// `cover` is the ordered list of source IDs to combine; `coefs[i]`
    /// is the coefficient for `cover[i]`.  Source IDs must be in the
    /// current window (caller is expected to have verified this).
    fn compute_coded_payload_targeted(&mut self, cover: &[SourceSymbolId], coefs: &[u8]) {
        // Both are in ascending order, so one walk over the window finds all.
        let mut symbols = self.window.iter_from(cover[0]);
        let mut used = 0;
        let mut sources: SmallVec<[(&[u8], u8); 64]> = cover
            .iter()
            .zip(coefs)
            .map(|(&id, &coef)| {
                let symbol = symbols
                    .find(|s| s.id == id)
                    .expect("cover_id must be in window");
                used = used.max(symbol.used);
                (&symbol.data[..], coef)
            })
            .collect();
        // What follows is zero in all of them, and so in the sum.
        for (data, _) in &mut sources {
            *data = &data[..used];
        }

        self.scratch.fill(0);
        match self.config.field {
            Field::Gf2_8 => mul_acc_many_gf2_8(&mut self.scratch[..used], &sources),
            Field::Gf2_4 => mul_acc_many_gf2_4(&mut self.scratch[..used], &sources),
        }
    }
}

/// Build the state snapshot handed to policy callbacks.
///
/// A free function, so that the policy fields of `Encoder` stay available for
/// the mutable borrow the callback needs.
fn make_state<'a>(
    config: &EncoderConfig,
    window: &EncodingWindow,
    window_ids: &'a [SourceSymbolId],
    next_coded_id: u32,
    receiver_high_id: SourceSymbolId,
    loss_rate: f64,
) -> EncoderState<'a> {
    EncoderState {
        window_size: window.len(),
        window_capacity: config.window_capacity,
        next_source_id: window.next_id,
        next_coded_id,
        receiver_high_id,
        loss_rate,
        window_ids,
    }
}

/// The part of `ids` that one GF(2⁸) Vandermonde packet can usefully cover.
///
/// Coefficients repeat every 255 IDs, so of any IDs a multiple of that apart
/// only the oldest is kept, or the newest if `newest_first`.  The result is
/// limited to the 254 IDs that the 254 coded IDs can solve for, which also fits
/// in an encoding vector.
fn separable_cover(ids: &[SourceSymbolId], newest_first: bool) -> SmallVec<[u32; 64]> {
    const PERIOD: usize = 255;
    let mut taken = [false; PERIOD];
    let mut keep =
        |id: &SourceSymbolId| !core::mem::replace(&mut taken[*id as usize % PERIOD], true);
    let mut cover: SmallVec<[u32; 64]>;
    if newest_first {
        cover = ids
            .iter()
            .rev()
            .copied()
            .filter(|id| keep(id))
            .take(PERIOD - 1)
            .collect();
        cover.reverse();
    } else {
        cover = ids
            .iter()
            .copied()
            .filter(|id| keep(id))
            .take(PERIOD - 1)
            .collect();
    }
    cover
}

// ── Convenience type alias ────────────────────────────────────────────────

use crate::policy::defaults::{AnyAckPolicy, ConstantFecRate, NoCongestionControl};

/// A ready-to-use encoder with sensible zero-config defaults.
///
/// - `AnyAckPolicy` — remove symbols on first ACK (unicast-optimal)
/// - `NoCongestionControl` — no pacing, no CCI
/// - `ConstantFecRate` — derived from the config's `fec_numer`/`fec_denom`
///   (defaults to 1:4 = 25 % overhead when the builder default is used)
pub type DefaultEncoder = Encoder<AnyAckPolicy, NoCongestionControl, ConstantFecRate>;

impl DefaultEncoder {
    pub fn with_defaults(config: EncoderConfig) -> Self {
        let fec = ConstantFecRate::new(config.fec_numer, config.fec_denom);
        Encoder::new(config, AnyAckPolicy, NoCongestionControl, fec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EncoderConfig;
    use crate::policy::defaults::{AnyAckPolicy, ConstantFecRate, NoCongestionControl};

    fn make_encoder(sym_size: usize, fec_numer: usize, fec_denom: usize) -> DefaultEncoder {
        let cfg = EncoderConfig::builder(sym_size)
            .window_capacity(32)
            .fec_rate(fec_numer, fec_denom)
            .build()
            .unwrap();
        DefaultEncoder::with_defaults(cfg)
    }

    #[test]
    fn submit_returns_source_packet() {
        let mut enc = make_encoder(64, 0, 1); // FEC disabled
        let data = Bytes::from(vec![0xABu8; 64]);
        let out = enc.submit_source(data).unwrap();
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], EncoderOutput::Source(_)));
    }

    #[test]
    fn submit_returns_coded_packet_at_rate() {
        // Build encoder explicitly with 1:1 FEC rate (not using DefaultEncoder::with_defaults)
        let cfg = EncoderConfig::builder(64)
            .window_capacity(32)
            .fec_rate(1, 1)
            .build()
            .unwrap();
        let mut enc = Encoder::new(
            cfg,
            AnyAckPolicy,
            NoCongestionControl,
            ConstantFecRate::new(1, 1),
        );
        let data = Bytes::from(vec![0u8; 64]);
        let out = enc.submit_source(data).unwrap();
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], EncoderOutput::Source(_)));
        assert!(matches!(out[1], EncoderOutput::Coded(_)));
    }

    #[test]
    fn symbol_size_mismatch_error() {
        let mut enc = make_encoder(64, 0, 1);
        let result = enc.submit_source(Bytes::from(vec![0u8; 32]));
        assert!(matches!(result, Err(DelpError::SymbolSizeMismatch { .. })));
    }

    #[test]
    fn window_full_reject() {
        let cfg = EncoderConfig::builder(8)
            .window_capacity(2)
            .fec_rate(0, 1)
            .build()
            .unwrap();
        let mut enc = DefaultEncoder::with_defaults(cfg);
        enc.submit_source(Bytes::from(vec![1u8; 8])).unwrap();
        enc.submit_source(Bytes::from(vec![2u8; 8])).unwrap();
        let result = enc.submit_source(Bytes::from(vec![3u8; 8]));
        assert!(matches!(result, Err(DelpError::WindowFull { .. })));
    }

    #[test]
    fn coded_payload_length_matches_symbol_size() {
        let mut enc = make_encoder(128, 1, 1);
        for _ in 0..4 {
            enc.submit_source(Bytes::from(vec![0xFFu8; 128])).unwrap();
        }
        if let Ok(Some(EncoderOutput::Coded(pkt))) = enc.generate_coded() {
            assert!(!pkt.is_empty());
        }
    }

    /// Vandermonde wraps coded_id beyond the per-cycle limit without
    /// erroring — sliding-window operation keeps wrapped IDs distinct.
    #[test]
    fn vandermonde_wraps_past_cycle_without_error() {
        let cfg = EncoderConfig::builder(8)
            .window_capacity(32)
            .fec_rate(0, 1)
            .build()
            .unwrap();
        let mut enc = DefaultEncoder::with_defaults(cfg);
        enc.submit_source(Bytes::from(vec![0xABu8; 8])).unwrap();

        let cycle = enc.coded_id_cycle();
        // Generate 3× the cycle — every call must succeed.
        for i in 0..(cycle * 3) {
            enc.generate_coded()
                .unwrap_or_else(|e| panic!("packet {i} failed: {e}"))
                .expect("window should be non-empty");
        }
        assert_eq!(enc.coded_ids_used(), (cycle * 3) as u64);
        // Vandermonde never advances the generation counter.
        assert_eq!(enc.generation(), 0);
    }

    #[test]
    fn seeded_coded_ids_wrap_to_one() {
        let cfg = EncoderConfig::builder(8)
            .field(Field::Gf2_4)
            .fec_rate(0, 1)
            .build()
            .unwrap();
        let mut enc = DefaultEncoder::with_defaults(cfg);
        enc.submit_source(Bytes::from(vec![1u8; 8])).unwrap();
        enc.next_coded_id = u32::MAX;
        for expected in [u32::MAX, 1, 2] {
            let Some(EncoderOutput::Coded(raw)) = enc.generate_coded().unwrap() else {
                panic!("no coded packet");
            };
            let pkt = CodedPacket::parse(&raw).unwrap();
            assert_eq!(pkt.coded_symbol_id, expected);
            assert!(pkt.ev.is_seeded());
        }
    }

    /// Cauchy advances the generation counter when coded_id wraps,
    /// rotating the y-point set so the session can run indefinitely.
    #[test]
    fn cauchy_generation_rotates_on_wrap() {
        let cfg = EncoderConfig::builder(8)
            .window_capacity(32)
            .matrix_strategy(crate::config::MatrixStrategy::Cauchy)
            .fec_rate(0, 1)
            .build()
            .unwrap();
        let mut enc = DefaultEncoder::with_defaults(cfg);
        enc.submit_source(Bytes::from(vec![0x42u8; 8])).unwrap();

        // 127 packets — still generation 0 (next_coded_id 0..127 used).
        for _ in 0..127u32 {
            enc.generate_coded().unwrap().unwrap();
        }
        assert_eq!(
            enc.generation(),
            0,
            "first cycle should keep generation at 0"
        );

        // 128th packet uses coded_id=127, then wraps and bumps generation.
        enc.generate_coded().unwrap().unwrap();
        assert_eq!(
            enc.generation(),
            1,
            "wrap after one full cycle should bump generation to 1"
        );

        // Six more full cycles → generation reaches 7.
        for _ in 0..(128u32 * 6) {
            enc.generate_coded().unwrap().unwrap();
        }
        assert_eq!(enc.generation(), 7);
        assert_eq!(enc.coded_ids_used(), 128u64 * 7);
    }

    /// Wire-format round-trip: a Cauchy coded packet generated after
    /// generation rotation must serialise / parse cleanly with the
    /// generation byte preserved.
    #[test]
    fn cauchy_generation_survives_wire_round_trip() {
        use crate::wire::coded::CodedPacket;
        let cfg = EncoderConfig::builder(8)
            .window_capacity(32)
            .matrix_strategy(crate::config::MatrixStrategy::Cauchy)
            .fec_rate(0, 1)
            .build()
            .unwrap();
        let mut enc = DefaultEncoder::with_defaults(cfg);
        enc.submit_source(Bytes::from(vec![0x55u8; 8])).unwrap();

        // Burn through one cycle to roll generation to 1.
        for _ in 0..128u32 {
            enc.generate_coded().unwrap().unwrap();
        }
        assert_eq!(enc.generation(), 1);

        // Next coded packet carries generation=1.
        if let Some(EncoderOutput::Coded(raw)) = enc.generate_coded().unwrap() {
            let parsed = CodedPacket::parse(&raw).unwrap();
            assert_eq!(parsed.ev.generation, 1, "parsed EV must carry generation=1");
            assert!(parsed.ev.has_explicit_coefs());
        } else {
            panic!("expected Coded output");
        }
    }
}

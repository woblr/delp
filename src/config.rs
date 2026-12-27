use core::time::Duration;

use crate::error::{DelpError, Result};
use crate::wire::ev::MAX_SOURCE_IDS;
use crate::wire::FeedbackPacket;

/// Largest encoding window: as many symbols as one feedback packet can
/// acknowledge selectively.
pub const MAX_WINDOW: usize = FeedbackPacket::MAX_SACK_BYTES * 8;

/// Which Galois field to use for coefficient arithmetic.
///
/// - `Gf2_8` — 8-bit coefficients, lower overhead per symbol, wider window.
/// - `Gf2_4` — 4-bit coefficients, two per byte.  Only makes packets smaller
///   with [`MatrixStrategy::Cauchy`], as others do not carry coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Field {
    #[default]
    Gf2_8,
    Gf2_4,
}

/// Which matrix construction to use for generating coded-packet coefficients.
///
/// Both strategies produce valid FEC — the difference is in their
/// mathematical guarantees and parameter constraints.
///
/// | Strategy    | MDS guarantee | Max window | Notes                        |
/// |-------------|---------------|------------|------------------------------|
/// | Vandermonde | none¹         | 2040 (GF2⁸), 255 (GF2⁴) | lower per-coef cost |
/// | Cauchy      | **proven**    | 128 (GF2⁸), 7 (GF2⁴) | every k×k submatrix full rank|
///
/// ¹ Vandermonde can produce linearly-dependent rows when
///   `src_id * coded_id mod 255` collides across different (src, coded) pairs.
///
/// **Default:** `Vandermonde` — compatible with the original Delp protocol.
/// Use `Cauchy` when you need guaranteed recovery from any k-erasure pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatrixStrategy {
    /// `coef(src, coded) = alpha ^ (src * coded mod (ORDER-1))`
    ///
    /// Standard Delp/RFC 9407 construction.  Fast to compute; no strict
    /// MDS proof for all window sizes.
    ///
    /// That formula is for GF(2⁸).  With GF(2⁴) it would repeat every 15 IDs, so
    /// the coefficients are pseudorandom ones that follow from the two IDs.
    #[default]
    Vandermonde,

    /// `coef(src, coded) = 1 / (src XOR (128 + coded))` in GF(2⁸)
    ///
    /// Every square submatrix is provably full rank.  IDs are taken modulo
    /// 128, which is why the window is limited to 128 symbols.
    Cauchy,
}

/// What the encoder should do when [`submit_source`] is called while the
/// encoding window is already at `window_capacity`.
///
/// [`submit_source`]: crate::codec::encoder::Encoder::submit_source
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackpressureMode {
    /// Return [`DelpError::WindowFull`] — the caller must retry or apply
    /// application-level backpressure.
    #[default]
    Reject,
    /// Silently evict the oldest symbol from the window and proceed.
    /// The evicted symbol can no longer be recovered by any receiver.
    EvictOldest,
}

/// Immutable configuration shared by an encoder and all its paired decoders.
///
/// Constructed via [`EncoderConfig::builder`].
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// Fixed byte length of every source symbol.
    pub(crate) symbol_size: usize,
    /// Maximum number of source symbols kept in the encoding window.
    pub(crate) window_capacity: usize,
    /// Which finite field to use for coefficient arithmetic.
    pub(crate) field: Field,
    /// Numerator of the base FEC rate (can be overridden by a
    /// [`FecRateController`] policy at runtime).
    ///
    /// [`FecRateController`]: crate::policy::FecRateController
    pub(crate) fec_numer: usize,
    /// Denominator of the base FEC rate.
    pub(crate) fec_denom: usize,
    /// Backpressure behaviour when the window is full.
    pub(crate) backpressure: BackpressureMode,
    /// Which matrix construction to use for coefficient generation.
    pub(crate) matrix_strategy: MatrixStrategy,
    /// See [`EncoderConfigBuilder::trim`].
    pub(crate) trim: bool,
}

impl EncoderConfig {
    /// Start building a new configuration.
    ///
    /// # Example
    /// ```
    /// use delp::config::{EncoderConfig, Field};
    ///
    /// let cfg = EncoderConfig::builder(1024)
    ///     .window_capacity(128)
    ///     .field(Field::Gf2_8)
    ///     .fec_rate(1, 4)   // 1 coded packet every 4 source packets
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn builder(symbol_size: usize) -> EncoderConfigBuilder {
        EncoderConfigBuilder::new(symbol_size)
    }

    pub fn symbol_size(&self) -> usize {
        self.symbol_size
    }
    pub fn window_capacity(&self) -> usize {
        self.window_capacity
    }
    pub fn field(&self) -> Field {
        self.field
    }
    pub fn fec_numer(&self) -> usize {
        self.fec_numer
    }
    pub fn fec_denom(&self) -> usize {
        self.fec_denom
    }
    pub fn backpressure(&self) -> BackpressureMode {
        self.backpressure
    }
    pub fn matrix_strategy(&self) -> MatrixStrategy {
        self.matrix_strategy
    }
    pub fn trim(&self) -> bool {
        self.trim
    }
}

/// Builder for [`EncoderConfig`].
#[derive(Debug)]
pub struct EncoderConfigBuilder {
    symbol_size: usize,
    window_capacity: usize,
    field: Field,
    fec_numer: usize,
    fec_denom: usize,
    backpressure: BackpressureMode,
    matrix_strategy: MatrixStrategy,
    trim: bool,
}

impl EncoderConfigBuilder {
    fn new(symbol_size: usize) -> Self {
        Self {
            symbol_size,
            window_capacity: 128,
            field: Field::Gf2_8,
            fec_numer: 1,
            fec_denom: 4,
            backpressure: BackpressureMode::Reject,
            matrix_strategy: MatrixStrategy::Vandermonde,
            trim: false,
        }
    }

    /// Maximum source symbols in the encoding window (default: 128).
    ///
    /// At most [`MAX_WINDOW`]; 255 with GF(2⁴), 128 with Cauchy.  To keep a link busy it has to
    /// hold one round trip's worth of symbols.  A coded packet covers at most
    /// 255 of them.
    pub fn window_capacity(mut self, n: usize) -> Self {
        self.window_capacity = n;
        self
    }

    /// Galois field for coefficient arithmetic (default: `Gf2_8`).
    pub fn field(mut self, f: Field) -> Self {
        self.field = f;
        self
    }

    /// Base FEC redundancy as a fraction `numer / denom`.
    ///
    /// E.g. `fec_rate(1, 4)` means one coded packet per four source packets.
    /// The runtime [`FecRateController`] policy may override this per-symbol.
    ///
    /// [`FecRateController`]: crate::policy::FecRateController
    pub fn fec_rate(mut self, numer: usize, denom: usize) -> Self {
        self.fec_numer = numer;
        self.fec_denom = denom;
        self
    }

    /// Backpressure mode when window is full (default: `Reject`).
    pub fn backpressure(mut self, mode: BackpressureMode) -> Self {
        self.backpressure = mode;
        self
    }

    /// Coefficient matrix strategy (default: `Vandermonde`).
    ///
    /// Use `Cauchy` for a mathematically proven MDS code; requires
    /// `window_capacity ≤ 128` and `coded_id < 128`.
    pub fn matrix_strategy(mut self, s: MatrixStrategy) -> Self {
        self.matrix_strategy = s;
        self
    }

    /// Leave zeros at the end of a symbol out of its packets (default: `false`).
    ///
    /// For data that does not fill its symbols, such as short
    /// [messages](crate::message): a source packet is then only as long as its
    /// data, and a coded packet as long as the longest of the symbols it covers.
    /// The decoder adds the zeros again by itself.  Decoders of versions without
    /// this option drop such packets.
    ///
    /// The length of a packet then tells the length of the data in it, also if
    /// the packets are encrypted.
    pub fn trim(mut self, on: bool) -> Self {
        self.trim = on;
        self
    }

    /// Validate and build the [`EncoderConfig`].
    pub fn build(self) -> Result<EncoderConfig> {
        if self.symbol_size == 0 || self.symbol_size > 65_535 {
            return Err(DelpError::InvalidSymbolSize(self.symbol_size));
        }
        if self.window_capacity == 0 || self.window_capacity > MAX_WINDOW {
            return Err(DelpError::InvalidWindowCapacity);
        }
        // Only GF(2⁸) packets are limited to a part of a larger window.
        if self.field == Field::Gf2_4 && self.window_capacity > MAX_SOURCE_IDS {
            return Err(DelpError::InvalidWindowCapacity);
        }
        if self.fec_denom == 0 {
            return Err(DelpError::InvalidFecDenom);
        }
        if self.matrix_strategy == MatrixStrategy::Cauchy {
            let cauchy_max = match self.field {
                Field::Gf2_8 => 128,
                Field::Gf2_4 => 7,
            };
            if self.window_capacity > cauchy_max {
                return Err(DelpError::InvalidWindowCapacity);
            }
        }
        Ok(EncoderConfig {
            symbol_size: self.symbol_size,
            window_capacity: self.window_capacity,
            field: self.field,
            fec_numer: self.fec_numer,
            fec_denom: self.fec_denom,
            backpressure: self.backpressure,
            matrix_strategy: self.matrix_strategy,
            trim: self.trim,
        })
    }
}

/// Immutable configuration for a decoder instance.
///
/// The `symbol_size` and `field` **must** match those used by the paired
/// encoder; mismatches produce silent data corruption.
#[derive(Debug, Clone)]
pub struct DecoderConfig {
    pub(crate) symbol_size: usize,
    pub(crate) field: Field,
    /// Maximum number of coded equations held simultaneously in the
    /// decoding matrix.  Rows beyond this limit are discarded.
    pub(crate) max_matrix_rows: usize,
    /// [`DefaultDecoder`] emits a feedback packet after every
    /// `feedback_every` received packets (source or coded).
    ///
    /// [`DefaultDecoder`]: crate::codec::DefaultDecoder
    pub(crate) feedback_every: u32,
    /// See [`DecoderConfigBuilder::late_recovery`].
    pub(crate) late_recovery: bool,
    /// See [`DecoderConfigBuilder::max_wait`].
    pub(crate) max_wait: Option<Duration>,
    /// See [`DecoderConfigBuilder::unordered`].
    pub(crate) unordered: bool,
    /// See [`DecoderConfigBuilder::gather_feedback`].
    pub(crate) gather_feedback: Option<(Duration, u64)>,
    /// See [`DecoderConfigBuilder::join_late`].
    pub(crate) join_late: bool,
}

impl DecoderConfig {
    pub fn builder(symbol_size: usize) -> DecoderConfigBuilder {
        DecoderConfigBuilder::new(symbol_size)
    }

    pub fn symbol_size(&self) -> usize {
        self.symbol_size
    }
    pub fn field(&self) -> Field {
        self.field
    }
    pub fn max_matrix_rows(&self) -> usize {
        self.max_matrix_rows
    }
    pub fn feedback_every(&self) -> u32 {
        self.feedback_every
    }
    pub fn late_recovery(&self) -> bool {
        self.late_recovery
    }
    pub fn max_wait(&self) -> Option<Duration> {
        self.max_wait
    }
    pub fn unordered(&self) -> bool {
        self.unordered
    }
    /// Longest wait set with [`DecoderConfigBuilder::gather_feedback`].
    pub fn feedback_wait(&self) -> Option<Duration> {
        self.gather_feedback.map(|(wait, _)| wait)
    }
    pub fn join_late(&self) -> bool {
        self.join_late
    }
}

/// Builder for [`DecoderConfig`].
#[derive(Debug)]
pub struct DecoderConfigBuilder {
    symbol_size: usize,
    field: Field,
    max_matrix_rows: usize,
    feedback_every: u32,
    late_recovery: bool,
    max_wait: Option<Duration>,
    unordered: bool,
    gather_feedback: Option<(Duration, u64)>,
    join_late: bool,
}

impl DecoderConfigBuilder {
    fn new(symbol_size: usize) -> Self {
        Self {
            symbol_size,
            field: Field::Gf2_8,
            max_matrix_rows: 512,
            feedback_every: 16,
            late_recovery: true,
            max_wait: None,
            unordered: false,
            gather_feedback: None,
            join_late: false,
        }
    }

    pub fn field(mut self, f: Field) -> Self {
        self.field = f;
        self
    }
    pub fn max_matrix_rows(mut self, n: usize) -> Self {
        self.max_matrix_rows = n;
        self
    }
    pub fn feedback_every(mut self, n: u32) -> Self {
        self.feedback_every = n;
        self
    }

    /// Whether to wait for symbols that have left the encoder's window but can
    /// still be solved from equations already received (default: `true`).
    ///
    /// This recovers more under bursty loss at no cost in bandwidth.  As
    /// delivery is in order, later symbols wait too, so the worst-case latency
    /// goes up.  Turn it off, or limit the wait with [`Self::max_wait`], when
    /// late data is as good as lost.
    pub fn late_recovery(mut self, on: bool) -> Self {
        self.late_recovery = on;
        self
    }

    /// Longest time a symbol that is already here may be held back by an
    /// earlier one that is missing (default: no limit).
    ///
    /// Once it has passed, the missing symbols are reported as
    /// [`DecoderEvent::UnrecoverableGap`] and delivery goes on, even if they
    /// could still be recovered.  Meant for real-time media, where the wait
    /// should be what the playout buffer can absorb.  Zero never waits.
    ///
    /// The decoder has no clock of its own: a [`Decoder`] used directly has to
    /// be told the time, see [`Decoder::set_time`].  `FecReceiver` does that by
    /// itself.
    ///
    /// [`Decoder`]: crate::codec::Decoder
    /// [`Decoder::set_time`]: crate::codec::Decoder::set_time
    /// [`DecoderEvent::UnrecoverableGap`]: crate::codec::DecoderEvent::UnrecoverableGap
    pub fn max_wait(mut self, limit: Duration) -> Self {
        self.max_wait = Some(limit);
        self
    }

    /// Deliver each symbol as soon as it is there, even if earlier ones are
    /// missing (default: `false`).
    ///
    /// Then a lost symbol only delays itself.  For data whose parts are of use
    /// independently of each other, such as datagrams or the positions of
    /// players in a game.  The [IDs] tell the order in which the symbols were
    /// sent.  Nothing changes for the sender.
    ///
    /// Symbols that cannot be recovered are still reported, in ascending order,
    /// as [`DecoderEvent::UnrecoverableGap`].  With [`Self::max_wait`] a missing
    /// symbol is given up on that long after a later one has arrived, so set it
    /// if the sender should not go on repairing what comes too late to be of
    /// use.
    ///
    /// [IDs]: crate::policy::SourceSymbolId
    /// [`DecoderEvent::UnrecoverableGap`]: crate::codec::DecoderEvent::UnrecoverableGap
    pub fn unordered(mut self, on: bool) -> Self {
        self.unordered = on;
        self
    }

    /// Wait before sending feedback, and say with one packet what several would
    /// have said (default: feedback is sent as soon as the policy asks for it).
    ///
    /// Meant for many receivers of the same packets: the sender gets the feedback
    /// of all of them.  Most of what is missing is repaired within a few
    /// milliseconds by the redundancy that is sent anyway, and needs no report.
    ///
    /// While symbols are missing, the wait is random and at most `max`, divided by
    /// the number of coded packets that it would take to recover them.  Repair comes
    /// later by as much, so `max` should be short compared with the time within
    /// which symbols are of use.  If nothing is missing any more by then, or was in
    /// the first place, the report follows up to eight times `max` after the first
    /// request.  The first one of all does not wait, as the sender only keeps symbols
    /// for receivers that it has heard from.
    ///
    /// `seed` has to be a different number for each receiver, or else they may all
    /// report at the same time.  The [`FeedbackPolicy`] still decides what is worth a
    /// report.  For many receivers `LossAwareFeedbackPolicy::new(32, 32)`, which
    /// seldom repeats one, takes less feedback than its default.  `FecReceiver` also
    /// answers coded packets later by default, so that `FecSender::flush` may send a few
    /// more of them.
    ///
    /// A [`Decoder`] used directly has to be told the time, as for
    /// [`Self::max_wait`].  Without it, no feedback is ever sent.
    ///
    /// [`Decoder`]: crate::codec::Decoder
    /// [`FeedbackPolicy`]: crate::policy::FeedbackPolicy
    pub fn gather_feedback(mut self, max: Duration, seed: u64) -> Self {
        self.gather_feedback = Some((max, seed));
        self
    }

    /// Begin with the first symbol that arrives, whatever was sent before it
    /// (default: `false`, the stream begins with symbol 0).
    ///
    /// For receivers that join a stream which others already receive, or that are
    /// started again in the middle of one.  Otherwise everything sent earlier counts
    /// as missing: symbols are held back for it, and the sender is told of a loss of
    /// nearly 100 % and repairs it for all receivers.
    ///
    /// Coded packets that arrive before the first symbol are ignored, and symbols that
    /// it has overtaken are not delivered.  So if a receiver that is there from the
    /// beginning loses the first packets, it does not get what was in them: leave this
    /// off if it needs all.  The first symbol is acknowledged at once, as the sender
    /// only keeps symbols for receivers that it has heard from.  See also
    /// [`Decoder::has_started`](crate::codec::Decoder::has_started).
    pub fn join_late(mut self, on: bool) -> Self {
        self.join_late = on;
        self
    }

    pub fn build(self) -> Result<DecoderConfig> {
        if self.symbol_size == 0 || self.symbol_size > 65_535 {
            return Err(DelpError::InvalidSymbolSize(self.symbol_size));
        }
        Ok(DecoderConfig {
            symbol_size: self.symbol_size,
            field: self.field,
            max_matrix_rows: self.max_matrix_rows,
            feedback_every: self.feedback_every,
            late_recovery: self.late_recovery,
            max_wait: self.max_wait,
            unordered: self.unordered,
            gather_feedback: self.gather_feedback,
            join_late: self.join_late,
        })
    }
}

/// Derive a [`DecoderConfig`] that is guaranteed to be compatible with a
/// given [`EncoderConfig`] (same `symbol_size` and `field`).
impl From<&EncoderConfig> for DecoderConfigBuilder {
    fn from(enc: &EncoderConfig) -> Self {
        DecoderConfigBuilder::new(enc.symbol_size).field(enc.field)
    }
}

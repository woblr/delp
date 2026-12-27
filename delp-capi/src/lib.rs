//! C interface to [`delp`].  See `include/delp.h` for its documentation; every
//! declaration there has to match the function or type of the same name here.
//!
//! Safety: all functions rely on what C callers have to ensure anyway: pointers
//! are NULL or valid, and an encoder or decoder is not used by two threads at
//! once or after it was freed.

#![allow(clippy::missing_safety_doc)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Duration;

use bytes::Bytes;
use delp::message::{self, Reassembler};
use delp::pace::PacedGroup;
use delp::policy::{EncoderState, ReceiverId};
use delp::silence::Silence;
use delp::wire::DelpPacket;
use delp::{
    AllAckPolicy, BackpressureMode, ConstantFecRate, Decoder, DecoderConfig, DecoderEvent,
    DelpError, Encoder, EncoderConfig, EncoderOutput, FecRateController, Field, HybridFecRate,
    LossAwareFeedbackPolicy, MatrixStrategy, NoCongestionControl, SourceSymbolId,
};

#[cfg(target_family = "wasm")]
mod wasm;

const OK: c_int = 0;
const INVALID_ARGUMENT: c_int = -1;
const WINDOW_FULL: c_int = -2;
const SIZE: c_int = -3;
const PACKET: c_int = -4;
const EXHAUSTED: c_int = -5;
const INTERNAL: c_int = -6;

const RECEIVER_UNKNOWN: c_int = 0;
const RECEIVER_COUNTS: c_int = 1;
const RECEIVER_LEFT_OUT: c_int = 2;

/// Longest time from the arrival of a repair packet to the next feedback, as in
/// `FecReceiver`: this, or four times `feedback_wait_us` if that is longer.
const FEEDBACK_DELAY: Duration = Duration::from_millis(10);

type Outcome = Result<(), c_int>;

/// Run `f`.  A panic must not cross into C.
fn guard(f: impl FnOnce() -> Outcome) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => OK,
        Ok(Err(code)) => code,
        Err(_) => INTERNAL,
    }
}

/// Like [`guard`], for functions that return 1 or 0.
fn poll(f: impl FnOnce() -> Option<()>) -> c_int {
    let result = catch_unwind(AssertUnwindSafe(f));
    c_int::from(matches!(result, Ok(Some(()))))
}

/// # Safety
/// `data` is valid for reads of `len` bytes, unless it is NULL.
unsafe fn slice<'a>(data: *const c_void, len: usize) -> Result<&'a [u8], c_int> {
    match (data.is_null(), len) {
        (_, 0) => Ok(&[]),
        (true, _) => Err(INVALID_ARGUMENT),
        // SAFETY: as promised by the caller.
        (false, _) => Ok(unsafe { std::slice::from_raw_parts(data.cast(), len) }),
    }
}

/// # Safety
/// `out` and `len` are NULL or valid for writes.
unsafe fn give(data: &[u8], out: *mut *const u8, len: *mut usize) {
    // SAFETY: as promised by the caller.
    unsafe {
        if let Some(out) = out.as_mut() {
            *out = data.as_ptr();
        }
        if let Some(len) = len.as_mut() {
            *len = data.len();
        }
    }
}

#[no_mangle]
pub extern "C" fn delp_strerror(code: c_int) -> *const c_char {
    match code {
        OK => c"success",
        INVALID_ARGUMENT => c"invalid argument",
        WINDOW_FULL => c"window is full until the receiver acknowledges something",
        SIZE => c"wrong symbol size, or message too long for the window",
        PACKET => c"invalid packet",
        EXHAUSTED => c"session has used up all symbol numbers",
        INTERNAL => c"internal error",
        _ => c"unknown error",
    }
    .as_ptr()
}

#[repr(C)]
#[allow(non_camel_case_types)]
pub struct delp_config {
    pub symbol_size: usize,
    pub field_bits: c_int,
    pub window: usize,
    pub strategy: c_int,
    pub evict_oldest: c_int,
    pub fec_numer: usize,
    pub fec_denom: usize,
    pub pacing: c_int,
    pub trim: c_int,
    pub min_rate: f64,
    pub forget_silent_after_us: u64,
    pub max_wait_us: u64,
    pub max_message_len: usize,
    pub unordered: c_int,
    pub join_late: c_int,
    pub feedback_wait_us: u64,
    pub feedback_seed: u64,
}

impl delp_config {
    fn field(&self) -> Result<Field, c_int> {
        match self.field_bits {
            8 => Ok(Field::Gf2_8),
            4 => Ok(Field::Gf2_4),
            _ => Err(INVALID_ARGUMENT),
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn delp_config_init(config: *mut delp_config) {
    if !config.is_null() {
        let defaults = delp_config {
            symbol_size: 1024,
            field_bits: 8,
            window: 128,
            strategy: 0,
            evict_oldest: 0,
            fec_numer: 0,
            fec_denom: 0,
            pacing: 0,
            trim: 0,
            min_rate: 0.0,
            forget_silent_after_us: 0,
            max_wait_us: 0,
            max_message_len: Reassembler::DEFAULT_MAX_LEN,
            unordered: 0,
            join_late: 0,
            feedback_wait_us: 0,
            feedback_seed: 0,
        };
        // SAFETY: valid, but maybe not initialised yet.
        unsafe { config.write(defaults) };
    }
}

#[repr(C)]
#[allow(non_camel_case_types)]
pub struct delp_message {
    pub data: *const c_void,
    pub len: usize,
}

// ── Encoder ───────────────────────────────────────────────────────────────

enum Fec {
    Constant(ConstantFecRate),
    Hybrid(HybridFecRate),
}

impl FecRateController for Fec {
    fn coded_packets_to_generate(&mut self, state: EncoderState<'_>) -> usize {
        match self {
            Self::Constant(fec) => fec.coded_packets_to_generate(state),
            Self::Hybrid(fec) => fec.coded_packets_to_generate(state),
        }
    }

    fn on_feedback(&mut self, state: EncoderState<'_>, loss: f64, missing: u32, unused: u32) {
        match self {
            Self::Constant(fec) => fec.on_feedback(state, loss, missing, unused),
            Self::Hybrid(fec) => fec.on_feedback(state, loss, missing, unused),
        }
    }

    fn on_feedback_from(
        &mut self,
        receiver: ReceiverId,
        state: EncoderState<'_>,
        loss: f64,
        missing: u32,
        unused: u32,
    ) {
        match self {
            Self::Constant(fec) => fec.on_feedback_from(receiver, state, loss, missing, unused),
            Self::Hybrid(fec) => fec.on_feedback_from(receiver, state, loss, missing, unused),
        }
    }

    fn on_receiver_removed(&mut self, receiver: ReceiverId) {
        match self {
            Self::Constant(fec) => fec.on_receiver_removed(receiver),
            Self::Hybrid(fec) => fec.on_receiver_removed(receiver),
        }
    }
}

type Codec = Encoder<AllAckPolicy, NoCongestionControl, Fec>;

#[allow(non_camel_case_types)]
pub struct delp_encoder {
    codec: Codec,
    /// Encoded, with the ID of the source symbol if it is one.
    packets: VecDeque<(Option<SourceSymbolId>, Vec<u8>)>,
    /// The one the caller is looking at.
    current: Vec<u8>,
    pacing: Option<Pacing>,
    /// Finds receivers that have left, if it is to.
    silence: Option<Silence>,
}

/// What an encoder with pacing needs in addition.
struct Pacing {
    /// See [`PacedGroup::set_min_rate`].
    min_rate: f64,
    /// The ways to all receivers.
    path: Option<PacedGroup>,
    /// Symbols to encode as soon as the first packet for them may be sent.
    /// Encoding them earlier would cover symbols with repair packets that have
    /// been acknowledged by the time these are sent.
    symbols: VecDeque<Bytes>,
    /// Whether the caller asked for a repair packet.
    repair: bool,
}

impl Pacing {
    fn new(min_rate: f64) -> Self {
        Self {
            min_rate,
            path: None,
            symbols: VecDeque::new(),
            repair: false,
        }
    }

    /// The path starts with the first time the caller passes.  `expected` is the
    /// number of receivers that the encoder waits for.
    fn path(&mut self, expected: usize, now: Duration) -> &mut PacedGroup {
        self.path.get_or_insert_with(|| {
            let mut path = PacedGroup::new(now);
            path.expect_receivers(expected);
            path.set_min_rate(self.min_rate);
            path
        })
    }

    /// Take account of the same receivers as the encoder.
    fn follow(&mut self, codec: &Codec) {
        let Some(path) = &mut self.path else {
            return;
        };
        path.expect_receivers(codec.expected_receivers());
        let gone: Vec<_> = path
            .receiver_ids()
            .filter(|&id| codec.receiver_ids().all(|known| known != id))
            .collect();
        for id in gone {
            path.remove_receiver(id);
        }
    }
}

/// Rounded up: before that time nothing would happen.
fn micros(at: Duration) -> u64 {
    u64::try_from(at.as_nanos().div_ceil(1000)).unwrap_or(u64::MAX)
}

impl delp_encoder {
    fn new(config: &delp_config) -> Result<Self, c_int> {
        let strategy = match config.strategy {
            0 => MatrixStrategy::Vandermonde,
            1 => MatrixStrategy::Cauchy,
            _ => return Err(INVALID_ARGUMENT),
        };
        let backpressure = if config.evict_oldest != 0 {
            BackpressureMode::EvictOldest
        } else {
            BackpressureMode::Reject
        };
        let fec = if config.fec_denom == 0 {
            Fec::Hybrid(HybridFecRate::default())
        } else {
            Fec::Constant(ConstantFecRate::new(config.fec_numer, config.fec_denom))
        };
        if !(config.min_rate >= 0.0 && config.min_rate.is_finite()) {
            return Err(INVALID_ARGUMENT);
        }
        let limit = Duration::from_micros(config.forget_silent_after_us);
        let codec_config = EncoderConfig::builder(config.symbol_size)
            .field(config.field()?)
            .window_capacity(config.window)
            .matrix_strategy(strategy)
            .backpressure(backpressure)
            .trim(config.trim != 0)
            .build()
            .map_err(|_| INVALID_ARGUMENT)?;
        Ok(Self {
            codec: Encoder::new(codec_config, AllAckPolicy, NoCongestionControl, fec),
            packets: VecDeque::new(),
            current: Vec::new(),
            pacing: (config.pacing != 0).then(|| Pacing::new(config.min_rate)),
            silence: (!limit.is_zero()).then(|| Silence::new(limit)),
        })
    }

    /// Symbols waiting to be encoded.
    fn waiting(&self) -> usize {
        self.pacing.as_ref().map_or(0, |p| p.symbols.len())
    }

    /// Whether so many symbols can be taken now.
    fn check_room(&self, symbols: usize) -> Outcome {
        let capacity = self.codec.window_capacity();
        let reject = self.codec.config().backpressure() == BackpressureMode::Reject;
        let mut used = self.waiting();
        if reject {
            used += self.codec.window_size();
        }
        // Without pacing, nothing waits and the window drops old symbols.
        if (reject || self.pacing.is_some()) && used + symbols > capacity {
            return Err(WINDOW_FULL);
        }
        let left = (u32::MAX - self.codec.next_source_id()) as usize;
        if self.waiting() + symbols > left {
            return Err(EXHAUSTED);
        }
        Ok(())
    }

    fn send_symbol(&mut self, symbol: Bytes) -> Outcome {
        if symbol.len() != self.codec.config().symbol_size() {
            return Err(SIZE);
        }
        self.check_room(1)?;
        if let Some(pacing) = &mut self.pacing {
            pacing.symbols.push_back(symbol);
            return Ok(());
        }
        self.encode(symbol)
    }

    fn encode(&mut self, symbol: Bytes) -> Outcome {
        let id = self.codec.next_source_id();
        let packets = self.codec.submit_source(symbol).map_err(|e| match e {
            DelpError::SymbolSizeMismatch { .. } => SIZE,
            DelpError::WindowFull { .. } => WINDOW_FULL,
            DelpError::SourceIdExhausted => EXHAUSTED,
            _ => INTERNAL,
        })?;
        self.packets.extend(packets.into_iter().map(|p| match p {
            EncoderOutput::Source(raw) => (Some(id), raw),
            EncoderOutput::Coded(raw) => (None, raw),
        }));
        Ok(())
    }

    fn encode_repair(&mut self) -> Outcome {
        match self.codec.generate_coded().map_err(|_| INTERNAL)? {
            Some(EncoderOutput::Source(raw) | EncoderOutput::Coded(raw)) => {
                self.packets.push_back((None, raw));
            }
            None => {}
        }
        Ok(())
    }

    fn repair(&mut self) -> Outcome {
        match &mut self.pacing {
            Some(pacing) => {
                pacing.repair = true;
                Ok(())
            }
            None => self.encode_repair(),
        }
    }

    /// Whether [`poll_packet`](Self::poll_packet) has something to send, now or
    /// later.
    fn has_packet(&self) -> bool {
        !self.packets.is_empty()
            || self
                .pacing
                .as_ref()
                .is_some_and(|p| !p.symbols.is_empty() || p.repair && self.codec.window_size() > 0)
    }

    fn poll_packet(&mut self, now_us: u64) -> Option<Vec<u8>> {
        if !self.has_packet() {
            return None;
        }
        let Some(pacing) = &mut self.pacing else {
            let (source, raw) = self.packets.pop_front()?;
            self.on_send(source);
            return Some(raw);
        };
        let now = Duration::from_micros(now_us);
        let expected = self.codec.expected_receivers();
        if !pacing.path(expected, now).may_send(now) {
            return None;
        }
        if self.packets.is_empty() {
            if std::mem::take(&mut pacing.repair) && self.codec.window_size() > 0 {
                self.encode_repair().ok()?;
            } else if let Some(symbol) = pacing.symbols.pop_front() {
                self.encode(symbol).ok()?;
            }
        }
        let (source, raw) = self.packets.pop_front()?;
        let path = self.pacing.as_mut()?.path.as_mut()?;
        path.on_send(source, now);
        self.on_send(source);
        Some(raw)
    }

    fn on_send(&mut self, source: Option<SourceSymbolId>) {
        if let (None, Some(silence)) = (source, &mut self.silence) {
            silence.on_ask();
        }
    }

    /// In microseconds.
    fn next_send(&self) -> Option<u64> {
        self.has_packet().then(|| {
            let path = self.pacing.as_ref().and_then(|p| p.path.as_ref());
            path.map_or(0, |path| micros(path.next_send()))
        })
    }

    fn feedback(&mut self, receiver: ReceiverId, packet: &[u8], now_us: u64) -> Outcome {
        let Ok(DelpPacket::Feedback(feedback)) = DelpPacket::parse(packet) else {
            return Err(PACKET);
        };
        let now = Duration::from_micros(now_us);
        let expected = self.codec.expected_receivers();
        let path = self.pacing.as_mut().map(|p| p.path(expected, now));
        let admitted = path.is_none_or(|path| path.admits(receiver, &feedback, now));
        if admitted {
            self.codec.handle_feedback(receiver, &feedback);
        }
        // One that is left out still shows that it is there, and that others are not.
        let silence = self.silence.as_mut();
        for gone in silence.map_or_else(Vec::new, |s| s.on_feedback(receiver, now)) {
            self.codec.remove_receiver(gone);
            // Not `follow` yet: the last receiver that was expected is no late one.
            if let Some(path) = self.pacing.as_mut().and_then(|p| p.path.as_mut()) {
                path.remove_receiver(gone);
            }
        }
        let Some(pacing) = self.pacing.as_mut().filter(|_| admitted) else {
            return Ok(());
        };
        let missing = self.codec.unacknowledged_by(receiver);
        let path = pacing.path(expected, now);
        path.on_feedback(receiver, &feedback, missing, now);
        if let Some(slow) = path.leave_out_slowest(now) {
            // It has been heard from, and will not be again for the encoder.
            let expected = self.codec.expected_receivers().saturating_sub(1);
            self.codec.expect_receivers(expected);
            self.codec.remove_receiver(slow);
        }
        pacing.follow(&self.codec);
        Ok(())
    }

    fn expect_receivers(&mut self, count: usize) {
        self.codec.expect_receivers(count);
        if let Some(pacing) = &mut self.pacing {
            pacing.follow(&self.codec);
        }
    }

    /// Returns whether it was known.
    fn remove_receiver(&mut self, receiver: ReceiverId) -> bool {
        let known = self.codec.remove_receiver(receiver);
        let Some(pacing) = &mut self.pacing else {
            return known;
        };
        // The codec does not know those that are left out.
        let path = pacing.path.as_mut();
        let left_out = path.is_some_and(|path| path.remove_receiver(receiver));
        pacing.follow(&self.codec);
        known || left_out
    }

    fn receiver_state(&self, receiver: ReceiverId) -> c_int {
        let path = self.pacing.as_ref().and_then(|p| p.path.as_ref());
        if self.codec.receiver_ids().any(|id| id == receiver) {
            RECEIVER_COUNTS
        } else if path.is_some_and(|path| path.left_out().any(|id| id == receiver)) {
            RECEIVER_LEFT_OUT
        } else {
            RECEIVER_UNKNOWN
        }
    }

    fn send_message(&mut self, data: &[u8]) -> Outcome {
        let size = self.codec.config().symbol_size();
        let symbols = message::split(data, size).map_err(|_| SIZE)?;
        let needed = data.len().div_ceil(size - message::OVERHEAD).max(1);
        self.send_all(needed, symbols)
    }

    fn send_messages(&mut self, messages: &[&[u8]]) -> Outcome {
        let size = self.codec.config().symbol_size();
        let symbols: Vec<_> = message::split_all(messages, size)
            .map_err(|_| SIZE)?
            .collect();
        self.send_all(symbols.len(), symbols)
    }

    /// Take all of the `needed` symbols or none.
    fn send_all(&mut self, needed: usize, symbols: impl IntoIterator<Item = Bytes>) -> Outcome {
        if needed > self.codec.window_capacity() {
            return Err(SIZE);
        }
        self.check_room(needed)?;
        for symbol in symbols {
            self.send_symbol(symbol)?;
        }
        Ok(())
    }
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_new(
    config: *const delp_config,
    encoder: *mut *mut delp_encoder,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let config = unsafe { config.as_ref() }.ok_or(INVALID_ARGUMENT)?;
        let out = unsafe { encoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        *out = std::ptr::null_mut();
        *out = Box::into_raw(Box::new(delp_encoder::new(config)?));
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_free(encoder: *mut delp_encoder) {
    if !encoder.is_null() {
        // SAFETY: it comes from `delp_encoder_new` and is not used any more.
        drop(unsafe { Box::from_raw(encoder) });
    }
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_send_message(
    encoder: *mut delp_encoder,
    data: *const c_void,
    len: usize,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let encoder = unsafe { encoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        encoder.send_message(unsafe { slice(data, len) }?)
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_send_messages(
    encoder: *mut delp_encoder,
    messages: *const delp_message,
    count: usize,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let encoder = unsafe { encoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        let messages = match (messages.is_null(), count) {
            (_, 0) => &[],
            (true, _) => return Err(INVALID_ARGUMENT),
            // SAFETY: as above, for `count` of them.
            (false, _) => unsafe { std::slice::from_raw_parts(messages, count) },
        };
        let messages = messages
            .iter()
            // SAFETY: as above.
            .map(|message| unsafe { slice(message.data, message.len) })
            .collect::<Result<Vec<_>, _>>()?;
        encoder.send_messages(&messages)
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_send_symbol(
    encoder: *mut delp_encoder,
    data: *const c_void,
    len: usize,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let encoder = unsafe { encoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        encoder.send_symbol(Bytes::copy_from_slice(unsafe { slice(data, len) }?))
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_repair(encoder: *mut delp_encoder) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or a valid pointer.
        unsafe { encoder.as_mut() }
            .ok_or(INVALID_ARGUMENT)?
            .repair()
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_poll_packet(
    encoder: *mut delp_encoder,
    now_us: u64,
    packet: *mut *const u8,
    len: *mut usize,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let encoder = unsafe { encoder.as_mut() }?;
        encoder.current = encoder.poll_packet(now_us)?;
        unsafe { give(&encoder.current, packet, len) };
        Some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_next_send(
    encoder: *const delp_encoder,
    at_us: *mut u64,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let at = unsafe { encoder.as_ref() }?.next_send()?;
        if let Some(out) = unsafe { at_us.as_mut() } {
            *out = at;
        }
        Some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_feedback(
    encoder: *mut delp_encoder,
    packet: *const c_void,
    len: usize,
    now_us: u64,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let encoder = unsafe { encoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        encoder.feedback(0, unsafe { slice(packet, len) }?, now_us)
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_feedback_from(
    encoder: *mut delp_encoder,
    receiver: u64,
    packet: *const c_void,
    len: usize,
    now_us: u64,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let encoder = unsafe { encoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        encoder.feedback(receiver, unsafe { slice(packet, len) }?, now_us)
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_expect_receivers(
    encoder: *mut delp_encoder,
    count: usize,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or a valid pointer.
        let encoder = unsafe { encoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        encoder.expect_receivers(count);
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_remove_receiver(
    encoder: *mut delp_encoder,
    receiver: u64,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or a valid pointer.
        let encoder = unsafe { encoder.as_mut() }?;
        encoder.remove_receiver(receiver).then_some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_receiver_state(
    encoder: *const delp_encoder,
    receiver: u64,
) -> c_int {
    // SAFETY: the caller passes NULL or a valid pointer.
    unsafe { encoder.as_ref() }.map_or(RECEIVER_UNKNOWN, |e| e.receiver_state(receiver))
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_unacknowledged_by(
    encoder: *const delp_encoder,
    receiver: u64,
) -> usize {
    // SAFETY: the caller passes NULL or a valid pointer.
    unsafe { encoder.as_ref() }.map_or(0, |e| e.codec.unacknowledged_by(receiver) + e.waiting())
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_unacknowledged(encoder: *const delp_encoder) -> usize {
    // SAFETY: the caller passes NULL or a valid pointer.
    unsafe { encoder.as_ref() }.map_or(0, |e| e.codec.window_size() + e.waiting())
}

#[no_mangle]
pub unsafe extern "C" fn delp_encoder_loss_rate(encoder: *const delp_encoder) -> f64 {
    // SAFETY: the caller passes NULL or a valid pointer.
    unsafe { encoder.as_ref() }.map_or(0.0, |e| e.codec.loss_rate())
}

// ── Decoder ───────────────────────────────────────────────────────────────

#[allow(non_camel_case_types)]
pub struct delp_decoder {
    codec: Decoder<LossAwareFeedbackPolicy>,
    ready: VecDeque<(SourceSymbolId, Bytes)>,
    messages: Reassembler,
    feedback: VecDeque<Vec<u8>>,
    /// The symbol, message or packet the caller is looking at.
    current: Bytes,
    /// When to report on a repair packet that no feedback has followed yet.
    report_at: Option<Duration>,
    /// How long after such a packet that is.
    report_delay: Duration,
}

impl delp_decoder {
    fn new(config: &delp_config) -> Result<Self, c_int> {
        let mut codec_config = DecoderConfig::builder(config.symbol_size)
            .field(config.field()?)
            .max_matrix_rows(config.window.clamp(512, delp::config::MAX_WINDOW))
            .unordered(config.unordered != 0)
            .join_late(config.join_late != 0);
        if config.max_wait_us != 0 {
            codec_config = codec_config.max_wait(Duration::from_micros(config.max_wait_us));
        }
        let wait = Duration::from_micros(config.feedback_wait_us);
        let mut policy = LossAwareFeedbackPolicy::default();
        if !wait.is_zero() {
            codec_config = codec_config.gather_feedback(wait, config.feedback_seed);
            // Seldom repeats a report.
            policy = LossAwareFeedbackPolicy::new(32, 32);
        }
        let codec_config = codec_config.build().map_err(|_| INVALID_ARGUMENT)?;
        Ok(Self {
            codec: Decoder::new(codec_config, policy),
            ready: VecDeque::new(),
            messages: if config.unordered != 0 {
                Reassembler::unordered(config.max_message_len)
            } else {
                Reassembler::new(config.max_message_len)
            },
            feedback: VecDeque::new(),
            current: Bytes::new(),
            report_at: None,
            report_delay: FEEDBACK_DELAY.max(wait.saturating_mul(4)),
        })
    }

    fn receive(&mut self, packet: &[u8], now: Duration) -> Outcome {
        self.codec.set_time(now);
        let mut coded = false;
        let events = match DelpPacket::parse(packet) {
            Ok(DelpPacket::Source(p)) => self.codec.handle_source(&p),
            Ok(DelpPacket::Coded(p)) => {
                coded = true;
                self.codec.handle_coded(&p)
            }
            Ok(DelpPacket::Feedback(_)) | Err(_) => return Err(PACKET),
        };
        let reported = self.queue(events.map_err(|_| PACKET)?);
        if reported {
            self.report_at = None;
        } else if coded && self.report_at.is_none() && self.codec.has_started() {
            self.report_at = now.checked_add(self.report_delay);
        }
        Ok(())
    }

    fn timeout(&mut self, now: Duration) {
        let events = self.codec.handle_timeout(now);
        if self.queue(events) {
            self.report_at = None;
        }
        if self.report_at.is_some_and(|at| at <= now) {
            self.report_at = None;
            self.feedback.push_back(self.codec.report());
        }
    }

    /// Returns whether there was feedback among the events.
    fn queue(&mut self, events: Vec<DecoderEvent>) -> bool {
        let mut reported = false;
        for event in events {
            match event {
                DecoderEvent::SourceReady { id, data } => self.ready.push_back((id, data)),
                DecoderEvent::SendFeedback(raw) => {
                    self.feedback.push_back(raw);
                    reported = true;
                }
                DecoderEvent::UnrecoverableGap { .. } => {}
            }
        }
        reported
    }

    /// In microseconds.
    fn next_timeout(&self) -> Option<u64> {
        let at = [self.codec.next_deadline(), self.report_at]
            .into_iter()
            .flatten()
            .min()?;
        Some(micros(at))
    }
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_new(
    config: *const delp_config,
    decoder: *mut *mut delp_decoder,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let config = unsafe { config.as_ref() }.ok_or(INVALID_ARGUMENT)?;
        let out = unsafe { decoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        *out = std::ptr::null_mut();
        *out = Box::into_raw(Box::new(delp_decoder::new(config)?));
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_free(decoder: *mut delp_decoder) {
    if !decoder.is_null() {
        // SAFETY: it comes from `delp_decoder_new` and is not used any more.
        drop(unsafe { Box::from_raw(decoder) });
    }
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_receive(
    decoder: *mut delp_decoder,
    packet: *const c_void,
    len: usize,
    now_us: u64,
) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let decoder = unsafe { decoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        decoder.receive(
            unsafe { slice(packet, len) }?,
            Duration::from_micros(now_us),
        )
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_next_timeout(
    decoder: *const delp_decoder,
    at_us: *mut u64,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let at = unsafe { decoder.as_ref() }?.next_timeout()?;
        if let Some(out) = unsafe { at_us.as_mut() } {
            *out = at;
        }
        Some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_timeout(decoder: *mut delp_decoder, now_us: u64) -> c_int {
    guard(|| {
        // SAFETY: the caller passes NULL or a valid pointer.
        let decoder = unsafe { decoder.as_mut() }.ok_or(INVALID_ARGUMENT)?;
        decoder.timeout(Duration::from_micros(now_us));
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_poll_feedback(
    decoder: *mut delp_decoder,
    packet: *mut *const u8,
    len: *mut usize,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let decoder = unsafe { decoder.as_mut() }?;
        decoder.current = decoder.feedback.pop_front()?.into();
        unsafe { give(&decoder.current, packet, len) };
        Some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_poll_message(
    decoder: *mut delp_decoder,
    data: *mut *const u8,
    len: *mut usize,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let decoder = unsafe { decoder.as_mut() }?;
        decoder.current = loop {
            if let Some(message) = decoder.messages.pop() {
                break message;
            }
            let Some((id, symbol)) = decoder.ready.pop_front() else {
                let next = decoder.codec.next_delivery_id();
                decoder.messages.settle(next);
                return None;
            };
            if let Some(message) = decoder.messages.push(id, &symbol) {
                break message;
            }
        };
        unsafe { give(&decoder.current, data, len) };
        Some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_poll_symbol(
    decoder: *mut delp_decoder,
    id: *mut u32,
    data: *mut *const u8,
    len: *mut usize,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let decoder = unsafe { decoder.as_mut() }?;
        let (number, symbol) = decoder.ready.pop_front()?;
        decoder.current = symbol;
        if let Some(id) = unsafe { id.as_mut() } {
            *id = number;
        }
        unsafe { give(&decoder.current, data, len) };
        Some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_symbols_lost(decoder: *const delp_decoder) -> u64 {
    // SAFETY: the caller passes NULL or a valid pointer.
    unsafe { decoder.as_ref() }.map_or(0, |d| d.codec.stats().lost)
}

#[repr(C)]
#[derive(Default)]
#[allow(non_camel_case_types)]
pub struct delp_stats {
    pub received: u64,
    pub recovered: u64,
    pub lost: u64,
    pub recovery_time_us: u64,
    pub source_packets: u64,
    pub coded_packets: u64,
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_stats(decoder: *const delp_decoder, stats: *mut delp_stats) {
    if stats.is_null() {
        return;
    }
    // SAFETY: the caller passes NULL or a valid pointer.
    let now = unsafe { decoder.as_ref() }.map_or_else(delp_stats::default, |d| {
        let stats = d.codec.stats();
        delp_stats {
            received: stats.received,
            recovered: stats.recovered,
            lost: stats.lost,
            recovery_time_us: micros(stats.recovery_time),
            source_packets: stats.source_packets,
            coded_packets: stats.coded_packets,
        }
    });
    // SAFETY: valid, but maybe not initialised yet.
    unsafe { stats.write(now) };
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_recovery_quantile(
    decoder: *const delp_decoder,
    fraction: f64,
    time_us: *mut u64,
) -> c_int {
    poll(|| {
        // SAFETY: the caller passes NULL or valid pointers.
        let times = unsafe { decoder.as_ref() }?.codec.stats().recovery_times;
        let time = times.quantile(fraction)?;
        if let Some(out) = unsafe { time_us.as_mut() } {
            *out = micros(time);
        }
        Some(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn delp_decoder_recovered_within(
    decoder: *const delp_decoder,
    limit_us: u64,
) -> u64 {
    // SAFETY: the caller passes NULL or a valid pointer.
    unsafe { decoder.as_ref() }.map_or(0, |d| {
        let times = d.codec.stats().recovery_times;
        times.within(Duration::from_micros(limit_us))
    })
}

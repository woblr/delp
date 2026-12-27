//! `delp send` — file sender with optional simulated loss.
//!
//! Wire protocol (on top of delp's coded/source/feedback packets):
//!
//! ```text
//!   START packet (1 datagram, type=0xFF, NOT fed through delp)
//!     [magic: 4 'DELP'][version: 1][reserved: 1][symbol_size: 2 BE]
//!     [n_symbols: 4 BE][file_size: 8 BE][sha256: 32]
//!
//!   delp source + coded packets (the file payload, chunked into symbols)
//!
//!   END packet (1 datagram, type=0xFE) — also outside delp.
//! ```
//!
//! The receiver knows the packet is a control frame because byte 3 of the
//! delp common header is the packet type; control frames use values
//! outside `{0x00, 0x01, 0x02}` so the receiver can demultiplex.
//!
//! With a key, all of this is sealed by a [`SecureSocket`].
//!
//! A symbol stays in the encoder's window until the receiver has acknowledged
//! it, so nothing is given up while the receiver is there: when the window is
//! full, the sender waits for feedback and sends as many coded packets as the
//! receiver still needs.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context};
use bytes::Bytes;
use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

use delp::codec::encoder::{Encoder, EncoderOutput};
use delp::config::{BackpressureMode, EncoderConfig, MAX_WINDOW};
use delp::policy::defaults::{AnyAckPolicy, ConstantFecRate, HybridFecRate, NoCongestionControl};
use delp::policy::{FecRateController, ReceiverId};
use delp::transport::{Pacer, SecureSocket};
use delp::wire::FeedbackPacket;

use crate::wire::Wire;
use crate::{AltcMode, Strategy};

pub struct Config {
    pub file: PathBuf,
    pub dest: SocketAddr,
    pub symbol_size: usize,
    pub window: usize,
    /// Fixed redundancy as coded per source packets; adaptive if `None`.
    pub fec: Option<(usize, usize)>,
    pub strategy: Strategy,
    pub altc: AltcMode,
    pub altc_recent: usize,
    pub loss_rate: f64,
    /// Give up when the receiver has been silent for this long.
    pub silence: Duration,
    /// Encrypt the transfer.
    pub key: Option<[u8; 32]>,
}

pub const CTRL_START: u8 = 0xFF;
pub const CTRL_END: u8 = 0xFE;
const MAGIC: &[u8; 4] = b"DELP";
const PROTO_VERSION: u8 = 1;

pub fn build_start_frame(
    symbol_size: u16,
    n_symbols: u32,
    file_size: u64,
    sha256: &[u8; 32],
) -> Vec<u8> {
    // Layout chosen so byte 3 holds the control type (matches delp's
    // common-header convention).
    let mut buf = Vec::with_capacity(4 + 4 + 4 + 8 + 32);
    buf.extend_from_slice(MAGIC);
    buf.push(PROTO_VERSION);
    buf.push(0); // reserved
    buf.extend_from_slice(&symbol_size.to_be_bytes());
    // Repeat the type tag at byte 3 so the receiver's byte-3 demux sees
    // CTRL_START before the magic check.
    buf[3] = CTRL_START;
    buf.extend_from_slice(&n_symbols.to_be_bytes());
    buf.extend_from_slice(&file_size.to_be_bytes());
    buf.extend_from_slice(sha256);
    buf
}

pub fn build_end_frame() -> Vec<u8> {
    // Minimum 4 bytes so the receiver's byte-3 dispatch works.
    let mut buf = vec![0u8; 4];
    buf[0..4].copy_from_slice(MAGIC);
    buf[3] = CTRL_END;
    buf
}

/// The sender talks to a single peer, so all feedback is from this receiver.
const RECEIVER: ReceiverId = 0;

/// Control frames are not protected by FEC, so each is sent this many times.
const CTRL_REPEAT: usize = 3;

/// Largest symbol that still fits in a UDP datagram next to the longest
/// possible coded-packet header (HDR_LEN is at most 255 words) and encryption.
const MAX_SYMBOL_SIZE: usize = 65_507 - 255 * 4 - SecureSocket::OVERHEAD;

type FileEncoder<F> = Encoder<AnyAckPolicy, NoCongestionControl, F>;

/// How long to wait for feedback before the round-trip time is known.
const INITIAL_WAIT: Duration = Duration::from_millis(100);
const MAX_WAIT: Duration = Duration::from_millis(500);

/// The sending side of a transfer: encoder, socket and what is known about the
/// receiver.
struct Sender<F: FecRateController> {
    encoder: FileEncoder<F>,
    wire: Wire,
    dest: SocketAddr,
    start_frame: Vec<u8>,
    silence: Duration,

    loss_rate: f64,
    rng: u64,

    /// The time that the pacer's times are relative to.
    started: Instant,
    pacer: Pacer,
    /// When each source symbol not known to have arrived was sent, and how many
    /// packets had been sent by then.
    sent_at: BTreeMap<u32, (Instant, u64)>,
    /// How many packets had been sent when the newest one that the receiver
    /// reacted to was.  All later ones may be in flight.
    settled: u64,
    /// Lowest symbol the receiver is missing.
    first_missing: u32,
    last_send: Instant,
    last_repair: Instant,
    /// Last time the receiver was heard of, and whether it ever was.
    last_heard: Instant,
    heard: bool,

    sent_src: u64,
    sent_cod: u64,
    dropped: u64,
}

impl<F: FecRateController> Sender<F> {
    /// Simulate loss (xorshift64*).
    fn should_drop(&mut self) -> bool {
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        // Top 53 bits as a uniform value in [0, 1).
        let r = self.rng.wrapping_mul(0x2545F4914F6CDD1D) >> 11;
        (r as f64 / (1u64 << 53) as f64) < self.loss_rate
    }

    async fn send(&mut self, pkt: EncoderOutput) -> anyhow::Result<()> {
        // Timers are too coarse to wait for less than a millisecond.
        while let Some(wait) = self
            .pacer
            .next_send()
            .checked_sub(self.started.elapsed())
            .filter(|wait| wait.as_millis() >= 1)
        {
            self.pacer.on_wait();
            sleep(wait).await;
            self.drain_feedback();
        }
        self.last_send = Instant::now();
        self.pacer.on_send(self.last_send - self.started);
        let (raw, count) = match pkt {
            EncoderOutput::Source(b) => (b, &mut self.sent_src),
            EncoderOutput::Coded(b) => (b, &mut self.sent_cod),
        };
        *count += 1;
        if self.should_drop() {
            self.dropped += 1;
        } else {
            self.wire.send(&raw).await?;
        }
        Ok(())
    }

    async fn send_source(&mut self, data: Bytes) -> anyhow::Result<()> {
        let id = self.encoder.next_source_id();
        for pkt in self.encoder.submit_source(data)? {
            let is_source = matches!(pkt, EncoderOutput::Source(_));
            self.send(pkt).await?;
            if is_source {
                self.sent_at.insert(id, (self.last_send, self.sent()));
            }
        }
        Ok(())
    }

    /// Packets sent so far.
    fn sent(&self) -> u64 {
        self.sent_src + self.sent_cod
    }

    async fn send_repair(&mut self, count: usize) -> anyhow::Result<()> {
        self.last_repair = Instant::now();
        for _ in 0..count {
            let Some(pkt) = self.encoder.generate_coded()? else {
                break;
            };
            self.send(pkt).await?;
        }
        Ok(())
    }

    /// Returns the feedback if `datagram` is some.
    fn on_datagram(&mut self, datagram: &[u8]) -> Option<FeedbackPacket> {
        let fb = FeedbackPacket::parse(datagram).ok()?;
        self.encoder.handle_feedback(RECEIVER, &fb);

        let now = Instant::now();
        self.last_heard = now;
        self.heard = true;
        self.first_missing = self.first_missing.max(fb.first_src_id);
        let mut rtt = None;
        let high = fb.acked_ids().last().or(fb.first_src_id.checked_sub(1));
        if let Some(high) = high {
            if let Some(&(at, sent)) = self.sent_at.get(&high) {
                rtt = Some(now - at);
                self.settled = self.settled.max(sent);
            }
            self.sent_at.retain(|&id, _| id > high);
        }
        // With everything acknowledged, nothing in flight matters any more, and
        // there is nothing left that would make the receiver report again.
        if self.encoder.window_size() == 0 || now - self.last_send >= self.round_trip() {
            self.settled = self.sent();
        }
        if let Ok(delivered) = fb.cci.as_slice().try_into() {
            let sent = self.sent();
            let delivered = u32::from_be_bytes(delivered);
            self.pacer
                .on_feedback(now - self.started, delivered, rtt, self.settled, sent);
        }
        Some(fb)
    }

    /// Time until the effect of sending something shows.
    fn round_trip(&self) -> Duration {
        self.pacer.smoothed_rtt().unwrap_or(INITIAL_WAIT)
    }

    fn may_send(&self) -> bool {
        // The receiver cannot acknowledge symbols too far from the first one it
        // is missing.
        let reach = self.encoder.next_source_id() - self.first_missing;
        (reach as usize) < MAX_WINDOW
            && ((self.sent() - self.settled) as f64) < self.pacer.max_in_flight()
    }

    /// Handle all feedback that has already arrived.
    fn drain_feedback(&mut self) {
        let mut buf = [0u8; 2048];
        while let Ok(n) = self.wire.try_recv(&mut buf) {
            self.on_datagram(&buf[..n]);
        }
    }

    /// Wait, repairing losses, until the window holds at most `max` symbols and
    /// the link can take more.
    async fn wait_for_window(&mut self, max: usize) -> anyhow::Result<()> {
        let mut buf = [0u8; 2048];
        let mut timeouts = 0u32;
        // Whether the next feedback is the answer to a probe.
        let mut probed = false;
        while self.encoder.window_size() > max || (max > 0 && !self.may_send()) {
            ensure!(
                self.last_heard.elapsed() < self.silence,
                "the receiver at {} {}",
                self.dest,
                if self.heard {
                    "stopped responding before it had the whole file"
                } else {
                    "does not respond; does it have the same key, or also none?"
                }
            );

            // Room for the receiver's own delay before it reports.
            let wait = self.pacer.smoothed_rtt().map_or(INITIAL_WAIT, |rtt| {
                rtt * 2 + 4 * crate::recv::FEEDBACK_DELAY
            });
            let wait = (wait * 2u32.pow(timeouts.min(4))).min(MAX_WAIT);
            let Ok(received) = timeout(wait, self.wire.recv(&mut buf)).await else {
                // Whatever was in flight has arrived or is lost.
                self.settled = self.sent();
                if !self.heard {
                    // It may have missed all START frames.
                    self.wire.send(&self.start_frame).await?;
                }
                // Makes the receiver report what it is missing.  If it stays
                // silent, the probes are probably getting lost.
                self.send_repair(1 << timeouts.min(4)).await?;
                probed = true;
                timeouts += 1;
                continue;
            };
            // Some systems report an ICMP error for an earlier datagram here.
            // Only silence decides whether the receiver is gone.
            let Ok(n) = received else {
                sleep(Duration::from_millis(1)).await;
                continue;
            };
            let Some(fb) = self.on_datagram(&buf[..n]) else {
                continue;
            };
            timeouts = 0;
            let probed = std::mem::take(&mut probed);

            let rtt = self.round_trip();
            let outstanding = self.encoder.window_size();
            let needed = if probed || self.last_send.elapsed() >= rtt {
                // Nothing is in flight: what is not acknowledged is lost.
                outstanding
            } else if outstanding > max && self.last_repair.elapsed() >= rtt {
                outstanding.min(fb.nb_missing_src as usize)
            } else {
                0
            };
            // No more than the link takes in a round trip.
            let needed = needed.saturating_sub(fb.nb_not_used_coded as usize);
            // Repair gets lost like everything else.
            let arrives = (1.0 - FeedbackPacket::decode_plr(fb.plr_raw)).max(0.25);
            let needed = (needed as f64 / arrives).ceil() as usize;
            let limit = self.pacer.max_in_flight() as usize;
            self.send_repair(needed.min(limit)).await?;
        }
        Ok(())
    }
}

pub async fn run(cfg: Config) -> anyhow::Result<()> {
    match cfg.fec {
        Some((n, d)) => run_with(cfg, ConstantFecRate::new(n, d)).await,
        // The file is complete when the last symbol is: one more round trip for
        // a few symbols costs less than extra repair packets for all.
        None => {
            run_with(
                cfg,
                HybridFecRate::new(1.5, 0.02, 1.0).repair_allowance(false),
            )
            .await
        }
    }
}

async fn run_with<F: FecRateController>(cfg: Config, rate: F) -> anyhow::Result<()> {
    ensure!(
        (1..=MAX_SYMBOL_SIZE).contains(&cfg.symbol_size),
        "--symbol-size must be in 1..={MAX_SYMBOL_SIZE}"
    );
    ensure!(
        (0.0..=1.0).contains(&cfg.loss_rate),
        "--loss-rate must be in 0.0..=1.0"
    );
    let raw =
        std::fs::read(&cfg.file).with_context(|| format!("reading {}", cfg.file.display()))?;
    let file_size = raw.len() as u64;
    let sha256 = {
        let mut h = Sha256::new();
        h.update(&raw);
        let d = h.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&d);
        out
    };

    // Pad the trailing chunk to a full symbol — the actual file size in
    // the START frame tells the receiver how many bytes to keep.
    let n_symbols = raw.len().div_ceil(cfg.symbol_size);
    let n_symbols_wire = u32::try_from(n_symbols).context("file has too many symbols")?;
    let padded_len = n_symbols * cfg.symbol_size;
    let mut padded = raw;
    padded.resize(padded_len, 0);

    println!("delp send");
    println!(
        "  file:        {} ({} bytes)",
        cfg.file.display(),
        file_size
    );
    println!(
        "  destination: {}  symbol_size={} window={} fec={}",
        cfg.dest,
        cfg.symbol_size,
        cfg.window,
        cfg.fec
            .map_or("adaptive".into(), |(n, d)| format!("{n}:{d}"))
    );
    println!(
        "  strategy:    {:?}  altc={:?}  loss_rate={:.1}%  encrypted={}",
        cfg.strategy,
        cfg.altc,
        cfg.loss_rate * 100.0,
        if cfg.key.is_some() { "yes" } else { "no" }
    );

    let enc_cfg = EncoderConfig::builder(cfg.symbol_size)
        .window_capacity(cfg.window)
        .matrix_strategy(cfg.strategy.into_delp())
        .backpressure(BackpressureMode::Reject)
        .build()?;
    let encoder = Encoder::new(enc_cfg, AnyAckPolicy, NoCongestionControl, rate);

    // Bind a sending socket.
    let local: SocketAddr = if cfg.dest.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(local).await?;
    let peer = cfg.dest;
    let wire = match &cfg.key {
        Some(key) => Wire::Sealed(SecureSocket::connect(socket, peer, key, cfg.silence).await?),
        None => Wire::plain(socket, peer),
    };

    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as u64 | 1);

    let started = Instant::now();
    let mut tx = Sender {
        encoder,
        wire,
        dest: cfg.dest,
        start_frame: build_start_frame(cfg.symbol_size as u16, n_symbols_wire, file_size, &sha256),
        silence: cfg.silence,
        loss_rate: cfg.loss_rate,
        rng: seed,
        sent_at: BTreeMap::new(),
        started,
        pacer: Pacer::new(Duration::ZERO, crate::recv::FEEDBACK_DELAY),
        settled: 0,
        first_missing: 0,
        last_send: started,
        last_repair: started,
        last_heard: started,
        heard: false,
        sent_src: 0,
        sent_cod: 0,
        dropped: 0,
    };

    // No simulated loss for control frames.
    for _ in 0..CTRL_REPEAT {
        tx.wire.send(&tx.start_frame).await?;
    }
    let result = stream(&mut tx, &cfg, &padded).await;
    // Also after a failure, so that the receiver need not wait.
    for _ in 0..CTRL_REPEAT {
        tx.wire.send(&build_end_frame()).await?;
    }
    result?;

    let elapsed = started.elapsed();
    let mb_per_s = file_size as f64 / 1_000_000.0 / elapsed.as_secs_f64();
    println!();
    println!(
        "✓ sent {file_size} bytes, all acknowledged, in {:.3} s ({:.2} MB/s)",
        elapsed.as_secs_f64(),
        mb_per_s
    );
    println!(
        "  source pkts={}  coded pkts={}  dropped(simulated)={}",
        tx.sent_src, tx.sent_cod, tx.dropped
    );
    println!("  encoder generation={}", tx.encoder.generation());

    Ok(())
}

/// Send all symbols and wait until the receiver has them.
async fn stream<F: FecRateController>(
    tx: &mut Sender<F>,
    cfg: &Config,
    padded: &[u8],
) -> anyhow::Result<()> {
    for (i, chunk) in padded.chunks_exact(cfg.symbol_size).enumerate() {
        tx.drain_feedback();
        tx.wait_for_window(cfg.window - 1).await?;
        tx.send_source(Bytes::copy_from_slice(chunk)).await?;

        // ALTC: emit one extra targeted coded packet per symbol.
        let extra = match cfg.altc {
            AltcMode::None => None,
            AltcMode::Recent => tx.encoder.generate_coded_recent(cfg.altc_recent)?,
            AltcMode::PerReceiver => tx.encoder.generate_coded_for_receiver(RECEIVER)?,
        };
        if let Some(pkt) = extra {
            tx.send(pkt).await?;
        }

        // Feedback is only noticed when the runtime gets to look for it.
        if i % 32 == 31 {
            tokio::task::yield_now().await;
        }
    }
    tx.wait_for_window(0).await
}

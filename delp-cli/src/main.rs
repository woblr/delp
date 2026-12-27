//! `delp` — command-line tool for the delp FEC library.
//!
//! Transfer a file over a lossy UDP link, measure codec throughput,
//! and run live demos of delp's ALTC and Generation-Rotation extensions.

use clap::{Parser, Subcommand, ValueEnum};
use delp::links::Spread;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

mod bench;
mod demo;
mod recv;
mod send;
mod sim;
mod tunnel;
mod wire;

#[derive(Parser)]
#[command(name = "delp", version, about = "delp FEC — CLI test harness")]
#[command(long_about = "\
delp is a pure-Rust forward-error-correction library.  This CLI exposes:

  send / recv      file transfer over UDP with simulated packet loss
  tunnel           carry other programs' UDP datagrams over a lossy link
  keygen           key to encrypt transfers and tunnels with
  sim              recovery and latency over a simulated lossy network
  bench            encoder + decoder throughput (MB/s)
  demo altc        live wire-size proof of Adaptive Loss-Targeted Coding
  demo generation  multi-cycle Cauchy session past the RFC 9407 cap
")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Strategy {
    Vandermonde,
    Cauchy,
}

impl Strategy {
    pub fn into_delp(self) -> delp::config::MatrixStrategy {
        match self {
            Strategy::Vandermonde => delp::config::MatrixStrategy::Vandermonde,
            Strategy::Cauchy => delp::config::MatrixStrategy::Cauchy,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum FieldArg {
    Gf16,
    Gf256,
}

impl FieldArg {
    fn into_delp(self) -> delp::config::Field {
        match self {
            FieldArg::Gf16 => delp::config::Field::Gf2_4,
            FieldArg::Gf256 => delp::config::Field::Gf2_8,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum AltcMode {
    /// Cover the entire window (RFC 9407 default).
    None,
    /// Cover the most-recent N symbols (`--altc-recent N`).
    Recent,
    /// Per-receiver coding: only symbols not yet ACK'd by the receiver.
    PerReceiver,
}

#[derive(Subcommand)]
enum Command {
    /// Send a file through delp over UDP, optionally simulating loss.
    Send {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        dest: SocketAddr,
        #[arg(long, default_value = "1024")]
        symbol_size: usize,
        /// Symbols in flight at most; limits throughput to window / round-trip time.
        /// Default: 1024, or 128 with Cauchy.
        #[arg(long)]
        window: Option<usize>,
        /// Fixed FEC redundancy ratio numer:denom — e.g. "1:2" = one coded per
        /// two source.  Default: adapt to the measured loss.
        #[arg(long)]
        fec: Option<String>,
        /// Galois field strategy.
        #[arg(long, value_enum, default_value_t = Strategy::Vandermonde)]
        strategy: Strategy,
        /// Adaptive Loss-Targeted Coding mode.
        #[arg(long, value_enum, default_value_t = AltcMode::None)]
        altc: AltcMode,
        /// `--altc-recent N` is only used when `--altc recent`.
        #[arg(long, default_value = "8")]
        altc_recent: usize,
        /// Drop a fraction of source and coded packets before they hit the wire (0.0..=1.0).
        #[arg(long, default_value = "0.0")]
        loss_rate: f64,
        /// Give up after this many seconds without a sign of the receiver.
        #[arg(long, default_value = "10")]
        timeout_secs: u64,
        /// Encrypt and authenticate the transfer with the key in this file, which
        /// `delp recv` needs too.  See `delp keygen`.
        #[arg(long, value_name = "FILE")]
        key_file: Option<PathBuf>,
    },
    /// Receive a file sent by `delp send`.
    Recv {
        #[arg(long)]
        bind: SocketAddr,
        #[arg(long)]
        output: PathBuf,
        /// Inactivity timeout in seconds before bailing out.
        #[arg(long, default_value = "30")]
        timeout_secs: u64,
        /// Only accept a transfer encrypted with the key in this file.
        #[arg(long, value_name = "FILE")]
        key_file: Option<PathBuf>,
    },
    /// Carry the UDP datagrams of other programs over a lossy link, encrypted.
    Tunnel {
        #[command(subcommand)]
        end: TunnelCmd,
    },
    /// Write a new random key for `--key-file` to a file.
    Keygen {
        /// Must not exist yet.
        file: PathBuf,
    },
    /// Encoder + decoder throughput benchmark.
    Bench {
        #[arg(long, default_value = "1024")]
        symbol_size: usize,
        #[arg(long, default_value = "64")]
        window: usize,
        #[arg(long, default_value = "10000")]
        symbols: usize,
        #[arg(long, value_enum, default_value_t = Strategy::Vandermonde)]
        strategy: Strategy,
        #[arg(long, value_enum, default_value_t = FieldArg::Gf256)]
        field: FieldArg,
        /// Drop this fraction of source packets before decoding (0.0..=1.0).
        #[arg(long, default_value = "0.0")]
        loss_rate: f64,
    },
    /// Measure recovery and latency over a simulated lossy network.
    Sim {
        #[arg(long, default_value = "10000")]
        symbols: u32,
        /// Independent runs to combine.
        #[arg(long, default_value = "10")]
        runs: u64,
        #[arg(long, default_value = "32")]
        symbol_size: usize,
        /// Bytes of data per symbol, uniform between two numbers; zeros make up
        /// the rest (default: full symbols).  Also reports the bytes sent.
        #[arg(long, value_name = "MIN:MAX")]
        data: Option<String>,
        /// Leave those zeros out of the packets.
        #[arg(long)]
        trim: bool,
        #[arg(long, default_value = "32")]
        window: usize,
        /// Field of the coefficients.
        #[arg(long, value_enum, default_value_t = FieldArg::Gf256)]
        field: FieldArg,
        /// FEC redundancy ratio numer:denom.
        #[arg(long, default_value = "1:4")]
        fec: String,
        /// Adapt the redundancy to feedback instead of using --fec.  The value
        /// scales the measured loss rate to the proactive redundancy.
        #[arg(long, value_name = "MARGIN", conflicts_with = "fec")]
        hybrid: Option<f64>,
        /// Packets received per feedback packet sent.
        #[arg(long, default_value = "16")]
        feedback_every: u32,
        /// Send feedback when symbols go missing and then every N packets until
        /// none are; --feedback-every applies the rest of the time.
        #[arg(long, value_name = "N")]
        feedback_busy: Option<u32>,
        /// Send repair as soon as feedback asks for it, not along with the next
        /// symbol.
        #[arg(long)]
        repair_at_once: bool,
        /// Also send a coded packet when no symbol has followed the last one for
        /// this many milliseconds, once 0.5 % loss was measured.
        #[arg(long, value_name = "MS")]
        fill_gaps_ms: Option<f64>,
        /// Average packet loss rate.
        #[arg(long, default_value = "0.05")]
        loss: f64,
        /// Mean length of a loss burst in packets (default: independent losses).
        #[arg(long)]
        burst: Option<f64>,
        /// Mean time in milliseconds for which a link loses everything, however
        /// many packets that are.
        #[arg(long, value_name = "MS", conflicts_with = "burst")]
        burst_ms: Option<f64>,
        /// Add a second link with losses of its own, and send this over it.
        #[arg(long, value_enum)]
        spread: Option<sim::Spread>,
        /// Average packet loss rate of the second link (default: as the first).
        #[arg(long, requires = "spread")]
        second_loss: Option<f64>,
        /// One-way delay of the second link (default: as the first).
        #[arg(long, value_name = "MS", requires = "spread")]
        second_delay_ms: Option<f64>,
        /// Receivers of the same packets, as with multicast, each with losses of its
        /// own.  Only the overhead counts packets once, the rest is over all receivers.
        #[arg(long, default_value = "1", conflicts_with = "spread")]
        receivers: u32,
        /// Average packet loss rate of all receivers but the first (default: as the
        /// first).
        #[arg(long, value_name = "LOSS", requires = "receivers")]
        others_loss: Option<f64>,
        /// Let all receivers but the first join only when this many symbols were sent.
        #[arg(long, value_name = "SYMBOLS", requires = "receivers")]
        join_after: Option<u32>,
        /// Let receivers wait before they send feedback, for a random time of up to
        /// this many milliseconds while symbols are missing.
        #[arg(long, value_name = "MS")]
        feedback_wait_ms: Option<f64>,
        /// Milliseconds between source symbols.
        #[arg(long, default_value = "1.0")]
        interval_ms: f64,
        /// One-way delay in milliseconds.
        #[arg(long, default_value = "25.0")]
        delay_ms: f64,
        /// Extra random delay per packet in milliseconds; causes reordering.
        #[arg(long, default_value = "0.0")]
        jitter_ms: f64,
        /// Give up on missing symbols once they have held up a later one for
        /// this many milliseconds (default: wait as long as they are recoverable).
        #[arg(long, value_name = "MS")]
        max_wait_ms: Option<f64>,
        /// Deliver each symbol as soon as it is there instead of in order.
        #[arg(long)]
        unordered: bool,
        /// Also report the symbols not delivered within this many milliseconds
        /// of being submitted, as a player with that much delay would see it.
        #[arg(long, value_name = "MS")]
        playout_ms: Option<f64>,
        #[arg(long, default_value = "1")]
        seed: u64,
        /// Only simulate this strategy (default: all).
        #[arg(long, value_enum)]
        strategy: Option<Strategy>,
    },
    /// Live demos of delp-specific features.
    Demo {
        #[command(subcommand)]
        what: DemoCmd,
    },
}

#[derive(Subcommand)]
enum TunnelCmd {
    /// The end near the programs: takes their datagrams and calls the other end.
    Connect {
        /// Where programs send to instead of to the service.
        #[arg(long)]
        listen: SocketAddr,
        /// Address of the end that runs `delp tunnel serve`.
        #[arg(long)]
        peer: SocketAddr,
        /// Use a second link, too, and go on without a pause when either fails: the
        /// IP address of the network interface that it begins at, or on Linux its
        /// name, which also works after its address has changed.  The system chooses
        /// the first link.
        #[arg(long, value_name = "ADDR|INTERFACE")]
        second_link: Option<tunnel::Origin>,
        /// Address of the serving end over the second link (default: the same).
        #[arg(long, value_name = "ADDR")]
        second_peer: Option<SocketAddr>,
        #[command(flatten)]
        options: TunnelOptions,
    },
    /// The end near the service: waits for any number of other ends.
    Serve {
        /// Where the other ends connect to.
        #[arg(long)]
        bind: SocketAddr,
        /// Address of the service.
        #[arg(long)]
        forward: SocketAddr,
        #[command(flatten)]
        options: TunnelOptions,
    },
}

#[derive(clap::Args)]
struct TunnelOptions {
    /// The key that both ends share.  See `delp keygen`.
    #[arg(long, value_name = "FILE")]
    key_file: PathBuf,
    /// Datagrams of up to 6 bytes less than this take one packet, longer ones
    /// several.  Packets are usually up to 80 bytes longer than this.
    #[arg(long, default_value = "1360")]
    symbol_size: usize,
    /// Packets that can still be repaired.  Should cover several round trips, and
    /// the moments in which a busy machine does not run the tunnel.
    #[arg(long, default_value = "1024")]
    window: usize,
    /// Repair packets per datagram at most, on average.  Keeps the tunnel from
    /// making things worse on a link that is full.  Raise it if the link loses
    /// more than a quarter of the packets even when it is not.
    #[arg(long, value_name = "RATIO", default_value = "0.5")]
    max_overhead: f64,
    /// Kilobits per second at most for extra repair packets while datagrams are
    /// more than 8 ms apart, once the link loses some.  Without them, the loss of
    /// a datagram is only noticed when a later one arrives.
    #[arg(long, value_name = "KBPS", default_value = "128")]
    gap_kbps: u32,
    /// Give each datagram a packet of its own, even if several wait to be sent and
    /// would fit into one.  Takes more packets and bytes, but a lost packet costs
    /// less.
    #[arg(long)]
    no_sharing: bool,
    /// Send everything over both links if there are two, instead of over the one
    /// that works better.  Loses the least, for twice the packets.  Concerns what
    /// this end sends.
    #[arg(long)]
    duplicate: bool,
    /// Send datagrams over both links in turn if there are two and both are good,
    /// so that fewer of them are lost at once.  Concerns what this end sends.
    #[arg(long, conflicts_with = "duplicate")]
    balance: bool,
    /// Connect anew after this many seconds without a sign of the other end.
    #[arg(long, default_value = "10")]
    timeout_secs: u64,
    /// Print every this many seconds what each session has sent, received and
    /// repaired since the last time (0: never).
    #[arg(long, default_value = "0", value_name = "SECS")]
    stats_secs: u64,
}

impl TunnelOptions {
    fn with(self, role: tunnel::Role) -> anyhow::Result<tunnel::Config> {
        Ok(tunnel::Config {
            role,
            key: wire::read_key(&self.key_file)?,
            symbol_size: self.symbol_size,
            window: self.window,
            max_overhead: self.max_overhead,
            gap_kbps: self.gap_kbps,
            sharing: !self.no_sharing,
            spread: match (self.duplicate, self.balance) {
                (true, _) => Spread::Duplicate,
                (_, true) => Spread::Balance,
                _ => Spread::Switch,
            },
            silence: Duration::from_secs(self.timeout_secs),
            stats_every: Duration::from_secs(self.stats_secs),
        })
    }
}

#[derive(Subcommand)]
enum DemoCmd {
    /// Compare wire size and matrix-row weight: full-window vs ALTC.
    Altc {
        #[arg(long, default_value = "32")]
        window: usize,
        #[arg(long, default_value = "1024")]
        symbol_size: usize,
        #[arg(long, default_value = "8")]
        cover: usize,
    },
    /// Drive a Cauchy session past the RFC 9407 128-packet cap and prove
    /// that delp's generation-rotation extension keeps it going.
    Generation {
        #[arg(long, default_value = "12")]
        symbols: usize,
        #[arg(long, default_value = "1200")]
        coded: u32,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Command::Send {
            file,
            dest,
            symbol_size,
            window,
            fec,
            strategy,
            altc,
            altc_recent,
            loss_rate,
            timeout_secs,
            key_file,
        } => {
            let fec = fec.as_deref().map(parse_fec_ratio).transpose()?;
            let window = window.unwrap_or(match strategy {
                Strategy::Vandermonde => 1024,
                Strategy::Cauchy => 128,
            });
            send::run(send::Config {
                file,
                dest,
                symbol_size,
                window,
                fec,
                strategy,
                altc,
                altc_recent,
                loss_rate,
                silence: Duration::from_secs(timeout_secs),
                key: key_file.as_deref().map(wire::read_key).transpose()?,
            })
            .await
        }
        Command::Recv {
            bind,
            output,
            timeout_secs,
            key_file,
        } => {
            let key = key_file.as_deref().map(wire::read_key).transpose()?;
            recv::run(bind, output, Duration::from_secs(timeout_secs), key).await
        }
        Command::Tunnel { end } => {
            let cfg = match end {
                TunnelCmd::Connect {
                    listen,
                    peer,
                    second_link,
                    second_peer,
                    options,
                } => {
                    let two = second_link.is_some() || second_peer.is_some();
                    options.with(tunnel::Role::Connect {
                        listen,
                        first: tunnel::Path { from: None, peer },
                        second: two.then(|| tunnel::Path {
                            from: second_link,
                            peer: second_peer.unwrap_or(peer),
                        }),
                    })?
                }
                TunnelCmd::Serve {
                    bind,
                    forward,
                    options,
                } => options.with(tunnel::Role::Serve { bind, forward })?,
            };
            tunnel::run(cfg).await
        }
        Command::Keygen { file } => wire::write_key(&file),
        Command::Bench {
            symbol_size,
            window,
            symbols,
            strategy,
            field,
            loss_rate,
        } => bench::run(symbol_size, window, symbols, strategy, field, loss_rate),
        Command::Sim {
            symbols,
            runs,
            symbol_size,
            data,
            trim,
            window,
            field,
            fec,
            hybrid,
            feedback_every,
            feedback_busy,
            repair_at_once,
            fill_gaps_ms,
            loss,
            burst,
            burst_ms,
            spread,
            second_loss,
            second_delay_ms,
            receivers,
            others_loss,
            join_after,
            feedback_wait_ms,
            interval_ms,
            delay_ms,
            jitter_ms,
            max_wait_ms,
            unordered,
            playout_ms,
            seed,
            strategy,
        } => {
            let us = |ms: f64| (ms * 1000.0) as u64;
            let burst_at = |loss| burst.unwrap_or_else(|| sim::independent_burst(loss));
            let sc = sim::Scenario {
                symbols,
                symbol_size,
                data: match data {
                    Some(range) => parse_range(&range)?,
                    None => (symbol_size, symbol_size),
                },
                trim,
                window,
                field: field.into_delp(),
                rate: match hybrid {
                    Some(margin) => sim::Rate::Hybrid(margin),
                    None => {
                        let (n, d) = parse_fec_ratio(&fec)?;
                        sim::Rate::Fixed(n, d)
                    }
                },
                feedback_every,
                feedback_busy,
                repair_at_once,
                fill_gaps_us: fill_gaps_ms.map(us),
                loss,
                burst: burst_at(loss),
                burst_us: burst_ms.map(|ms| ms * 1000.0),
                second_link: spread.map(|spread| {
                    let loss = second_loss.unwrap_or(loss);
                    sim::SecondLink {
                        spread,
                        loss,
                        burst: burst_at(loss),
                        delay_us: us(second_delay_ms.unwrap_or(delay_ms)),
                    }
                }),
                receivers,
                others_loss,
                join_after,
                feedback_wait_us: feedback_wait_ms.map(us),
                interval_us: us(interval_ms),
                delay_us: us(delay_ms),
                jitter_us: us(jitter_ms),
                max_wait_us: max_wait_ms.map(us),
                unordered,
                seed,
            };
            let strategies = strategy.map_or(Strategy::value_variants().to_vec(), |s| vec![s]);
            sim::run(&sc, &strategies, runs, playout_ms.map(us))
        }
        Command::Demo { what } => match what {
            DemoCmd::Altc {
                window,
                symbol_size,
                cover,
            } => demo::altc(window, symbol_size, cover),
            DemoCmd::Generation { symbols, coded } => demo::generation(symbols, coded),
        },
    }
}

fn parse_range(s: &str) -> anyhow::Result<(usize, usize)> {
    let (min, max) = s
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("a range must be MIN:MAX, e.g. 60:200"))?;
    Ok((min.trim().parse()?, max.trim().parse()?))
}

fn parse_fec_ratio(s: &str) -> anyhow::Result<(usize, usize)> {
    let mut parts = s.splitn(2, ':');
    let n: usize = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing FEC numerator"))?
        .trim()
        .parse()?;
    let d: usize = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("FEC ratio must be N:D, e.g. 1:2"))?
        .trim()
        .parse()?;
    if d == 0 {
        anyhow::bail!("FEC denominator must be > 0");
    }
    Ok((n, d))
}

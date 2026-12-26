//! `delp recv` — receives a file sent by `delp send`.
//!
//! Listens for the START control frame, builds a delp decoder matched to
//! that session, then absorbs source + coded packets until the file is
//! complete, giving up shortly after the END frame or when the inactivity
//! timeout fires.  Once complete, it keeps acknowledging until the sender knows.
//!  The SHA-256 of the reconstructed file must match the
//! digest from the START frame before anything is written to disk.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context};
use bytes::Bytes;
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::time::{timeout, Instant};

use delp::codec::decoder::Decoder;
use delp::codec::DecoderEvent;
use delp::config::DecoderConfig;
use delp::policy::defaults::LossAwareFeedbackPolicy;
use delp::transport::SecureSocket;
use delp::wire::DelpPacket;

use crate::send::{CTRL_END, CTRL_START};
use crate::wire::Wire;

const MAGIC: &[u8; 4] = b"DELP";
const RX_BUF: usize = 65_536;
/// How long to wait for stragglers once END has been seen.
const END_GRACE: Duration = Duration::from_millis(500);

/// How long the sender may be quiet before it is told where things stand.  It
/// may be waiting for an acknowledgement that the feedback policy held back.
pub const FEEDBACK_DELAY: Duration = Duration::from_millis(5);
/// How long to keep acknowledging a complete file if END never arrives.
const LINGER: Duration = Duration::from_secs(1);

struct Session {
    symbol_size: usize,
    n_symbols: u32,
    file_size: u64,
    sha256: [u8; 32],
}

fn parse_start(buf: &[u8]) -> anyhow::Result<Session> {
    if buf.len() < 4 + 4 + 4 + 8 + 32 {
        anyhow::bail!("START frame too short ({} B)", buf.len());
    }
    // Layout (see `build_start_frame` in send.rs).  Byte 3 of the magic is
    // overwritten with the frame type:
    //   [0..3]='DEL' [3]=CTRL_START [4]=version [5]=0 [6..8]=symbol_size BE
    //   [8..12]=n_symbols BE [12..20]=file_size BE [20..52]=sha256
    if buf[0..3] != MAGIC[0..3] || buf[3] != CTRL_START {
        anyhow::bail!("malformed START frame header");
    }
    let version = buf[4];
    if version != 1 {
        anyhow::bail!("unsupported START version {version}");
    }
    let symbol_size = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let n_symbols = u32::from_be_bytes(buf[8..12].try_into().unwrap());
    let file_size = u64::from_be_bytes(buf[12..20].try_into().unwrap());
    if symbol_size == 0 || file_size.div_ceil(symbol_size as u64) != u64::from(n_symbols) {
        anyhow::bail!("inconsistent START frame: {n_symbols} × {symbol_size} B for {file_size} B");
    }
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&buf[20..52]);
    Ok(Session {
        symbol_size,
        n_symbols,
        file_size,
        sha256,
    })
}

/// Returns the session if `datagram` begins one.
fn on_start(datagram: &[u8], from: SocketAddr) -> Option<Session> {
    if datagram.get(3) != Some(&CTRL_START) {
        return None;
    }
    match parse_start(datagram) {
        Ok(s) => {
            println!(
                "  session: {} symbols × {} B = {} bytes  (peer {from})",
                s.n_symbols, s.symbol_size, s.file_size
            );
            Some(s)
        }
        // Not ours, or corrupted: keep listening.
        Err(e) => {
            eprintln!("  ignoring START from {from}: {e}");
            None
        }
    }
}

pub async fn run(
    bind: SocketAddr,
    output: PathBuf,
    inactivity: Duration,
    key: Option<[u8; 32]>,
) -> anyhow::Result<()> {
    // Build the socket via socket2 so we can crank up SO_RCVBUF before
    // the kernel hands us the bound fd.  Loopback floods at >100 MB/s,
    // and the default 208 KB receive buffer drops packets long before
    // the user-space loop can drain them.
    let domain = match bind {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let s2 = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .with_context(|| format!("creating UDP socket for {bind}"))?;
    // 16 MB receive buffer — kernel may cap to net.core.rmem_max.
    s2.set_recv_buffer_size(16 * 1024 * 1024).ok();
    s2.set_nonblocking(true)?;
    s2.bind(&bind.into())
        .with_context(|| format!("binding {bind}"))?;
    let std_sock: std::net::UdpSocket = s2.into();
    let socket = UdpSocket::from_std(std_sock)?;
    let actual = socket.local_addr()?;
    println!("delp recv  listening on {actual} → {}", output.display());

    let mut buf = vec![0u8; RX_BUF];

    // 1) Wait for the START frame.  With a key, only from a sender that has it.
    let (session, mut wire) = match key {
        Some(key) => {
            let mut socket = SecureSocket::accept(socket, &key, inactivity).await?;
            let session = loop {
                let n = timeout(inactivity, socket.recv(&mut buf))
                    .await
                    .map_err(|_| anyhow!("timed out waiting for START"))??;
                if let Some(session) = on_start(&buf[..n], socket.remote()) {
                    break session;
                }
            };
            (session, Wire::Sealed(socket))
        }
        None => loop {
            let (n, peer) = timeout(inactivity, socket.recv_from(&mut buf))
                .await
                .map_err(|_| anyhow!("timed out waiting for START"))??;
            if let Some(session) = on_start(&buf[..n], peer) {
                break (session, Wire::plain(socket, peer));
            }
        },
    };

    // 2) Build the matched decoder.
    let dec_cfg = DecoderConfig::builder(session.symbol_size).build()?;
    let mut decoder = Decoder::new(dec_cfg, LossAwareFeedbackPolicy::new(4, 16));
    let epoch = Instant::now();

    let mut symbols: BTreeMap<u32, Bytes> = BTreeMap::new();
    let mut pkts_in = 0u64;
    // After END, packets that were overtaken by it may still trickle in.
    let mut wait = inactivity;

    // 3) Receive loop.
    while (symbols.len() as u32) < session.n_symbols {
        let mut received = timeout(FEEDBACK_DELAY.min(wait), wire.recv(&mut buf)).await;
        if received.is_err() {
            // What it wants to report is part of the feedback that follows.
            let _ = decoder.handle_timeout(epoch.elapsed());
            let _ = wire.send(&decoder.feedback()).await;
            received = timeout(wait, wire.recv(&mut buf)).await;
        }
        let n = match received {
            Ok(r) => r?,
            Err(_) => anyhow::bail!(
                "transfer incomplete: {} of {} symbols did not arrive",
                session.n_symbols - symbols.len() as u32,
                session.n_symbols
            ),
        };
        if n < 4 {
            continue;
        }
        pkts_in += 1;
        decoder.set_time(epoch.elapsed());

        let events = match buf[3] {
            CTRL_END => {
                wait = END_GRACE.min(inactivity);
                continue;
            }
            CTRL_START => continue, // repeated START
            _ => match DelpPacket::parse(&buf[..n]) {
                Ok(DelpPacket::Source(p)) => decoder.handle_source(&p),
                Ok(DelpPacket::Coded(p)) => decoder.handle_coded(&p),
                _ => continue,
            },
        };
        for ev in events.unwrap_or_default() {
            match ev {
                DecoderEvent::SourceReady { id, data } if id < session.n_symbols => {
                    symbols.insert(id, data);
                }
                DecoderEvent::SendFeedback(fb) => {
                    // Best-effort: lets the sender code for what is missing.
                    let _ = wire.send(&fb).await;
                }
                _ => {}
            }
        }
    }

    // 4) Stitch the file together.
    let mut out_buf = Vec::with_capacity(symbols.len() * session.symbol_size);
    for data in symbols.values() {
        out_buf.extend_from_slice(data);
    }
    out_buf.truncate(session.file_size as usize);

    // 5) Verify SHA-256.
    let got = {
        let mut h = Sha256::new();
        h.update(&out_buf);
        let d = h.finalize();
        let mut a = [0u8; 32];
        a.copy_from_slice(&d);
        a
    };

    if got != session.sha256 {
        anyhow::bail!(
            "SHA-256 mismatch: the received data is corrupt, {} was not written",
            output.display()
        );
    }
    std::fs::write(&output, &out_buf).with_context(|| format!("writing {}", output.display()))?;
    println!(
        "✓ {} bytes received and verified ({} packets in)",
        out_buf.len(),
        pkts_in
    );

    // 6) The sender waits for the last acknowledgement, which may get lost.
    let done = decoder.feedback();
    let _ = wire.send(&done).await;
    while let Ok(Ok(n)) = timeout(LINGER, wire.recv(&mut buf)).await {
        if n < 4 {
            continue;
        }
        if buf[3] == CTRL_END {
            break;
        }
        let _ = wire.send(&done).await;
    }
    Ok(())
}

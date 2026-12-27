//! How much a [`Listener`](delp::transport::Listener) takes from many busy peers.
//!
//! ```text
//! cargo run --release --features secure --example many_peers -- serve 127.0.0.1:9000 10
//! cargo run --release --features secure --example many_peers -- load 127.0.0.1:9000 10 32 4000
//! ```
//!
//! The first command serves for 10 s, the second has 32 peers send 4000 symbols of
//! 1200 bytes per second each for as long.  Then the first tells how many symbols
//! arrived in the middle of that time, and how long they took.  Both have to run on
//! the same machine, as they compare its clock.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use delp::config::BackpressureMode;
use delp::transport::session::SessionBuilder;
use tokio::task::JoinSet;
use tokio::time::{interval, sleep, timeout, Instant, MissedTickBehavior};

const SYMBOL: usize = 1200;
/// At the start and at the end, which do not count.
const EDGE: Duration = Duration::from_secs(1);

type Failure = Box<dyn std::error::Error + Send + Sync>;

fn builder() -> SessionBuilder {
    SessionBuilder::new()
        .key([7; 32])
        .symbol_size(SYMBOL)
        .window_capacity(256)
        .max_overhead(0.5)
        .unordered(true)
        .backpressure(BackpressureMode::EvictOldest)
}

fn now_us() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |t| t.as_micros() as u64)
}

async fn serve(addr: SocketAddr, time: Duration) -> Result<(), Failure> {
    let mut listener = builder().listen(addr).await?;
    let delays = Arc::new(Mutex::new(Vec::new()));
    let mut sessions = JoinSet::new();
    let mut first = timeout(time, listener.accept()).await??;
    let start = Instant::now();
    let counts = start + EDGE..start + time - EDGE;
    let end = counts.end;
    loop {
        let (delays, counts) = (Arc::clone(&delays), counts.clone());
        sessions.spawn(async move {
            let mut own = Vec::new();
            while let Ok(Ok((_, data))) =
                timeout(end - Instant::now(), first.receiver_mut().recv_source()).await
            {
                if counts.contains(&Instant::now()) {
                    let sent = u64::from_le_bytes(data[..8].try_into().unwrap());
                    own.push(now_us().saturating_sub(sent));
                }
            }
            delays.lock().unwrap().append(&mut own);
        });
        first = match timeout(end - Instant::now(), listener.accept()).await {
            Ok(session) => session?,
            Err(_) => break,
        };
    }
    let peers = sessions.len();
    while sessions.join_next().await.is_some() {}
    let mut delays = std::mem::take(&mut *delays.lock().unwrap());
    delays.sort_unstable();
    let at = |q: f64| delays[((delays.len() - 1) as f64 * q) as usize] as f64 / 1000.0;
    if delays.is_empty() {
        return Err("nothing arrived".into());
    }
    println!(
        "{peers} peers, {:.0} symbols/s, delay {:.2} ms (median), {:.2} ms (p99)",
        delays.len() as f64 / (time - 2 * EDGE).as_secs_f64(),
        at(0.5),
        at(0.99)
    );
    Ok(())
}

async fn load(to: SocketAddr, time: Duration, peers: usize, rate: f64) -> Result<(), Failure> {
    let mut tasks = JoinSet::new();
    for _ in 0..peers {
        tasks.spawn(async move {
            let from = SocketAddr::new(to.ip(), 0);
            let mut session = builder().connect(from, to, EDGE * 5).await?;
            // All of them begin before the time that counts.
            let start = Instant::now();
            let mut tick = interval(Duration::from_millis(1));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut sent = 0;
            while start.elapsed() < time {
                tick.tick().await;
                let due = (start.elapsed().as_secs_f64() * rate) as u64;
                while sent < due {
                    let mut symbol = vec![0; SYMBOL];
                    symbol[..8].copy_from_slice(&now_us().to_le_bytes());
                    session
                        .sender_mut()
                        .send_source(Bytes::from(symbol))
                        .await?;
                    sent += 1;
                }
            }
            Ok::<_, Failure>(sent)
        });
        sleep(EDGE / 2 / peers as u32).await;
    }
    let mut sent = 0;
    while let Some(result) = tasks.join_next().await {
        sent += result??;
    }
    println!("sent {:.0} symbols/s", sent as f64 / time.as_secs_f64());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["serve", addr, secs] => serve(addr.parse()?, Duration::from_secs(secs.parse()?)).await,
        ["load", addr, secs, peers, rate] => {
            let time = Duration::from_secs(secs.parse()?);
            load(addr.parse()?, time, peers.parse()?, rate.parse()?).await
        }
        _ => Err("usage: many_peers serve ADDR SECS | load ADDR SECS PEERS RATE".into()),
    }
}

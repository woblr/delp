//! Sessions over two links, each of which may fail.
#![cfg(feature = "secure")]

mod common;

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use delp::links::Spread;
use delp::policy::defaults::{HybridFecRate, LossAwareFeedbackPolicy};
use delp::policy::{AnyAckPolicy, NoCongestionControl};
use delp::transport::session::SessionBuilder;
use delp::transport::{DelpSession, LinkStats, TransportError};
use tokio::net::UdpSocket;
use tokio::time::{interval, sleep, timeout, Instant};

use common::free_addr;

/// Only reached if something hangs, also on a busy machine.
const LIMIT: Duration = Duration::from_secs(30);
const DELAY: Duration = Duration::from_millis(25);
const SIZE: usize = 200;

type Session =
    DelpSession<AnyAckPolicy, NoCongestionControl, HybridFecRate, LossAwareFeedbackPolicy>;

fn builder() -> SessionBuilder {
    SessionBuilder::new()
        .symbol_size(SIZE)
        .window_capacity(1024)
        .unordered(true)
        .key([42; 32])
}

/// A link to `dest` that takes 25 ms each way while it works.
struct Relay {
    inside: SocketAddr,
    /// From the end that connects, and to it.
    up: [Arc<AtomicBool>; 2],
    carried: Arc<AtomicU64>,
    /// Loses one in this many of those from the end that connects, or none if 0.
    loses_one_in: Arc<AtomicU64>,
}

impl Relay {
    async fn new(dest: SocketAddr) -> Self {
        let bind = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
        let (inside, outside) = (bind().await, bind().await);
        let relay = Self {
            inside: inside.local_addr().unwrap(),
            up: [(); 2].map(|()| Arc::new(AtomicBool::new(true))),
            carried: Arc::default(),
            loses_one_in: Arc::default(),
        };
        let client = Arc::new(Mutex::new(dest));
        for (from, to, there) in [(&inside, &outside, true), (&outside, &inside, false)] {
            let (from, to, client) = (Arc::clone(from), Arc::clone(to), Arc::clone(&client));
            let up = Arc::clone(&relay.up[usize::from(!there)]);
            let carried = Arc::clone(&relay.carried);
            let loses = Arc::clone(&relay.loses_one_in);
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                let mut count = 0;
                loop {
                    let Ok((n, src)) = from.recv_from(&mut buf).await else {
                        continue;
                    };
                    if there {
                        *client.lock().unwrap() = src;
                    }
                    if !up.load(Ordering::Relaxed) {
                        continue;
                    }
                    count += 1;
                    let loses = loses.load(Ordering::Relaxed);
                    if there && loses > 0 && count % loses == 0 {
                        continue;
                    }
                    carried.fetch_add(1, Ordering::Relaxed);
                    let (to, raw) = (Arc::clone(&to), buf[..n].to_vec());
                    let addr = if there { dest } else { *client.lock().unwrap() };
                    tokio::spawn(async move {
                        sleep(DELAY).await;
                        let _ = to.send_to(&raw, addr).await;
                    });
                }
            });
        }
        relay
    }

    fn set_up(&self, up: bool) {
        for direction in &self.up {
            direction.store(up, Ordering::Relaxed);
        }
    }
}

/// A session of one end that has two links, unless it is told not to use the second,
/// and one that listens.
async fn pair(two: bool) -> (Session, Session, [Relay; 2]) {
    let addr = free_addr();
    let mut listener = builder().listen(addr).await.unwrap();
    let relays = [Relay::new(addr).await, Relay::new(addr).await];
    let connect = builder().connect(free_addr(), relays[0].inside, LIMIT);
    let mut client = connect.await.unwrap();
    let mut served = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    if two {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.add_link(socket, relays[1].inside).unwrap();
        timeout(LIMIT, meet(&mut client, &mut served))
            .await
            .unwrap();
    }
    (client, served, relays)
}

/// Both ends have to read for the links to be found.
async fn meet(client: &mut Session, served: &mut Session) {
    while !(client.has_two_links() && served.has_two_links()) {
        tokio::select! {
            _ = client.receiver_mut().recv_source() => unreachable!(),
            _ = served.receiver_mut().recv_source() => unreachable!(),
            () = sleep(Duration::from_millis(5)) => {}
        }
    }
}

async fn read_for(client: &mut Session, served: &mut Session, time: Duration) {
    tokio::select! {
        _ = client.receiver_mut().recv_source() => unreachable!(),
        _ = served.receiver_mut().recv_source() => unreachable!(),
        () = sleep(time) => {}
    }
}

/// Send a symbol every 5 ms for `time` while something happens to the links, and
/// return how long each took.  Fails if one is lost for good.
async fn stream(
    from: Session,
    to: Session,
    time: Duration,
    events: impl std::future::Future<Output = ()>,
) -> Vec<Duration> {
    let n = time.as_millis() as u32 / 5;
    let begin = Instant::now();
    let (mut tx, mut from_rx) = from.split();
    let (mut to_tx, mut rx) = to.split();
    let sending = async {
        let mut tick = interval(Duration::from_millis(5));
        for i in 0..n {
            tick.tick().await;
            let mut data = i.to_be_bytes().to_vec();
            data.extend((begin.elapsed().as_micros() as u64).to_be_bytes());
            data.resize(SIZE, 0);
            tx.recv_feedback().await.unwrap();
            tx.send_source(Bytes::from(data)).await.unwrap();
        }
        assert!(tx.flush(LIMIT).await.unwrap());
        std::future::pending::<()>().await
    };
    let receiving = async {
        let mut times = vec![None; n as usize];
        for _ in 0..n {
            let (id, data) = rx.recv_source().await.unwrap();
            let sent = u64::from_be_bytes(data[4..12].try_into().unwrap());
            let time = begin.elapsed().saturating_sub(Duration::from_micros(sent));
            assert_eq!(times[id as usize].replace(time), None);
        }
        times.into_iter().flatten().collect()
    };
    let everything = async {
        tokio::select! {
            times = async { tokio::join!(receiving, events).0 } => times,
            () = sending => unreachable!(),
            _ = from_rx.recv_source() => unreachable!(),
            _ = async { loop { to_tx.wait_feedback().await.unwrap() } } => unreachable!(),
        }
    };
    timeout(LIMIT, everything).await.expect("symbols are lost")
}

fn later_than(ms: u64, times: &[Duration]) -> usize {
    let limit = Duration::from_millis(ms);
    times.iter().filter(|&&time| time > limit).count()
}

/// The first link is down for a second, and then the second one is.
async fn outages(relays: &[Relay; 2]) {
    for relay in relays {
        sleep(Duration::from_millis(500)).await;
        relay.set_up(false);
        sleep(Duration::from_secs(1)).await;
        relay.set_up(true);
    }
}

const OUTAGES: Duration = Duration::from_millis(3500);

/// The longest delay of a stream through outages, and how many symbols come later
/// than 800 ms.
async fn worst(two: bool, back: bool) -> (Duration, usize) {
    let (client, served, relays) = pair(two).await;
    let (from, to) = if back {
        (served, client)
    } else {
        (client, served)
    };
    let times = stream(from, to, OUTAGES, outages(&relays)).await;
    let max = *times.iter().max().unwrap();
    println!(
        "two links: {two}, back: {back}, longest delay: {max:?}, later than 400 ms: {} of {}",
        later_than(400, &times),
        times.len()
    );
    (max, later_than(800, &times))
}

// Separate tests, as rebuilding all that a single link loses keeps a thread busy
// without optimisation, which would delay the others.

/// Shows that the outages are ones: the symbols of the first 200 ms of one second
/// come later than 800 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn one_link_alone_delays_what_it_loses() {
    let (_, late) = worst(false, false).await;
    assert!(late > 30, "{late}");
}

/// The failure of the first link is noticed after about 200 ms, and what it has lost
/// is repaired soon after.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn goes_on_when_either_link_fails() {
    let (max, late) = worst(true, false).await;
    assert!(late < 10, "{late}, {max:?}");
}

/// From the end that has not added the second link.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn the_other_end_goes_on_too() {
    let (max, late) = worst(true, true).await;
    assert!(late < 10, "{late}, {max:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn duplicates_bridge_an_outage_without_delay() {
    let (client, served, relays) = pair(true).await;
    let client = client.spread(Spread::Duplicate);
    let times = stream(client, served, OUTAGES, outages(&relays)).await;
    let slow = times.iter().filter(|&&time| time > 3 * DELAY).count();
    println!("late: {slow} of {}", times.len());
    // Some may be on a busy machine.
    assert!(slow < times.len() / 10);
    // The one that is down takes nothing, but each takes the rest.
    for relay in &relays {
        assert!(relay.carried.load(Ordering::Relaxed) > times.len() as u64 / 2);
    }
}

/// Both links are used while they work, and an outage of either is bridged.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn balance_takes_both_links_and_goes_on_when_either_fails() {
    let (client, served, relays) = pair(true).await;
    let client = client.spread(Spread::Balance);
    let before = relays.each_ref().map(|r| r.carried.load(Ordering::Relaxed));
    let times = stream(client, served, OUTAGES, outages(&relays)).await;
    let max = times.iter().max().unwrap();
    let late = later_than(800, &times);
    println!("late: {late} of {}, longest delay: {max:?}", times.len());
    assert!(late < 10, "{late}, {max:?}");
    for (relay, before) in relays.iter().zip(before) {
        let carried = relay.carried.load(Ordering::Relaxed) - before;
        assert!(carried > times.len() as u64 / 4, "{carried}");
    }
}

/// Both ends know what each link loses in each direction, also after an outage, of
/// which they cannot know anything while it lasts.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn both_ends_count_what_each_link_loses() {
    let (client, served, relays) = pair(true).await;
    let client = client.spread(Spread::Duplicate);
    let monitors = [client.monitor(), served.monitor()];
    let stats = || monitors.each_ref().map(|monitor| monitor.stats().links);
    let before = stats();
    relays[0].loses_one_in.store(4, Ordering::Relaxed);
    let during = Mutex::new(None);
    let events = async {
        sleep(Duration::from_millis(1500)).await;
        relays[1].set_up(false);
        // What was on its way has arrived.
        sleep(Duration::from_millis(200)).await;
        let start = stats();
        sleep(Duration::from_millis(1000)).await;
        *during.lock().unwrap() = Some((start, stats()));
        relays[1].set_up(true);
        // Until signs of life have taken both ways again.
        sleep(Duration::from_millis(1500)).await;
    };
    stream(client, served, Duration::from_millis(3000), events).await;
    let (start, end) = during.into_inner().unwrap().unwrap();
    let after = stats();

    for end in 0..2 {
        // From the end that connects to the other one, and back.
        let ways = |links: &[LinkStats; 2], i: usize| match end {
            0 => [links[i].sent, links[i].received],
            _ => [links[i].received, links[i].sent],
        };
        let loss = |i| {
            let (now, then) = (ways(&after[end], i), ways(&before[end], i));
            [0, 1].map(|way| now[way].loss_since(&then[way]).unwrap())
        };
        let ([there, back], [there_2, _]) = (loss(0), loss(1));
        println!("end {end}: {there:.3} there, {back:.3} back, {there_2:.3} over the second");
        assert!((0.2..0.3).contains(&there), "{there}");
        assert!(back < 0.05, "{back}");
        assert!((0.01..0.6).contains(&there_2), "{there_2}");
        // Only the end that added the link asks for answers.
        let rtt = after[end].map(|link| link.rtt);
        assert!(rtt.iter().all(|rtt| rtt.is_some() == (end == 0)), "{rtt:?}");
        assert!(rtt.iter().flatten().all(|&rtt| rtt >= 2 * DELAY));
    }
    for (start, end) in start.iter().zip(&end) {
        assert_eq!(end[1].sent.loss_since(&start[1].sent), None);
        assert_eq!(end[1].received.loss_since(&start[1].received), None);
    }
}

/// Without a listener, both ends read their own sockets.
#[tokio::test]
async fn an_accepted_session_has_two_links_too() {
    let addr = free_addr();
    let relays = [Relay::new(addr).await, Relay::new(addr).await];
    let (client, served) = tokio::join!(
        builder().connect(free_addr(), relays[0].inside, LIMIT),
        builder().accept(addr, LIMIT),
    );
    let (mut client, mut served) = (client.unwrap(), served.unwrap());
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.add_link(socket, relays[1].inside).unwrap();
    timeout(LIMIT, meet(&mut client, &mut served))
        .await
        .unwrap();
    // For good, and also what is on its way back.
    relays[0].set_up(false);
    for (from, to) in [(0, 1), (1, 0), (0, 1), (1, 0)] {
        let ends = [&mut client, &mut served];
        let message = format!("from {from}");
        ends[from]
            .sender_mut()
            .send_message(message.as_bytes())
            .await
            .unwrap();
        let [a, b] = ends;
        let (from, to) = if to == 1 { (a, b) } else { (b, a) };
        let got = async {
            tokio::select! {
                got = to.receiver_mut().recv_message() => got.unwrap(),
                _ = async { from.sender_mut().flush(LIMIT).await.unwrap();
                    std::future::pending::<()>().await } => unreachable!(),
            }
        };
        assert_eq!(timeout(LIMIT, got).await.unwrap(), message.as_bytes());
    }
}

/// As when an interface gets another address, or appears late: the session is split
/// already.
#[tokio::test]
async fn a_second_link_can_be_replaced_at_any_time() {
    let addr = free_addr();
    let mut listener = builder().listen(addr).await.unwrap();
    let relays = [Relay::new(addr).await, Relay::new(addr).await];
    let bind = || async { UdpSocket::bind("127.0.0.1:0").await.unwrap() };
    let connect = builder().connect_from(bind().await, relays[0].inside, LIMIT);
    let client = connect.await.unwrap();
    let served = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    let link = client.second_link().unwrap();
    assert_eq!(link.working(), [true, false]);

    let ((_tx, mut rx), (_served_tx, mut served_rx)) = (client.split(), served.split());
    let steps = async {
        // Nobody is there.
        link.open(bind().await, free_addr());
        sleep(Duration::from_millis(300)).await;
        assert!(!link.working()[1]);
        for _ in 0..2 {
            let socket = bind().await;
            let ours = socket.local_addr().unwrap();
            link.open(socket, relays[1].inside);
            assert!(!link.working()[1], "not before it has answered");
            while link.working() != [true; 2] {
                sleep(Duration::from_millis(5)).await;
            }
            // The one before is closed.
            link.open(bind().await, relays[1].inside);
            while UdpSocket::bind(ours).await.is_err() {
                sleep(Duration::from_millis(5)).await;
            }
        }
        // The other end sends to where the link begins now.
        relays[0].set_up(false);
        while link.working() != [false, true] {
            sleep(Duration::from_millis(5)).await;
        }
    };
    let steps = async {
        tokio::select! {
            () = steps => {}
            _ = rx.recv_source() => unreachable!(),
            _ = served_rx.recv_source() => unreachable!(),
        }
    };
    timeout(LIMIT, steps).await.unwrap();
}

/// The end that still gets something over the link has to learn that the other one
/// does not, and neither may think that it works again before it does.
#[tokio::test]
async fn a_link_that_fails_in_one_direction_is_left_out_by_both_ends() {
    let case = |link: usize, direction: usize| async move {
        let (mut client, mut served, relays) = pair(true).await;
        // Learn how long answers take.
        read_for(&mut client, &mut served, Duration::from_millis(1200)).await;
        let up = &relays[link].up[direction];
        up.store(false, Ordering::Relaxed);
        let noticed = async {
            while client.has_two_links() || served.has_two_links() {
                read_for(&mut client, &mut served, Duration::from_millis(5)).await;
            }
        };
        timeout(LIMIT, noticed).await.unwrap();
        for _ in 0..150 {
            read_for(&mut client, &mut served, Duration::from_millis(10)).await;
            assert!(!client.has_two_links() && !served.has_two_links());
        }
        up.store(true, Ordering::Relaxed);
        timeout(LIMIT, meet(&mut client, &mut served))
            .await
            .unwrap();
    };
    tokio::join!(case(0, 0), case(0, 1), case(1, 0), case(1, 1));
}

#[tokio::test]
async fn refuses_links_that_cannot_work() {
    let kind = |session: &mut Session, socket| match session.add_link(socket, free_addr()) {
        Err(TransportError::Io(e)) => e.kind(),
        other => panic!("{other:?}"),
    };
    let bind = || async { UdpSocket::bind("127.0.0.1:0").await.unwrap() };
    let (mut client, mut served, _relays) = pair(true).await;
    assert_eq!(kind(&mut client, bind().await), ErrorKind::AlreadyExists);
    assert_eq!(kind(&mut served, bind().await), ErrorKind::Unsupported);
    assert!(served.second_link().is_err());

    // Nobody could tell whose packets come over it.
    let plain = SessionBuilder::new();
    let mut plain = plain
        .build_adaptive(free_addr(), free_addr())
        .await
        .unwrap();
    assert_eq!(kind(&mut plain, bind().await), ErrorKind::Unsupported);
}

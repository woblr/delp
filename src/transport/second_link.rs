//! [`SecondLink`] — reads the socket of a second link that this end has added to a
//! session, and keeps both links open.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{interval, sleep, Instant, MissedTickBehavior};

use super::channel::Channel;
use super::demux::Inlet;
use super::routes::{DOUBT_PAUSE, SIGN_OF_LIFE};

/// How often to try while nothing has come over both links yet.
const FIRST_SIGNS: Duration = Duration::from_millis(50);
/// For how long to try that often.
const EAGER: Duration = Duration::from_secs(1);
/// Signs of life sent in quick succession when a link has failed or works again, as
/// some may get lost.
const REPEAT: u32 = 3;

/// The second link of a session, which can be opened at any time and more than once.
/// Made by [`DelpSession::second_link`](super::DelpSession::second_link), and of use
/// while the halves of the session are busy elsewhere.
#[derive(Clone)]
pub struct SecondLink {
    channel: Channel,
    inlet: Inlet,
}

impl SecondLink {
    pub(super) fn new(channel: Channel, inlet: Inlet) -> Self {
        Self { channel, inlet }
    }

    /// Use this socket, in place of that of any second link so far, whose own is
    /// closed soon after.  See [`DelpSession::add_link`](super::DelpSession::add_link)
    /// for what it has to be like.
    ///
    /// The other end follows as it does when an address changes.  Until it has
    /// answered, everything takes the first link.  Call this within a Tokio runtime.
    pub fn open(&self, socket: UdpSocket, remote: SocketAddr) {
        let socket = Arc::new(socket);
        self.channel.routes().add(Arc::clone(&socket), remote);
        tokio::spawn(run(self.channel.clone(), socket, self.inlet.clone()));
    }

    /// Whether the link that the session began with and the second one work, as far
    /// as this end can tell: something has come over them of late, and what it sends
    /// over them is answered.
    pub fn working(&self) -> [bool; 2] {
        self.channel.routes().working()
    }
}

/// Runs until both halves of the session are gone or the socket is replaced.
async fn run(channel: Channel, socket: Arc<UdpSocket>, inlet: Inlet) {
    let mut buf = vec![0u8; 65536];
    let begin = Instant::now();
    let mut last = None;
    let mut working = [false; 2];
    let mut repeat = 0;
    let mut tick = interval(FIRST_SIGNS);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = inlet.closed() => return,
            _ = tick.tick() => {
                if !channel.routes().is_second(&socket) {
                    return;
                }
                let (now, in_doubt) = {
                    let routes = channel.routes();
                    (routes.working(), routes.in_doubt())
                };
                if now != working {
                    working = now;
                    repeat = REPEAT;
                }
                let eager = begin.elapsed() < EAGER && now != [true; 2];
                let soon = eager || in_doubt || repeat > 0;
                repeat = repeat.saturating_sub(1);
                if soon || last.is_none_or(|at: Instant| at.elapsed() >= SIGN_OF_LIFE) {
                    last = Some(Instant::now());
                    show_life(&channel);
                }
            }
            () = channel.doubt.notified() => {
                let recent = last.is_some_and(|at| at.elapsed() < DOUBT_PAUSE);
                // If one is left out already, there is nothing to find out.
                if !recent && channel.routes().two_work() {
                    // If there is no answer, the next ones follow soon.
                    last = Some(Instant::now());
                    show_life(&channel);
                }
            }
            received = socket.recv_from(&mut buf) => match received {
                Ok((n, src)) => {
                    if let Some(packet) = channel.open_second(&mut buf[..n], src, &socket) {
                        inlet.put(packet, src);
                    }
                }
                // The link may be down, but the session has another one.
                Err(_) => sleep(Duration::from_millis(10)).await,
            }
        }
    }
}

/// Tells the other end which link is which, keeps NATs on the way from forgetting
/// them, and asks for an answer over each.
fn show_life(channel: &Channel) {
    let Some(signs) = channel.routes().signs_of_life() else {
        return;
    };
    for (route, packet) in &signs {
        channel.send_copy(&packet.serialise(), route);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::session::SessionBuilder;

    /// Either end may lose something, and only one of them can find out why.
    #[tokio::test]
    async fn shows_signs_of_life_early_if_either_end_is_in_doubt() {
        let limit = Duration::from_secs(30);
        let bind = || async { UdpSocket::bind("127.0.0.1:0").await.unwrap() };
        let builder = || SessionBuilder::new().key([42; 32]);
        let mut listener = builder().listen(([127, 0, 0, 1], 0).into()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connect = builder().connect_from(bind().await, addr, limit);
        let mut client = connect.await.unwrap();
        let mut served = listener.accept().await.unwrap();
        client.add_link(bind().await, addr).unwrap();
        let channels = [client.channel.clone(), served.channel.clone()];
        let signs = || channels[0].routes().signs_sent();
        let steps = async {
            while !channels.iter().all(|channel| channel.routes().two_work()) {
                sleep(Duration::from_millis(5)).await;
            }
            for channel in &channels {
                // Those of the beginning are over.
                sleep(Duration::from_millis(300)).await;
                let before = signs();
                for _ in 0..10 {
                    channel.on_doubt();
                    sleep(DOUBT_PAUSE * 3 / 2).await;
                }
                let sent = signs() - before;
                // 3 or 4 otherwise.
                assert!(sent >= 7, "{sent}");
            }
        };
        tokio::select! {
            () = steps => {}
            _ = client.receiver_mut().recv_source() => unreachable!(),
            _ = served.receiver_mut().recv_source() => unreachable!(),
        }
    }
}

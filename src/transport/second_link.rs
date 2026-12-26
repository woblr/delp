//! Reads the socket of a second link that this end has added to a session, and
//! keeps both links open.

use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{interval, sleep, Instant, MissedTickBehavior};

use crate::wire::LinkPacket;

use super::channel::Channel;
use super::demux::Inlet;
use super::routes::SIGN_OF_LIFE;

/// How often to try while nothing has come over both links yet.
const FIRST_SIGNS: Duration = Duration::from_millis(50);
/// For how long to try that often.
const EAGER: Duration = Duration::from_secs(1);

/// Runs until both halves of the session are gone.
pub(super) async fn run(channel: Channel, socket: Arc<UdpSocket>, inlet: Inlet) {
    let mut buf = vec![0u8; 65536];
    let begin = Instant::now();
    let mut last = None;
    let mut tick = interval(FIRST_SIGNS);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = inlet.closed() => return,
            _ = tick.tick() => {
                let eager = begin.elapsed() < EAGER && !channel.routes().two_work();
                if eager || last.is_none_or(|at: Instant| at.elapsed() >= SIGN_OF_LIFE) {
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
    let Some(routes) = channel.routes().own() else {
        return;
    };
    for (route, second) in routes.iter().zip([false, true]) {
        let packet = LinkPacket {
            second,
            answer: false,
        };
        channel.send_copy(&packet.serialise(), route);
    }
}

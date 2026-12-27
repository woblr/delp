//! The socket as the two halves of a session see it: datagrams go through
//! [`Channel::send`] and come through [`Channel::open`], which take care of
//! encryption and of late handshake packets.

use std::borrow::Cow;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{ready, Context, Poll};

use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
#[cfg(feature = "secure")]
use tokio::sync::Notify;

use crate::links::Via;
#[cfg(feature = "secure")]
use crate::wire::LinkPacket;

use super::contact::Contact;
use super::demux::is_feedback;
use super::handshake::Greeting;
use super::monitor::Monitor;
use super::outage::{is_unreachable, Outcomes};
use super::routes::{Route, Routes};
#[cfg(feature = "secure")]
use super::secure::{SessionKeys, OVERHEAD};

#[derive(Clone)]
pub(super) struct Channel {
    pub(super) socket: Arc<UdpSocket>,
    /// Shared by all clones.
    routes: Arc<Mutex<Routes>>,
    /// Wakes the task of the second link if this end has added it: signs of life
    /// are wanted now.  Shared by all clones.
    #[cfg(feature = "secure")]
    pub(super) doubt: Arc<Notify>,
    /// Shared by all clones.
    pub(super) contact: Contact,
    /// Shared by all clones.
    pub(super) monitor: Monitor,
    outcomes: Arc<Outcomes>,
    /// Present if the session began with a handshake.
    pub(super) greeting: Option<Arc<Greeting>>,
    /// Present if the two ends share a key.
    #[cfg(feature = "secure")]
    pub(super) keys: Option<Arc<SessionKeys>>,
    /// A listener reads the socket, for this session among others.  Datagrams
    /// then come through the [`Link`](super::demux::Link) only, opened already.
    #[cfg(feature = "secure")]
    pub(super) listener: Option<super::listener::Alive>,
}

impl Channel {
    pub(super) fn new(socket: Arc<UdpSocket>, remote: SocketAddr) -> Self {
        Self {
            socket,
            routes: Arc::new(Mutex::new(Routes::new(remote))),
            #[cfg(feature = "secure")]
            doubt: Arc::default(),
            contact: Contact::new(),
            monitor: Monitor::default(),
            outcomes: Arc::default(),
            greeting: None,
            #[cfg(feature = "secure")]
            keys: None,
            #[cfg(feature = "secure")]
            listener: None,
        }
    }

    /// The address of the other end.  If the ends share a key, this follows it:
    /// a NAT on the way may forget it, or it may move to another network.
    pub(super) fn remote(&self) -> SocketAddr {
        self.routes().get(Via::First).0.addr
    }

    pub(super) fn routes(&self) -> MutexGuard<'_, Routes> {
        self.routes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether only what the other end sealed is let through, wherever it is.
    pub(super) fn is_sealed(&self) -> bool {
        #[cfg(feature = "secure")]
        return self.keys.is_some();
        #[cfg(not(feature = "secure"))]
        false
    }

    fn has_listener(&self) -> bool {
        #[cfg(feature = "secure")]
        return self.listener.is_some();
        #[cfg(not(feature = "secure"))]
        false
    }

    /// Like that of the socket, but never ready if a listener reads it, and not
    /// disturbed by reports that an earlier datagram did not reach anyone.
    pub(super) fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<SocketAddr>> {
        if self.has_listener() {
            return Poll::Pending;
        }
        loop {
            match self.socket.poll_recv_from(cx, buf) {
                Poll::Ready(Err(e)) if is_unreachable(&e) => {}
                other => return other,
            }
        }
    }

    /// See [`Self::poll_recv_from`].
    pub(super) async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        if self.has_listener() {
            return poll_fn(|_| Poll::Pending).await;
        }
        loop {
            match self.socket.recv_from(buf).await {
                Err(e) if is_unreachable(&e) => {}
                other => return other,
            }
        }
    }

    /// See [`Self::poll_recv_from`].
    pub(super) fn try_recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        if self.has_listener() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        loop {
            match self.socket.try_recv_from(buf) {
                Err(e) if is_unreachable(&e) => {}
                other => return other,
            }
        }
    }

    /// One of two links may have failed, as something sent over it was lost.  Only the
    /// end that has added the second link finds out for sure, so the other one asks it
    /// to, with a sign of life of its own over each.
    pub(super) fn on_doubt(&self) {
        #[cfg(feature = "secure")]
        {
            let questions = {
                let mut routes = self.routes();
                if routes.has_second_socket() {
                    self.doubt.notify_one();
                    return;
                }
                routes.questions()
            };
            for (route, packet) in questions.iter().flatten() {
                self.send_link(*packet, route);
            }
        }
    }

    fn seal<'a>(&self, raw: &'a [u8]) -> Cow<'a, [u8]> {
        #[cfg(feature = "secure")]
        if let Some(keys) = &self.keys {
            return keys.seal(raw).into();
        }
        raw.into()
    }

    /// Returns the length of the datagram, or of both if it takes two links.
    ///
    /// One that the system cannot send at the moment is lost like any other,
    /// except if none was ever sent: then the address is probably wrong.
    pub(super) async fn send(&self, raw: &[u8], via: Via) -> io::Result<usize> {
        let (route, copy) = self.routes().get(via);
        let copied = copy.map_or(0, |copy| self.send_copy(raw, &copy));
        let sealed = self.seal(raw);
        self.monitor.on_datagram(route.second, sealed.len());
        let result = self.socket_of(&route).send_to(&sealed, route.addr).await;
        Ok(copied + self.settle(result, sealed.len())?)
    }

    /// See [`Self::send`].
    pub(super) fn try_send(&self, raw: &[u8], via: Via) -> io::Result<usize> {
        let (route, copy) = self.routes().get(via);
        let copied = copy.map_or(0, |copy| self.send_copy(raw, &copy));
        let sealed = self.seal(raw);
        self.monitor.on_datagram(route.second, sealed.len());
        let result = self.socket_of(&route).try_send_to(&sealed, route.addr);
        Ok(copied + self.settle(result, sealed.len())?)
    }

    /// See [`Self::send`].
    pub(super) fn poll_send(
        &self,
        cx: &mut Context<'_>,
        raw: &[u8],
        via: Via,
    ) -> Poll<io::Result<usize>> {
        let (route, copy) = self.routes().get(via);
        let sealed = self.seal(raw);
        let socket = self.socket_of(&route);
        let result = ready!(socket.poll_send_to(cx, &sealed, route.addr));
        // Only now, as it may have taken several calls.
        self.monitor.on_datagram(route.second, sealed.len());
        let copied = copy.map_or(0, |copy| self.send_copy(raw, &copy));
        Poll::Ready(Ok(copied + self.settle(result, sealed.len())?))
    }

    fn socket_of<'a>(&'a self, route: &'a Route) -> &'a UdpSocket {
        route.socket.as_ref().unwrap_or(&self.socket)
    }

    /// Send right now or not at all: the same goes over the other link, too.
    pub(super) fn send_copy(&self, raw: &[u8], route: &Route) -> usize {
        // Sealed on its own, as repetitions are rejected.
        let sealed = self.seal(raw);
        self.monitor.on_datagram(route.second, sealed.len());
        self.send_now(&sealed, route);
        sealed.len()
    }

    /// Send a sign of life or an answer to one, with what this end has counted.
    #[cfg(feature = "secure")]
    pub(super) fn send_link(&self, packet: LinkPacket, route: &Route) {
        let len = LinkPacket::FULL_SIZE + OVERHEAD;
        let packet = LinkPacket {
            counts: Some(self.monitor.on_datagram(route.second, len)),
            ..packet
        };
        self.send_now(&self.seal(&packet.serialise()), route);
    }

    fn send_now(&self, sealed: &[u8], route: &Route) {
        let result = self.socket_of(route).try_send_to(sealed, route.addr);
        if result.is_err() {
            self.outcomes.count_unsent();
        }
    }

    fn settle(&self, result: io::Result<usize>, len: usize) -> io::Result<usize> {
        self.outcomes.settle(result, len, self.greeting.is_some())
    }

    /// Datagrams that the system could not send.
    pub(super) fn unsent(&self) -> u64 {
        self.outcomes.unsent()
    }

    /// Returns the packet in a datagram from the socket, unless there is none
    /// for the session in it.
    pub(super) fn open<'a>(&self, raw: &'a mut [u8], src: SocketAddr) -> Option<&'a [u8]> {
        if let Some(greeting) = &self.greeting {
            if greeting.answer(raw, src, self.remote(), &self.socket) {
                return None;
            }
        }
        #[cfg(feature = "secure")]
        if let Some(keys) = &self.keys {
            let (packet, counter) = keys.open(raw)?;
            return self.on_genuine(packet, counter, src, None);
        }
        self.monitor.on_arrival(false, raw.len());
        self.contact.on_heard(is_feedback(raw));
        Some(raw)
    }

    /// Like [`Self::open`] for a datagram that a listener has read.  `Some(None)` if
    /// it belongs to this session, but there is nothing in it for its halves.  If it
    /// does not, it only counts as rejected if it was `expected` to.
    #[cfg(feature = "secure")]
    pub(super) fn try_open<'a>(
        &self,
        raw: &'a mut [u8],
        src: SocketAddr,
        expected: bool,
    ) -> Option<Option<&'a [u8]>> {
        let keys = self.keys.as_ref()?;
        let (packet, counter) = if expected {
            keys.open(raw)?
        } else {
            keys.try_open(raw)?
        };
        Some(self.on_genuine(packet, counter, src, None))
    }

    /// Like [`Self::open`] for a datagram from the socket of a second link.
    #[cfg(feature = "secure")]
    pub(super) fn open_second<'a>(
        &self,
        raw: &'a mut [u8],
        src: SocketAddr,
        socket: &Arc<UdpSocket>,
    ) -> Option<&'a [u8]> {
        let (packet, counter) = self.keys.as_ref()?.open(raw)?;
        self.on_genuine(packet, counter, src, Some(socket))
    }

    /// See [`SessionKeys::distance`].
    #[cfg(feature = "secure")]
    pub(super) fn distance(&self, raw: &[u8]) -> Option<u64> {
        self.keys.as_ref()?.distance(raw)
    }

    /// The other end sealed `packet`, which came from `src` to the socket of the
    /// second link or to the one that the session began with.  Returns it if it is
    /// for the halves of the session.
    #[cfg(feature = "secure")]
    fn on_genuine<'a>(
        &self,
        packet: &'a [u8],
        counter: u64,
        src: SocketAddr,
        second: Option<&Arc<UdpSocket>>,
    ) -> Option<&'a [u8]> {
        let feedback = is_feedback(packet);
        self.contact.on_heard(feedback);
        let link = LinkPacket::matches(packet).then(|| LinkPacket::parse(packet));
        let link = match link {
            Some(link) => Some(link.ok()?),
            None => None,
        };
        // An answer only goes back where it was asked for.
        let both = feedback || link.is_some_and(|link| !link.answer);
        let arrival = self
            .routes()
            .on_genuine(counter, src, second.is_some(), link, both);
        let len = packet.len() + OVERHEAD;
        self.monitor.on_arrival(arrival.second, len);
        let Some(link) = link else {
            return Some(packet);
        };
        self.monitor
            .on_link(arrival.second, link.counts, arrival.rtt);
        if !link.answer {
            let back = Route {
                socket: second.cloned(),
                addr: src,
                second: arrival.second,
            };
            let answer = LinkPacket {
                answer: true,
                deaf: false,
                ..link
            };
            self.send_link(answer, &back);
            if self.routes().has_second_socket() {
                // The other end only sends one if it has doubts.
                self.doubt.notify_one();
            }
        }
        None
    }

    /// Datagrams dropped because they were not sealed by the other end.
    pub(super) fn rejected(&self) -> u64 {
        #[cfg(feature = "secure")]
        if let Some(keys) = &self.keys {
            return keys.rejected();
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refused by the system without `SO_BROADCAST`.
    const FORBIDDEN: &str = "255.255.255.255:9";

    #[tokio::test]
    async fn what_cannot_be_sent_is_lost_unless_nothing_ever_was() {
        let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap());
        let forbidden = FORBIDDEN.parse().unwrap();
        let channel = Channel::new(Arc::clone(&socket), forbidden);
        let point_at = |addr| *channel.routes() = Routes::new(addr);
        let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fine = other.local_addr().unwrap();

        assert!(channel.send(b"one", Via::First).await.is_err());
        assert_eq!(channel.unsent(), 0);
        point_at(fine);
        channel.send(b"two", Via::First).await.unwrap();
        point_at(forbidden);
        assert_eq!(channel.send(b"three", Via::First).await.unwrap(), 5);
        let polled = poll_fn(|cx| channel.poll_send(cx, b"four", Via::First)).await;
        assert_eq!(polled.unwrap(), 4);
        assert_eq!(channel.clone().unsent(), 2);
        // Would never work.
        point_at(fine);
        let too_long = vec![0; 70_000];
        assert!(channel.send(&too_long, Via::First).await.is_err());

        channel.send(b"five", Via::First).await.unwrap();
        let mut buf = [0; 10];
        for expected in [&b"two"[..], b"five"] {
            let n = other.recv(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], expected);
        }
    }

    #[cfg(feature = "secure")]
    #[tokio::test]
    async fn only_newer_datagrams_change_the_address() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let [first, second, third] = [1, 2, 3].map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
        let channel = Channel::new(socket, first);
        let half = channel.clone();
        // Already that of the first datagram counts.
        for (counter, from, now) in [
            (0, second, second),
            (5, third, third),
            (3, second, third),
            (6, third, third),
            (7, first, first),
        ] {
            channel.on_genuine(b"packet", counter, from, None);
            assert_eq!(half.remote(), now, "{counter}");
        }
    }

    /// A connected socket is told that its datagram did not reach anyone.
    #[tokio::test]
    async fn receiving_goes_on_if_nobody_listens_yet() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let ours = socket.local_addr().unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = peer.local_addr().unwrap();
        socket.connect(addr).await.unwrap();
        drop(peer);
        let refuse = || async {
            // Tokio on Linux may not see that there is something to receive if it is
            // only an error, which the next call reports then instead of sending.
            while let Err(e) = socket.send(b"anyone?").await {
                assert!(is_unreachable(&e), "{e}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        // The system does report it.
        let plain = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        plain.connect(addr).unwrap();
        plain.send(b"anyone?").unwrap();
        plain
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        assert!(is_unreachable(&plain.recv(&mut [0; 10]).unwrap_err()));

        let channel = Channel::new(Arc::clone(&socket), addr);
        let mut buf = [0; 10];
        refuse().await;
        let e = channel.try_recv_from(&mut buf).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);

        for polled in [false, true] {
            refuse().await;
            // Later than the error is read.
            let peer = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let peer = UdpSocket::bind(addr).await.unwrap();
                peer.send_to(b"here", ours).await.unwrap();
            });
            let n = if polled {
                let mut buf = ReadBuf::new(&mut buf);
                poll_fn(|cx| channel.poll_recv_from(cx, &mut buf))
                    .await
                    .unwrap();
                buf.filled().len()
            } else {
                channel.recv_from(&mut buf).await.unwrap().0
            };
            assert_eq!(&buf[..n], b"here");
            peer.await.unwrap();
        }
    }
}

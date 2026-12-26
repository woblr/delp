//! The socket as the two halves of a session see it: datagrams go through
//! [`Channel::send_to`] and come through [`Channel::open`], which take care of
//! encryption and of late handshake packets.

use std::borrow::Cow;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use tokio::io::ReadBuf;
use tokio::net::UdpSocket;

use super::contact::Contact;
use super::demux::is_feedback;
use super::handshake::Greeting;
use super::outage::{is_unreachable, Outcomes};
#[cfg(feature = "secure")]
use super::secure::SessionKeys;

#[derive(Clone)]
pub(super) struct Channel {
    pub(super) socket: Arc<UdpSocket>,
    /// Shared by all clones.
    remote: Arc<Mutex<Remote>>,
    /// Shared by all clones.
    pub(super) contact: Contact,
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

/// Where the other end is.
struct Remote {
    addr: SocketAddr,
    /// The counter of the latest datagram, which came from there.
    as_of: Option<u64>,
}

impl Channel {
    pub(super) fn new(socket: Arc<UdpSocket>, remote: SocketAddr) -> Self {
        Self {
            socket,
            remote: Arc::new(Mutex::new(Remote {
                addr: remote,
                as_of: None,
            })),
            contact: Contact::new(),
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
        self.lock_remote().addr
    }

    fn lock_remote(&self) -> std::sync::MutexGuard<'_, Remote> {
        self.remote.lock().unwrap_or_else(PoisonError::into_inner)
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

    fn seal<'a>(&self, raw: &'a [u8]) -> Cow<'a, [u8]> {
        #[cfg(feature = "secure")]
        if let Some(keys) = &self.keys {
            return keys.seal(raw).into();
        }
        raw.into()
    }

    /// A datagram that the system cannot send at the moment is lost like any other,
    /// except if none was ever sent: then the address is probably wrong.
    pub(super) async fn send_to(&self, raw: &[u8], to: SocketAddr) -> io::Result<usize> {
        let sealed = self.seal(raw);
        let result = self.socket.send_to(&sealed, to).await;
        self.settle(result, sealed.len())
    }

    /// See [`Self::send_to`].
    pub(super) fn try_send_to(&self, raw: &[u8], to: SocketAddr) -> io::Result<usize> {
        let sealed = self.seal(raw);
        let result = self.socket.try_send_to(&sealed, to);
        self.settle(result, sealed.len())
    }

    /// See [`Self::send_to`].
    pub(super) fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        raw: &[u8],
        to: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        let sealed = self.seal(raw);
        let result = self.socket.poll_send_to(cx, &sealed, to);
        result.map(|result| self.settle(result, sealed.len()))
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
            self.on_genuine(packet, counter, src);
            return Some(packet);
        }
        self.contact.on_heard(is_feedback(raw));
        Some(raw)
    }

    /// Like [`Self::open`] for a datagram that may well belong to another session.
    #[cfg(feature = "secure")]
    pub(super) fn try_open<'a>(&self, raw: &'a mut [u8], src: SocketAddr) -> Option<&'a [u8]> {
        let (packet, counter) = self.keys.as_ref()?.try_open(raw)?;
        self.on_genuine(packet, counter, src);
        Some(packet)
    }

    /// See [`SessionKeys::distance`].
    #[cfg(feature = "secure")]
    pub(super) fn distance(&self, raw: &[u8]) -> Option<u64> {
        self.keys.as_ref()?.distance(raw)
    }

    /// The other end sealed `packet`, which came from `src`.
    #[cfg(feature = "secure")]
    fn on_genuine(&self, packet: &[u8], counter: u64, src: SocketAddr) {
        self.contact.on_heard(is_feedback(packet));
        let mut remote = self.lock_remote();
        // Not one that was overtaken on its way from where the other end was before.
        if Some(counter) > remote.as_of {
            *remote = Remote {
                addr: src,
                as_of: Some(counter),
            };
        }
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
        let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fine = other.local_addr().unwrap();

        assert!(channel.send_to(b"one", forbidden).await.is_err());
        assert_eq!(channel.unsent(), 0);
        channel.send_to(b"two", fine).await.unwrap();
        assert_eq!(channel.send_to(b"three", forbidden).await.unwrap(), 5);
        let polled = poll_fn(|cx| channel.poll_send_to(cx, b"four", forbidden)).await;
        assert_eq!(polled.unwrap(), 4);
        assert_eq!(channel.clone().unsent(), 2);
        // Would never work.
        let too_long = vec![0; 70_000];
        assert!(channel.send_to(&too_long, fine).await.is_err());

        channel.send_to(b"five", fine).await.unwrap();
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
            channel.on_genuine(b"packet", counter, from);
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

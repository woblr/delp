//! Where the other end of a session is: at one address, or at the ends of two links.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::Instant;

use crate::links::Via;

/// Over each of two links, each end shows this often that the link works.
#[cfg(feature = "secure")]
pub(super) const SIGN_OF_LIFE: Duration = Duration::from_millis(500);
/// A link over which nothing has come for this long is not used while the other
/// one works.
const SILENCE: Duration = Duration::from_secs(2);
/// The same goes for one that has failed to bring this many packets which came over
/// the other one, of those that take both, and nothing else for `BEHIND`.
const MISSED: u32 = 3;
const BEHIND: Duration = Duration::from_millis(100);

/// Where a datagram goes.
pub(super) struct Route {
    /// `None` for the socket that the session began with.
    pub(super) socket: Option<Arc<UdpSocket>>,
    pub(super) addr: SocketAddr,
}

/// One link, or the only one.
struct Way {
    addr: SocketAddr,
    /// The counter of the latest datagram, which came from there.
    #[cfg(feature = "secure")]
    as_of: Option<u64>,
    heard: Instant,
    /// Packets that take both links and have come over the other one since then.
    missed: u32,
    /// Of this end, if it is not the one that the session began with.
    socket: Option<Arc<UdpSocket>>,
}

impl Way {
    fn new(addr: SocketAddr, socket: Option<Arc<UdpSocket>>) -> Self {
        Self {
            addr,
            #[cfg(feature = "secure")]
            as_of: None,
            heard: Instant::now(),
            missed: 0,
            socket,
        }
    }

    #[cfg(feature = "secure")]
    fn on_genuine(&mut self, counter: u64, src: SocketAddr) {
        // Not one that was overtaken on its way from where the other end was before.
        if Some(counter) > self.as_of {
            self.addr = src;
            self.as_of = Some(counter);
        }
        self.heard = Instant::now();
        self.missed = 0;
    }

    fn is_alive(&self) -> bool {
        let silence = self.heard.elapsed();
        silence < BEHIND || silence < SILENCE && self.missed < MISSED
    }

    fn route(&self) -> Route {
        Route {
            socket: self.socket.clone(),
            addr: self.addr,
        }
    }
}

pub(super) struct Routes {
    first: Way,
    second: Option<Way>,
}

impl Routes {
    pub(super) fn new(remote: SocketAddr) -> Self {
        Self {
            first: Way::new(remote, None),
            second: None,
        }
    }

    /// This end has a second socket for a second link.  Not used until something
    /// comes over it.  Takes the place of one that was added before.
    #[cfg(feature = "secure")]
    pub(super) fn add(&mut self, socket: Arc<UdpSocket>, remote: SocketAddr) {
        let mut way = Way::new(remote, Some(socket));
        way.heard = way.heard.checked_sub(SILENCE).unwrap_or(way.heard);
        self.second = Some(way);
    }

    /// Whether this end has added a link.
    #[cfg(feature = "secure")]
    pub(super) fn has_second_socket(&self) -> bool {
        self.second.as_ref().is_some_and(|way| way.socket.is_some())
    }

    /// Whether this is the socket of the second link, not one that was replaced.
    #[cfg(feature = "secure")]
    pub(super) fn is_second(&self, socket: &Arc<UdpSocket>) -> bool {
        let second = self.second.as_ref().and_then(|way| way.socket.as_ref());
        second.is_some_and(|second| Arc::ptr_eq(second, socket))
    }

    /// The other end sealed the datagram with this counter, which came from `src`,
    /// to the second socket or the first.  If it told the link it came over, that is
    /// `link`: `Some(true)` for the second.  `both` if it takes both links.
    #[cfg(feature = "secure")]
    pub(super) fn on_genuine(
        &mut self,
        counter: u64,
        src: SocketAddr,
        second_socket: bool,
        link: Option<bool>,
        both: bool,
    ) {
        let own = self.has_second_socket();
        if !own && link == Some(true) {
            self.second.get_or_insert_with(|| Way::new(src, None));
        }
        let Some(second) = &mut self.second else {
            return self.first.on_genuine(counter, src);
        };
        let over_second = if own {
            second_socket
        } else {
            // Both links lead to the only socket of this end.
            link.unwrap_or(second.addr == src)
        };
        let (way, other) = if over_second {
            (second, &mut self.first)
        } else {
            (&mut self.first, second)
        };
        way.on_genuine(counter, src);
        other.missed += u32::from(both);
    }

    /// Whether the first and the second link work.
    pub(super) fn working(&self) -> [bool; 2] {
        let second = self.second.as_ref();
        [self.first.is_alive(), second.is_some_and(Way::is_alive)]
    }

    /// Whether there are two links that both work.
    pub(super) fn two_work(&self) -> bool {
        self.working() == [true; 2]
    }

    /// Where a packet goes that should take these links, and where its copy does.
    pub(super) fn get(&self, via: Via) -> (Route, Option<Route>) {
        let Some(second) = &self.second else {
            return (self.first.route(), None);
        };
        match (self.first.is_alive(), second.is_alive()) {
            (true, true) => match via {
                Via::First => (self.first.route(), None),
                Via::Second => (second.route(), None),
                Via::Both => (self.first.route(), Some(second.route())),
            },
            (false, true) => (second.route(), None),
            (true, false) => (self.first.route(), None),
            // Either may be the first to work again.
            (false, false) => (self.first.route(), Some(second.route())),
        }
    }

    /// The addresses of the other end.
    #[cfg(feature = "secure")]
    pub(super) fn addresses(&self) -> impl Iterator<Item = SocketAddr> {
        let second = self.second.as_ref().map(|way| way.addr);
        [Some(self.first.addr), second].into_iter().flatten()
    }

    /// Both links, whether they work or not.  `None` if there is only one, or the
    /// other end has added the second.
    #[cfg(feature = "secure")]
    pub(super) fn own(&self) -> Option<[Route; 2]> {
        let second = self.second.as_ref().filter(|way| way.socket.is_some())?;
        Some([self.first.route(), second.route()])
    }
}

#[cfg(all(test, feature = "secure"))]
mod tests {
    use super::*;
    use tokio::time::advance;

    fn addr(port: u16) -> SocketAddr {
        ([127, 0, 0, 1], port).into()
    }

    fn ports(routes: &Routes, via: Via) -> (u16, Option<u16>) {
        let (one, copy) = routes.get(via);
        (one.addr.port(), copy.map(|route| route.addr.port()))
    }

    #[tokio::test(start_paused = true)]
    async fn an_announced_link_is_used_while_it_works() {
        let mut routes = Routes::new(addr(1));
        routes.on_genuine(1, addr(1), false, Some(false), false);
        assert_eq!(ports(&routes, Via::Second), (1, None));
        // A new address alone is no second link.
        routes.on_genuine(2, addr(3), false, None, false);
        assert_eq!(ports(&routes, Via::Both), (3, None));
        routes.on_genuine(3, addr(2), false, Some(true), false);
        assert_eq!(ports(&routes, Via::First), (3, None));
        assert_eq!(ports(&routes, Via::Second), (2, None));
        assert_eq!(ports(&routes, Via::Both), (3, Some(2)));

        // The second one goes on alone, wherever it comes from.
        advance(SILENCE / 2).await;
        routes.on_genuine(4, addr(2), false, None, false);
        routes.on_genuine(5, addr(4), false, Some(true), false);
        advance(SILENCE / 2).await;
        assert!(!routes.two_work());
        for via in [Via::First, Via::Second, Via::Both] {
            assert_eq!(ports(&routes, via), (4, None));
        }
        routes.on_genuine(6, addr(3), false, None, false);
        assert!(routes.two_work());
        // Nobody knows which one will work again first.
        advance(SILENCE).await;
        for via in [Via::First, Via::Second, Via::Both] {
            assert_eq!(ports(&routes, via), (3, Some(4)));
        }
        routes.on_genuine(7, addr(4), false, None, false);
        assert_eq!(ports(&routes, Via::First), (4, None));
    }

    /// Over a link with loss, one or two packets in a row may be missing.
    #[tokio::test(start_paused = true)]
    async fn a_link_that_falls_behind_is_left_out() {
        let mut routes = Routes::new(addr(1));
        routes.on_genuine(1, addr(2), false, Some(true), true);
        routes.on_genuine(2, addr(1), false, None, true);
        for i in 0..2 {
            advance(BEHIND).await;
            routes.on_genuine(3 + i, addr(2), false, None, true);
            // Data only takes one link, so this says nothing.
            routes.on_genuine(5 + i, addr(2), false, None, false);
            assert!(routes.two_work());
        }
        routes.on_genuine(7, addr(2), false, None, true);
        assert_eq!(ports(&routes, Via::First), (2, None));
        routes.on_genuine(8, addr(1), false, None, false);
        assert_eq!(ports(&routes, Via::First), (1, None));
        // The other one may only be a bit slower.
        for i in 0..5 {
            routes.on_genuine(9 + i, addr(1), false, None, true);
        }
        assert!(routes.two_work());
        advance(BEHIND).await;
        assert_eq!(ports(&routes, Via::Second), (1, None));
    }

    #[tokio::test(start_paused = true)]
    async fn an_own_link_is_used_once_it_answers() {
        // The clock must be able to go back.
        advance(SILENCE).await;
        let mut routes = Routes::new(addr(1));
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        // Both links lead to the same address.
        routes.add(socket, addr(1));
        assert!(!routes.two_work());
        routes.on_genuine(1, addr(1), false, None, false);
        assert!(!routes.two_work());
        routes.on_genuine(2, addr(1), true, Some(true), false);
        assert!(routes.two_work());
        assert!(routes.get(Via::First).0.socket.is_none());
        assert!(routes.get(Via::Second).0.socket.is_some());
    }
}

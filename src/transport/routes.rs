//! Where the other end of a session is: at one address, or at the ends of two links.

#[cfg(feature = "secure")]
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::Instant;

use crate::links::Via;
#[cfg(feature = "secure")]
use crate::wire::LinkPacket;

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
/// An answer to a sign of life is overdue after twice the usual time and this.  A
/// link is not used either while `MISSED` answers are.
#[cfg(feature = "secure")]
const SLACK: Duration = Duration::from_millis(50);

/// Shortest time between two times that signs of life are sent early because of a loss.
#[cfg(feature = "secure")]
pub(super) const DOUBT_PAUSE: Duration = Duration::from_millis(100);

/// Where a datagram goes.
pub(super) struct Route {
    /// `None` for the socket that the session began with.
    pub(super) socket: Option<Arc<UdpSocket>>,
    pub(super) addr: SocketAddr,
    /// Whether this is the second link.
    pub(super) second: bool,
}

/// What a genuine datagram tells about the link it came over.
#[cfg(feature = "secure")]
#[derive(Debug, PartialEq)]
pub(super) struct Arrival {
    /// Whether that is the second link.
    pub(super) second: bool,
    /// How long the answer took if it is one to a sign of life.
    pub(super) rtt: Option<Duration>,
}

/// The signs of life that this end has sent over a link.  Something may still come
/// over one that takes nothing there any more, so only the answers tell.
#[cfg(feature = "secure")]
#[derive(Default)]
struct Signs {
    /// The number of the latest one.
    number: u8,
    /// Those that neither they nor any later ones were answered, and when they were
    /// sent.
    open: VecDeque<(u8, Instant)>,
    /// How long answers take.  `None` before the first one, and if the other end is
    /// a version that does not repeat the numbers.
    rtt: Option<Duration>,
}

#[cfg(feature = "secure")]
impl Signs {
    /// Fewer than there are numbers.
    const MAX_OPEN: usize = 128;

    /// The number of one that is sent now.
    fn next(&mut self) -> u8 {
        // Earlier versions answer with 0.
        self.number = self.number.checked_add(1).unwrap_or(1);
        if self.open.len() >= Self::MAX_OPEN {
            self.open.pop_front();
        }
        self.open.push_back((self.number, Instant::now()));
        self.number
    }

    /// Returns how long it took, unless it or a later one was answered before.
    fn on_answer(&mut self, number: u8) -> Option<Duration> {
        let i = self.open.iter().position(|&(n, _)| n == number)?;
        let rtt = self.open[i].1.elapsed();
        self.open.drain(..=i);
        // Forgets slowly how long they may take.
        self.rtt = Some(self.rtt.map_or(rtt, |before| rtt.max(before * 7 / 8)));
        Some(rtt)
    }

    /// How many should have been answered by now.
    fn overdue(&self) -> usize {
        let Some(rtt) = self.rtt else {
            return 0;
        };
        let patience = rtt * 2 + SLACK;
        self.open
            .iter()
            .take_while(|(_, sent)| sent.elapsed() > patience)
            .count()
    }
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
    #[cfg(feature = "secure")]
    signs: Signs,
    /// The other end has said that nothing reaches it from here.
    #[cfg(feature = "secure")]
    refused: bool,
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
            #[cfg(feature = "secure")]
            signs: Signs::default(),
            #[cfg(feature = "secure")]
            refused: false,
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
        #[cfg(feature = "secure")]
        if self.refused || self.signs.overdue() >= MISSED as usize {
            return false;
        }
        let silence = self.heard.elapsed();
        silence < BEHIND || silence < SILENCE && self.missed < MISSED
    }

    fn route(&self, second: bool) -> Route {
        Route {
            socket: self.socket.clone(),
            addr: self.addr,
            second,
        }
    }
}

pub(super) struct Routes {
    first: Way,
    second: Option<Way>,
    /// When this end last asked the other one to show signs of life.
    #[cfg(feature = "secure")]
    asked: Option<Instant>,
}

impl Routes {
    pub(super) fn new(remote: SocketAddr) -> Self {
        Self {
            first: Way::new(remote, None),
            second: None,
            #[cfg(feature = "secure")]
            asked: None,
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
    /// to the second socket or the first.  `link` if it is a sign of life or an answer
    /// to one, which tell the link they came over.  `both` if it takes both links.
    #[cfg(feature = "secure")]
    pub(super) fn on_genuine(
        &mut self,
        counter: u64,
        src: SocketAddr,
        second_socket: bool,
        link: Option<LinkPacket>,
        both: bool,
    ) -> Arrival {
        let own = self.has_second_socket();
        let told = link.map(|link| link.second);
        if !own && told == Some(true) {
            self.second.get_or_insert_with(|| Way::new(src, None));
        }
        let Some(second) = &mut self.second else {
            self.first.on_genuine(counter, src);
            return Arrival {
                second: false,
                rtt: None,
            };
        };
        let over_second = if own {
            second_socket
        } else {
            // Both links lead to the only socket of this end.
            told.unwrap_or(second.addr == src)
        };
        let (way, other) = if over_second {
            (second, &mut self.first)
        } else {
            (&mut self.first, second)
        };
        way.on_genuine(counter, src);
        other.missed += u32::from(both);
        let mut rtt = None;
        match link {
            Some(link) if link.answer => rtt = way.signs.on_answer(link.number),
            // They may overtake each other.
            Some(link) if way.as_of == Some(counter) => way.refused = link.deaf,
            _ => {}
        }
        Arrival {
            second: over_second,
            rtt,
        }
    }

    /// Whether it takes another sign of life to tell if both links work.
    #[cfg(feature = "secure")]
    pub(super) fn in_doubt(&self) -> bool {
        let second = self.second.as_ref();
        let mut overdue = [Some(&self.first), second].map(|w| w.map_or(0, |w| w.signs.overdue()));
        overdue.sort_unstable();
        // If neither is answered, the other end may just be gone.
        overdue[0] == 0 && (1..MISSED as usize).contains(&overdue[1])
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
            return (self.first.route(false), None);
        };
        match (self.first.is_alive(), second.is_alive()) {
            (true, true) => match via {
                Via::First => (self.first.route(false), None),
                Via::Second => (second.route(true), None),
                Via::Both => (self.first.route(false), Some(second.route(true))),
            },
            (false, true) => (second.route(true), None),
            (true, false) => (self.first.route(false), None),
            // Either may be the first to work again.
            (false, false) => (self.first.route(false), Some(second.route(true))),
        }
    }

    /// The addresses of the other end.
    #[cfg(feature = "secure")]
    pub(super) fn addresses(&self) -> impl Iterator<Item = SocketAddr> {
        let second = self.second.as_ref().map(|way| way.addr);
        [Some(self.first.addr), second].into_iter().flatten()
    }

    /// What makes the end that has added the second link show signs of life at once,
    /// one for each link, as either may have failed.  `None` if this end was in doubt
    /// a moment ago already, or if there is only one link.
    #[cfg(feature = "secure")]
    pub(super) fn questions(&mut self) -> Option<[(Route, LinkPacket); 2]> {
        let second = self.second.as_ref()?;
        if self.asked.is_some_and(|at| at.elapsed() < DOUBT_PAUSE) {
            return None;
        }
        self.asked = Some(Instant::now());
        Some([(&self.first, false), (second, true)].map(|(way, second)| {
            let packet = LinkPacket {
                second,
                answer: false,
                deaf: false,
                number: 0,
                counts: None,
            };
            (way.route(second), packet)
        }))
    }

    /// The number of the latest sign of life over the first link.
    #[cfg(all(test, feature = "secure"))]
    pub(super) fn signs_sent(&self) -> u8 {
        self.first.signs.number
    }

    /// A sign of life for each link, whether it works or not.  `None` if there is only
    /// one, or the other end has added the second.
    #[cfg(feature = "secure")]
    pub(super) fn signs_of_life(&mut self) -> Option<[(Route, LinkPacket); 2]> {
        let second = self.second.as_mut().filter(|way| way.socket.is_some())?;
        Some(
            [(&mut self.first, false), (second, true)].map(|(way, second)| {
                let packet = LinkPacket {
                    second,
                    answer: false,
                    deaf: !way.is_alive(),
                    number: way.signs.next(),
                    counts: None,
                };
                (way.route(second), packet)
            }),
        )
    }
}

#[cfg(all(test, feature = "secure"))]
mod tests {
    use super::*;
    use tokio::time::advance;

    fn addr(port: u16) -> SocketAddr {
        ([127, 0, 0, 1], port).into()
    }

    fn sign(second: bool) -> Option<LinkPacket> {
        Some(LinkPacket {
            second,
            answer: false,
            deaf: false,
            number: 1,
            counts: None,
        })
    }

    fn ports(routes: &Routes, via: Via) -> (u16, Option<u16>) {
        let (one, copy) = routes.get(via);
        (one.addr.port(), copy.map(|route| route.addr.port()))
    }

    #[tokio::test(start_paused = true)]
    async fn an_announced_link_is_used_while_it_works() {
        let mut routes = Routes::new(addr(1));
        routes.on_genuine(1, addr(1), false, sign(false), false);
        assert_eq!(ports(&routes, Via::Second), (1, None));
        // A new address alone is no second link.
        routes.on_genuine(2, addr(3), false, None, false);
        assert_eq!(ports(&routes, Via::Both), (3, None));
        routes.on_genuine(3, addr(2), false, sign(true), false);
        assert_eq!(ports(&routes, Via::First), (3, None));
        assert_eq!(ports(&routes, Via::Second), (2, None));
        assert_eq!(ports(&routes, Via::Both), (3, Some(2)));

        // The second one goes on alone, wherever it comes from.
        advance(SILENCE / 2).await;
        routes.on_genuine(4, addr(2), false, None, false);
        routes.on_genuine(5, addr(4), false, sign(true), false);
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
        routes.on_genuine(1, addr(2), false, sign(true), true);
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
        routes.on_genuine(2, addr(1), true, sign(true), false);
        assert!(routes.two_work());
        assert!(routes.get(Via::First).0.socket.is_none());
        assert!(routes.get(Via::Second).0.socket.is_some());
    }

    /// Sends signs of life, of which the other end answers those over these links at
    /// once, and returns what it was told about the links.
    fn show_life(routes: &mut Routes, counter: &mut u64, answered: [bool; 2]) -> [bool; 2] {
        let signs = routes.signs_of_life().unwrap();
        for ((_, packet), _) in signs.iter().zip(answered).filter(|(_, answered)| *answered) {
            *counter += 1;
            let answer = LinkPacket {
                answer: true,
                deaf: false,
                ..*packet
            };
            routes.on_genuine(*counter, addr(1), packet.second, Some(answer), false);
        }
        signs.map(|(_, packet)| packet.deaf)
    }

    async fn with_own_link() -> Routes {
        advance(SILENCE).await;
        let mut routes = Routes::new(addr(1));
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        routes.add(socket, addr(1));
        routes
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_without_answers_is_left_out_though_something_comes_over_it() {
        let (mut routes, mut counter) = (with_own_link().await, 0);
        show_life(&mut routes, &mut counter, [true; 2]);
        assert!(routes.two_work() && !routes.in_doubt());
        for i in 0..MISSED {
            assert!(routes.two_work());
            assert_eq!(routes.in_doubt(), i > 0);
            let deaf = show_life(&mut routes, &mut counter, [false, true]);
            assert_eq!(deaf, [false; 2]);
            // Data, which is no answer.
            counter += 1;
            routes.on_genuine(counter, addr(1), false, None, false);
            advance(SLACK + Duration::from_millis(1)).await;
        }
        assert_eq!(routes.working(), [false, true]);
        assert!(!routes.in_doubt());
        let deaf = show_life(&mut routes, &mut counter, [true; 2]);
        assert_eq!(deaf, [true, false]);
        assert!(routes.two_work());
        assert_eq!(show_life(&mut routes, &mut counter, [true; 2]), [false; 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn questions_take_both_links_but_not_too_often() {
        let mut routes = Routes::new(addr(1));
        assert!(routes.questions().is_none());
        routes.on_genuine(1, addr(2), false, sign(true), true);
        let asked = routes.questions().unwrap();
        let asked = asked.map(|(route, packet)| {
            assert!(!packet.answer && !packet.deaf);
            (route.addr.port(), packet.second)
        });
        assert_eq!(asked, [(1, false), (2, true)]);
        assert!(routes.questions().is_none());
        advance(DOUBT_PAUSE).await;
        assert!(routes.questions().is_some());
    }

    /// They answer with 0 whatever they were asked.
    #[tokio::test(start_paused = true)]
    async fn missing_answers_mean_nothing_with_earlier_versions() {
        let mut routes = with_own_link().await;
        for counter in 1..300 {
            routes.signs_of_life().unwrap();
            for second in [false, true] {
                let answer = LinkPacket {
                    second,
                    answer: true,
                    deaf: false,
                    number: 0,
                    counts: None,
                };
                let counter = 2 * counter + u64::from(second);
                routes.on_genuine(counter, addr(1), second, Some(answer), false);
            }
            advance(SIGN_OF_LIFE).await;
            assert!(routes.two_work() && !routes.in_doubt());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_that_the_other_end_refuses_is_left_out() {
        let mut routes = Routes::new(addr(1));
        let deaf = |second, deaf| sign(second).map(|sign| LinkPacket { deaf, ..sign });
        routes.on_genuine(1, addr(1), false, deaf(false, false), true);
        routes.on_genuine(2, addr(2), false, deaf(true, false), true);
        assert!(routes.two_work());
        routes.on_genuine(4, addr(1), false, deaf(false, true), true);
        assert_eq!(ports(&routes, Via::First), (2, None));
        // Data does not change that, nor what was sent before.
        routes.on_genuine(5, addr(1), false, None, false);
        assert_eq!(routes.working(), [false, true]);
        routes.on_genuine(3, addr(1), false, deaf(false, false), true);
        assert_eq!(routes.working(), [false, true]);
        routes.on_genuine(6, addr(1), false, deaf(false, false), true);
        assert!(routes.two_work());
        // If neither is any good, both are tried.
        routes.on_genuine(7, addr(1), false, deaf(false, true), true);
        routes.on_genuine(8, addr(2), false, deaf(true, true), true);
        assert_eq!(ports(&routes, Via::First), (1, Some(2)));
    }
}

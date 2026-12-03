//! DHCPv4 client state machine (RFC 2131 section 4.4).
//!
//! Pure logic: time, random numbers and packets are passed in.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use crate::packet::{self, INFINITE, Lease, Mac, PacketError, Reply, Request};

const FIRST_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(64);
/// Requests for one offer before looking for servers again.
const MAX_SELECT: u32 = 4;
/// Pause after a refusal, so that a confused server is not flooded.
const AFTER_NAK: Duration = Duration::from_secs(10);
/// An endless lease is never renewed; waking up once a day is harmless.
const IDLE: Duration = Duration::from_secs(24 * 60 * 60);
/// Shortest time between renewing requests.
const MIN_RENEW: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// To the given server, or to all machines.
    Send { data: Vec<u8>, to: Option<Ipv4Addr> },
    /// Use these settings for `seconds` ([`INFINITE`]: no limit).
    Configure { lease: Lease, seconds: u32 },
    /// Stop using the address.
    Deconfigure { reason: &'static str },
}

#[derive(Debug)]
enum State {
    Discover,
    Select { offer: Lease },
    Bound(Bound),
}

#[derive(Debug)]
struct Bound {
    lease: Lease,
    t1: Option<Instant>,
    t2: Option<Instant>,
    end: Option<Instant>,
}

#[derive(Debug)]
pub struct Client<R> {
    mac: Mac,
    random: R,
    state: State,
    xid: u32,
    /// Sent in the current state.
    tries: u32,
    /// When the current exchange began.
    began: Instant,
    /// When the last request was sent: a lease counts from there.
    sent: Instant,
    next: Instant,
    /// Address to ask for, such as one used before a restart.
    wanted: Option<Ipv4Addr>,
}

impl<R: FnMut() -> u32> Client<R> {
    pub fn new(mac: Mac, wanted: Option<Ipv4Addr>, now: Instant, mut random: R) -> Self {
        Self {
            mac,
            xid: random(),
            random,
            state: State::Discover,
            tries: 0,
            began: now,
            sent: now,
            next: now,
            wanted,
        }
    }

    /// When [`Self::poll`] must be called next.
    pub fn deadline(&self) -> Instant {
        match &self.state {
            State::Bound(bound) => bound.end.map_or(self.next, |end| end.min(self.next)),
            _ => self.next,
        }
    }

    pub fn poll(&mut self, now: Instant) -> Vec<Action> {
        if let State::Bound(bound) = &self.state
            && bound.end.is_some_and(|end| now >= end)
        {
            self.wanted = Some(bound.lease.config.cidr().address());
            self.restart(now, now);
            return vec![Action::Deconfigure {
                reason: "the lease ended",
            }];
        }
        if now < self.next {
            return Vec::new();
        }
        match &self.state {
            State::Select { .. } if self.tries >= MAX_SELECT => {
                self.restart(now, now);
                self.discover(now)
            }
            State::Discover => self.discover(now),
            State::Select { offer } => {
                let request = Request::Select {
                    address: offer.config.cidr().address(),
                    server: offer.server,
                };
                self.send(request, None, now)
            }
            State::Bound(bound) if bound.t1.is_none() => {
                self.next = now + IDLE;
                Vec::new()
            }
            State::Bound(bound) => {
                let address = bound.lease.config.cidr().address();
                // Until T2 only the server of the lease is asked, then any.
                let rebinding = bound.t2.is_some_and(|t2| now >= t2);
                let to = (!rebinding).then_some(bound.lease.server);
                let until = if rebinding { bound.end } else { bound.t2 };
                let first = bound.t1.is_some_and(|t1| self.sent < t1);
                if first {
                    self.xid = (self.random)();
                    self.began = now;
                }
                let actions = self.send(Request::Extend { address }, to, now);
                // Half of the time left, but not too often.
                let left = until.map_or(MAX_RETRY, |u| u.saturating_duration_since(now));
                let wait = (left / 2).max(MIN_RENEW);
                self.next = match until {
                    Some(until) if now + wait > until => until.max(now + FIRST_RETRY),
                    _ => now + wait,
                };
                actions
            }
        }
    }

    fn discover(&mut self, now: Instant) -> Vec<Action> {
        let wanted = self.wanted;
        self.send(Request::Discover { wanted }, None, now)
    }

    /// `data` was received from a DHCP server port.
    pub fn receive(&mut self, data: &[u8], now: Instant) -> Result<Vec<Action>, PacketError> {
        let reply = packet::parse(data, self.mac, self.xid)?;
        // Nothing was asked yet, so no reply can be for us.
        if self.tries == 0 {
            return Ok(Vec::new());
        }
        Ok(match (&self.state, reply) {
            (State::Discover, Reply::Offer(offer)) => {
                self.state = State::Select { offer };
                self.tries = 0;
                self.next = now;
                self.poll(now)
            }
            (State::Select { offer }, Reply::Ack(lease))
                if lease.server == offer.server
                    && lease.config.cidr().address() == offer.config.cidr().address() =>
            {
                self.bind(lease)
            }
            (State::Select { offer }, Reply::Nak { server }) if server == offer.server => {
                self.wanted = None;
                self.restart(now, now + AFTER_NAK);
                Vec::new()
            }
            (State::Bound(bound), Reply::Ack(lease))
                if self.may_answer(bound, lease.server)
                    && lease.config.cidr().address() == bound.lease.config.cidr().address() =>
            {
                self.bind(lease)
            }
            (State::Bound(bound), Reply::Nak { server }) if self.may_answer(bound, server) => {
                self.wanted = None;
                self.restart(now, now + AFTER_NAK);
                vec![Action::Deconfigure {
                    reason: "the server refused to renew",
                }]
            }
            // Late, or not for this state.
            _ => Vec::new(),
        })
    }

    /// Only the server of the lease while renewing; any server once the request
    /// went to all of them.
    fn may_answer(&self, bound: &Bound, server: Ipv4Addr) -> bool {
        server == bound.lease.server || bound.t2.is_some_and(|t2| self.sent >= t2)
    }

    fn bind(&mut self, lease: Lease) -> Vec<Action> {
        let at = |seconds: u32| {
            (lease.seconds != INFINITE)
                .then(|| self.sent.checked_add(Duration::from_secs(seconds.into())))
                .flatten()
        };
        let bound = Bound {
            t1: at(lease.t1),
            t2: at(lease.t2),
            end: at(lease.seconds),
            lease: lease.clone(),
        };
        self.next = bound.t1.unwrap_or(self.sent + IDLE);
        self.state = State::Bound(bound);
        self.tries = 0;
        let seconds = lease.seconds;
        vec![Action::Configure { lease, seconds }]
    }

    fn restart(&mut self, now: Instant, next: Instant) {
        self.state = State::Discover;
        self.xid = (self.random)();
        self.tries = 0;
        self.began = now;
        self.next = next;
    }

    fn send(&mut self, request: Request, to: Option<Ipv4Addr>, now: Instant) -> Vec<Action> {
        let elapsed = now.saturating_duration_since(self.began).as_secs();
        let seconds = u16::try_from(elapsed).unwrap_or(u16::MAX);
        let data = packet::build(request, self.mac, self.xid, seconds);
        let wait = 2u32
            .checked_pow(self.tries)
            .and_then(|factor| FIRST_RETRY.checked_mul(factor))
            .map_or(MAX_RETRY, |w| w.min(MAX_RETRY));
        // Up to one second of difference, so that machines that start together
        // do not stay in step.
        let jitter = Duration::from_millis(u64::from((self.random)() % 1000));
        self.tries = self.tries.saturating_add(1);
        self.sent = now;
        self.next = now + wait + jitter;
        vec![Action::Send { data, to }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::tests::{MAC, ip, message};

    /// Seconds.
    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    type TestClient = Client<Box<dyn FnMut() -> u32>>;

    fn client(now: Instant) -> TestClient {
        let mut n = 0;
        let random = move || {
            n += 1000;
            n
        };
        Client::new(MAC, None, now, Box::new(random))
    }

    /// Kind of message and destination of the only action.
    fn sent(actions: &[Action]) -> (u8, Option<Ipv4Addr>) {
        let [Action::Send { data, to }] = actions else {
            panic!("{actions:?}");
        };
        (data[242], *to)
    }

    fn receive(client: &mut TestClient, kind: u8, now: Instant) -> Vec<Action> {
        let data = message(client.xid, kind);
        client.receive(&data, now).unwrap()
    }

    /// A client with a lease of 3600 seconds (T1 1800, T2 3150) from `now`.
    fn bound(now: Instant) -> TestClient {
        let mut c = client(now);
        assert_eq!(sent(&c.poll(now)), (1, None));
        assert_eq!(sent(&receive(&mut c, 2, now)), (3, None));
        let actions = receive(&mut c, 5, now);
        assert!(matches!(
            &actions[..],
            [Action::Configure { seconds: 3600, .. }]
        ));
        c
    }

    #[test]
    fn address_is_obtained_then_nothing_happens_until_t1() {
        let now = Instant::now();
        let mut c = bound(now);
        assert_eq!(c.deadline(), now + s(1800));
        assert!(c.poll(now + s(1799)).is_empty());
    }

    #[test]
    fn discover_is_repeated_more_and_more_slowly() {
        let mut now = Instant::now();
        let mut c = client(now);
        for wait in [2, 4, 8, 16, 32, 64, 64] {
            assert_eq!(sent(&c.poll(now)), (1, None));
            let next = c.deadline();
            assert!(next >= now + s(wait) && next < now + s(wait + 1));
            assert!(c.poll(next - Duration::from_millis(1)).is_empty());
            now = next;
        }
    }

    #[test]
    fn unanswered_selection_starts_over() {
        let mut now = Instant::now();
        let mut c = client(now);
        c.poll(now);
        receive(&mut c, 2, now);
        let first_xid = c.xid;
        for _ in 1..MAX_SELECT {
            now = c.deadline();
            assert_eq!(sent(&c.poll(now)), (3, None));
        }
        now = c.deadline();
        assert_eq!(sent(&c.poll(now)), (1, None));
        assert_ne!(c.xid, first_xid);
    }

    #[test]
    fn refused_selection_waits_and_starts_over() {
        let now = Instant::now();
        let mut c = client(now);
        c.poll(now);
        receive(&mut c, 2, now);
        assert!(receive(&mut c, 6, now).is_empty());
        assert_eq!(c.deadline(), now + AFTER_NAK);
        assert_eq!(sent(&c.poll(now + AFTER_NAK)), (1, None));
    }

    #[test]
    fn renewing_asks_the_server_and_extends_the_lease() {
        let now = Instant::now();
        let mut c = bound(now);
        let t1 = now + s(1800);
        assert_eq!(sent(&c.poll(t1)), (3, Some(ip("10.0.2.2"))));
        let actions = receive(&mut c, 5, t1 + s(1));
        assert!(matches!(&actions[..], [Action::Configure { .. }]));
        // Counted from the request, not from the answer.
        assert_eq!(c.deadline(), t1 + s(1800));
    }

    #[test]
    fn unanswered_renewing_turns_to_all_servers_then_the_lease_ends() {
        let now = Instant::now();
        let mut c = bound(now);
        let (mut renewing, mut rebinding) = (0, 0);
        let end = now + s(3600);
        while c.deadline() < end {
            let at = c.deadline();
            let (kind, to) = sent(&c.poll(at));
            assert_eq!(kind, 3);
            assert_eq!(to.is_none(), at >= now + s(3150), "{:?}", at - now);
            match to {
                Some(_) => renewing += 1,
                None => rebinding += 1,
            }
        }
        assert!((2..20).contains(&renewing), "{renewing}");
        assert!((2..20).contains(&rebinding), "{rebinding}");
        let actions = c.poll(end);
        assert!(matches!(&actions[..], [Action::Deconfigure { .. }]));
        // Asks for the same address again, at once.
        assert_eq!(c.wanted, Some(ip("10.0.2.15")));
        assert_eq!(sent(&c.poll(end)), (1, None));
    }

    #[test]
    fn late_wakeup_after_the_end_stops_using_the_address() {
        let now = Instant::now();
        let mut c = bound(now);
        let actions = c.poll(now + s(100_000));
        assert!(matches!(&actions[..], [Action::Deconfigure { .. }]));
    }

    #[test]
    fn refused_renewing_stops_using_the_address() {
        let now = Instant::now();
        let mut c = bound(now);
        c.poll(now + s(1800));
        let actions = receive(&mut c, 6, now + s(1801));
        assert!(matches!(&actions[..], [Action::Deconfigure { .. }]));
        assert_eq!(c.deadline(), now + s(1801) + AFTER_NAK);
    }

    #[test]
    fn another_server_may_answer_only_when_rebinding() {
        let now = Instant::now();
        for (at, accepted) in [(1800, false), (3150, true)] {
            let mut c = bound(now);
            let at = now + s(at);
            c.poll(at);
            let mut data = message(c.xid, 5);
            // The server identifier is the second option.
            data[243..249].copy_from_slice(&[54, 4, 10, 0, 2, 9]);
            let actions = c.receive(&data, at).unwrap();
            assert_eq!(!actions.is_empty(), accepted);
        }
    }

    #[test]
    fn unexpected_replies_change_nothing() {
        let now = Instant::now();
        // Before anything was sent.
        let mut c = client(now);
        assert!(receive(&mut c, 2, now).is_empty());
        // A confirmation or refusal without a selection.
        c.poll(now);
        assert!(receive(&mut c, 5, now).is_empty());
        assert!(receive(&mut c, 6, now).is_empty());
        // Another address than the offered one.
        receive(&mut c, 2, now);
        let mut other = message(c.xid, 5);
        other[19] = 16;
        assert!(c.receive(&other, now).unwrap().is_empty());
        assert!(!receive(&mut c, 5, now).is_empty());
        // Any reply while the lease is simply in use.
        for kind in [2, 5, 6] {
            assert!(receive(&mut c, kind, now).is_empty());
        }
    }

    #[test]
    fn another_transaction_is_refused() {
        let now = Instant::now();
        let mut c = client(now);
        c.poll(now);
        let data = message(c.xid ^ 1, 2);
        assert_eq!(c.receive(&data, now), Err(PacketError::Transaction));
    }

    #[test]
    fn endless_lease_is_never_renewed_or_ended() {
        let now = Instant::now();
        let mut c = client(now);
        c.poll(now);
        receive(&mut c, 2, now);
        let mut data = message(c.xid, 5);
        let end = data.len() - 1;
        data[end - 4..end].copy_from_slice(&[255; 4]);
        let actions = c.receive(&data, now).unwrap();
        assert!(matches!(
            &actions[..],
            [Action::Configure {
                seconds: INFINITE,
                ..
            }]
        ));
        for _ in 0..10 {
            let at = c.deadline();
            assert!(c.poll(at).is_empty());
            assert!(c.deadline() > at);
        }
    }
}

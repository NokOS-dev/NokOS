//! SNTP client messages and decisions (RFC 4330, client part of RFC 5905).
//!
//! Pure logic: times, random numbers and packets are passed in. Replies come
//! from the network and are not trusted: parsing never panics.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// Seconds from 1900 (NTP) to 1970 (Unix).
const NTP_TO_UNIX: i128 = 2_208_988_800;
const NANOS: i128 = 1_000_000_000;
/// Unix time of 2026-01-01. No real reply can be older, so a reply is placed
/// in the NTP era (136 years) that starts here; this also handles 2036.
pub const MIN_TIME: i128 = 1_767_225_600 * NANOS;
const PACKET: usize = 48;
/// Longer replies carry extensions, which are ignored.
pub const MAX_PACKET: usize = 1024;
/// Answers that took longer are too unsure.
pub const MAX_DELAY: Duration = Duration::from_secs(1);
/// Smaller differences are left alone: the next check comes soon enough.
pub const STEP_THRESHOLD: Duration = Duration::from_millis(128);
pub const DEFAULT_PORT: u16 = 123;
const MAX_HOST: usize = 253;

/// Nanoseconds since 1970-01-01, the form every time is compared in.
pub type Nanos = i128;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplyError {
    #[error("wrong size")]
    Size,
    #[error("not a server reply")]
    Mode,
    #[error("unknown version {0}")]
    Version(u8),
    #[error("the server is not synchronized")]
    Unsynchronized,
    #[error("the server asked us to stop or slow down ({0})")]
    KissOfDeath(String),
    #[error("stratum {0} is not usable")]
    Stratum(u8),
    #[error("not the answer to our request")]
    Origin,
    #[error("missing or impossible time stamps")]
    Timestamps,
    #[error("the answer took too long ({} ms)", .0.as_millis())]
    Delay(Duration),
}

/// A request. `nonce` is sent instead of our time, so that only someone who saw
/// the request can answer it; the reply must return it unchanged.
pub fn request(nonce: u64) -> [u8; PACKET] {
    let mut out = [0; PACKET];
    // No leap warning, version 4, client.
    out[0] = (4 << 3) | 3;
    out[40..48].copy_from_slice(&nonce.to_be_bytes());
    out
}

/// The times a server put in its reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply {
    pub stratum: u8,
    /// When the server received the request and sent the reply.
    pub received: Nanos,
    pub sent: Nanos,
}

pub fn parse(data: &[u8], nonce: u64) -> Result<Reply, ReplyError> {
    if !(PACKET..=MAX_PACKET).contains(&data.len()) {
        return Err(ReplyError::Size);
    }
    let byte = |i: usize| data.get(i).copied().unwrap_or_default();
    let word = |i: usize| {
        data.get(i..i + 8)
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map_or(0, u64::from_be_bytes)
    };
    let (leap, version, mode) = (byte(0) >> 6, (byte(0) >> 3) & 7, byte(0) & 7);
    if mode != 4 {
        return Err(ReplyError::Mode);
    }
    if !(3..=4).contains(&version) {
        return Err(ReplyError::Version(version));
    }
    if word(24) != nonce {
        return Err(ReplyError::Origin);
    }
    let stratum = byte(1);
    if stratum == 0 {
        // The reference identifier holds four ASCII letters.
        let code = data.get(12..16).unwrap_or_default();
        let code: String = code
            .iter()
            .map(|&b| {
                if b.is_ascii_alphanumeric() {
                    char::from(b)
                } else {
                    '?'
                }
            })
            .collect();
        return Err(ReplyError::KissOfDeath(code));
    }
    if leap == 3 {
        return Err(ReplyError::Unsynchronized);
    }
    if stratum >= 16 {
        return Err(ReplyError::Stratum(stratum));
    }
    let (received, sent) = (word(32), word(40));
    if received == 0 || sent == 0 {
        return Err(ReplyError::Timestamps);
    }
    let (received, sent) = (to_unix(received), to_unix(sent));
    if sent < received {
        return Err(ReplyError::Timestamps);
    }
    Ok(Reply {
        stratum,
        received,
        sent,
    })
}

/// NTP time stamp (seconds since 1900 and a binary fraction) to Unix time.
pub fn to_unix(stamp: u64) -> Nanos {
    let seconds = i128::from(stamp >> 32);
    let fraction = (i128::from(stamp & 0xffff_ffff) * NANOS) >> 32;
    let era = 1i128 << 32;
    // Within the era that starts at MIN_TIME.
    let first = MIN_TIME / NANOS + NTP_TO_UNIX;
    let seconds = first + (seconds - first).rem_euclid(era);
    (seconds - NTP_TO_UNIX) * NANOS + fraction
}

#[cfg(test)]
fn to_ntp(unix: Nanos) -> u64 {
    let seconds = (unix.div_euclid(NANOS) + NTP_TO_UNIX) as u64;
    let fraction = ((unix.rem_euclid(NANOS) << 32) / NANOS) as u64;
    (seconds << 32) | fraction
}

/// One exchange: what the clock was when asking and answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// How far our clock is behind (positive) or ahead (negative).
    pub offset: Nanos,
    pub delay: Duration,
}

/// `asked` is our clock when sending; `waited` how long the answer took, from a
/// clock that never jumps.
pub fn sample(asked: Nanos, waited: Duration, reply: &Reply) -> Result<Sample, ReplyError> {
    let answered = asked + waited.as_nanos() as i128;
    let server_time = reply.sent - reply.received;
    let delay = (answered - asked) - server_time;
    let delay = u64::try_from(delay).map_err(|_| ReplyError::Timestamps)?;
    let delay = Duration::from_nanos(delay);
    if delay > MAX_DELAY {
        return Err(ReplyError::Delay(delay));
    }
    let offset = ((reply.received - asked) + (reply.sent - answered)) / 2;
    Ok(Sample { offset, delay })
}

/// The answer that took the least time is the most exact.
pub fn best(samples: &[Sample]) -> Option<Sample> {
    samples.iter().min_by_key(|s| s.delay).copied()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Close enough already.
    Keep,
    /// Set the clock to this time.
    Step { to: Nanos, backwards: bool },
    /// The result would be before [`MIN_TIME`]: a wrong server or an attack.
    Refuse,
}

/// `now` is our clock at the time of the decision.
pub fn decide(now: Nanos, sample: Sample) -> Decision {
    let to = now + sample.offset;
    if to < MIN_TIME {
        return Decision::Refuse;
    }
    if sample.offset.unsigned_abs() <= STEP_THRESHOLD.as_nanos() {
        return Decision::Keep;
    }
    Decision::Step {
        to,
        backwards: sample.offset < 0,
    }
}

/// When to check again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    failures: u32,
}

impl Schedule {
    pub const FIRST_RETRY: Duration = Duration::from_secs(8);
    pub const MAX_RETRY: Duration = Duration::from_secs(1024);
    /// After a success. Clocks of machines drift by far less than a second in
    /// this time.
    pub const INTERVAL: Duration = Duration::from_secs(1024);

    pub fn new() -> Self {
        Self { failures: 0 }
    }

    pub fn failed(&mut self) -> Duration {
        let wait = 2u32
            .checked_pow(self.failures)
            .and_then(|factor| Self::FIRST_RETRY.checked_mul(factor))
            .map_or(Self::MAX_RETRY, |w| w.min(Self::MAX_RETRY));
        self.failures = self.failures.saturating_add(1);
        wait
    }

    pub fn succeeded(&mut self) -> Duration {
        self.failures = 0;
        Self::INTERVAL
    }
}

impl Default for Schedule {
    fn default() -> Self {
        Self::new()
    }
}

/// A time server, as given on the command line: `host` or `host:port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub host: String,
    pub port: u16,
}

impl fmt::Display for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl FromStr for Server {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (host, port) = match text.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        };
        let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
        if host.is_empty() || host.len() > MAX_HOST || !host.bytes().all(valid) {
            return Err("not a host name or IPv4 address".into());
        }
        let port = match port {
            None => DEFAULT_PORT,
            Some(port) => match port.parse() {
                Ok(port) if port != 0 => port,
                _ => return Err("the port must be 1 to 65535".into()),
            },
        };
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: u64 = 0x0123_4567_89ab_cdef;
    /// 2026-12-06 00:00:00 UTC.
    const NOW: Nanos = 1_796_515_200 * NANOS;

    fn secs(n: i128) -> Nanos {
        n * NANOS
    }

    /// A good reply: received and sent at the given Unix times.
    fn reply(received: Nanos, sent: Nanos) -> Vec<u8> {
        let mut out = vec![0; PACKET];
        out[0] = (4 << 3) | 4;
        out[1] = 2;
        out[24..32].copy_from_slice(&NONCE.to_be_bytes());
        out[32..40].copy_from_slice(&to_ntp(received).to_be_bytes());
        out[40..48].copy_from_slice(&to_ntp(sent).to_be_bytes());
        out
    }

    #[test]
    fn request_carries_the_nonce_and_no_time() {
        let data = request(NONCE);
        assert_eq!(data[0], 0x23);
        assert_eq!(data[40..48], NONCE.to_be_bytes());
        assert!(data[1..40].iter().all(|&b| b == 0));
    }

    #[test]
    fn good_reply_is_read() {
        let got = parse(&reply(NOW, NOW + 5_000), NONCE).unwrap();
        assert_eq!(got.stratum, 2);
        // The fraction loses less than a nanosecond.
        assert!((got.received - NOW).abs() <= 1);
        assert!((got.sent - NOW - 5_000).abs() <= 1);
        // Extensions after the header are ignored.
        let mut longer = reply(NOW, NOW);
        longer.extend([0; 20]);
        assert!(parse(&longer, NONCE).is_ok());
    }

    #[test]
    fn bad_replies_are_refused() {
        let good = reply(NOW, NOW);
        let with = |i: usize, value: u8| {
            let mut data = good.clone();
            data[i] = value;
            parse(&data, NONCE)
        };
        assert_eq!(parse(&good[..47], NONCE), Err(ReplyError::Size));
        assert_eq!(parse(&[0; 1025], NONCE), Err(ReplyError::Size));
        assert_eq!(with(0, (4 << 3) | 3), Err(ReplyError::Mode));
        assert_eq!(with(0, (4 << 3) | 5), Err(ReplyError::Mode));
        assert_eq!(with(0, (2 << 3) | 4), Err(ReplyError::Version(2)));
        assert_eq!(with(0, (5 << 3) | 4), Err(ReplyError::Version(5)));
        assert_eq!(
            with(0, (3 << 6) | (4 << 3) | 4),
            Err(ReplyError::Unsynchronized)
        );
        assert_eq!(with(1, 16), Err(ReplyError::Stratum(16)));
        assert_eq!(with(1, 255), Err(ReplyError::Stratum(255)));
        assert_eq!(with(31, 0), Err(ReplyError::Origin));
        assert_eq!(parse(&good, NONCE ^ 1), Err(ReplyError::Origin));
        // Version 3 and a leap second warning are fine.
        assert!(with(0, (1 << 6) | (3 << 3) | 4).is_ok());
    }

    #[test]
    fn kiss_of_death_is_reported_with_its_code() {
        let mut data = reply(NOW, NOW);
        data[1] = 0;
        data[12..16].copy_from_slice(b"RATE");
        let error = parse(&data, NONCE).unwrap_err();
        assert_eq!(error, ReplyError::KissOfDeath("RATE".into()));
        data[12..16].copy_from_slice(b"\x1b[1m");
        let error = parse(&data, NONCE).unwrap_err();
        assert_eq!(error, ReplyError::KissOfDeath("??1m".into()));
    }

    #[test]
    fn missing_or_impossible_time_stamps_are_refused() {
        let mut data = reply(NOW, NOW);
        data[32..40].fill(0);
        assert_eq!(parse(&data, NONCE), Err(ReplyError::Timestamps));
        let mut data = reply(NOW, NOW);
        data[40..48].fill(0);
        assert_eq!(parse(&data, NONCE), Err(ReplyError::Timestamps));
        let data = reply(NOW + secs(1), NOW);
        assert_eq!(parse(&data, NONCE), Err(ReplyError::Timestamps));
    }

    #[test]
    fn times_after_2036_are_in_the_next_era() {
        // 2036-02-07 06:28:16 UTC: NTP seconds wrap to 0.
        let wrap = (1i128 << 32) - NTP_TO_UNIX;
        for unix in [
            MIN_TIME,
            NOW,
            secs(wrap - 1),
            secs(wrap),
            secs(wrap + 1),
            secs(4_000_000_000),
        ] {
            assert_eq!(to_unix(to_ntp(unix)), unix, "{unix}");
        }
        assert_eq!(to_ntp(secs(wrap)) >> 32, 0);
        // A server answering across the wrap.
        let got = parse(&reply(secs(wrap) - 1, secs(wrap) + 1), NONCE).unwrap();
        assert_eq!(got.sent - got.received, 2);
    }

    #[test]
    fn offset_and_delay_are_computed() {
        // Our clock is 10 s behind; 40 ms each way, 20 ms in the server.
        let asked = NOW;
        let ms = |n: i128| n * 1_000_000;
        let received = asked + secs(10) + ms(40);
        let reply = Reply {
            stratum: 1,
            received,
            sent: received + ms(20),
        };
        let got = sample(asked, Duration::from_millis(100), &reply).unwrap();
        assert_eq!(got.offset, secs(10));
        assert_eq!(got.delay, Duration::from_millis(80));

        let slow = sample(asked, Duration::from_millis(1200), &reply);
        assert!(matches!(slow, Err(ReplyError::Delay(_))));
        // The server claims to have worked longer than the whole exchange.
        let impossible = sample(asked, Duration::from_millis(10), &reply);
        assert_eq!(impossible, Err(ReplyError::Timestamps));
    }

    #[test]
    fn the_quickest_answer_wins() {
        let slow = Sample {
            offset: secs(5),
            delay: Duration::from_millis(300),
        };
        let quick = Sample {
            offset: secs(4),
            delay: Duration::from_millis(20),
        };
        assert_eq!(best(&[slow, quick, slow]), Some(quick));
        assert_eq!(best(&[]), None);
    }

    #[test]
    fn small_differences_are_kept_and_old_times_refused() {
        let at = |offset: Nanos| Sample {
            offset,
            delay: Duration::ZERO,
        };
        assert_eq!(decide(NOW, at(100_000_000)), Decision::Keep);
        assert_eq!(decide(NOW, at(-100_000_000)), Decision::Keep);
        assert_eq!(
            decide(NOW, at(secs(3600))),
            Decision::Step {
                to: NOW + secs(3600),
                backwards: false
            }
        );
        assert_eq!(
            decide(NOW, at(-secs(3600))),
            Decision::Step {
                to: NOW - secs(3600),
                backwards: true
            }
        );
        // A clock that starts in 1970 is moved forward.
        assert!(matches!(decide(0, at(NOW)), Decision::Step { to: NOW, .. }));
        assert_eq!(decide(NOW, at(-secs(400 * 86_400))), Decision::Refuse);
    }

    #[test]
    fn retries_slow_down_and_success_resets() {
        let mut schedule = Schedule::new();
        let waits: Vec<_> = (0..9).map(|_| schedule.failed().as_secs()).collect();
        assert_eq!(waits, [8, 16, 32, 64, 128, 256, 512, 1024, 1024]);
        for _ in 0..100 {
            schedule.failed();
        }
        assert_eq!(schedule.succeeded(), Schedule::INTERVAL);
        assert_eq!(schedule.failed(), Schedule::FIRST_RETRY);
    }

    #[test]
    fn servers_are_read() {
        let server: Server = "time.example.com".parse().unwrap();
        assert_eq!(server.to_string(), "time.example.com:123");
        let server: Server = "10.0.2.2:12345".parse().unwrap();
        assert_eq!((server.host.as_str(), server.port), ("10.0.2.2", 12345));
        for bad in [
            "", ":1", "a b", "host:0", "host:x", "host:1:2", "[::1]", "a/b",
        ] {
            assert!(bad.parse::<Server>().is_err(), "{bad}");
        }
    }

    /// Repeatable random numbers (xorshift).
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        for _ in 0..100_000 {
            let len = random.next() as usize % 1100;
            let data: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
            let _ = parse(&data, NONCE);
        }
        let good = reply(NOW, NOW);
        for _ in 0..200_000 {
            let mut data = good.clone();
            for _ in 0..=random.next() % 4 {
                let position = random.next() as usize % data.len();
                data[position] = random.next() as u8;
            }
            if let Ok(reply) = parse(&data, NONCE) {
                let waited = Duration::from_nanos(random.next() % 2_000_000_000);
                if let Ok(sample) = sample(random.next() as i64 as i128, waited, &reply) {
                    let _ = decide(random.next() as i64 as i128, sample);
                }
            }
        }
    }
}

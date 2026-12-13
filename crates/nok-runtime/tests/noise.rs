//! A cheap stand-in for the fuzzer (WBS 2.7): the cgroup statistics parsers
//! never panic, whatever the input.

use nok_runtime::cgroup::parse::{MAX_INPUT, keyed, pressure, value};

/// xorshift: the same inputs on every run.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[(self.next() % from.len() as u64) as usize]
    }
}

/// Pieces of real files, so mutations reach deep into parsing.
const PIECES: &[&str] = &[
    " ",
    "\n",
    "=",
    ".",
    "0",
    "1",
    "99",
    "100.00",
    "max",
    "-1",
    "+1",
    "18446744073709551615",
    "18446744073709551616",
    "some",
    "full",
    "avg10",
    "avg60",
    "avg300",
    "total",
    "anon",
    "oom_kill",
    "usage_usec",
    "\u{0}",
    "\u{ffff}",
    "é",
];

fn parse_all(input: &[u8]) {
    let _ = value(input);
    let _ = keyed(input);
    let _ = pressure(input);
}

#[test]
fn parsers_survive_noise() {
    let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
    for _ in 0..30_000 {
        let mut text = String::new();
        for _ in 0..noise.next() % 24 {
            text.push_str(noise.pick(PIECES));
        }
        parse_all(text.as_bytes());

        let bytes: Vec<u8> = (0..noise.next() % 64)
            .map(|_| (noise.next() & 0xff) as u8)
            .collect();
        parse_all(&bytes);
    }
}

#[test]
fn parsers_survive_large_inputs() {
    parse_all(&vec![b'\n'; MAX_INPUT]);
    parse_all(&vec![b'1'; MAX_INPUT + 1]);
    parse_all("a 1\n".repeat(MAX_INPUT / 4).as_bytes());
    parse_all(
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
            .repeat(1000)
            .as_bytes(),
    );
}

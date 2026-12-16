//! Writing and parsing single log entries.
//!
//! A chunk of output becomes entries as it is read: each line that ends in
//! `\n` gives `F` (after `P` parts if it is longer than [`MAX_LINE`]), and
//! what follows the last `\n` is written at once as `P`. Nothing waits in
//! memory, so a writer killed between two chunks loses no half line.
//!
//! [`parse`] reads a file that may be damaged; it never panics and is a fuzz
//! target (`cri_log`).

use super::Stream;

/// Longest content of one entry, as containerd's default
/// `max_container_log_line_size`. Longer lines are cut into `P` parts.
pub const MAX_LINE: usize = 16 * 1024;
/// Longest timestamp [`parse`] takes.
pub const MAX_TIME: usize = 64;

/// One entry of a log file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry<'a> {
    pub time: &'a str,
    pub stream: Stream,
    /// `P`: the line goes on in the next entry of this stream.
    pub partial: bool,
    pub content: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("no timestamp")]
    Time,
    #[error("no stream")]
    Stream,
    #[error("no F or P tag")]
    Tag,
}

/// Splits `chunk` into the entries to write: (partial, content).
pub fn split(chunk: &[u8]) -> impl Iterator<Item = (bool, &[u8])> {
    let ends_line = chunk.last() == Some(&b'\n');
    let mut lines: Vec<&[u8]> = chunk.split(|&b| b == b'\n').collect();
    if ends_line {
        // The empty piece after the last `\n`.
        lines.pop();
    }
    let count = lines.len();
    lines
        .into_iter()
        .enumerate()
        .filter(move |&(i, line)| !(i + 1 == count && !ends_line && line.is_empty()))
        .flat_map(move |(i, line)| {
            let full = i + 1 < count || ends_line;
            let parts = line.len().div_ceil(MAX_LINE).max(1);
            (0..parts).map(move |part| {
                let start = part * MAX_LINE;
                let end = line.len().min(start + MAX_LINE);
                let last = part + 1 == parts;
                (!(last && full), line.get(start..end).unwrap_or_default())
            })
        })
}

/// Appends one entry, with its `\n`, to `out`.
pub fn write(out: &mut Vec<u8>, time: &str, stream: Stream, partial: bool, content: &[u8]) {
    out.extend_from_slice(time.as_bytes());
    out.push(b' ');
    out.extend_from_slice(stream.as_str().as_bytes());
    out.extend_from_slice(if partial { b" P " } else { b" F " });
    out.extend_from_slice(content);
    out.push(b'\n');
}

/// The length [`write`] gives an entry.
pub fn len(time: &str, stream: Stream, content: &[u8]) -> usize {
    time.len() + 1 + stream.as_str().len() + 3 + content.len() + 1
}

/// Parses one line of a log file, without its `\n`.
pub fn parse(line: &[u8]) -> Result<Entry<'_>, ParseError> {
    let (time, rest) = field(line).ok_or(ParseError::Time)?;
    let time = std::str::from_utf8(time)
        .ok()
        .filter(|t| t.len() <= MAX_TIME && t.bytes().all(time_byte))
        .ok_or(ParseError::Time)?;
    let (stream, rest) = field(rest).ok_or(ParseError::Stream)?;
    let stream = match stream {
        b"stdout" => Stream::Stdout,
        b"stderr" => Stream::Stderr,
        _ => return Err(ParseError::Stream),
    };
    // The content may be empty; then the space after the tag may be missing.
    let (tag, content) = match rest.iter().position(|&b| b == b' ') {
        Some(at) => (rest.get(..at), rest.get(at + 1..)),
        None => (Some(rest), Some(&b""[..])),
    };
    let partial = match tag {
        Some(b"F") => false,
        Some(b"P") => true,
        _ => return Err(ParseError::Tag),
    };
    Ok(Entry {
        time,
        stream,
        partial,
        content: content.unwrap_or_default(),
    })
}

/// The bytes before the first space (at least one) and those after it.
fn field(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = line.iter().position(|&b| b == b' ').filter(|&at| at > 0)?;
    Some((line.get(..at)?, line.get(at + 1..)?))
}

fn time_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'+' | b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "2026-12-16T01:02:03.000000004Z";

    fn entries(chunk: &[u8]) -> Vec<(bool, Vec<u8>)> {
        split(chunk).map(|(p, c)| (p, c.to_vec())).collect()
    }

    fn full(s: &str) -> (bool, Vec<u8>) {
        (false, s.as_bytes().to_vec())
    }

    fn part(s: &str) -> (bool, Vec<u8>) {
        (true, s.as_bytes().to_vec())
    }

    #[test]
    fn lines_end_in_f_and_the_rest_is_p() {
        assert_eq!(entries(b"a\nbc\n"), [full("a"), full("bc")]);
        assert_eq!(entries(b"a\nbc"), [full("a"), part("bc")]);
        assert_eq!(entries(b"half"), [part("half")]);
        assert_eq!(entries(b"\n\n"), [full(""), full("")]);
        assert_eq!(entries(b""), []);
        // Carriage returns are content, as containerd keeps them.
        assert_eq!(entries(b"dos\r\n"), [full("dos\r")]);
    }

    #[test]
    fn long_lines_are_cut() {
        let long = vec![b'x'; MAX_LINE * 2 + 5];
        let mut chunk = long.clone();
        chunk.push(b'\n');
        let got = entries(&chunk);
        assert_eq!(
            got.iter().map(|(p, c)| (*p, c.len())).collect::<Vec<_>>(),
            [(true, MAX_LINE), (true, MAX_LINE), (false, 5)]
        );
        // Exactly the limit is one entry; without `\n` every part is P.
        assert_eq!(entries(&long[..MAX_LINE]).len(), 1);
        assert!(entries(&long).iter().all(|(p, _)| *p));
        let joined: Vec<u8> = got.into_iter().flat_map(|(_, c)| c).collect();
        assert_eq!(joined, long);
    }

    #[test]
    fn written_entries_parse_back() {
        let mut out = Vec::new();
        write(&mut out, T, Stream::Stderr, true, b"a b  c");
        assert_eq!(out, format!("{T} stderr P a b  c\n").as_bytes());
        assert_eq!(out.len(), len(T, Stream::Stderr, b"a b  c"));
        let line = out.strip_suffix(b"\n").unwrap();
        assert_eq!(
            parse(line),
            Ok(Entry {
                time: T,
                stream: Stream::Stderr,
                partial: true,
                content: b"a b  c",
            })
        );
        let empty = format!("{T} stdout F ");
        assert_eq!(parse(empty.as_bytes()).map(|e| e.content), Ok(&b""[..]));
        let bare = format!("{T} stdout F");
        assert_eq!(parse(bare.as_bytes()).map(|e| e.partial), Ok(false));
    }

    #[test]
    fn broken_lines_are_refused() {
        let cases: [(&[u8], ParseError); 8] = [
            (b"", ParseError::Time),
            (b" stdout F x", ParseError::Time),
            (b"2026\xff stdout F x", ParseError::Time),
            (b"2026", ParseError::Time),
            (b"2026 stdin F x", ParseError::Stream),
            (b"2026 stdout", ParseError::Stream),
            (b"2026 stdout X x", ParseError::Tag),
            (b"2026 stdout  x", ParseError::Tag),
        ];
        for (line, error) in cases {
            assert_eq!(parse(line), Err(error), "{line:?}");
        }
        let long = format!("{} stdout F x", "1".repeat(MAX_TIME + 1));
        assert_eq!(parse(long.as_bytes()), Err(ParseError::Time));
    }
}

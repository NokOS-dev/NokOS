//! SPDY/3.1 frames from kubelet's streaming proxy (WBS 3.11, ADR-018).
//! The input is a connection's bytes: frames are parsed one after another,
//! their header blocks inflated by one zlib stream and parsed, as the
//! session's reader does. Nothing may panic, and limits must hold.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_cri::streaming::spdy::frame::{self, Frame, MAX_HEADERS, MAX_PAYLOAD};
use nok_cri::streaming::spdy::zlib::{Inflater, MAX_BLOCK};

fuzz_target!(|data: &[u8]| {
    let mut inflater = Inflater::new();
    let mut rest = data;
    while let Ok(Some((parsed, used))) = frame::parse(rest) {
        assert!((frame::HEADER_LEN..=frame::HEADER_LEN + MAX_PAYLOAD).contains(&used));
        rest = &rest[used..];
        let block = match parsed {
            Frame::SynStream { block, .. }
            | Frame::SynReply { block, .. }
            | Frame::Headers { block, .. } => block,
            Frame::Data { stream, fin, data } => {
                // Written again, it parses to the same frame.
                let mut out = Vec::new();
                frame::write_data(&mut out, stream, fin, data);
                let again = frame::parse(&out).expect("a written frame parses");
                assert_eq!(again, Some((parsed, out.len())));
                continue;
            }
            _ => continue,
        };
        let Ok(plain) = inflater.block(block) else {
            // The session ends on a bad block; so does this.
            return;
        };
        assert!(plain.len() <= MAX_BLOCK);
        if let Ok(headers) = frame::parse_block(&plain) {
            assert!(headers.len() <= MAX_HEADERS);
        }
    }
});

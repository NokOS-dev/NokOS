//! Messages between nokd and nok-init (ADR-016). A crash here is a panic in
//! PID 1. Whatever decodes must encode within the size limit and decode to
//! the same message again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_common::init_proto::{
    MAX_MESSAGE, decode_reply, decode_request, encode_reply, encode_request, request_id,
};

fuzz_target!(|data: &[u8]| {
    if let Ok((id, request)) = decode_request(data) {
        assert_eq!(request_id(data), Some(id));
        let again = encode_request(id, &request);
        assert!(again.len() <= MAX_MESSAGE);
        assert_eq!(decode_request(&again), Ok((id, request)));
    }
    if let Ok((id, reply)) = decode_reply(data) {
        let again = encode_reply(id, &reply);
        assert!(again.len() <= MAX_MESSAGE);
        assert_eq!(decode_reply(&again), Ok((id, reply)));
    }
});

//! What registries say about authentication: `WWW-Authenticate`, token
//! responses and `Retry-After`. The first byte picks the parser.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_fuzz::choice;
use nok_image::registry::auth::{
    Challenge, MAX_RETRY_AFTER, MAX_TOKEN_LIFE, MIN_TOKEN_LIFE, parse_challenge, parse_retry_after,
    parse_token,
};

fuzz_target!(|data: &[u8]| {
    let (pick, bytes) = choice(data);
    match pick % 3 {
        0 => {
            if let Ok(Challenge::Bearer { realm, .. }) =
                parse_challenge(&String::from_utf8_lossy(bytes))
            {
                assert!(!realm.is_empty());
            }
        }
        1 => {
            if let Ok(token) = parse_token(bytes) {
                assert!(!token.value.expose().is_empty());
                assert!((MIN_TOKEN_LIFE..=MAX_TOKEN_LIFE).contains(&token.lifetime));
            }
        }
        _ => {
            if let Some(wait) = parse_retry_after(&String::from_utf8_lossy(bytes)) {
                assert!(wait <= MAX_RETRY_AFTER);
            }
        }
    }
});

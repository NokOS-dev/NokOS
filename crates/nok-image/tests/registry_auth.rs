//! Parsers for what registries say about authentication.

use std::time::Duration;

use nok_config::Secret;
use nok_image::registry::auth::{
    AuthError, Challenge, MAX_CHALLENGE, basic, parse_challenge, parse_retry_after, parse_token,
};

#[test]
fn docker_hub_style_bearer_challenge() {
    let header = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#;
    assert_eq!(
        parse_challenge(header),
        Ok(Challenge::Bearer {
            realm: "https://auth.docker.io/token".to_owned(),
            service: Some("registry.docker.io".to_owned()),
            scope: Some("repository:library/nginx:pull".to_owned()),
        })
    );
}

#[test]
fn challenges_in_other_shapes() {
    let loose =
        r#"bearer  Realm = "https://r/t" , SCOPE=repository:a:pull,error="insufficient_scope""#;
    assert_eq!(
        parse_challenge(loose),
        Ok(Challenge::Bearer {
            realm: "https://r/t".to_owned(),
            service: None,
            scope: Some("repository:a:pull".to_owned()),
        })
    );
    let escaped = r#"Bearer realm="https://r/t?a=\"b\"""#;
    assert!(matches!(
        parse_challenge(escaped),
        Ok(Challenge::Bearer { realm, .. }) if realm == r#"https://r/t?a="b""#
    ));
    assert_eq!(
        parse_challenge(r#"Basic realm="registry""#),
        Ok(Challenge::Basic)
    );
    assert_eq!(parse_challenge("Basic"), Ok(Challenge::Basic));
}

#[test]
fn bad_challenges_are_refused() {
    assert_eq!(
        parse_challenge("Bearer service=\"x\""),
        Err(AuthError::NoRealm)
    );
    assert_eq!(
        parse_challenge("Bearer realm=\"\""),
        Err(AuthError::NoRealm)
    );
    assert!(matches!(
        parse_challenge("Negotiate abc"),
        Err(AuthError::Scheme(_))
    ));
    assert!(matches!(
        parse_challenge("Bearer realm=\"open"),
        Err(AuthError::Malformed(_))
    ));
    assert!(matches!(
        parse_challenge("Bearer realm"),
        Err(AuthError::Malformed(_))
    ));
    assert!(matches!(
        parse_challenge("Bearer =x"),
        Err(AuthError::Malformed(_))
    ));
    let long = format!("Bearer realm=\"{}\"", "a".repeat(MAX_CHALLENGE));
    assert_eq!(parse_challenge(&long), Err(AuthError::TooLong));
}

#[test]
fn token_responses() {
    let t = parse_token(br#"{"token": "abc", "expires_in": 300, "issued_at": "x"}"#).unwrap();
    assert_eq!(
        (t.value.expose(), t.lifetime),
        ("abc", Duration::from_secs(300))
    );
    let t = parse_token(br#"{"access_token": "def"}"#).unwrap();
    assert_eq!(
        (t.value.expose(), t.lifetime),
        ("def", Duration::from_secs(60))
    );
    let t = parse_token(br#"{"token": "", "access_token": "g", "expires_in": 5}"#).unwrap();
    assert_eq!(
        (t.value.expose(), t.lifetime),
        ("g", Duration::from_secs(60))
    );
    let t = parse_token(br#"{"token": "h", "expires_in": 99999999999}"#).unwrap();
    assert_eq!(t.lifetime, Duration::from_secs(24 * 3600));
    assert_eq!(
        format!("{:?}", t.value),
        "<secret>",
        "tokens are not printed"
    );
    for bad in [
        &b"{}"[..],
        b"{\"token\": 1}",
        b"not json",
        b"{\"expires_in\": -1, \"token\": \"x\"}",
    ] {
        assert!(
            parse_token(bad).is_err(),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
    let big = format!("{{\"token\": \"{}\"}}", "a".repeat(70 << 10));
    assert!(parse_token(big.as_bytes()).is_err());
}

#[test]
fn retry_after_and_basic() {
    assert_eq!(parse_retry_after("5"), Some(Duration::from_secs(5)));
    assert_eq!(parse_retry_after(" 3600 "), Some(Duration::from_secs(60)));
    assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    assert_eq!(parse_retry_after("-1"), None);
    let header = basic("user", &Secret::new("pass".to_owned()));
    assert_eq!(header.expose(), "Basic dXNlcjpwYXNz");
    assert!(!format!("{header:?}").contains("dXNlcjpwYXNz"));
}

#[test]
fn noise_never_panics() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let pieces = [
        "Bearer",
        "Basic",
        " ",
        ",",
        "=",
        "\"",
        "\\",
        "realm",
        "scope",
        "service",
        "https://a/b",
        "é",
        "{",
        "}",
        ":",
        "\"token\"",
        "\"expires_in\"",
        "1",
        "null",
    ];
    for _ in 0..20_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let n = (state % 24) as usize;
        let text: String = (0..n)
            .map(|i| pieces[((state >> (i % 50)) as usize + i) % pieces.len()])
            .collect();
        let _ = parse_challenge(&text);
        let _ = parse_token(text.as_bytes());
        let _ = parse_retry_after(&text);
    }
}

use super::*;

fn running() -> ContainerState {
    ContainerState {
        version: VERSION,
        id: "web-1".to_owned(),
        pid: 4242,
        start_time: 987_654,
        created: 1_765_000_000,
        started: Some(1_765_000_001),
        finished: None,
        cgroup: "/nok/web-1".to_owned(),
        status: Status::Running,
        exit: None,
        oom_killed: false,
        vault_keys: vec!["ctr/web-1/stdout".to_owned(), "ctr/web-1/stderr".to_owned()],
        log_path: Some("/var/log/pods/nok-debug_web-1_web-1/web-1/0.log".to_owned()),
    }
}

fn stopped(exit: Exit) -> ContainerState {
    ContainerState {
        status: Status::Stopped,
        exit: Some(exit),
        finished: Some(1_765_000_009),
        ..running()
    }
}

fn json(state: &ContainerState) -> serde_json::Value {
    serde_json::from_slice(&encode(state).unwrap()).unwrap()
}

fn with(state: &ContainerState, key: &str, value: serde_json::Value) -> Vec<u8> {
    let mut object = json(state);
    object[key] = value;
    serde_json::to_vec(&object).unwrap()
}

#[test]
fn round_trips() {
    for state in [
        running(),
        stopped(Exit::Code(7)),
        stopped(Exit::Signal(9)),
        stopped(Exit::Unknown),
        ContainerState {
            status: Status::Created,
            started: None,
            vault_keys: Vec::new(),
            ..running()
        },
    ] {
        assert_eq!(decode(&encode(&state).unwrap()), Ok(state));
    }
}

#[test]
fn the_format_is_stable() {
    let state = ContainerState {
        oom_killed: true,
        vault_keys: Vec::new(),
        log_path: None,
        ..stopped(Exit::Signal(9))
    };
    let expected = serde_json::json!({
        "version": 1,
        "id": "web-1",
        "pid": 4242,
        "start_time": 987_654,
        "created": 1_765_000_000,
        "started": 1_765_000_001,
        "finished": 1_765_000_009,
        "cgroup": "/nok/web-1",
        "status": "stopped",
        "exit": {"signal": 9},
        "oom_killed": true,
    });
    assert_eq!(json(&state), expected);
    assert_eq!(
        json(&running())["log_path"],
        "/var/log/pods/nok-debug_web-1_web-1/web-1/0.log"
    );
    assert_eq!(json(&stopped(Exit::Unknown))["exit"], "unknown");
    assert_eq!(
        json(&stopped(Exit::Code(0)))["exit"],
        serde_json::json!({"code": 0})
    );
}

#[test]
fn optional_fields_may_be_left_out_and_unknown_ones_are_ignored() {
    let bytes = br#"{"version":1,"id":"a","pid":1,"start_time":0,"created":0,
        "cgroup":"/nok/a","status":"created","added_later":[1,2]}"#;
    let state = decode(bytes).unwrap();
    assert_eq!(state.started, None);
    assert!(state.vault_keys.is_empty() && !state.oom_killed);
    // Files of nokd before WBS 2.12 have no log.
    assert_eq!(state.log_path, None);
}

#[test]
fn other_versions_are_reported_as_such() {
    assert_eq!(
        decode(&with(&running(), "version", 2.into())),
        Err(StateError::Version(2))
    );
    // A later format may change every other field.
    assert_eq!(
        decode(br#"{"version":2,"pid":"not a number"}"#),
        Err(StateError::Version(2))
    );
    assert!(matches!(decode(b"{}"), Err(StateError::Syntax(_))));
}

#[test]
fn large_and_broken_files_are_refused() {
    let large = vec![b' '; MAX_SIZE + 1];
    assert_eq!(decode(&large), Err(StateError::TooLarge(MAX_SIZE + 1)));
    let good = encode(&running()).unwrap();
    for end in 0..good.len() {
        assert!(decode(&good[..end]).is_err(), "cut at {end}");
    }
    for bad in [&b""[..], b"null", b"[]", b"\xff\xfe", b"{\"version\":-1}"] {
        assert!(decode(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn bad_fields_are_refused() {
    let state = running();
    let cases: Vec<(&str, serde_json::Value)> = vec![
        ("id", "".into()),
        ("id", "..".into()),
        ("id", "a/b".into()),
        ("pid", 0.into()),
        ("pid", (u64::from(u32::MAX)).into()),
        ("pid", (-1).into()),
        ("cgroup", "".into()),
        ("cgroup", "/".into()),
        ("cgroup", "nok/a".into()),
        ("cgroup", "/nok/../../etc".into()),
        ("cgroup", "/nok/..".into()),
        ("status", "paused".into()),
        ("exit", serde_json::json!({"code": 1})),
        ("exit", "lost".into()),
        ("vault_keys", serde_json::json!([""])),
        ("vault_keys", serde_json::json!(["k".repeat(MAX_KEY + 1)])),
        ("vault_keys", serde_json::json!(vec!["k"; MAX_KEYS + 1])),
        ("log_path", "".into()),
        ("log_path", "/".into()),
        ("log_path", "var/log/pods/a/0.log".into()),
        ("log_path", "/var/log/pods/../../etc/passwd".into()),
        ("log_path", format!("/{}", "l".repeat(MAX_LOG_PATH)).into()),
        ("log_path", 7.into()),
    ];
    for (key, value) in cases {
        let bytes = with(&state, key, value.clone());
        assert!(decode(&bytes).is_err(), "{key} = {value}");
    }
}

#[test]
fn status_and_exit_must_agree() {
    let mut no_exit = json(&stopped(Exit::Code(1)));
    no_exit.as_object_mut().unwrap().remove("exit");
    assert!(matches!(
        decode(&serde_json::to_vec(&no_exit).unwrap()),
        Err(StateError::Field { field: "exit", .. })
    ));
    let created = ContainerState {
        status: Status::Created,
        ..running()
    };
    assert!(matches!(
        encode(&created),
        Err(StateError::Field {
            field: "started",
            ..
        })
    ));
}

#[test]
fn the_longest_allowed_values_pass() {
    let state = ContainerState {
        id: "i".repeat(crate::config::MAX_ID),
        pid: i32::MAX as u32,
        start_time: u64::MAX,
        vault_keys: vec!["k".repeat(MAX_KEY); MAX_KEYS],
        log_path: Some(format!("/{}", "l".repeat(MAX_LOG_PATH - 1))),
        ..running()
    };
    assert_eq!(decode(&encode(&state).unwrap()), Ok(state));
}

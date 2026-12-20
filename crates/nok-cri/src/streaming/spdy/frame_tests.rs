use super::*;

#[test]
fn written_frames_parse_back() {
    let mut out = Vec::new();
    write_data(&mut out, 3, true, b"hello");
    write_syn_reply(&mut out, 5, b"block");
    write_rst_stream(&mut out, 7, REFUSED_STREAM);
    write_ping(&mut out, 9);
    write_go_away(&mut out, 1);
    let mut frames = Vec::new();
    let mut rest = out.as_slice();
    while let Some((frame, used)) = parse(rest).unwrap() {
        frames.push(frame);
        rest = &rest[used..];
    }
    assert!(rest.is_empty());
    assert_eq!(
        frames,
        [
            Frame::Data {
                stream: 3,
                fin: true,
                data: b"hello"
            },
            Frame::SynReply {
                stream: 5,
                block: b"block"
            },
            Frame::RstStream {
                stream: 7,
                status: REFUSED_STREAM
            },
            Frame::Ping { id: 9 },
            Frame::GoAway,
        ]
    );
}

#[test]
fn syn_stream_skips_the_priority_fields() {
    // Control bit, version 3, type 1, FIN, length 14.
    let mut b = vec![0x80, 3, 0, 1, FLAG_FIN, 0, 0, 14];
    b.extend(1u32.to_be_bytes());
    b.extend(0u32.to_be_bytes());
    b.extend([0, 0]);
    b.extend(b"blck");
    let (frame, used) = parse(&b).unwrap().unwrap();
    assert_eq!(used, b.len());
    assert_eq!(
        frame,
        Frame::SynStream {
            stream: 1,
            fin: true,
            block: b"blck"
        }
    );
}

#[test]
fn partial_frames_wait_for_more() {
    let mut out = Vec::new();
    write_data(&mut out, 1, false, b"abcdef");
    for n in 0..out.len() {
        assert_eq!(parse(&out[..n]).unwrap(), None, "{n} bytes");
    }
}

#[test]
fn bad_frames_are_errors() {
    // Version 2.
    assert_eq!(
        parse(&[0x80, 2, 0, 6, 0, 0, 0, 4, 0, 0, 0, 1]),
        Err(FrameError::Version(2))
    );
    // Larger than allowed, even before it is all there.
    assert!(matches!(
        parse(&[0, 0, 0, 1, 0, 0x10, 0, 1]),
        Err(FrameError::TooLarge(_))
    ));
    // A PING without its ID.
    assert!(matches!(
        parse(&[0x80, 3, 0, 6, 0, 0, 0, 2, 0, 0]),
        Err(FrameError::Short { .. })
    ));
}

#[test]
fn unknown_control_frames_are_ignored() {
    // WINDOW_UPDATE (9) with its 8 bytes.
    let b = [0x80, 3, 0, 9, 0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 5];
    assert_eq!(parse(&b).unwrap(), Some((Frame::Ignored, b.len())));
}

#[test]
fn blocks_round_trip() {
    let block = encode_block(&[("StreamType", "data"), ("port", "8080")]);
    let headers = parse_block(&block).unwrap();
    assert_eq!(
        headers,
        [
            ("streamtype".to_owned(), "data".to_owned()),
            ("port".to_owned(), "8080".to_owned())
        ]
    );
    assert_eq!(header(&headers, "PORT"), Some("8080"));
    assert_eq!(header(&headers, "requestid"), None);
}

#[test]
fn nul_separated_values_are_several_headers() {
    let block = encode_block(&[("a", "1\u{0}2")]);
    let headers = parse_block(&block).unwrap();
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[1].1, "2");
}

#[test]
fn bad_blocks_are_errors() {
    assert!(parse_block(&[0, 0]).is_err());
    assert!(parse_block(&[0, 0, 0, 1, 0, 0, 0, 9, b'a']).is_err());
    assert_eq!(
        parse_block(&[0xff, 0xff, 0xff, 0xff]),
        Err(FrameError::TooManyHeaders(u32::MAX))
    );
    // 64 values in one header plus one more header.
    let many = vec!["x"; MAX_HEADERS].join("\u{0}");
    let block = encode_block(&[("a", &many), ("b", "1")]);
    assert!(matches!(
        parse_block(&block),
        Err(FrameError::TooManyHeaders(_))
    ));
}

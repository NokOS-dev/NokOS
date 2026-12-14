//! Reading tar streams: formats, extensions, broken and hostile headers.
//! No filesystem: runs everywhere.

mod tarball;

use std::io::Read;

use nok_image::unpack::archive::Archive;
use nok_image::unpack::tar::{Header, Kind, MAX_PATH, TarError, parse_header, parse_pax};
use tarball::{BLOCK, Head, Tar, checksum};

/// Every entry, with the data of files.
fn read_all(bytes: &[u8]) -> Result<Vec<(Header, Vec<u8>)>, TarError> {
    let mut archive = Archive::new(bytes);
    let mut out = Vec::new();
    while let Some(h) = archive.next_entry()? {
        let mut data = Vec::new();
        archive.data().read_to_end(&mut data)?;
        out.push((h, data));
    }
    Ok(out)
}

#[test]
fn entries_of_every_kind() {
    let mut tar = Tar::new();
    tar.dir("etc/")
        .file("etc/hosts", b"127.0.0.1 localhost\n")
        .symlink("etc/localtime", "/usr/share/zoneinfo/UTC")
        .hardlink("etc/hosts2", "etc/hosts")
        .entry(Head::new(b"run/fifo", b'6'), b"")
        .entry(
            Head {
                major: 1,
                minor: 3,
                ..Head::new(b"dev/null", b'3')
            },
            b"",
        )
        .entry(
            Head {
                mode: 0o4755,
                uid: 1000,
                gid: 100,
                ..Head::new(b"bin/su", b'0')
            },
            &[7; 1500],
        );
    let entries = read_all(&tar.finish()).unwrap();
    let kinds: Vec<_> = entries.iter().map(|(h, _)| h.kind).collect();
    use Kind::*;
    assert_eq!(kinds, [Dir, File, Symlink, Hardlink, Fifo, Char, File]);
    assert_eq!(entries[1].1, b"127.0.0.1 localhost\n");
    assert_eq!(entries[2].0.link, b"/usr/share/zoneinfo/UTC");
    assert_eq!(entries[3].0.link, b"etc/hosts");
    assert_eq!(entries[5].0.device, (1, 3));
    let su = &entries[6].0;
    assert_eq!(
        (su.mode, su.uid, su.gid, su.size),
        (0o4755, 1000, 100, 1500)
    );
    assert_eq!(su.mtime, 1_700_000_000);
    assert_eq!(entries[6].1, vec![7; 1500]);
}

#[test]
fn unread_data_is_skipped() {
    let mut tar = Tar::new();
    tar.file("a", &[1; 700]).file("b", b"second");
    let bytes = tar.finish();
    let mut archive = Archive::new(&bytes[..]);
    assert_eq!(archive.next_entry().unwrap().unwrap().path, b"a");
    let mut b = Vec::new();
    let h = archive.next_entry().unwrap().unwrap();
    archive.data().read_to_end(&mut b).unwrap();
    assert_eq!((h.path, b), (b"b".to_vec(), b"second".to_vec()));
    assert!(archive.next_entry().unwrap().is_none());
}

#[test]
fn pax_records_override_the_header() {
    let long = format!("{}/file", "d".repeat(300));
    let mut tar = Tar::new();
    tar.pax(&[
        ("path", long.as_bytes()),
        ("uid", b"70000"),
        ("mtime", b"1700000123.25"),
        ("SCHILY.xattr.user.mime", b"text/plain"),
        ("SCHILY.xattr.security.capability", b"\x01\x00"),
        ("comment", b"ignored"),
    ])
    .file("short", b"x");
    let entries = read_all(&tar.finish()).unwrap();
    let h = &entries[0].0;
    assert_eq!(h.path, long.as_bytes());
    assert_eq!((h.uid, h.mtime), (70000, 1_700_000_123));
    assert_eq!(
        h.xattrs,
        [
            ("user.mime".to_owned(), b"text/plain".to_vec()),
            ("security.capability".to_owned(), b"\x01\x00".to_vec())
        ]
    );
}

#[test]
fn gnu_long_names_and_the_ustar_prefix() {
    let name = "n".repeat(200);
    let target = "t".repeat(150);
    let mut tar = Tar::new();
    tar.gnu_long(b'L', name.as_bytes())
        .gnu_long(b'K', target.as_bytes())
        .symlink("cut", "cut");
    let mut prefixed = Head::new(b"file", b'0').block();
    prefixed[345..351].copy_from_slice(b"prefix");
    checksum(&mut prefixed);
    tar.raw(prefixed, b"");
    let entries = read_all(&tar.finish()).unwrap();
    assert_eq!(entries[0].0.path, name.as_bytes());
    assert_eq!(entries[0].0.link, target.as_bytes());
    assert_eq!(entries[1].0.path, b"prefix/file");
}

#[test]
fn base_256_numbers() {
    let mut block = Head::new(b"big", b'0').block();
    block[124..136].fill(0);
    block[124] = 0x80;
    block[135] = 5;
    checksum(&mut block);
    assert_eq!(parse_header(&block).unwrap().unwrap().size, 5);
    block[124] = 0xff;
    checksum(&mut block);
    assert!(matches!(
        parse_header(&block),
        Err(TarError::Number("size"))
    ));
}

#[test]
fn broken_headers_are_errors() {
    let mut block = Head::new(b"x", b'0').block();
    block[0] = b'y';
    assert!(matches!(parse_header(&block), Err(TarError::Checksum)));

    let mut block = Head::new(b"x", b'0').block();
    block[100..108].copy_from_slice(b"0000089\0");
    checksum(&mut block);
    assert!(matches!(
        parse_header(&block),
        Err(TarError::Number("mode"))
    ));

    let cut = Tar::new().file("x", b"data").finish();
    assert!(matches!(read_all(&cut[..300]), Err(TarError::Truncated(_))));
    let short_data = &cut[..BLOCK + 2];
    assert!(read_all(short_data).is_err());

    let mut dangling = Tar::new();
    dangling.pax(&[("path", b"x")]);
    assert!(matches!(
        read_all(&dangling.finish()),
        Err(TarError::Dangling)
    ));
}

#[test]
fn unsupported_entries_are_refused() {
    for (flag, want) in [(b'S', "sparse"), (b'M', "multi-volume"), (b'Z', "type")] {
        let tar = Tar::new().entry(Head::new(b"x", flag), b"").finish();
        let err = read_all(&tar).unwrap_err().to_string();
        assert!(err.contains(want), "{err}");
    }
    let mut tar = Tar::new();
    tar.pax(&[("GNU.sparse.map", b"0,1")]).file("x", b"");
    assert!(matches!(
        read_all(&tar.finish()),
        Err(TarError::Unsupported(_))
    ));
}

#[test]
fn limits() {
    let long = vec![b'a'; MAX_PATH + 1];
    let mut tar = Tar::new();
    tar.pax(&[("path", &long)]).file("x", b"");
    assert!(matches!(
        read_all(&tar.finish()),
        Err(TarError::TooLong { .. })
    ));

    let mut tar = Tar::new();
    tar.gnu_long(b'L', &vec![b'a'; MAX_PATH + 10])
        .file("x", b"");
    assert!(matches!(
        read_all(&tar.finish()),
        Err(TarError::TooLong { .. })
    ));

    // A pax header claiming 2 MiB is refused before it is read.
    let mut head = Head::new(b"pax", b'x').block();
    head[124..136].copy_from_slice(b"00010000000\0");
    checksum(&mut head);
    let mut tar = Tar::new();
    tar.raw(head, b"");
    assert!(matches!(
        read_all(&tar.finish()),
        Err(TarError::TooLong { .. })
    ));
}

#[test]
fn the_end_is_the_first_zero_block_or_the_end_of_the_stream() {
    let mut tar = Tar::new();
    tar.file("x", b"1");
    let mut one_zero = tar.bytes.clone();
    one_zero.extend([0; BLOCK]);
    assert_eq!(read_all(&one_zero).unwrap().len(), 1);
    assert_eq!(read_all(&tar.bytes).unwrap().len(), 1);
    assert_eq!(read_all(&[]).unwrap().len(), 0);
}

#[test]
fn directories_carry_no_data() {
    // A size on a directory is not data, as in Go's archive/tar.
    let mut tar = Tar::new();
    let dir = Head {
        size: 3,
        ..Head::new(b"d/", b'5')
    };
    tar.raw(dir.block(), b"").file("f", b"ok");
    let entries = read_all(&tar.finish()).unwrap();
    assert_eq!(entries[0].0.size, 0);
    assert_eq!(entries[1].1, b"ok");
}

#[test]
fn pax_records() {
    assert_eq!(
        parse_pax(b"8 a=bcd\n\0\0").unwrap(),
        [(b"a".to_vec(), b"bcd".to_vec())]
    );
    for bad in [
        &b"9 a=bcd"[..],
        b"x a=b\n",
        b"99 a=b\n",
        b"5 a=b\n",
        b"6 ab\n\n",
        b"+6 a=b\n",
    ] {
        assert!(
            parse_pax(bad).is_err(),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn random_bytes_never_panic() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let valid = Tar::new()
        .file("a", b"1")
        .pax(&[("path", b"b")])
        .file("x", b"2")
        .finish();
    for _ in 0..20_000 {
        let mut bytes = valid.clone();
        for _ in 0..(next() % 8) {
            let i = (next() as usize) % bytes.len();
            bytes[i] = next() as u8;
        }
        bytes.truncate((next() as usize) % (bytes.len() + 1));
        let _ = read_all(&bytes);
        let block: [u8; BLOCK] = std::array::from_fn(|_| next() as u8);
        let _ = parse_header(&block);
        let _ = parse_pax(&block);
    }
}

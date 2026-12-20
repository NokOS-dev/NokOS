use super::*;

#[test]
fn dictionary_is_the_spdy3_one() {
    assert_eq!(DICTIONARY.len(), 1423);
    assert_eq!(adler32(DICTIONARY), 0xe3c6_a7c2);
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// Made by zlib level 9 with the dictionary and a sync flush per block, as
/// Go's spdystream writes them (3.2 spike).
const GO_BLOCKS: [(&str, &str); 3] = [
    (
        "000000010000000a73747265616d74797065000000056572726f72",
        "78f9e3c6a7c202a62346703a2b294a4dcc851625aca9a08006000000ffff",
    ),
    (
        "000000010000000a73747265616d74797065000000067374646f7574",
        "c22a054ccc29f9a52500000000ffff",
    ),
    (
        "0000000300000004706f727400000004383038300000000972657175657374696400000001300000000a73747265616d747970650000000464617461",
        "02a55548b15d04ce2116061606409ab30812cd99a0e4cf6880a11b54462502000000ffff",
    ),
];

#[test]
fn blocks_with_the_dictionary_inflate() {
    let mut inflater = Inflater::new();
    for (plain, packed) in GO_BLOCKS {
        assert_eq!(inflater.block(&hex(packed)).unwrap(), hex(plain));
    }
}

#[test]
fn the_zlib_header_may_come_in_pieces() {
    let packed = hex(GO_BLOCKS[0].1);
    let mut inflater = Inflater::new();
    for byte in &packed[..3] {
        assert_eq!(inflater.block(std::slice::from_ref(byte)).unwrap(), b"");
    }
    let rest = inflater.block(&packed[3..]).unwrap();
    assert_eq!(rest, hex(GO_BLOCKS[0].0));
}

#[test]
fn our_blocks_inflate() {
    let mut deflater = Deflater::new();
    let mut inflater = Inflater::new();
    for n in 0..50 {
        let plain = format!("block {n} streamtype error port 8080 ").repeat(n + 1);
        let packed = deflater.block(plain.as_bytes()).unwrap();
        assert_eq!(inflater.block(&packed).unwrap(), plain.as_bytes());
    }
}

#[test]
fn bad_streams_are_errors() {
    assert_eq!(Inflater::new().block(&[0x00, 0x00]), Err(ZlibError::Header));
    // FDICT with another dictionary ID.
    assert_eq!(
        Inflater::new().block(&[0x78, 0xf9, 0, 0, 0, 1]),
        Err(ZlibError::Dictionary(1))
    );
    // A reserved block type after a good header.
    assert!(matches!(
        Inflater::new().block(&[0x78, 0x9c, 0xff, 0xff]),
        Err(ZlibError::Inflate(_))
    ));
}

#[test]
fn huge_blocks_are_refused() {
    let mut deflater = Deflater::new();
    let packed = deflater.block(&vec![b'a'; MAX_BLOCK + 1]).unwrap();
    assert_eq!(Inflater::new().block(&packed), Err(ZlibError::TooLarge));
}

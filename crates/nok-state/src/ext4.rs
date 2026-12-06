//! The ext4 superblock, and what a partition holds.
//!
//! Disk contents are untrusted: nothing here panics on any input.

use crate::crc::crc32c_raw;

/// Label of a finished STATE filesystem.
pub const LABEL: &str = "nok-state";
/// Label while the first format is not finished; such a filesystem holds no
/// data yet and may be formatted again.
pub const LABEL_NEW: &str = "nok-state-new";

/// Where the superblock starts in the partition, and its size.
pub const SUPERBLOCK_OFFSET: u64 = 1024;
pub const SUPERBLOCK_SIZE: usize = 1024;

/// Bytes read from each end of a partition to tell what it holds. Covers the
/// signatures of the usual filesystems, LUKS, LVM and RAID.
pub const PROBE_BYTES: u64 = 1 << 20;

const MAGIC: u16 = 0xEF53;
const INCOMPAT_64BIT: u32 = 0x80;
const RO_COMPAT_METADATA_CSUM: u32 = 0x400;
const CHECKSUM_AT: usize = 0x3FC;
const LABEL_AT: usize = 0x78;
const LABEL_LEN: usize = 16;

/// What matters here from an ext2/3/4 superblock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub label: String,
    pub block_size: u64,
    pub blocks: u64,
}

impl Superblock {
    pub fn bytes(&self) -> u64 {
        self.block_size.saturating_mul(self.blocks)
    }
}

fn get16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn get32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Parses the superblock in `sb` (its 1024 bytes, not the partition start).
pub fn parse(sb: &[u8]) -> Option<Superblock> {
    if sb.len() < SUPERBLOCK_SIZE || get16(sb, 0x38)? != MAGIC {
        return None;
    }
    let log = get32(sb, 0x18)?;
    // 1 KiB to 64 KiB.
    if log > 6 {
        return None;
    }
    let mut blocks = u64::from(get32(sb, 0x04)?);
    if get32(sb, 0x60)? & INCOMPAT_64BIT != 0 {
        blocks |= u64::from(get32(sb, 0x150)?) << 32;
    }
    let raw = sb.get(LABEL_AT..LABEL_AT + LABEL_LEN)?;
    let end = raw.iter().position(|&b| b == 0).unwrap_or(LABEL_LEN);
    Some(Superblock {
        label: String::from_utf8_lossy(raw.get(..end)?).into_owned(),
        block_size: 1024 << log,
        blocks,
    })
}

fn has_checksum(sb: &[u8]) -> bool {
    get32(sb, 0x64).is_some_and(|f| f & RO_COMPAT_METADATA_CSUM != 0)
}

/// The superblock checksum as the kernel computes it.
fn checksum(sb: &[u8]) -> Option<u32> {
    Some(crc32c_raw(!0, sb.get(..CHECKSUM_AT)?))
}

/// Whether the checksum matches, or there is none.
pub fn checksum_ok(sb: &[u8]) -> bool {
    !has_checksum(sb) || (checksum(sb).is_some() && get32(sb, CHECKSUM_AT) == checksum(sb))
}

/// `sb` with a new label and checksum. `None` if it is not a superblock or the
/// label does not fit.
pub fn with_label(sb: &[u8], label: &str) -> Option<Vec<u8>> {
    parse(sb)?;
    if label.len() > LABEL_LEN {
        return None;
    }
    let mut out = sb.get(..SUPERBLOCK_SIZE)?.to_vec();
    let field = out.get_mut(LABEL_AT..LABEL_AT + LABEL_LEN)?;
    field.fill(0);
    field
        .get_mut(..label.len())?
        .copy_from_slice(label.as_bytes());
    if has_checksum(&out) {
        let sum = checksum(&out)?;
        out.get_mut(CHECKSUM_AT..)?
            .copy_from_slice(&sum.to_le_bytes());
    }
    Some(out)
}

/// What a partition holds, from its first and last [`PROBE_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// Only zeros: never used.
    Empty,
    /// A first format that did not finish.
    Unfinished,
    /// A STATE filesystem.
    State(Superblock),
    /// Anything else. Never touched.
    Foreign,
}

pub fn classify(head: &[u8], tail: &[u8]) -> Content {
    let at = SUPERBLOCK_OFFSET as usize;
    if let Some(sb) = head.get(at..at + SUPERBLOCK_SIZE).and_then(parse) {
        return match sb.label.as_str() {
            LABEL => Content::State(sb),
            LABEL_NEW => Content::Unfinished,
            _ => Content::Foreign,
        };
    }
    if head.iter().chain(tail).all(|&b| b == 0) {
        Content::Empty
    } else {
        Content::Foreign
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made by mke2fs 1.47.4: `mke2fs -t ext4 -L nok-state-new` on 16 MiB.
    const MADE: &[u8; 1024] = include_bytes!("testdata/ext4-superblock.bin");

    fn partition_head(sb: &[u8]) -> Vec<u8> {
        let mut head = vec![0; 4096];
        head[1024..2048].copy_from_slice(sb);
        head
    }

    #[test]
    fn reads_a_superblock_made_by_mke2fs() {
        let sb = parse(MADE).unwrap();
        assert_eq!(sb.label, LABEL_NEW);
        assert_eq!(sb.block_size, 1024);
        assert_eq!(sb.blocks, 16384);
        assert_eq!(sb.bytes(), 16 << 20);
        assert!(has_checksum(MADE));
        assert!(checksum_ok(MADE), "same checksum as the kernel");
    }

    #[test]
    fn relabelling_keeps_the_checksum_right() {
        let done = with_label(MADE, LABEL).unwrap();
        assert!(checksum_ok(&done));
        assert_eq!(parse(&done).unwrap().label, LABEL);
        // Only the label and the checksum change.
        let changed: Vec<usize> = (0..1024).filter(|&i| done[i] != MADE[i]).collect();
        assert!(
            changed
                .iter()
                .all(|&i| (LABEL_AT..LABEL_AT + 16).contains(&i) || i >= CHECKSUM_AT)
        );
        let mut bad = done.clone();
        bad[0x10] ^= 1;
        assert!(!checksum_ok(&bad));
        assert_eq!(with_label(MADE, "a label that is too long"), None);
        assert_eq!(with_label(&[0; 1024], LABEL), None);
    }

    #[test]
    fn classifies_contents() {
        let zero = vec![0; 4096];
        assert_eq!(classify(&zero, &zero), Content::Empty);
        assert_eq!(classify(&partition_head(MADE), &zero), Content::Unfinished);
        let state = with_label(MADE, LABEL).unwrap();
        assert!(matches!(
            classify(&partition_head(&state), &zero),
            Content::State(_)
        ));
        let other = with_label(MADE, "data").unwrap();
        assert_eq!(classify(&partition_head(&other), &zero), Content::Foreign);
        // XFS, and something only at the end (such as old RAID metadata).
        let mut xfs = zero.clone();
        xfs[..4].copy_from_slice(b"XFSB");
        assert_eq!(classify(&xfs, &zero), Content::Foreign);
        let mut tail = zero.clone();
        tail[4000] = 1;
        assert_eq!(classify(&zero, &tail), Content::Foreign);
        assert_eq!(classify(&[], &[]), Content::Empty);
    }

    #[test]
    fn random_input_never_panics() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..20_000 {
            let mut sb = MADE.to_vec();
            if round % 2 == 0 {
                for _ in 0..1 + next() % 8 {
                    let at = (next() % 1024) as usize;
                    sb[at] = next() as u8;
                }
            } else {
                sb.iter_mut().for_each(|b| *b = next() as u8);
                sb[0x38..0x3A].copy_from_slice(&MAGIC.to_le_bytes());
            }
            let len = (next() % 1100) as usize;
            let short = &sb[..len.min(1024)];
            let _ = parse(short);
            let _ = checksum_ok(short);
            let _ = with_label(short, LABEL);
            let _ = classify(&partition_head(&sb)[..len * 4 % 4096], short);
        }
    }
}

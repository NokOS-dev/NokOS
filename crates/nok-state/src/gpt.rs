//! GUID partition tables (UEFI specification, chapter 5): reading them,
//! growing the last partition to the end of the disk, and making new ones for
//! disk images.
//!
//! Disk contents are untrusted: nothing here panics on any input.

use std::fmt;

use thiserror::Error;

use crate::crc::crc32;

/// A GUID in the byte order GPT stores it: the first three fields are
/// little-endian.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    pub const ZERO: Guid = Guid([0; 16]);
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-",
            b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9]
        )?;
        b[10..].iter().try_for_each(|x| write!(f, "{x:02x}"))
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The `/var` partition type of the Discoverable Partitions Specification,
/// `4d21b016-b534-45c2-a9fb-5c16e091fd2d`.
pub const STATE_TYPE: Guid = Guid([
    0x16, 0xb0, 0x21, 0x4d, 0x34, 0xb5, 0xc2, 0x45, 0xa9, 0xfb, 0x5c, 0x16, 0xe0, 0x91, 0xfd, 0x2d,
]);

/// Partition name of the STATE partition.
pub const STATE_NAME: &str = "nok-state";

const SIGNATURE: &[u8; 8] = b"EFI PART";
const REVISION: u32 = 0x0001_0000;
const HEADER_SIZE: usize = 92;
/// The only entry size Linux accepts.
pub const ENTRY_SIZE: usize = 128;
/// Entries in a new table, the usual number.
const NEW_COUNT: u32 = 128;
/// Keeps a broken header from asking for a huge read.
const MAX_ENTRIES_BYTES: usize = 1 << 20;
/// UTF-16 code units in a partition name.
const NAME_UNITS: usize = 36;
/// Partitions start and end on this boundary.
const ALIGN_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GptError {
    #[error("no GPT signature")]
    Signature,
    #[error("GPT header is damaged")]
    Header,
    #[error("GPT header checksum does not match")]
    HeaderChecksum,
    #[error("GPT header says it is at sector {found}, not {expected}")]
    Location { expected: u64, found: u64 },
    #[error("GPT entry array is damaged")]
    Entries,
    #[error("GPT entry array checksum does not match")]
    EntriesChecksum,
    #[error("GPT entry {0} lies outside the usable sectors")]
    EntryRange(u32),
    #[error("the disk is smaller than its partition table says")]
    DiskShrank,
    #[error("cannot read sector {0}")]
    Read(u64),
    #[error("partition does not fit: {0}")]
    Layout(&'static str),
}

/// The fields of a GPT header that matter here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable: u64,
    pub last_usable: u64,
    pub disk_guid: Guid,
    pub entries_lba: u64,
    pub count: u32,
    pub entries_crc: u32,
}

impl Header {
    /// Bytes in the entry array.
    pub fn entries_len(&self) -> usize {
        self.count as usize * ENTRY_SIZE
    }

    /// Sectors the entry array takes.
    pub fn entries_sectors(&self, sector: u64) -> u64 {
        (self.entries_len() as u64).div_ceil(sector)
    }

    /// One sector with the header and its checksum.
    fn encode(&self, sector: u64) -> Vec<u8> {
        let mut out = vec![0; sector as usize];
        out[..8].copy_from_slice(SIGNATURE);
        put32(&mut out, 8, REVISION);
        put32(&mut out, 12, HEADER_SIZE as u32);
        put64(&mut out, 24, self.my_lba);
        put64(&mut out, 32, self.alternate_lba);
        put64(&mut out, 40, self.first_usable);
        put64(&mut out, 48, self.last_usable);
        out[56..72].copy_from_slice(&self.disk_guid.0);
        put64(&mut out, 72, self.entries_lba);
        put32(&mut out, 80, self.count);
        put32(&mut out, 84, ENTRY_SIZE as u32);
        put32(&mut out, 88, self.entries_crc);
        let crc = crc32(&out[..HEADER_SIZE]);
        put32(&mut out, 16, crc);
        out
    }
}

/// A used partition entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Position in the array; the kernel numbers the partition `index + 1`.
    pub index: u32,
    pub type_guid: Guid,
    pub unique: Guid,
    pub first_lba: u64,
    /// Inclusive.
    pub last_lba: u64,
    pub name: String,
}

impl Entry {
    pub fn sectors(&self) -> u64 {
        (self.last_lba - self.first_lba).saturating_add(1)
    }

    pub fn is_state(&self) -> bool {
        self.type_guid == STATE_TYPE && self.name == STATE_NAME
    }
}

/// A header with its entry array, both checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub header: Header,
    /// Exactly [`Header::entries_len`] bytes.
    pub raw_entries: Vec<u8>,
    pub entries: Vec<Entry>,
}

/// Data to write at a sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Write {
    pub lba: u64,
    pub data: Vec<u8>,
}

fn get32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn get64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

fn put32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(data: &mut [u8], at: usize, value: u64) {
    data[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn guid_at(data: &[u8], at: usize) -> Option<Guid> {
    Some(Guid(data.get(at..at + 16)?.try_into().ok()?))
}

/// Checks the header in `data`, read from sector `lba`.
pub fn parse_header(data: &[u8], lba: u64) -> Result<Header, GptError> {
    if data.get(..8) != Some(SIGNATURE.as_slice()) {
        return Err(GptError::Signature);
    }
    let size = get32(data, 12).ok_or(GptError::Header)? as usize;
    let bytes = data.get(..size).ok_or(GptError::Header)?;
    if size < HEADER_SIZE {
        return Err(GptError::Header);
    }
    let mut copy = bytes.to_vec();
    put32(&mut copy, 16, 0);
    if get32(data, 16) != Some(crc32(&copy)) {
        return Err(GptError::HeaderChecksum);
    }
    let field = |at| get64(data, at).ok_or(GptError::Header);
    let header = Header {
        my_lba: field(24)?,
        alternate_lba: field(32)?,
        first_usable: field(40)?,
        last_usable: field(48)?,
        disk_guid: guid_at(data, 56).ok_or(GptError::Header)?,
        entries_lba: field(72)?,
        count: get32(data, 80).ok_or(GptError::Header)?,
        entries_crc: get32(data, 88).ok_or(GptError::Header)?,
    };
    if header.my_lba != lba {
        return Err(GptError::Location {
            expected: lba,
            found: header.my_lba,
        });
    }
    let entry_size = get32(data, 84).ok_or(GptError::Header)? as usize;
    if entry_size != ENTRY_SIZE
        || header.count == 0
        || header.entries_len() > MAX_ENTRIES_BYTES
        || header.first_usable > header.last_usable
    {
        return Err(GptError::Entries);
    }
    Ok(header)
}

/// Checks the entry array of `header` in `data` and returns the used entries.
pub fn parse_entries(header: &Header, data: &[u8]) -> Result<Vec<Entry>, GptError> {
    let data = data.get(..header.entries_len()).ok_or(GptError::Entries)?;
    if crc32(data) != header.entries_crc {
        return Err(GptError::EntriesChecksum);
    }
    let mut entries = Vec::new();
    for (index, raw) in (0u32..).zip(data.as_chunks::<ENTRY_SIZE>().0) {
        let bad = || GptError::Entries;
        let type_guid = guid_at(raw, 0).ok_or_else(bad)?;
        if type_guid == Guid::ZERO {
            continue;
        }
        let entry = Entry {
            index,
            type_guid,
            unique: guid_at(raw, 16).ok_or_else(bad)?,
            first_lba: get64(raw, 32).ok_or_else(bad)?,
            last_lba: get64(raw, 40).ok_or_else(bad)?,
            name: decode_name(raw.get(56..).ok_or_else(bad)?),
        };
        if entry.first_lba > entry.last_lba
            || entry.first_lba < header.first_usable
            || entry.last_lba > header.last_usable
        {
            return Err(GptError::EntryRange(index));
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// UTF-16LE up to the first NUL.
fn decode_name(raw: &[u8]) -> String {
    let units = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0);
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Reads the primary table, or the backup at the end of the disk if the
/// primary is damaged. `read(lba, len)` returns `len` bytes from sector `lba`.
pub fn read_table(
    mut read: impl FnMut(u64, usize) -> Option<Vec<u8>>,
    sector: u64,
    disk_sectors: u64,
) -> Result<Table, GptError> {
    let mut one = |lba: u64| -> Result<Table, GptError> {
        let data = read(lba, sector as usize).ok_or(GptError::Read(lba))?;
        let header = parse_header(&data, lba)?;
        if header
            .entries_lba
            .saturating_add(header.entries_sectors(sector))
            > disk_sectors
        {
            return Err(GptError::Entries);
        }
        let raw = read(header.entries_lba, header.entries_len())
            .ok_or(GptError::Read(header.entries_lba))?;
        let entries = parse_entries(&header, &raw)?;
        let raw_entries = raw.get(..header.entries_len()).ok_or(GptError::Entries)?;
        Ok(Table {
            raw_entries: raw_entries.to_vec(),
            header,
            entries,
        })
    };
    match one(1) {
        Ok(table) => Ok(table),
        Err(primary) => match disk_sectors.checked_sub(1).map(&mut one) {
            Some(Ok(table)) => Ok(table),
            _ => Err(primary),
        },
    }
}

/// Last sector of a partition that ends at the last aligned boundary before
/// `last_usable`.
pub fn aligned_end(last_usable: u64, sector: u64) -> u64 {
    let align = (ALIGN_BYTES / sector.max(1)).max(1);
    (last_usable.saturating_add(1) / align * align).saturating_sub(1)
}

/// Where the backup table goes on a disk of `disk_sectors`: its entry array,
/// header, and the last usable sector before them.
fn backup_layout(entries_sectors: u64, disk_sectors: u64) -> Option<(u64, u64, u64)> {
    let header = disk_sectors.checked_sub(1)?;
    let entries = header.checked_sub(entries_sectors)?;
    Some((entries, header, entries.checked_sub(1)?))
}

/// What growing the table changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grow {
    /// In this order, so that a power cut leaves either the old or the new
    /// table readable: backup entries and header at the new end, primary
    /// entries, primary header, protective MBR.
    pub writes: Vec<Write>,
    /// New size in sectors of the partition, if it grew.
    pub grown_to: Option<u64>,
}

/// Plans to move the backup table to the end of a disk that grew, and to grow
/// the partition at `index` up to it if that partition is the last one.
///
/// `mbr` is sector 0. Returns `None` if the table already fits the disk.
pub fn plan_grow(
    table: &Table,
    index: u32,
    sector: u64,
    disk_sectors: u64,
    mbr: &[u8],
) -> Result<Option<Grow>, GptError> {
    if !(512..=65536).contains(&sector) || !sector.is_power_of_two() {
        return Err(GptError::Layout("unusual sector size"));
    }
    let old = &table.header;
    let entries_sectors = old.entries_sectors(sector);
    let (backup_entries, backup, last_usable) =
        backup_layout(entries_sectors, disk_sectors).ok_or(GptError::DiskShrank)?;
    if last_usable < old.last_usable {
        return Err(GptError::DiskShrank);
    }
    // A table read from the backup gets a primary in the usual place.
    let primary_entries = if old.my_lba == 1 { old.entries_lba } else { 2 };
    if primary_entries < 2 || primary_entries.saturating_add(entries_sectors) > old.first_usable {
        return Err(GptError::Entries);
    }
    let state = table
        .entries
        .iter()
        .find(|e| e.index == index)
        .ok_or(GptError::Layout("no such entry"))?;
    let is_last = table
        .entries
        .iter()
        .all(|e| e.index == index || e.last_lba < state.first_lba);
    let end = aligned_end(last_usable, sector);
    let grown_to = (is_last && end > state.last_lba).then(|| end - state.first_lba + 1);
    if grown_to.is_none()
        && old.my_lba == 1
        && old.alternate_lba == backup
        && old.last_usable == last_usable
    {
        return Ok(None);
    }

    let mut raw = table.raw_entries.clone();
    if grown_to.is_some() {
        put64(&mut raw, index as usize * ENTRY_SIZE + 40, end);
    }
    let primary = Header {
        my_lba: 1,
        alternate_lba: backup,
        last_usable,
        entries_lba: primary_entries,
        entries_crc: crc32(&raw),
        ..old.clone()
    };
    let backup_header = Header {
        my_lba: backup,
        alternate_lba: 1,
        entries_lba: backup_entries,
        ..primary.clone()
    };
    let mut writes = vec![
        Write {
            lba: backup_entries,
            data: raw.clone(),
        },
        Write {
            lba: backup,
            data: backup_header.encode(sector),
        },
        Write {
            lba: primary_entries,
            data: raw,
        },
        Write {
            lba: 1,
            data: primary.encode(sector),
        },
    ];
    if let Some(mbr) = protective_mbr(mbr, disk_sectors) {
        writes.push(Write { lba: 0, data: mbr });
    }
    Ok(Some(Grow { writes, grown_to }))
}

/// `mbr` with its protective entry covering the whole disk, or `None` if it
/// already does or is not a protective MBR.
pub fn protective_mbr(mbr: &[u8], disk_sectors: u64) -> Option<Vec<u8>> {
    if mbr.get(510..512) != Some([0x55, 0xAA].as_slice()) {
        return None;
    }
    let size = u32::try_from(disk_sectors.saturating_sub(1)).unwrap_or(u32::MAX);
    let at = (0..4)
        .map(|i| 446 + 16 * i)
        .find(|&at| mbr.get(at + 4) == Some(&0xEE) && get32(mbr, at + 8) == Some(1))?;
    if get32(mbr, at + 12) == Some(size) {
        return None;
    }
    let mut out = mbr.to_vec();
    put32(&mut out, at + 12, size);
    Some(out)
}

/// A partition of a new table.
#[derive(Debug, Clone)]
pub struct NewPartition<'a> {
    pub type_guid: Guid,
    pub unique: Guid,
    pub name: &'a str,
    pub first_lba: u64,
    pub last_lba: u64,
}

/// Usable sectors of a new table on a disk of `disk_sectors`.
pub fn new_usable(sector: u64, disk_sectors: u64) -> Option<(u64, u64)> {
    let entries_sectors = (NEW_COUNT as u64 * ENTRY_SIZE as u64).div_ceil(sector);
    let (_, _, last) = backup_layout(entries_sectors, disk_sectors)?;
    let first = 2 + entries_sectors;
    (first <= last).then_some((first, last))
}

/// Everything to write for a new table with a protective MBR.
pub fn new_disk(
    sector: u64,
    disk_sectors: u64,
    disk_guid: Guid,
    partitions: &[NewPartition<'_>],
) -> Result<Vec<Write>, GptError> {
    if !(512..=65536).contains(&sector) || !sector.is_power_of_two() {
        return Err(GptError::Layout("unusual sector size"));
    }
    let (first_usable, last_usable) =
        new_usable(sector, disk_sectors).ok_or(GptError::Layout("disk too small"))?;
    if partitions.len() > NEW_COUNT as usize {
        return Err(GptError::Layout("too many partitions"));
    }
    let mut raw = vec![0; NEW_COUNT as usize * ENTRY_SIZE];
    for (p, slot) in partitions.iter().zip(raw.as_chunks_mut::<ENTRY_SIZE>().0) {
        if p.first_lba < first_usable || p.last_lba > last_usable || p.first_lba > p.last_lba {
            return Err(GptError::Layout("outside the usable sectors"));
        }
        let name: Vec<u16> = p.name.encode_utf16().collect();
        if name.len() > NAME_UNITS {
            return Err(GptError::Layout("name too long"));
        }
        slot[..16].copy_from_slice(&p.type_guid.0);
        slot[16..32].copy_from_slice(&p.unique.0);
        put64(slot, 32, p.first_lba);
        put64(slot, 40, p.last_lba);
        for (i, unit) in name.iter().enumerate() {
            slot[56 + 2 * i..58 + 2 * i].copy_from_slice(&unit.to_le_bytes());
        }
    }
    let header = Header {
        my_lba: 1,
        alternate_lba: disk_sectors - 1,
        first_usable,
        last_usable,
        disk_guid,
        entries_lba: 2,
        count: NEW_COUNT,
        entries_crc: crc32(&raw),
    };
    let backup = Header {
        my_lba: disk_sectors - 1,
        alternate_lba: 1,
        entries_lba: last_usable + 1,
        ..header.clone()
    };
    let mut mbr = vec![0; sector as usize];
    mbr[446 + 4] = 0xEE;
    put32(&mut mbr, 446 + 8, 1);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    put32(
        &mut mbr,
        446 + 12,
        u32::try_from(disk_sectors - 1).unwrap_or(u32::MAX),
    );
    Ok(vec![
        Write { lba: 0, data: mbr },
        Write {
            lba: 1,
            data: header.encode(sector),
        },
        Write {
            lba: 2,
            data: raw.clone(),
        },
        Write {
            lba: backup.entries_lba,
            data: raw,
        },
        Write {
            lba: backup.my_lba,
            data: backup.encode(sector),
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 512;
    const MIB: u64 = 1 << 20;

    /// A disk image in memory.
    struct Disk(Vec<u8>);

    impl Disk {
        fn new(bytes: u64) -> Self {
            Disk(vec![0; bytes as usize])
        }

        fn sectors(&self) -> u64 {
            self.0.len() as u64 / S
        }

        fn apply(&mut self, writes: &[Write]) {
            for w in writes {
                let at = (w.lba * S) as usize;
                self.0[at..at + w.data.len()].copy_from_slice(&w.data);
            }
        }

        fn read(&self, lba: u64, len: usize) -> Option<Vec<u8>> {
            let at = usize::try_from(lba.checked_mul(S)?).ok()?;
            Some(self.0.get(at..at.checked_add(len)?)?.to_vec())
        }

        fn table(&self) -> Result<Table, GptError> {
            read_table(|lba, len| self.read(lba, len), S, self.sectors())
        }

        fn grow_to(&mut self, bytes: u64) {
            self.0.resize(bytes as usize, 0);
        }
    }

    fn other_type() -> Guid {
        Guid([7; 16])
    }

    /// A disk of `bytes` with a 1 MiB partition and then the STATE partition
    /// filling the rest.
    fn disk(bytes: u64) -> Disk {
        let mut d = Disk::new(bytes);
        let (_, last) = new_usable(S, d.sectors()).unwrap();
        let parts = [
            NewPartition {
                type_guid: other_type(),
                unique: Guid([1; 16]),
                name: "esp",
                first_lba: 2048,
                last_lba: 4095,
            },
            NewPartition {
                type_guid: STATE_TYPE,
                unique: Guid([2; 16]),
                name: STATE_NAME,
                first_lba: 4096,
                last_lba: aligned_end(last, S),
            },
        ];
        let writes = new_disk(S, d.sectors(), Guid([9; 16]), &parts).unwrap();
        d.apply(&writes);
        d
    }

    fn state(t: &Table) -> &Entry {
        t.entries.iter().find(|e| e.is_state()).unwrap()
    }

    fn mbr(d: &Disk) -> Vec<u8> {
        d.read(0, S as usize).unwrap()
    }

    #[test]
    fn state_type_is_the_discoverable_var_type() {
        assert_eq!(
            STATE_TYPE.to_string(),
            "4d21b016-b534-45c2-a9fb-5c16e091fd2d"
        );
    }

    #[test]
    fn new_disk_reads_back() {
        let d = disk(64 * MIB);
        let t = d.table().unwrap();
        assert_eq!(t.header.my_lba, 1);
        assert_eq!(t.header.alternate_lba, d.sectors() - 1);
        assert_eq!(t.entries.len(), 2);
        let s = state(&t);
        assert_eq!(s.index, 1);
        assert_eq!(s.first_lba, 4096);
        assert_eq!((s.last_lba + 1) * S, 63 * MIB);
        assert_eq!(t.entries[0].name, "esp");
        assert_eq!(protective_mbr(&mbr(&d), d.sectors()), None);
    }

    #[test]
    fn a_table_that_fits_needs_nothing() {
        let d = disk(64 * MIB);
        let t = d.table().unwrap();
        assert_eq!(plan_grow(&t, 1, S, d.sectors(), &mbr(&d)), Ok(None));
    }

    #[test]
    fn grows_the_last_partition_to_the_end() {
        let mut d = disk(64 * MIB);
        d.grow_to(128 * MIB);
        let t = d.table().unwrap();
        let grow = plan_grow(&t, 1, S, d.sectors(), &mbr(&d)).unwrap().unwrap();
        assert_eq!(grow.grown_to, Some((127 * MIB - 2 * MIB) / S));
        assert_eq!(grow.writes.len(), 5, "with the protective MBR");
        d.apply(&grow.writes);

        let t = d.table().unwrap();
        assert_eq!(t.header.alternate_lba, d.sectors() - 1);
        assert_eq!((state(&t).last_lba + 1) * S, 127 * MIB);
        // The backup is complete on its own.
        let backup = read_table(
            |lba, len| (lba != 1).then(|| d.read(lba, len)).flatten(),
            S,
            d.sectors(),
        )
        .unwrap();
        assert_eq!(backup.entries, t.entries);
        assert_eq!(plan_grow(&t, 1, S, d.sectors(), &mbr(&d)), Ok(None));
    }

    #[test]
    fn a_power_cut_leaves_the_old_or_the_new_table() {
        let mut before = disk(64 * MIB);
        before.grow_to(128 * MIB);
        let t = before.table().unwrap();
        let old_last = state(&t).last_lba;
        let grow = plan_grow(&t, 1, S, before.sectors(), &mbr(&before))
            .unwrap()
            .unwrap();
        let new_last = state(&t).first_lba + grow.grown_to.unwrap() - 1;
        for done in 0..=grow.writes.len() {
            let mut d = Disk(before.0.clone());
            d.apply(&grow.writes[..done]);
            let last = state(&d.table().unwrap()).last_lba;
            let expected = if done >= 3 { new_last } else { old_last };
            assert_eq!(last, expected, "after {done} writes");
        }
        // Torn between the primary entries and their header: the backup wins.
        let mut d = Disk(before.0.clone());
        d.apply(&grow.writes[..3]);
        assert_eq!(d.table().unwrap().header.my_lba, d.sectors() - 1);
    }

    #[test]
    fn a_table_read_from_the_backup_gets_a_new_primary() {
        let mut d = disk(64 * MIB);
        d.0[(S + 40) as usize] ^= 1;
        let t = d.table().unwrap();
        assert_eq!(t.header.my_lba, d.sectors() - 1);
        let grow = plan_grow(&t, 1, S, d.sectors(), &mbr(&d)).unwrap().unwrap();
        assert_eq!(grow.grown_to, None);
        d.apply(&grow.writes);
        assert_eq!(d.table().unwrap().header.my_lba, 1);
    }

    #[test]
    fn only_the_last_partition_grows() {
        let mut d = disk(64 * MIB);
        d.grow_to(128 * MIB);
        let t = d.table().unwrap();
        let grow = plan_grow(&t, 0, S, d.sectors(), &mbr(&d)).unwrap().unwrap();
        // The backup still moves to the end.
        assert_eq!(grow.grown_to, None);
        d.apply(&grow.writes);
        let t = d.table().unwrap();
        assert_eq!(t.header.alternate_lba, d.sectors() - 1);
        assert_eq!(t.entries[0].last_lba, 4095);
    }

    #[test]
    fn less_than_an_aligned_step_does_not_grow() {
        let mut d = disk(64 * MIB);
        d.grow_to(64 * MIB + 8 * 1024);
        let t = d.table().unwrap();
        let grow = plan_grow(&t, 1, S, d.sectors(), &mbr(&d)).unwrap().unwrap();
        assert_eq!(grow.grown_to, None);
    }

    #[test]
    fn a_smaller_disk_is_refused() {
        let mut d = disk(64 * MIB);
        let t = d.table().unwrap();
        d.grow_to(32 * MIB);
        assert_eq!(
            plan_grow(&t, 1, S, d.sectors(), &mbr(&d)),
            Err(GptError::DiskShrank)
        );
    }

    #[test]
    fn damage_is_detected() {
        let d = disk(64 * MIB);
        let header = d.read(1, S as usize).unwrap();
        assert_eq!(
            parse_header(&header, 2),
            Err(GptError::Location {
                expected: 2,
                found: 1
            })
        );
        let mut bad = header.clone();
        bad[40] ^= 1;
        assert_eq!(parse_header(&bad, 1), Err(GptError::HeaderChecksum));
        assert_eq!(parse_header(&[0; 512], 1), Err(GptError::Signature));
        let h = parse_header(&header, 1).unwrap();
        let mut entries = d.read(2, h.entries_len()).unwrap();
        entries[200] ^= 1;
        assert_eq!(parse_entries(&h, &entries), Err(GptError::EntriesChecksum));
        assert_eq!(parse_entries(&h, &entries[..100]), Err(GptError::Entries));
        // Both copies damaged.
        let mut d = disk(64 * MIB);
        d.0[(S + 40) as usize] ^= 1;
        let end = d.0.len() - S as usize + 40;
        d.0[end] ^= 1;
        assert_eq!(d.table(), Err(GptError::HeaderChecksum));
    }

    #[test]
    fn foreign_mbr_is_left_alone() {
        let mut m = vec![0; 512];
        m[510] = 0x55;
        m[511] = 0xAA;
        m[446 + 4] = 0x83;
        assert_eq!(protective_mbr(&m, 1000), None);
    }

    /// Repeatable random numbers (xorshift).
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn random_input_never_panics() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        let good = disk(4 * MIB);
        let sectors = good.sectors();
        for round in 0..20_000 {
            // Random bytes, and a good table with a few bytes changed.
            let mut d = Disk(good.0.clone());
            if round % 2 == 0 {
                for _ in 0..1 + random.next() % 4 {
                    let at = (S + random.next() % (S * 34)) as usize;
                    d.0[at] = random.next() as u8;
                }
            } else {
                for b in &mut d.0[..(S * 40) as usize] {
                    *b = random.next() as u8;
                }
                d.0[S as usize..S as usize + 8].copy_from_slice(SIGNATURE);
            }
            let header = d.read(1, S as usize).unwrap();
            let _ = parse_header(&header, 1);
            let disk_sectors = 1 + random.next() % (2 * sectors);
            if let Ok(t) = read_table(|lba, len| d.read(lba, len), S, disk_sectors) {
                for e in &t.entries {
                    let _ = plan_grow(&t, e.index, S, disk_sectors, &mbr(&d));
                }
                let _ = plan_grow(&t, 7, S, disk_sectors, &header);
            }
            let _ = protective_mbr(&header, random.next());
        }
    }
}

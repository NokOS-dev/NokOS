//! `cargo xtask disk`: the GPT disk image (ADR-015).
//!
//! The layout of ADR-010 from the start, so that Phase 4 never has to move a
//! partition on an installed node: ESP, ROOT-A/B, VERITY-A/B and the STATE
//! partition last, which grows to the end of the disk on the first boot
//! (ADR-014). Phase 1 fills only the ESP (the kernel as the default EFI
//! program, with its built-in command line) and ROOT-A; the other partitions
//! stay zero. The GPT comes from nok-state's own code, the ESP from mkfs.fat and
//! mtools. Same inputs, same bytes. Runs in the builder.
//!
//! Next to the image, `sources/` holds the source of the GPL programs in it
//! (the kernel and e2fsprogs) and `SHA256SUMS` lists everything.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use nok_state::gpt::{self, Guid, NewPartition};

use crate::kernel::{self, Profile};
use crate::vm::Arch;
use crate::{e2fsprogs, rootfs, util};

const MIB: u64 = 1 << 20;
const SECTOR: u64 = 512;
pub const IMAGE: &str = "nokos.img";
pub const QCOW2: &str = "nokos.qcow2";
const ESP_IMAGE: &str = "esp.img";
/// Times on the ESP: FAT cannot store 1970, and mtools reads this variable.
const ESP_TIME: u64 = 946_684_800; // 2000-01-01T00:00:00Z

/// What goes into a partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    Esp,
    Root,
    Empty,
}

/// One partition of the layout.
#[derive(Debug)]
pub struct Partition {
    pub name: &'static str,
    type_guid: &'static str,
    unique: &'static str,
    pub mib: u64,
    pub content: Content,
}

/// Disk GUID, fixed for reproducible images.
const DISK_GUID: &str = "9ec7ea12-57ca-4385-b4bb-ea2c9dce8045";
const ESP_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
/// Discoverable Partitions Specification, x86-64.
const ROOT_X86_64: &str = "4f68bce3-e8cd-4db1-96e7-fbcaf984b709";
const ROOT_VERITY_X86_64: &str = "2c7357ed-ebd2-46d9-aec1-23d437ec2bf5";

/// ADR-015, in disk order. The kernel finds ROOT-A by its name
/// (`root=PARTLABEL=nok-root-a`) and nok-state finds STATE by type and name.
pub const LAYOUT: &[Partition] = &[
    Partition {
        name: "esp",
        type_guid: ESP_TYPE,
        unique: "4b1bdf08-2e24-4a93-ae0f-e6e309eab574",
        mib: 256,
        content: Content::Esp,
    },
    Partition {
        name: "nok-root-a",
        type_guid: ROOT_X86_64,
        unique: "a6f431b0-2ece-4843-8e70-b9c2fd8f93ba",
        mib: 1024,
        content: Content::Root,
    },
    Partition {
        name: "nok-root-b",
        type_guid: ROOT_X86_64,
        unique: "93df45fe-1bfc-4182-b196-66e5a83077c0",
        mib: 1024,
        content: Content::Empty,
    },
    Partition {
        name: "nok-verity-a",
        type_guid: ROOT_VERITY_X86_64,
        unique: "6c5cbc8d-b483-431c-ac90-b722f761e3d9",
        mib: 64,
        content: Content::Empty,
    },
    Partition {
        name: "nok-verity-b",
        type_guid: ROOT_VERITY_X86_64,
        unique: "2f799495-56fc-4edc-beb8-098757344af2",
        mib: 64,
        content: Content::Empty,
    },
    Partition {
        name: gpt::STATE_NAME,
        type_guid: "4d21b016-b534-45c2-a9fb-5c16e091fd2d",
        unique: "159cd180-e091-4db2-a705-0420e7a4c9b4",
        mib: 64,
        content: Content::Empty,
    },
];

/// Parses a GUID in its usual text form into the byte order GPT stores.
fn guid(text: &str) -> Result<Guid> {
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || text.len() != 36 {
        bail!("not a GUID: {text}");
    }
    let mut b = [0; 16];
    for (i, byte) in b.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
            .with_context(|| format!("not a GUID: {text}"))?;
    }
    // The first three fields are little-endian on disk.
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    Ok(Guid(b))
}

/// Partitions with their first and last sector, from 1 MiB on, and the size
/// of the disk in sectors: 1 MiB after the last partition for the backup GPT.
fn placed() -> Result<(Vec<NewPartition<'static>>, u64)> {
    let mut next = MIB / SECTOR;
    let mut out = Vec::new();
    for p in LAYOUT {
        let sectors = p.mib * MIB / SECTOR;
        out.push(NewPartition {
            type_guid: guid(p.type_guid)?,
            unique: guid(p.unique)?,
            name: p.name,
            first_lba: next,
            last_lba: next + sectors - 1,
        });
        next += sectors;
    }
    Ok((out, next + MIB / SECTOR))
}

pub fn run(arch: Arch, qcow2: bool, check: bool) -> Result<()> {
    rootfs::check_arch(arch)?;
    let out = rootfs::dir(arch);
    let erofs = out.join(rootfs::IMAGE);
    if !erofs.is_file() {
        bail!(
            "{} not found; build it first with `cargo xtask builder run cargo xtask rootfs`",
            erofs.display()
        );
    }
    let kernel = Profile::VirtX86_64.built_image(&std::path::absolute(util::target_dir())?);
    if !kernel.is_file() {
        bail!(
            "{} not found; build it with `cargo xtask builder run cargo xtask kernel`",
            kernel.display()
        );
    }
    assemble(&out, &kernel)?;
    if qcow2 {
        let mut convert = Command::new("qemu-img");
        convert
            .args(["convert", "-f", "raw", "-O", "qcow2"])
            .arg(out.join(IMAGE))
            .arg(out.join(QCOW2));
        util::run(convert)?;
    } else {
        let _ = fs::remove_file(out.join(QCOW2));
    }
    sources(&out)?;
    checksums(&out)?;
    if check {
        reproducible(arch, &out, &kernel)?;
    }
    println!("{}", out.join(IMAGE).display());
    Ok(())
}

/// Writes the ESP image and the disk image in `out`, from `out/rootfs.erofs`.
pub(crate) fn assemble(out: &Path, kernel: &Path) -> Result<()> {
    let (partitions, sectors) = placed()?;
    let esp = out.join(ESP_IMAGE);
    let erofs = out.join(rootfs::IMAGE);
    make_esp(&esp, kernel, LAYOUT[0].mib)?;

    let image = out.join(IMAGE);
    let _ = fs::remove_file(&image);
    let mut disk = fs::File::create(&image)?;
    // Sparse: only written blocks take space.
    disk.set_len(sectors * SECTOR)?;
    for write in gpt::new_disk(SECTOR, sectors, guid(DISK_GUID)?, &partitions)? {
        disk.seek(SeekFrom::Start(write.lba * SECTOR))?;
        disk.write_all(&write.data)?;
    }
    for (p, placed) in LAYOUT.iter().zip(&partitions) {
        let from = match p.content {
            Content::Esp => &esp,
            Content::Root => &erofs,
            Content::Empty => continue,
        };
        let room = (placed.last_lba + 1 - placed.first_lba) * SECTOR;
        copy_into(&mut disk, placed.first_lba * SECTOR, from, room)
            .with_context(|| format!("partition {}", p.name))?;
    }
    disk.sync_all()?;
    Ok(())
}

/// Copies `from` to `offset`, skipping blocks of zeros so the image stays
/// sparse (the new image is zero everywhere).
fn copy_into(disk: &mut fs::File, offset: u64, from: &Path, room: u64) -> Result<()> {
    let mut input = fs::File::open(from).with_context(|| format!("open {}", from.display()))?;
    let len = input.metadata()?.len();
    if len > room {
        bail!(
            "{} is {len} bytes, the partition holds {room}",
            from.display()
        );
    }
    let mut buf = vec![0; MIB as usize];
    let mut at = offset;
    loop {
        let n = read_full(&mut input, &mut buf)?;
        if n == 0 {
            return Ok(());
        }
        if buf[..n].iter().any(|b| *b != 0) {
            disk.seek(SeekFrom::Start(at))?;
            disk.write_all(&buf[..n])?;
        }
        at += n as u64;
    }
}

fn read_full(input: &mut fs::File, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// A FAT32 ESP with the kernel at the default path of removable media, which
/// firmware boots without any boot entry.
fn make_esp(esp: &Path, kernel: &Path, mib: u64) -> Result<()> {
    let _ = fs::remove_file(esp);
    let staged = esp.with_file_name("BOOTX64.EFI");
    fs::copy(kernel, &staged).with_context(|| format!("copy {}", kernel.display()))?;
    fs::File::options()
        .write(true)
        .open(&staged)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(ESP_TIME))?;
    let time = ESP_TIME.to_string();
    let mtools = |args: &[&str]| {
        let mut cmd = Command::new(args[0]);
        cmd.args(&args[1..])
            .env("SOURCE_DATE_EPOCH", &time)
            .env("TZ", "UTC")
            // No mtools configuration of the build machine.
            .env("MTOOLSRC", "/dev/null");
        cmd
    };
    let esp_arg = esp.to_string_lossy();
    let kib = (mib * 1024).to_string();
    // --invariant: a fixed volume ID and no time in the boot sector.
    util::run(mtools(&[
        "mkfs.fat",
        "-C",
        "-F",
        "32",
        "-s",
        "2",
        "-n",
        "ESP",
        "--invariant",
        &esp_arg,
        &kib,
    ]))?;
    util::run(mtools(&["mmd", "-i", &esp_arg, "::/EFI", "::/EFI/BOOT"]))?;
    util::run(mtools(&[
        "mcopy",
        "-m",
        "-i",
        &esp_arg,
        &staged.to_string_lossy(),
        "::/EFI/BOOT/BOOTX64.EFI",
    ]))?;
    fs::remove_file(&staged)?;
    Ok(())
}

/// The source of the GPL programs in the image (ADR-015): the kernel with its
/// configuration, and e2fsprogs.
fn sources(out: &Path) -> Result<()> {
    let dir = out.join("sources");
    fs::create_dir_all(&dir)?;
    let root = util::workspace_root();
    let e2fs = e2fsprogs::dir().join("src");
    let mut files = vec![
        util::fetch(&kernel::SOURCE)?,
        root.join("kernel/base.config"),
        root.join("kernel/profiles/virt-x86_64.config"),
    ];
    for entry in fs::read_dir(&e2fs).with_context(|| format!("read {}", e2fs.display()))? {
        files.push(entry?.path());
    }
    for from in files {
        let name = from.file_name().context("source without a name")?;
        let to = dir.join(name);
        let _ = fs::remove_file(&to);
        // The kernel tarball is large: link it when the cache is on the same
        // filesystem.
        if fs::hard_link(&from, &to).is_err() {
            fs::copy(&from, &to).with_context(|| format!("copy {}", from.display()))?;
        }
    }
    fs::write(dir.join("README"), SOURCES_README)?;
    Ok(())
}

const SOURCES_README: &str = "\
Source code of the GPL-2 programs in this NokOS disk image.

- linux-*.tar.xz: the Linux kernel, unchanged, as published on kernel.org.
  base.config and virt-x86_64.config are the configuration fragments; the
  kernel is built from tinyconfig with them (cargo xtask kernel).
- e2fsprogs-*.tar.xz: e2fsprogs, unchanged; mke2fs, e2fsck and resize2fs are
  built as static programs (builder/Dockerfile). NOTICE and uuid-COPYING are
  its license notices.

No patches are applied to either.
";

/// `SHA256SUMS` of the images and the sources, with paths relative to `out`.
fn checksums(out: &Path) -> Result<()> {
    let mut files = vec![PathBuf::from(IMAGE)];
    if out.join(QCOW2).is_file() {
        files.push(PathBuf::from(QCOW2));
    }
    let mut sources: Vec<_> = fs::read_dir(out.join("sources"))?
        .map(|e| e.map(|e| Path::new("sources").join(e.file_name())))
        .collect::<std::io::Result<_>>()?;
    sources.sort();
    files.extend(sources);
    let mut text = String::new();
    for file in files {
        text.push_str(&format!(
            "{}  {}\n",
            util::sha256(&out.join(&file))?,
            file.display()
        ));
    }
    fs::write(out.join("SHA256SUMS"), text)?;
    Ok(())
}

/// Builds the root filesystem and the disk again in `out/check` and fails if
/// a byte differs.
fn reproducible(arch: Arch, out: &Path, kernel: &Path) -> Result<()> {
    let again = out.join("check");
    fs::create_dir_all(&again)?;
    rootfs::make(arch, &again)?;
    assemble(&again, kernel)?;
    for name in [rootfs::IMAGE, ESP_IMAGE, IMAGE] {
        let (first, second) = (
            util::sha256(&out.join(name))?,
            util::sha256(&again.join(name))?,
        );
        if first != second {
            bail!("{name} is not reproducible: {first} then {second}");
        }
        println!("reproducible: {name} {first}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guids_parse_into_gpt_byte_order() {
        assert_eq!(
            guid(gpt::STATE_TYPE.to_string().as_str()).unwrap(),
            gpt::STATE_TYPE
        );
        for p in LAYOUT {
            assert_eq!(guid(p.type_guid).unwrap().to_string(), p.type_guid);
            assert_eq!(guid(p.unique).unwrap().to_string(), p.unique);
        }
        assert!(guid("4d21b016-b534-45c2-a9fb-5c16e091fd2").is_err());
        assert!(guid("4d21b016-b534-45c2-a9fb-5c16e091fd2x").is_err());
    }

    #[test]
    fn layout_follows_adr_015() {
        let names: Vec<_> = LAYOUT.iter().map(|p| p.name).collect();
        assert_eq!(
            names,
            [
                "esp",
                "nok-root-a",
                "nok-root-b",
                "nok-verity-a",
                "nok-verity-b",
                "nok-state"
            ]
        );
        let mut uniques: Vec<_> = LAYOUT.iter().map(|p| p.unique).collect();
        uniques.push(DISK_GUID);
        uniques.sort_unstable();
        uniques.dedup();
        assert_eq!(uniques.len(), LAYOUT.len() + 1);
        let state = LAYOUT.last().unwrap();
        assert_eq!(guid(state.type_guid).unwrap(), gpt::STATE_TYPE);
        assert_eq!(state.content, Content::Empty);
    }

    #[test]
    fn partitions_are_aligned_and_state_is_last() {
        let (partitions, sectors) = placed().unwrap();
        let per_mib = MIB / SECTOR;
        let mut end = per_mib - 1;
        for p in &partitions {
            assert_eq!(p.first_lba, end + 1, "{}", p.name);
            assert_eq!(p.first_lba % per_mib, 0, "{}", p.name);
            assert_eq!((p.last_lba + 1) % per_mib, 0, "{}", p.name);
            end = p.last_lba;
        }
        // 2498 MiB: 1 + 256 + 2 * 1024 + 2 * 64 + 64 + 1.
        assert_eq!(sectors * SECTOR, 2498 * MIB);
        // nok-state grows the last partition up to the aligned end.
        let (_, last_usable) = gpt::new_usable(SECTOR, sectors).unwrap();
        assert_eq!(gpt::aligned_end(last_usable, SECTOR), end);
    }

    #[test]
    fn table_reads_back_with_nok_state() {
        let (partitions, sectors) = placed().unwrap();
        let writes = gpt::new_disk(SECTOR, sectors, guid(DISK_GUID).unwrap(), &partitions).unwrap();
        let read = |lba: u64, len: usize| {
            let mut data = vec![0; len];
            for w in &writes {
                for (i, b) in w.data.iter().enumerate() {
                    let at = (w.lba * SECTOR) as usize + i;
                    let start = (lba * SECTOR) as usize;
                    if (start..start + len).contains(&at) {
                        data[at - start] = *b;
                    }
                }
            }
            Some(data)
        };
        let table = gpt::read_table(read, SECTOR, sectors).unwrap();
        assert_eq!(table.entries.len(), LAYOUT.len());
        assert!(table.entries.last().unwrap().is_state());
        assert_eq!(table.entries.iter().filter(|e| e.is_state()).count(), 1);
    }
}

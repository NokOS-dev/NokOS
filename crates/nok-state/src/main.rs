//! `nok-state`: prepares the STATE partition and mounts it on `/var`
//! (ADR-014). nok-init runs it once before any service; the exit code is one
//! of [`nok_state::exit`], or 1 for a failure.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    if let Err(e) = nok_telemetry::init_logging("nok-state") {
        eprintln!("nok-state: {e}");
    }
    match linux::prepare() {
        Ok(code) => std::process::ExitCode::from(code),
        Err(e) => {
            tracing::error!("STATE partition not used: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("nok-state runs only on Linux");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::process::Command;

    use anyhow::{Context, Result, bail};
    use nok_config::drive::{DEFAULT_LABEL, fat_label, label_from_cmdline};
    use nok_state::disk::{self, Disk, Partition, read_at, write_at};
    use nok_state::ext4::{self, Content, LABEL, LABEL_NEW, PROBE_BYTES};
    use nok_state::{exit, gpt};
    use rustix::mount::{MountFlags, mount};
    use tracing::{debug, info, warn};

    const VAR: &str = "/var";
    const MKE2FS: &str = "/usr/sbin/mke2fs";
    const E2FSCK: &str = "/usr/sbin/e2fsck";
    const RESIZE2FS: &str = "/usr/sbin/resize2fs";
    const MIB: u64 = 1 << 20;

    pub fn prepare() -> Result<u8> {
        let Some((disk, table, entry)) = find()? else {
            info!("no STATE partition");
            return Ok(exit::NOT_FOUND);
        };
        let mbr = disk
            .read(0, disk.sector as usize)
            .context("cannot read the MBR")?;
        if let Some(grow) = gpt::plan_grow(&table, entry.index, disk.sector, disk.sectors, &mbr)? {
            disk.write(&grow.writes)
                .with_context(|| format!("cannot write the partition table of {}", disk.path()))?;
            // A table that did not change would reboot the machine forever.
            let written = gpt::read_table(|l, n| disk.read(l, n), disk.sector, disk.sectors)?;
            if gpt::plan_grow(&written, entry.index, disk.sector, disk.sectors, &mbr)?
                .is_some_and(|g| g.grown_to.is_some())
            {
                bail!("the partition table of {} did not change", disk.path());
            }
            match grow.grown_to {
                Some(sectors) => {
                    info!(
                        "STATE partition grown to {} MiB in the partition table, reboot needed",
                        sectors * disk.sector / MIB
                    );
                    return Ok(exit::REBOOT);
                }
                None => info!("backup partition table moved to the end of {}", disk.path()),
            }
        }

        let part = disk.partition(entry.index + 1)?;
        if part.start != entry.first_lba * disk.sector {
            bail!(
                "the kernel and the partition table disagree about {}",
                part.path
            );
        }
        let table_bytes = entry.sectors() * disk.sector;
        if part.bytes != table_bytes {
            warn!(
                "the kernel sees {} MiB of {}, the partition table {} MiB; using the kernel's size",
                part.bytes / MIB,
                part.path,
                table_bytes / MIB
            );
        }
        info!("STATE partition {} ({} MiB)", part.path, part.bytes / MIB);

        let probe = PROBE_BYTES.min(part.bytes);
        let head = read_at(&part.path, 0, probe as usize)?;
        let tail = read_at(&part.path, part.bytes - probe, probe as usize)?;
        match ext4::classify(&head, &tail) {
            Content::Empty => format(&part)?,
            Content::Unfinished => {
                warn!("the first format of {} did not finish", part.path);
                format(&part)?;
            }
            Content::State(_) => check(&part)?,
            Content::Foreign => bail!(
                "{} holds data that is not a NokOS STATE filesystem; leaving it alone",
                part.path
            ),
        }

        fs::create_dir_all(VAR)?;
        let flags = MountFlags::NODEV | MountFlags::NOSUID | MountFlags::NOATIME;
        mount(&part.path, VAR, "ext4", flags, Some(c"errors=remount-ro"))
            .with_context(|| format!("cannot mount {} on {VAR}", part.path))?;
        info!("{} mounted on {VAR}", part.path);
        grow_filesystem(&part);
        Ok(exit::MOUNTED)
    }

    /// The one STATE partition on the disks, with its disk and table.
    fn find() -> Result<Option<(Disk, gpt::Table, gpt::Entry)>> {
        let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
        let config = label_from_cmdline(&cmdline).unwrap_or_else(|_| DEFAULT_LABEL.to_owned());
        let mut found = Vec::new();
        for name in disk::disks()? {
            let disk = match Disk::open(&name) {
                Ok(disk) => disk,
                Err(e) => {
                    debug!("skipping /dev/{name}: {e}");
                    continue;
                }
            };
            let first = disk.read(0, disk.sector as usize).unwrap_or_default();
            if fat_label(&first).as_deref() == Some(config.as_str()) {
                debug!("skipping the configuration drive /dev/{name}");
                continue;
            }
            let table = match gpt::read_table(|l, n| disk.read(l, n), disk.sector, disk.sectors) {
                Ok(table) => table,
                Err(e) => {
                    debug!("skipping /dev/{name}: {e}");
                    continue;
                }
            };
            let states: Vec<_> = table
                .entries
                .iter()
                .filter(|e| e.is_state())
                .cloned()
                .collect();
            if let [entry] = states.as_slice() {
                found.push((disk, table.clone(), entry.clone()));
            } else if !states.is_empty() {
                bail!("{} STATE partitions on /dev/{name}", states.len());
            }
        }
        if found.len() > 1 {
            let disks: Vec<String> = found.iter().map(|(d, ..)| d.path()).collect();
            bail!("STATE partitions on several disks: {}", disks.join(", "));
        }
        Ok(found.pop())
    }

    fn run(program: &str, args: &[&str]) -> Result<i32> {
        let status = Command::new(program)
            .args(args)
            .status()
            .with_context(|| format!("cannot run {program}"))?;
        status
            .code()
            .with_context(|| format!("{program} was killed: {status}"))
    }

    /// Formats under a temporary label and names it only when done, so that
    /// a power cut halfway leaves a filesystem that may be formatted again.
    fn format(part: &Partition) -> Result<()> {
        info!("formatting {}", part.path);
        let code = run(
            MKE2FS,
            &["-q", "-F", "-t", "ext4", "-L", LABEL_NEW, &part.path],
        )?;
        if code != 0 {
            bail!("mke2fs failed with exit code {code}");
        }
        let at = ext4::SUPERBLOCK_OFFSET;
        let sb = read_at(&part.path, at, ext4::SUPERBLOCK_SIZE)?;
        let named = ext4::with_label(&sb, LABEL).context("mke2fs left no superblock")?;
        write_at(&part.path, at, &named)?;
        info!("formatted {}", part.path);
        Ok(())
    }

    fn check(part: &Partition) -> Result<()> {
        let code = run(E2FSCK, &["-p", &part.path])?;
        // 1 and 2: errors were fixed.
        if code & !3 != 0 {
            bail!("e2fsck could not fix {} (exit code {code})", part.path);
        }
        info!("checked {}", part.path);
        Ok(())
    }

    /// Grows the mounted filesystem to the partition. A failure leaves it as
    /// it is, which still works.
    fn grow_filesystem(part: &Partition) {
        let sb = read_at(&part.path, ext4::SUPERBLOCK_OFFSET, ext4::SUPERBLOCK_SIZE)
            .ok()
            .and_then(|sb| ext4::parse(&sb));
        let Some(sb) = sb else {
            warn!("cannot read the superblock of {}", part.path);
            return;
        };
        if part.bytes < sb.bytes().saturating_add(MIB) {
            return;
        }
        match run(RESIZE2FS, &[&part.path]) {
            Ok(0) => info!(
                "filesystem grown from {} MiB to {} MiB",
                sb.bytes() / MIB,
                part.bytes / MIB
            ),
            Ok(code) => warn!("resize2fs failed with exit code {code}, keeping the size"),
            Err(e) => warn!("{e:#}, keeping the size"),
        }
    }
}

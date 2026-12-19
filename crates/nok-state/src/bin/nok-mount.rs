//! `nok-mount`: the host `mount` and `umount` (ADR-019, #97).
//!
//! The root filesystem links `/usr/bin/mount` and `/usr/bin/umount` to this
//! program, which acts by the name it was run as. It takes the forms kubelet
//! uses ([`nok_state::mount_cmd`]); errors and exit codes follow util-linux,
//! because kubelet reads them.

use std::process::ExitCode;

use nok_state::mount_cmd::{self, Program, exit};

fn main() -> ExitCode {
    let mut args = std::env::args();
    let argv0 = args.next().unwrap_or_default();
    let args: Vec<String> = args.collect();
    let Some(program) = mount_cmd::program(&argv0) else {
        eprintln!("nok-mount: run it as mount or umount");
        return ExitCode::from(exit::USAGE);
    };
    let (name, steps) = match program {
        Program::Mount => ("mount", mount_cmd::mount(&args)),
        Program::Umount => ("umount", mount_cmd::umount(&args)),
    };
    let steps = match steps {
        Ok(steps) => steps,
        Err(usage) => {
            eprintln!("{name}: {usage}");
            return ExitCode::from(exit::USAGE);
        }
    };
    for step in &steps {
        if let Err(message) = linux::run(step) {
            eprintln!("{name}: {message}");
            return ExitCode::from(exit::FAILURE);
        }
    }
    ExitCode::SUCCESS
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;

    use nok_state::mount_cmd::{Flags, PropagationKind, Step};
    use rustix::io::Errno;
    use rustix::mount::{
        MountFlags, MountPropagationFlags, UnmountFlags, mount, mount_bind, mount_bind_recursive,
        mount_change, mount_remount, unmount,
    };

    /// Makes the call of `step`; the error is the message for stderr.
    pub fn run(step: &Step) -> Result<(), String> {
        match step {
            Step::Mount {
                source,
                target,
                fstype,
                flags,
                data,
            } => {
                // Command line arguments never hold a NUL byte.
                let data = CString::new(data.as_str()).map_err(|e| format!("{target}: {e}"))?;
                let data = Some(data.as_c_str()).filter(|d| !d.is_empty());
                mount(
                    source.as_str(),
                    target.as_str(),
                    fstype.as_str(),
                    flags_of(*flags),
                    data,
                )
                .map_err(|e| format!("{target}: {e}"))
            }
            Step::Bind {
                source,
                target,
                recursive,
            } => {
                let bind = if *recursive {
                    mount_bind_recursive
                } else {
                    mount_bind
                };
                bind(source.as_str(), target.as_str()).map_err(|e| format!("{target}: {e}"))
            }
            Step::Remount {
                target,
                bind,
                flags,
                data,
            } => {
                let mut flags = flags_of(*flags);
                if *bind {
                    flags |= MountFlags::BIND;
                }
                mount_remount(target.as_str(), flags, data.as_str())
                    .map_err(|e| format!("{target}: {e}"))
            }
            Step::Propagate {
                target,
                propagation,
            } => {
                let mut flags = match propagation.kind {
                    PropagationKind::Shared => MountPropagationFlags::SHARED,
                    PropagationKind::Slave => MountPropagationFlags::DOWNSTREAM,
                    PropagationKind::Private => MountPropagationFlags::PRIVATE,
                    PropagationKind::Unbindable => MountPropagationFlags::UNBINDABLE,
                };
                if propagation.recursive {
                    flags |= MountPropagationFlags::REC;
                }
                mount_change(target.as_str(), flags).map_err(|e| format!("{target}: {e}"))
            }
            Step::Unmount {
                target,
                lazy,
                force,
            } => {
                let mut flags = UnmountFlags::empty();
                if *lazy {
                    flags |= UnmountFlags::DETACH;
                }
                if *force {
                    flags |= UnmountFlags::FORCE;
                }
                match unmount(target.as_str(), flags) {
                    Ok(()) => Ok(()),
                    // kubelet looks for these words to know that umount
                    // fails safely on a directory that is not mounted.
                    Err(Errno::INVAL) => Err(format!("{target}: not mounted.")),
                    Err(e) => Err(format!("{target}: {e}")),
                }
            }
        }
    }

    fn flags_of(flags: Flags) -> MountFlags {
        const TABLE: [(Flags, MountFlags); 13] = [
            (Flags::RDONLY, MountFlags::RDONLY),
            (Flags::NOSUID, MountFlags::NOSUID),
            (Flags::NODEV, MountFlags::NODEV),
            (Flags::NOEXEC, MountFlags::NOEXEC),
            (Flags::NOATIME, MountFlags::NOATIME),
            (Flags::NODIRATIME, MountFlags::NODIRATIME),
            (Flags::RELATIME, MountFlags::RELATIME),
            (Flags::STRICTATIME, MountFlags::STRICTATIME),
            (Flags::SYNC, MountFlags::SYNCHRONOUS),
            (Flags::DIRSYNC, MountFlags::DIRSYNC),
            (Flags::LAZYTIME, MountFlags::LAZYTIME),
            (Flags::SILENT, MountFlags::SILENT),
            (Flags::NOSYMFOLLOW, MountFlags::NOSYMFOLLOW),
        ];
        TABLE
            .iter()
            .filter(|(ours, _)| flags.contains(*ours))
            .fold(MountFlags::empty(), |all, (_, theirs)| all | *theirs)
    }
}

#[cfg(not(target_os = "linux"))]
mod linux {
    use nok_state::mount_cmd::Step;

    pub fn run(_step: &Step) -> Result<(), String> {
        Err("runs only on Linux".to_owned())
    }
}

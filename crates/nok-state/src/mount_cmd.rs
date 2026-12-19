//! The command line of the host `mount` and `umount` helper (ADR-019, #97).
//!
//! kubelet runs `mount` and `umount` as programs (mount-utils). The helper
//! takes only the forms kubelet uses and turns them into the system calls
//! that util-linux would make. Everything here is pure, so it is tested on any
//! platform; the `nok-mount` program makes the calls.

use std::fmt;

/// Flags of mount(2) that have a name in `-o`, independent of the platform.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Flags(u32);

impl Flags {
    pub const RDONLY: Self = Self(1);
    pub const NOSUID: Self = Self(1 << 1);
    pub const NODEV: Self = Self(1 << 2);
    pub const NOEXEC: Self = Self(1 << 3);
    pub const NOATIME: Self = Self(1 << 4);
    pub const NODIRATIME: Self = Self(1 << 5);
    pub const RELATIME: Self = Self(1 << 6);
    pub const STRICTATIME: Self = Self(1 << 7);
    pub const SYNC: Self = Self(1 << 8);
    pub const DIRSYNC: Self = Self(1 << 9);
    pub const LAZYTIME: Self = Self(1 << 10);
    pub const SILENT: Self = Self(1 << 11);
    pub const NOSYMFOLLOW: Self = Self(1 << 12);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn set(&mut self, flag: Self, on: bool) {
        if on {
            self.0 |= flag.0;
        } else {
            self.0 &= !flag.0;
        }
    }
}

/// A change of mount propagation (`--make-*` or `-o shared` and the like).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Propagation {
    pub kind: PropagationKind,
    /// Also every mount below the target (`r` prefix).
    pub recursive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropagationKind {
    Shared,
    Slave,
    Private,
    Unbindable,
}

/// One system call, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// mount(2) of a new filesystem.
    Mount {
        source: String,
        target: String,
        fstype: String,
        flags: Flags,
        data: String,
    },
    /// MS_BIND, with MS_REC if `recursive`.
    Bind {
        source: String,
        target: String,
        recursive: bool,
    },
    /// MS_REMOUNT, with MS_BIND if `bind`: changes the flags of a mount.
    Remount {
        target: String,
        bind: bool,
        flags: Flags,
        data: String,
    },
    Propagate {
        target: String,
        propagation: Propagation,
    },
    /// umount2(2).
    Unmount {
        target: String,
        lazy: bool,
        force: bool,
    },
}

/// A command line that the helper does not take. Exit code 1, as util-linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage(pub String);

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Exit codes of util-linux, which kubelet expects.
pub mod exit {
    pub const USAGE: u8 = 1;
    pub const FAILURE: u8 = 32;
}

/// Which program was run, from the file name it was run as.
pub fn program(argv0: &str) -> Option<Program> {
    match argv0.rsplit('/').next() {
        Some("mount") => Some(Program::Mount),
        Some("umount") => Some(Program::Umount),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    Mount,
    Umount,
}

/// The steps for `mount` with `args` (without the program name).
pub fn mount(args: &[String]) -> Result<Vec<Step>, Usage> {
    let mut fstype = None;
    let mut options = Options::default();
    let mut paths = Vec::new();
    let mut args = args.iter();
    let mut only_paths = false;
    while let Some(arg) = args.next() {
        if only_paths || !arg.starts_with('-') {
            paths.push(arg.clone());
            continue;
        }
        let mut value = |name: &str, inline: Option<&str>| match inline {
            Some(v) if !v.is_empty() => Ok(v.to_owned()),
            _ => args
                .next()
                .cloned()
                .ok_or_else(|| Usage(format!("{name} needs a value"))),
        };
        match arg.as_str() {
            "--" => only_paths = true,
            "-B" | "--bind" => options.bind = Some(false),
            "-R" | "--rbind" => options.bind = Some(true),
            "-r" | "--read-only" => options.flags.set(Flags::RDONLY, true),
            "-w" | "--rw" | "--read-write" => options.flags.set(Flags::RDONLY, false),
            // No /etc/mtab, no symlinks to resolve, nothing to print.
            "-n" | "--no-mtab" | "-c" | "--no-canonicalize" | "-v" | "--verbose" | "-i"
            | "--internal-only" => {}
            a if a.starts_with("--make-") => options.word(&a["--make-".len()..], true)?,
            a if a.starts_with("-t") || a.starts_with("--types") => {
                let inline = a.strip_prefix("-t").or_else(|| a.strip_prefix("--types="));
                let inline = if a == "--types" { None } else { inline };
                fstype = Some(value("-t", inline)?);
            }
            a if a.starts_with("-o") || a.starts_with("--options") => {
                let inline = a
                    .strip_prefix("-o")
                    .or_else(|| a.strip_prefix("--options="));
                let inline = if a == "--options" { None } else { inline };
                for word in value("-o", inline)?.split(',').filter(|w| !w.is_empty()) {
                    options.word(word, false)?;
                }
            }
            a => return Err(Usage(format!("unsupported option {a}"))),
        }
    }
    options.steps(fstype, paths)
}

/// The steps for `umount` with `args` (without the program name).
pub fn umount(args: &[String]) -> Result<Vec<Step>, Usage> {
    let (mut lazy, mut force, mut only_paths) = (false, false, false);
    let mut targets = Vec::new();
    for arg in args {
        if only_paths || !arg.starts_with('-') {
            targets.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => only_paths = true,
            "-l" | "--lazy" => lazy = true,
            "-f" | "--force" => force = true,
            "-n" | "--no-mtab" | "-c" | "--no-canonicalize" | "-v" | "--verbose" | "-i"
            | "--internal-only" => {}
            a => return Err(Usage(format!("unsupported option {a}"))),
        }
    }
    if targets.is_empty() {
        return Err(Usage("no mount point given".to_owned()));
    }
    Ok(targets
        .into_iter()
        .map(|target| Step::Unmount {
            target,
            lazy,
            force,
        })
        .collect())
}

#[derive(Debug, Default)]
struct Options {
    flags: Flags,
    /// Some(recursive) for a bind mount.
    bind: Option<bool>,
    remount: bool,
    propagation: Option<Propagation>,
    /// Options for the filesystem, joined by commas.
    data: Vec<String>,
}

impl Options {
    /// One word of `-o`, or of `--make-` when `make` (only propagation then).
    fn word(&mut self, word: &str, make: bool) -> Result<(), Usage> {
        if let Some(propagation) = propagation(word) {
            if self.propagation.replace(propagation).is_some() {
                return Err(Usage("more than one propagation change".to_owned()));
            }
            return Ok(());
        }
        if make {
            return Err(Usage(format!("unsupported option --make-{word}")));
        }
        let flag = |f: &mut Flags, flag, on| {
            f.set(flag, on);
            Ok(())
        };
        let f = &mut self.flags;
        match word {
            "ro" => flag(f, Flags::RDONLY, true),
            "rw" => flag(f, Flags::RDONLY, false),
            "nosuid" => flag(f, Flags::NOSUID, true),
            "suid" => flag(f, Flags::NOSUID, false),
            "nodev" => flag(f, Flags::NODEV, true),
            "dev" => flag(f, Flags::NODEV, false),
            "noexec" => flag(f, Flags::NOEXEC, true),
            "exec" => flag(f, Flags::NOEXEC, false),
            "noatime" => flag(f, Flags::NOATIME, true),
            "atime" => flag(f, Flags::NOATIME, false),
            "nodiratime" => flag(f, Flags::NODIRATIME, true),
            "diratime" => flag(f, Flags::NODIRATIME, false),
            "relatime" => flag(f, Flags::RELATIME, true),
            "norelatime" => flag(f, Flags::RELATIME, false),
            "strictatime" => flag(f, Flags::STRICTATIME, true),
            "nostrictatime" => flag(f, Flags::STRICTATIME, false),
            "sync" => flag(f, Flags::SYNC, true),
            "async" => flag(f, Flags::SYNC, false),
            "dirsync" => flag(f, Flags::DIRSYNC, true),
            "lazytime" => flag(f, Flags::LAZYTIME, true),
            "nolazytime" => flag(f, Flags::LAZYTIME, false),
            "silent" => flag(f, Flags::SILENT, true),
            "loud" => flag(f, Flags::SILENT, false),
            "nosymfollow" => flag(f, Flags::NOSYMFOLLOW, true),
            "symfollow" => flag(f, Flags::NOSYMFOLLOW, false),
            "bind" => {
                self.bind = Some(self.bind.unwrap_or(false));
                Ok(())
            }
            "rbind" => {
                self.bind = Some(true);
                Ok(())
            }
            "remount" => {
                self.remount = true;
                Ok(())
            }
            // Only for fstab and the mount program itself.
            "defaults" | "auto" | "noauto" | "user" | "nouser" | "users" | "owner" | "group"
            | "_netdev" | "nofail" => Ok(()),
            w if w.starts_with("x-") || w.starts_with("comment=") => Ok(()),
            w => {
                self.data.push(w.to_owned());
                Ok(())
            }
        }
    }

    fn steps(self, fstype: Option<String>, mut paths: Vec<String>) -> Result<Vec<Step>, Usage> {
        let data = self.data.join(",");
        let (source, target) = match paths.len() {
            1 => (None, paths.remove(0)),
            2 => {
                let target = paths.remove(1);
                (Some(paths.remove(0)), target)
            }
            0 => return Err(Usage("no mount point given".to_owned())),
            _ => return Err(Usage("too many arguments".to_owned())),
        };
        if target.is_empty() {
            return Err(Usage("empty mount point".to_owned()));
        }
        let mut steps = Vec::new();
        if self.remount {
            steps.push(Step::Remount {
                target: target.clone(),
                bind: self.bind.is_some(),
                flags: self.flags,
                data,
            });
        } else if let Some(recursive) = self.bind {
            let source = source.ok_or_else(|| Usage("bind needs a source".to_owned()))?;
            steps.push(Step::Bind {
                source,
                target: target.clone(),
                recursive,
            });
            // The kernel ignores flags on a new bind mount; util-linux
            // applies them with a second call.
            if !self.flags.is_empty() {
                steps.push(Step::Remount {
                    target: target.clone(),
                    bind: true,
                    flags: self.flags,
                    data: String::new(),
                });
            }
        } else if let Some(source) = source {
            let fstype = fstype.ok_or_else(|| {
                Usage("a filesystem type (-t) is needed: types are not detected".to_owned())
            })?;
            steps.push(Step::Mount {
                source,
                target: target.clone(),
                fstype,
                flags: self.flags,
                data,
            });
        } else if self.propagation.is_none() {
            return Err(Usage(
                "a source is needed: there is no fstab to look it up".to_owned(),
            ));
        }
        if let Some(propagation) = self.propagation {
            steps.push(Step::Propagate {
                target,
                propagation,
            });
        }
        Ok(steps)
    }
}

fn propagation(word: &str) -> Option<Propagation> {
    let (kind, recursive) = match word {
        "shared" => (PropagationKind::Shared, false),
        "rshared" => (PropagationKind::Shared, true),
        "slave" => (PropagationKind::Slave, false),
        "rslave" => (PropagationKind::Slave, true),
        "private" => (PropagationKind::Private, false),
        "rprivate" => (PropagationKind::Private, true),
        "unbindable" => (PropagationKind::Unbindable, false),
        "runbindable" => (PropagationKind::Unbindable, true),
        _ => return None,
    };
    Some(Propagation { kind, recursive })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn program_comes_from_the_file_name() {
        assert_eq!(program("/usr/bin/mount"), Some(Program::Mount));
        assert_eq!(program("umount"), Some(Program::Umount));
        assert_eq!(program("/usr/bin/nok-mount"), None);
    }

    #[test]
    fn tmpfs_for_a_secret_volume() {
        let steps = mount(&args("-t tmpfs -o size=1048576,nosuid,nodev tmpfs /v")).unwrap();
        assert_eq!(
            steps,
            [Step::Mount {
                source: "tmpfs".into(),
                target: "/v".into(),
                fstype: "tmpfs".into(),
                flags: Flags(Flags::NOSUID.0 | Flags::NODEV.0),
                data: "size=1048576".into(),
            }]
        );
    }

    #[test]
    fn read_only_bind_is_a_bind_then_a_remount() {
        let steps = mount(&args("-o bind,ro /a /b")).unwrap();
        assert_eq!(
            steps,
            [
                Step::Bind {
                    source: "/a".into(),
                    target: "/b".into(),
                    recursive: false,
                },
                Step::Remount {
                    target: "/b".into(),
                    bind: true,
                    flags: Flags::RDONLY,
                    data: String::new(),
                },
            ]
        );
        // A bind alone needs one call.
        assert_eq!(mount(&args("--bind /a /b")).unwrap().len(), 1);
        assert_eq!(
            mount(&args("--rbind /a /b")).unwrap(),
            [Step::Bind {
                source: "/a".into(),
                target: "/b".into(),
                recursive: true,
            }]
        );
    }

    #[test]
    fn kubelet_remounts_a_bind_read_only() {
        let steps = mount(&args("-t ext4 -o bind,remount,ro /a /b")).unwrap();
        assert_eq!(
            steps,
            [Step::Remount {
                target: "/b".into(),
                bind: true,
                flags: Flags::RDONLY,
                data: String::new(),
            }]
        );
    }

    #[test]
    fn propagation_alone_or_after_a_mount() {
        assert_eq!(
            mount(&args("--make-rshared /")).unwrap(),
            [Step::Propagate {
                target: "/".into(),
                propagation: Propagation {
                    kind: PropagationKind::Shared,
                    recursive: true,
                },
            }]
        );
        let steps = mount(&args("-o bind,slave /a /b")).unwrap();
        assert_eq!(steps.len(), 2);
        assert!(matches!(
            steps[1],
            Step::Propagate {
                propagation: Propagation {
                    kind: PropagationKind::Slave,
                    recursive: false
                },
                ..
            }
        ));
        assert!(mount(&args("-o shared,private /a")).is_err());
        assert!(mount(&args("--make-ro /a")).is_err());
    }

    #[test]
    fn value_forms_and_later_words_win() {
        let joined = mount(&args("-ttmpfs -oro,rw,noexec --options=mode=0755 tmpfs /t")).unwrap();
        let spaced = mount(&args("--types tmpfs -o noexec -o mode=0755 tmpfs /t")).unwrap();
        assert_eq!(joined, spaced);
        assert_eq!(
            joined,
            [Step::Mount {
                source: "tmpfs".into(),
                target: "/t".into(),
                fstype: "tmpfs".into(),
                flags: Flags::NOEXEC,
                data: "mode=0755".into(),
            }]
        );
    }

    #[test]
    fn fstab_words_are_dropped_and_flags_from_short_options() {
        let steps = mount(&args("-n -r -t ext4 -o defaults,nofail,x-a=b /dev/vdb /m")).unwrap();
        assert_eq!(
            steps,
            [Step::Mount {
                source: "/dev/vdb".into(),
                target: "/m".into(),
                fstype: "ext4".into(),
                flags: Flags::RDONLY,
                data: String::new(),
            }]
        );
    }

    #[test]
    fn double_dash_ends_options() {
        let steps = mount(&args("--bind -- -a -b")).unwrap();
        assert_eq!(
            steps,
            [Step::Bind {
                source: "-a".into(),
                target: "-b".into(),
                recursive: false,
            }]
        );
    }

    #[test]
    fn forms_it_does_not_take() {
        for line in [
            "",
            "-a",
            "/only-target",
            "/dev/vdb /m",
            "-t",
            "-t ext4 a b c",
            "--bind /b",
            "--fake /a /b",
            "-L label /m",
        ] {
            assert!(mount(&args(line)).is_err(), "{line:?}");
        }
    }

    #[test]
    fn umount_forms() {
        assert_eq!(
            umount(&args("/v")).unwrap(),
            [Step::Unmount {
                target: "/v".into(),
                lazy: false,
                force: false,
            }]
        );
        assert_eq!(
            umount(&args("-l -f /a /b")).unwrap(),
            [
                Step::Unmount {
                    target: "/a".into(),
                    lazy: true,
                    force: true,
                },
                Step::Unmount {
                    target: "/b".into(),
                    lazy: true,
                    force: true,
                },
            ]
        );
        assert!(umount(&args("")).is_err());
        assert!(umount(&args("-a")).is_err());
        assert!(umount(&args("-R /a")).is_err());
    }
}

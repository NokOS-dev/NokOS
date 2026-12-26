//! `cargo xtask test vm`: boot test for nok-init as PID 1.
//!
//! Packs the static nok-init binary as `/init` in an initramfs, boots the
//! NokOS kernel (`cargo xtask kernel`) in QEMU and checks the serial console for
//! nok-init's startup messages. The `supervised` example of nok-init takes the
//! place of nokd and fails on purpose to test supervision.
//!
//! Boots that must keep running, reboot or power off. QEMU exits for both of the
//! last two, so the reason it reports over QMP tells them apart. A kernel panic
//! also ends in a reset and is checked first. The last boots run the real nokd,
//! with certificates made for the test and without, and then reach it from outside
//! the VM with nokctl.
//!
//! The `state-*` boots share one disk with a STATE partition: the first formats
//! it, the next keeps a file on it, and after the disk grows the partition and
//! the filesystem grow, over one reboot inside QEMU. Another disk holds other
//! data in its STATE partition, which must stay as it was.
//!
//! The `disk-*` boots start the disk image of `cargo xtask disk` with UEFI
//! firmware (ADR-015): the real nok-init and nokd from the read-only erofs root,
//! with the kernel's built-in command line. They share a qcow2 overlay, so the
//! image itself is never written. The first boot formats STATE and is then cut
//! off like a power failure; the second keeps it; the third grows the disk.
//! The other boots get the same kernel with QEMU's -append, and their
//! initramfs must win over the built-in `root=`.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nok_state::gpt::{self, Guid, NewPartition};

use crate::kernel::Profile;
use crate::vm::{self, Arch, DirectBoot, Forward};
use crate::{
    cni, disk, e2fsprogs, ovmf, rootfs, test_apparmor, test_images, test_net, test_ntp,
    test_registry, util,
};

/// Messages nok-init prints on startup, in order.
const EXPECTED: &[&str] = &[
    "started as pid 1",
    "logging to /dev/kmsg",
    "early mounts: 9 ok, 0 failed",
];

/// Root filesystem of the initramfs boots: the kernel did not mount `root=`.
const ROOT_INITRAMFS: &[&str] = &["root is rootfs (rw)"];
/// Root filesystem of the disk boots.
const ROOT_DISK: &[&str] = &["root is erofs (ro)"];
/// Root filesystem after `tmpfs-root` moved the initramfs.
const ROOT_TMPFS: &[&str] = &["root is tmpfs (rw)"];

/// Messages when the `supervised` example runs in place of nokd.
const SUPERVISED: &[&str] = &[
    "nokd exited with code 3, restarting in 200 ms",
    "nokd was killed by signal 6, restarting in 400 ms",
    "supervised: run 3, 0 zombies",
];

/// Messages when the real nokd is asked to stop by a reboot. The CRI server
/// says it stopped only if it served its socket. nokd adds one mount to
/// nok-init's: the private bind of /run/nok/sandboxes (WBS 3.5).
const NOKD_STOPS: &[&str] = &[
    "shutdown: Reboot requested",
    "shutdown: stopping nokd",
    "nokd stopping",
    "CRI server stopped",
    "nokd stopped",
    "shutdown: nokd exited with code 0",
    "shutdown: all processes ended",
    "shutdown: unmounted 15, 0 failed",
    "shutdown: reboot now",
];

/// Messages when there is no STATE partition.
const IN_MEMORY: &[&str] = &[
    "no STATE partition",
    "/var is in memory: no STATE partition",
];

/// Messages when the shared disk is used as it is.
const STATE_KEPT: &[&str] = &[
    "STATE partition /dev/vda1 (62 MiB)",
    "checked /dev/vda1",
    "/dev/vda1 mounted on /var",
    "/var is on the STATE partition",
];

/// What the service reports about `/var` on the STATE partition.
const EXT4_VAR: &str = "supervised: /var is ext4 (rw,nosuid,nodev,noatime)";

/// Reboot asked by the service, which ends by SIGTERM.
const REBOOTS: &[&str] = &[
    "shutdown: Reboot requested",
    "shutdown: stopping nokd",
    "shutdown: nokd ended by signal 15",
    "shutdown: all processes ended",
    "shutdown: unmounted 14, 0 failed",
    "shutdown: reboot now",
];

/// The disk of a boot with a STATE partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateDisk {
    /// A new disk with an empty STATE partition filling it.
    New(&'static str),
    /// The shared disk as the last boot left it.
    Same,
    /// The shared disk, grown.
    Grow,
    /// A disk whose STATE partition holds other data.
    Foreign,
}

/// The disk of a boot from the disk image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskImage {
    /// A new overlay on the image.
    First,
    /// The overlay as the last boot left it.
    Again,
    /// The overlay, grown.
    Grown,
}

/// What nok-init says once the host paths for kubelet are ready (#97).
const NODE_HOST: &str = "node host: 4 mounts ok, 0 failed, mounts shared";

/// The real nokd on the disk image, before the clock is set from the network.
/// nok-init readies the host paths first. nokd logs the boot stages of
/// nok-init, with `/var` on the disk, and then its own; the machine ID is new
/// on the first boot of the disk.
const DISK_NOKD_FIRST: &[&str] = &[
    NODE_HOST,
    "nokd started",
    "(disk), recorded by nok-init",
    "machine id created",
    "network configured",
    "boot stage network.up at",
];
/// The same on the next boots, which keep the machine ID.
const DISK_NOKD: &[&str] = &[
    NODE_HOST,
    "nokd started",
    "(disk), recorded by nok-init",
    "machine id kept",
    "network configured",
    "boot stage network.up at",
];

/// One boot of the test.
#[derive(Debug)]
struct Case {
    name: &'static str,
    /// Messages after [`EXPECTED`] about `/var`, in order.
    var: &'static [&'static str],
    /// Messages after those, in order: from the service, then the rest.
    service: &'static [&'static str],
    messages: &'static [&'static str],
    /// Why QEMU must end, or `None` if the machine must keep running.
    end: Option<&'static str>,
    /// Address for [`test_net`], which runs after the messages of the service
    /// and reboots the VM.
    outside: Option<&'static str>,
    state: Option<StateDisk>,
    /// Booted from the disk image by UEFI firmware instead of `-kernel`.
    image: Option<DiskImage>,
    /// The initramfs program the kernel runs first (`rdinit=`), instead of
    /// nok-init at `/init`.
    rdinit: Option<&'static str>,
    /// Messages that must not be on the console.
    absent: &'static [&'static str],
}

const CASES: &[Case] = &[
    Case {
        name: "supervise",
        var: IN_MEMORY,
        service: SUPERVISED,
        messages: &[],
        end: None,
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "reboot",
        var: IN_MEMORY,
        service: SUPERVISED,
        messages: &[
            "shutdown: Reboot requested",
            "shutdown: stopping nokd",
            "shutdown: nokd ended by signal 15",
            "shutdown: all processes ended",
            "shutdown: unmounted 14, 0 failed",
            "shutdown: reboot now",
        ],
        end: Some("guest-reset"),
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "poweroff",
        var: IN_MEMORY,
        service: SUPERVISED,
        messages: &[
            "supervised: ignoring SIGTERM, with an orphan",
            "shutdown: PowerOff requested",
            "shutdown: nokd did not stop, killing it",
            "shutdown: nokd ended by signal 9",
            "shutdown: stopping remaining processes",
            "shutdown: killing remaining processes",
            "shutdown: all processes ended",
            "shutdown: unmounted 14, 0 failed",
            "shutdown: power off now",
        ],
        end: Some("guest-shutdown"),
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    // The CNI plugins of the root filesystem through the executor (WBS 3.6).
    Case {
        name: "cni",
        var: IN_MEMORY,
        service: &[],
        messages: &[
            "cni-check: plugins run",
            "cni-check: ADD ok",
            "cni-check: CHECK ok",
            "cni-check: DEL ok",
            "cni-check: all passed",
        ],
        end: None,
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &["cni-check: FAILED"],
    },
    // Host paths for kubelet and the mount helper (WBS 3.4, #97).
    Case {
        name: "node-host",
        var: &[
            "no STATE partition",
            "/var is in memory: no STATE partition",
            NODE_HOST,
        ],
        service: &[
            "supervised: / is shared",
            "supervised: host securityfs is unbindable",
            "supervised: host paths are shared mounts and writable",
            "supervised: mount -t tmpfs ok",
            "supervised: read-only bind ok",
            "supervised: umount says not mounted",
        ],
        messages: REBOOTS,
        end: Some("guest-reset"),
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &["node host: cannot"],
    },
    Case {
        name: "nokd",
        var: IN_MEMORY,
        service: &["nokd started", "management API listening"],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "net-dhcp",
        var: IN_MEMORY,
        service: &[
            "nokd started",
            "network configured",
            "supervised: address 10.0.2.15, gateway 10.0.2.2, dns 10.0.2.3",
            // As far as the test time server says; not as far as its forged
            // answers say.
            "supervised: clock moved forward 3 h",
            // The second run takes over the address of the first one, and the
            // boot stages of the first.
            "nokd was killed by signal 9, restarting in 200 ms",
            "nokd started",
            "stages kept from an earlier run of nokd",
            "network configured",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.15/24"),
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "net-static",
        var: IN_MEMORY,
        service: &[
            "nokd started",
            "network configured",
            "supervised: address 10.0.2.77, gateway 10.0.2.2, dns 10.0.2.3",
            "supervised: clock moved forward 3 h",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.77/24"),
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "nokd-nocert",
        var: IN_MEMORY,
        service: &[
            "nokd started",
            "management API closed: cannot read /nonexistent",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "config",
        var: IN_MEMORY,
        service: &[
            "nokd started",
            "machine configuration loaded",
            "--ntp-server ignored",
            "host name set",
            "network configured",
            "supervised: address 10.0.2.88, gateway 10.0.2.2, dns 10.0.2.3",
            "supervised: host name nokos-test-1",
            // Only the time server of the drive gives this.
            "supervised: clock moved forward 3 h",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.88/24"),
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "config-bad",
        var: IN_MEMORY,
        service: &[
            "nokd started",
            "machine configuration not used: hostname",
            // The defaults.
            "network configured",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: None,
        state: None,
        image: None,
        rdinit: None,
        absent: &[],
    },
    // Containers need a root that pivot_root accepts: `tmpfs-root` moves the
    // initramfs to a tmpfs first (WBS 2.8).
    Case {
        name: "runtime",
        var: IN_MEMORY,
        service: &[],
        messages: &[
            // What containers need of the kernel (WBS 2.2).
            "runtime-check: kernel features ok",
            "runtime-check: inspect ok",
            "runtime-check: exit code ok",
            "runtime-check: stdin ok",
            "runtime-check: stop ok",
            "runtime-check: kill before start ok",
            "runtime-check: setup error ok",
            "runtime-check: exists ok",
            // cgroup limits and statistics (WBS 2.9).
            "runtime-check: cgroup limits ok",
            "runtime-check: oom kill ok",
            "runtime-check: cpu quota ok",
            "runtime-check: pids limit ok",
            // Security defaults (WBS 2.10).
            "runtime-check: security root ok",
            "runtime-check: security user ok",
            // Output to a CRI log with rotation (WBS 2.12).
            "runtime-check: logs ok",
            // Pod sandboxes without a process (WBS 3.5).
            "runtime-check: sandbox ok",
            "runtime-check: sandbox host and failure ok",
            // A container in a sandbox's namespaces (WBS 3.8).
            "runtime-check: sandbox join ok",
            // Exec into a running container, a port in a Pod's network
            // (WBS 3.11).
            "runtime-check: exec ok",
            "runtime-check: sandbox connect ok",
            "runtime-check: pod-init isolation and orphan reaping ok",
            "runtime-check: pod-init interrupted handoffs ok",
            "runtime-check: pod-init ownership and cleanup retries ok",
            "runtime-check: pod-init candidates rounds=30",
            "runtime-check: pod-init ok",
            // The vault of nok-init (WBS 2.3): the checker kills itself and
            // gets the container's pipe and exit code back after the restart.
            "runtime-check: vault misuse ok",
            "runtime-check: vault before kill ok",
            "vault: holding 1 keys (1 descriptors) and ",
            "nokd was killed by signal 9, restarting in 200 ms",
            "runtime-check: vault after restart ok",
            "runtime-check: all passed",
        ],
        end: None,
        outside: None,
        state: None,
        image: None,
        rdinit: Some("/tmpfs-root"),
        absent: &["runtime-check: FAILED"],
    },
    // Layers unpacked as root on ext4, overlayfs and a container on it (WBS 2.6).
    Case {
        name: "unpack",
        var: &["/var is on the STATE partition"],
        service: &[],
        messages: &[
            "unpack-check: unpack ok",
            "unpack-check: owners and modes ok",
            "unpack-check: ext4 file capability ok",
            "unpack-check: whiteouts ok",
            "unpack-check: overlay mount ok",
            "unpack-check: merged view ok",
            "unpack-check: container ok",
            "unpack-check: remove ok",
            "unpack-check: all passed",
        ],
        end: None,
        outside: None,
        state: Some(StateDisk::New("unpack-state.img")),
        image: None,
        rdinit: Some("/tmpfs-root"),
        absent: &["unpack-check: FAILED"],
    },
    // Supervision across a nokd restart (WBS 2.11): `recover-check` leaves
    // containers and state files and kills itself; the real nokd started in
    // its place finds them again.
    Case {
        name: "recover",
        var: IN_MEMORY,
        service: &[],
        messages: &[
            "recover-check: before kill ok",
            "nokd was killed by signal 9, restarting in 200 ms",
            "nokd started",
            "container alive: got back ctr/alive/stderr (1 descriptors)",
            "container alive: got back ctr/alive/stdout (1 descriptors)",
            "container alive: adopted (running), pid ",
            // Ended while no nokd ran: the code comes from nok-init.
            "container ends: ended while nokd was down, exit code 7",
            "container waiting: adopted (created), pid ",
            // No state file: nokd died between creating it and writing one.
            "supervision: removed cgroup /nok/stray (no state file)",
            "supervision: removed dir /run/nok/containers/stray (no state file)",
            "supervision: 3 containers found, 2 adopted, 1 ended while nokd was down",
            // Its output, which went on while no nokd ran, goes on into the
            // same log (WBS 2.12), and none of it is missing.
            "container alive: output to /var/log/pods/nok-debug_alive_alive/alive/0.log",
            "recover-check: log kept 60000 lines ok",
            // Not a child of this nokd: seen through the pidfd, code from
            // the vault.
            "container alive: ended, exit code 9",
        ],
        end: None,
        outside: None,
        state: None,
        image: None,
        rdinit: Some("/tmpfs-root"),
        absent: &[
            "recover-check: FAILED",
            "supervision: recovery failed",
            "unknown exit",
            "cannot open its log",
            "cannot write its log",
            "copying its output",
        ],
    },
    // Debug containers through the management API (WBS 2.13): nokctl from
    // outside pulls from the registry of the test (a mirror in the machine
    // configuration), runs, lists, stops and removes containers.
    Case {
        name: "ctr",
        var: IN_MEMORY,
        service: &["nokd started", "management API listening"],
        messages: &[
            "container seven: ended, exit code 7",
            "container hostnet: ended, exit code 7",
            "container talk: ended, exit code 7",
            "container sleeper: did not stop in time, killing it",
            "container sleeper: ended, signal 9",
        ],
        end: None,
        outside: Some("10.0.2.15/24"),
        state: None,
        image: None,
        rdinit: Some("/tmpfs-root"),
        absent: &[
            "containers: ",
            "cannot watch it",
            "registry settings are not used",
        ],
    },
    // Like the other CRI container boots, pivot_root needs the tmpfs root.
    Case {
        name: "cri-apparmor",
        var: IN_MEMORY,
        service: &[
            "cri-apparmor: compiled test policy",
            "AppArmor policy bundle loaded",
            "cri-apparmor: profile requests and kernel enforcement ok",
            "AppArmor policy bundle recovered",
            "cri-apparmor: recovery, exec and policy loss ok",
            "cri-apparmor: all passed",
        ],
        messages: &[],
        end: None,
        outside: None,
        state: None,
        image: None,
        rdinit: Some("/tmpfs-root"),
        absent: &["cri-apparmor: FAILED", "AppArmor policy unavailable"],
    },
    // The real CRI socket, Pod and container cgroups and log rotation (WBS 3.12).
    // Keep the snapshots on a fresh guest STATE disk for block I/O accounting.
    Case {
        name: "cri-stats",
        var: &[
            "/dev/vda1 mounted on /var",
            "/var is on the STATE partition",
        ],
        service: &["nokd started", "CRI server listening on /run/nok/cri.sock"],
        messages: &[
            "cri-stats: ContainerStats ok",
            "cri-stats: cgroup files memory.swap.current=",
            "cri-stats: live swap and CPU control metrics ok",
            "cri-stats: cgroup metrics and legacy ContainerStats ok",
            "cri-stats: process and FD metrics ok",
            "cri-stats: upper metrics write and delete ok",
            "cri-stats: STATE block I/O charged to container",
            "pod-network-metrics-check: all passed",
            "cri-stats: metrics RPC schema and live container ok",
            "cri-stats: ListPodSandboxStats ok",
            "cri-stats: UpdateContainerResources ok",
            "cri-stats: metrics RPC omits stopped container",
            "cri-stats: ListContainerStats ok",
            "cri-stats: PodSandboxStats ok",
            "early SIGTERM waiting for PID 1 readiness",
            "cri-stats: StopContainer after start ok",
            "cri-stats: ExecSync normal reaped and pod removed",
            "cri-stats: ExecSync timeout reaped and pod removed",
            "cri-stats: ExecSync cancel left concurrent peer intact",
            "cri-stats: ExecSync cancel reaped and pod removed",
            "cri-stats: ExecSync helper reaped and pod removed",
            "cri-stats: ExecSync pre-register-helper reaped and pod removed",
            "cri-stats: SupplementalGroupsPolicy advertised before restart",
            "cri-stats: SupplementalGroupsPolicy Merge before restart ok",
            "cri-stats: SupplementalGroupsPolicy Strict before restart ok",
            "cri-stats: overlapping writable bind rejected",
            "cri-stats: ReopenContainerLog old/new logs ok",
            "cri-stats: ExecSync restart reaped and pod removed",
            "cri-stats: ReopenContainerLog after nokd restart ok",
            "cri-stats: recursive read-only mounts after nokd restart ok",
            "cri-stats: SupplementalGroupsPolicy advertised after restart",
            "cri-stats: SupplementalGroupsPolicy Merge after restart ok",
            "cri-stats: SupplementalGroupsPolicy Strict after restart ok",
            "cri-stats: metrics RPC preserves attribution after nokd restart",
            "cri-stats: recursive read-only mounts ok",
            "cri-stats: all passed",
        ],
        end: None,
        outside: None,
        state: Some(StateDisk::New("cri-stats-state.img")),
        image: None,
        rdinit: Some("/tmpfs-root"),
        absent: &["cri-stats: FAILED", "registry settings are not used"],
    },
    // Public images (WBS 2.14, #87): nginx, redis and postgres from the
    // registry of the test, their limits, and nokd killed while they run.
    // nokctl from outside does the rest (`test_apps`).
    Case {
        name: "apps",
        var: IN_MEMORY,
        service: &["nokd started", "management API listening"],
        messages: &[
            "container hog: ended, signal 9 (out of memory)",
            "container spin: ended, exit code 0",
            "supervised: killing nokd as asked",
            "nokd was killed by signal 9, restarting in",
            "container web: adopted (running), pid ",
            " containers found, ",
            "container counter: ended, exit code 0",
        ],
        end: None,
        outside: Some("10.0.2.15/24"),
        state: None,
        image: None,
        rdinit: Some("/tmpfs-root"),
        absent: &[
            "containers: ",
            "cannot watch it",
            "registry settings are not used",
            "supervision: recovery failed",
            "unknown exit",
            "cannot open its log",
            "cannot write its log",
            "copying its output",
        ],
    },
    Case {
        name: "state-new",
        var: &[
            "STATE partition /dev/vda1 (62 MiB)",
            "formatting /dev/vda1",
            "formatted /dev/vda1",
            "/dev/vda1 mounted on /var",
            "/var is on the STATE partition",
        ],
        service: &[EXT4_VAR, "supervised: wrote a file in /var"],
        messages: REBOOTS,
        end: Some("guest-reset"),
        outside: None,
        state: Some(StateDisk::New(STATE_IMAGE)),
        image: None,
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "state-keep",
        var: STATE_KEPT,
        service: &[EXT4_VAR, "supervised: the file in /var is still there"],
        messages: REBOOTS,
        end: Some("guest-reset"),
        outside: None,
        state: Some(StateDisk::Same),
        image: None,
        rdinit: None,
        absent: &["formatting"],
    },
    Case {
        name: "state-grow",
        // Two boots in one QEMU run: the partition table grows, and then the
        // filesystem.
        var: &[
            "STATE partition grown to 126 MiB in the partition table, reboot needed",
            "rebooting to use the grown STATE partition",
            "shutdown: reboot now",
            "started as pid 1",
            "STATE partition /dev/vda1 (126 MiB)",
            "checked /dev/vda1",
            "/dev/vda1 mounted on /var",
            "filesystem grown from 62 MiB to 126 MiB",
            "/var is on the STATE partition",
        ],
        service: &[
            EXT4_VAR,
            "supervised: the file in /var is still there",
            "supervised: /var holds more than 100 MiB",
        ],
        messages: &[
            "shutdown: PowerOff requested",
            "shutdown: nokd ended by signal 15",
            "shutdown: all processes ended",
            "shutdown: unmounted 14, 0 failed",
            "shutdown: power off now",
        ],
        end: Some("guest-shutdown"),
        outside: None,
        state: Some(StateDisk::Grow),
        image: None,
        rdinit: None,
        absent: &["formatting"],
    },
    Case {
        name: "state-foreign",
        var: &[
            "STATE partition /dev/vda1 (62 MiB)",
            "/dev/vda1 holds data that is not a NokOS STATE filesystem; leaving it alone",
            "/var is in memory: nok-state failed with exit code 1",
        ],
        service: &["supervised: /var is tmpfs (rw,nosuid,nodev,noatime)"],
        messages: REBOOTS,
        end: Some("guest-reset"),
        outside: None,
        state: Some(StateDisk::Foreign),
        image: None,
        rdinit: None,
        absent: &["formatting", "mounted on /var"],
    },
    Case {
        name: "disk-boot",
        var: &[
            "STATE partition /dev/vda6 (64 MiB)",
            "formatting /dev/vda6",
            "formatted /dev/vda6",
            "/dev/vda6 mounted on /var",
            "/var is on the STATE partition",
        ],
        service: DISK_NOKD_FIRST,
        messages: &[],
        // Then QEMU is killed: a power failure with /var mounted.
        end: None,
        outside: None,
        state: None,
        image: Some(DiskImage::First),
        rdinit: None,
        absent: &[],
    },
    Case {
        name: "disk-again",
        var: &[
            "STATE partition /dev/vda6 (64 MiB)",
            "checked /dev/vda6",
            "/dev/vda6 mounted on /var",
            "/var is on the STATE partition",
        ],
        service: DISK_NOKD,
        messages: &[],
        end: None,
        outside: None,
        state: None,
        image: Some(DiskImage::Again),
        rdinit: None,
        absent: &["formatting"],
    },
    Case {
        name: "disk-grow",
        var: &[
            "STATE partition grown to 128 MiB in the partition table, reboot needed",
            "rebooting to use the grown STATE partition",
            "shutdown: reboot now",
            "started as pid 1",
            "root is erofs (ro)",
            "STATE partition /dev/vda6 (128 MiB)",
            "checked /dev/vda6",
            "/dev/vda6 mounted on /var",
            "filesystem grown from 64 MiB to 128 MiB",
            "/var is on the STATE partition",
        ],
        service: DISK_NOKD,
        messages: &[],
        end: None,
        outside: None,
        state: None,
        image: Some(DiskImage::Grown),
        rdinit: None,
        absent: &["formatting"],
    },
    // The certificates of the configuration drive open the management API of
    // the disk image (#48), and nokctl reaches it from outside.
    Case {
        name: "disk-pki",
        var: DISK_GROWN_KEPT,
        service: &[
            NODE_HOST,
            "nokd started",
            "machine id kept",
            "management API certificates installed",
            "management API listening",
        ],
        messages: DISK_NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.15/24"),
        state: None,
        image: Some(DiskImage::Again),
        rdinit: None,
        absent: &[
            "formatting",
            "management API certificates not used",
            "management API closed",
        ],
    },
    // Without certificates on the drive, the ones kept on STATE are used.
    Case {
        name: "disk-pki-kept",
        var: DISK_GROWN_KEPT,
        service: &[
            NODE_HOST,
            "nokd started",
            "machine id kept",
            "management API listening",
        ],
        messages: DISK_NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.15/24"),
        state: None,
        image: Some(DiskImage::Again),
        rdinit: None,
        absent: &[
            "formatting",
            "management API certificates",
            "management API closed",
        ],
    },
    // kubelet from the root filesystem, started by nok-init with what nokd
    // wrote from `cluster:`, on the CRI socket (WBS 3.9). Joining is 3.10.
    Case {
        name: "disk-kubelet",
        var: DISK_GROWN_KEPT,
        service: &[
            NODE_HOST,
            "nokd started",
            "kubelet settings written",
            "kubelet started as pid",
            // RuntimeConfig.
            "Using cgroup driver setting received from the CRI runtime",
            "cgroupDriver=\"cgroupfs\"",
            // Version.
            "Container runtime initialized",
            "containerRuntime=\"nok\"",
            // Status, which kubelet 1.37 no longer logs by default (nokd
            // says so). With no API server (3.10) kubelet keeps running and
            // trying to register the node; those errors are expected.
            "CRI: first runtime status request",
            "Attempting to register node",
        ],
        messages: &[],
        end: None,
        outside: None,
        state: None,
        image: Some(DiskImage::Again),
        rdinit: None,
        absent: &[
            TOKEN_SECRET,
            "kubelet settings not written",
            "kubelet exited",
            "kubelet was killed",
            "kubelet could not start",
        ],
    },
];

/// `/var` on the disk image after `disk-grow`.
const DISK_GROWN_KEPT: &[&str] = &[
    "STATE partition /dev/vda6 (128 MiB)",
    "checked /dev/vda6",
    "/dev/vda6 mounted on /var",
    "/var is on the STATE partition",
];

/// nokd on the disk image stops for a reboot asked through the management API.
/// The number of mounts differs from the initramfs boots.
const DISK_NOKD_STOPS: &[&str] = &[
    "shutdown: Reboot requested",
    "shutdown: stopping nokd",
    "nokd stopping",
    "CRI server stopped",
    "nokd stopped",
    "shutdown: nokd exited with code 0",
    "shutdown: all processes ended",
    "shutdown: unmounted ",
    ", 0 failed",
    "shutdown: reboot now",
];

/// A configuration drive for a boot.
struct Drive {
    /// The name of the boot.
    name: &'static str,
    /// `@NTP@` is the port of [`test_ntp`].
    config: &'static str,
    /// Whether the drive has the certificates of the test in `pki/`.
    pki: bool,
}

/// The time server of the test, for boots that check the clock from outside.
const TEST_TIME: &str = "version: 1\ntime:\n  servers: [\"10.0.2.2:@NTP@\"]\n";

/// The test registry, reachable from an initramfs boot through QEMU's gateway.
const TEST_REGISTRY: &str = "version: 1\n\
         time:\n  servers: [\"10.0.2.2:@NTP@\"]\n\
         registries:\n  mirrors:\n    test.local: [\"http://10.0.2.2:@REG@\"]\n\
         \x20 insecure: [\"10.0.2.2:@REG@\"]\n";

const DRIVES: &[Drive] = &[
    Drive {
        name: "config",
        config: "version: 1\n\
         hostname: nokos-test-1\n\
         network:\n  ipv4:\n    address: 10.0.2.88/24\n    gateway: 10.0.2.2\n    dns: [10.0.2.3]\n\
         time:\n  servers: [\"10.0.2.2:@NTP@\"]\n",
        pki: false,
    },
    Drive {
        name: "config-bad",
        config: "version: 1\nhostname: Not_A_Host_Name\n",
        pki: false,
    },
    Drive {
        name: "disk-pki",
        config: TEST_TIME,
        pki: true,
    },
    Drive {
        name: "ctr",
        config: TEST_REGISTRY,
        pki: false,
    },
    Drive {
        name: "cri-apparmor",
        config: TEST_REGISTRY,
        pki: false,
    },
    Drive {
        name: "cri-stats",
        config: TEST_REGISTRY,
        pki: false,
    },
    // As `ctr`: the public images are asked for under `test.local`, so a
    // failing mirror never leads to Docker Hub.
    Drive {
        name: "apps",
        config: TEST_REGISTRY,
        pki: false,
    },
    Drive {
        name: "disk-pki-kept",
        config: TEST_TIME,
        pki: false,
    },
    // Nothing listens on the API server's port: kubelet runs without a
    // client certificate, which it waits for while it talks to the runtime.
    Drive {
        name: "disk-kubelet",
        config: "version: 1\n\
         hostname: nokos-kubelet\n\
         time:\n  servers: [\"10.0.2.2:@NTP@\"]\n\
         cluster:\n  server: https://10.0.2.2:9\n  ca: |\n@CA@\
         \x20 bootstrap_token: abcdef.0123456789abcdef\n\
         \x20 dns: [10.96.0.10]\n\
         \x20 labels: {nokos.dev/test: kubelet}\n",
        pki: false,
    },
];

/// The secret part of the bootstrap token of `disk-kubelet`.
const TOKEN_SECRET: &str = "0123456789abcdef";

/// Never allowed on the console.
pub(crate) const FORBIDDEN: &[&str] = &[
    "Kernel panic",
    "panicked at",
    "shutdown: still running",
    "CRI server failed",
    // The initramfs boots must never try the built-in root=.
    "Waiting for root device",
    "Cannot open root device",
];

/// How long nok-init must keep running after the last message.
const SETTLE: Duration = Duration::from_secs(1);

pub fn run(kernel: Option<PathBuf>, timeout: Duration) -> Result<()> {
    if !vm::kvm_available() {
        eprintln!("warning: /dev/kvm not available, using TCG emulation (slow)");
    }
    crate::build(Arch::X86_64, false)?;
    let init = util::target_dir()
        .join(Arch::X86_64.musl_target())
        .join("release")
        .join("nok-init");

    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo.current_dir(util::workspace_root()).args([
        "build",
        "--release",
        "--package",
        "nok-init",
        "--example",
        "supervised",
        "--example",
        "tmpfs-root",
        "--target",
        Arch::X86_64.musl_target(),
    ]);
    util::run(cargo)?;
    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo.current_dir(util::workspace_root()).args([
        "build",
        "--release",
        "--package",
        "nok-runtime",
        "--example",
        "vm-check",
        "--example",
        "recover-check",
        "--package",
        "nok-image",
        "--example",
        "unpack-check",
        "--package",
        "nok-net",
        "--example",
        "cni-check",
        "--package",
        "nok-cri",
        "--example",
        "cri-stats-check",
        "--example",
        "cri-apparmor-check",
        "--package",
        "nokd",
        "--example",
        "pod-network-metrics-check",
        "--target",
        Arch::X86_64.musl_target(),
    ]);
    util::run(cargo)?;
    let examples = init.with_file_name("examples");
    let service = examples.join("supervised");

    let work = util::target_dir().join("xtask").join("test-vm");
    fs::create_dir_all(&work)?;
    let initrd = work.join("initramfs.cpio");
    let nokctl = test_net::build_nokctl()?;
    let pki = std::path::absolute(work.join("pki"))?;
    test_net::make_certificates(&pki)?;
    let read = |path: &Path| fs::read(path).with_context(|| format!("read {}", path.display()));
    let mut files = vec![
        ("init", 0o755, read(&init)?),
        (
            "usr/bin/nok-state",
            0o755,
            read(&init.with_file_name("nok-state"))?,
        ),
        ("usr/bin/nokd", 0o755, read(&service)?),
        // The initramfs has no symbolic links: nok-mount goes in twice.
        (
            "usr/bin/mount",
            0o755,
            read(&init.with_file_name("nok-mount"))?,
        ),
        (
            "usr/bin/umount",
            0o755,
            read(&init.with_file_name("nok-mount"))?,
        ),
        ("tmpfs-root", 0o755, read(&examples.join("tmpfs-root"))?),
        (
            "usr/bin/runtime-check",
            0o755,
            read(&examples.join("vm-check"))?,
        ),
        (
            "usr/bin/unpack-check",
            0o755,
            read(&examples.join("unpack-check"))?,
        ),
        (
            "usr/bin/recover-check",
            0o755,
            read(&examples.join("recover-check"))?,
        ),
        (
            "usr/bin/cni-check",
            0o755,
            read(&examples.join("cni-check"))?,
        ),
        (
            "usr/bin/cri-stats-check",
            0o755,
            read(&examples.join("cri-stats-check"))?,
        ),
        (
            "usr/bin/pod-network-metrics-check",
            0o755,
            read(&examples.join("pod-network-metrics-check"))?,
        ),
        ("etc/nok-test/pki/ca.crt", 0o644, read(&pki.join("ca.crt"))?),
        (
            "etc/nok-test/pki/node.crt",
            0o644,
            read(&pki.join("node.crt"))?,
        ),
        (
            "etc/nok-test/pki/node.key",
            0o600,
            read(&pki.join("node.key"))?,
        ),
    ];
    let sbin: Vec<_> = e2fsprogs::programs("x86_64")?
        .into_iter()
        .map(|(name, data)| (format!("usr/sbin/{name}"), data))
        .collect();
    for (path, data) in &sbin {
        files.push((path, 0o755, data.clone()));
    }
    // The plugins of the root filesystem, for the `cni` boot (WBS 3.6).
    let plugins: Vec<_> = cni::files("x86_64")?
        .into_iter()
        .filter(|(name, _)| *name != cni::LICENSE)
        .map(|(name, data)| (format!("usr/libexec/cni/{name}"), data))
        .collect();
    for (path, data) in &plugins {
        files.push((path, 0o755, data.clone()));
    }
    let cri_stats_initrd = work.join("initramfs-cri-stats.cpio");
    let fixture_nokd = build_cri_stats_nokd(&work)?;
    let common_files = files.len();
    files.push(("usr/bin/nokd-real", 0o755, read(&fixture_nokd)?));
    fs::write(&cri_stats_initrd, initramfs(&files)?)?;
    files.truncate(common_files);
    files.push((
        "usr/bin/nokd-real",
        0o755,
        read(&init.with_file_name("nokd"))?,
    ));
    fs::write(&initrd, initramfs(&files)?)?;

    let apparmor_initrd = work.join("initramfs-apparmor.cpio");
    files.extend([
        (
            "usr/bin/cri-apparmor-check",
            0o755,
            read(&examples.join("cri-apparmor-check"))?,
        ),
        (
            "usr/libexec/nok-test/apparmor/sudo",
            0o755,
            read(&examples.join("cri-apparmor-check"))?,
        ),
    ]);
    let tools = test_apparmor::files(&work)?;
    for (path, mode, data) in &tools {
        files.push((path.as_str(), *mode, data.clone()));
    }
    fs::write(&apparmor_initrd, initramfs(&files)?)?;

    let kernel = match kernel {
        Some(k) => k,
        None => built_kernel(&util::target_dir())?,
    };
    let image = rootfs::dir(Arch::X86_64).join(disk::IMAGE);
    if !image.is_file() {
        bail!(
            "{} not found; build it with `cargo xtask builder run cargo xtask rootfs` \
             and `cargo xtask builder run cargo xtask disk`",
            image.display()
        );
    }
    let firmware = ovmf::files()?;

    let files = Files {
        kernel: &kernel,
        initrd: &initrd,
        cri_stats_initrd: &cri_stats_initrd,
        apparmor_initrd: &apparmor_initrd,
        work: &work,
        nokctl: &nokctl,
        pki: &pki,
        ntp_port: test_ntp::start()?,
        registry_port: test_registry::start(
            &work.join("registry"),
            &examples.join("vm-check"),
            // Fetched once into the cache of the runner, then only verified.
            &test_images::prepare(&util::cache_dir()?.join("test-images"))?,
        )?,
        image: &image,
        firmware: (&firmware.0, &firmware.1),
    };
    let logs = CASES
        .iter()
        .map(|case| boot(case, &files, timeout))
        .collect::<Result<Vec<_>>>();
    // One file with all boots for the CI artifact, also after a failure.
    let all: Vec<String> = CASES
        .iter()
        .map(|c| {
            let log = read_lossy(&work.join(format!("console-{}.log", c.name)));
            format!("==== {} ====\n{log}", c.name)
        })
        .collect();
    let combined = work.join("console.log");
    fs::write(&combined, all.join("\n"))?;
    logs?;
    println!("console log: {}", combined.display());
    Ok(())
}

fn build_cri_stats_nokd(work: &Path) -> Result<PathBuf> {
    let arch = Arch::X86_64;
    let target_dir = work.join("cri-stats-target");
    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo
        .current_dir(util::workspace_root())
        .args([
            "build",
            "--release",
            "--package",
            "nokd",
            "--features",
            "nok-runtime/execsync-preregister-fixture",
            "--target",
            arch.musl_target(),
            "--target-dir",
        ])
        .arg(&target_dir);
    crate::cc::configure(&mut cargo, arch)?;
    util::run(cargo)?;
    Ok(target_dir.join(arch.musl_target()).join("release/nokd"))
}

/// What every boot uses.
struct Files<'a> {
    kernel: &'a Path,
    initrd: &'a Path,
    cri_stats_initrd: &'a Path,
    apparmor_initrd: &'a Path,
    work: &'a Path,
    nokctl: &'a Path,
    pki: &'a Path,
    /// Of [`test_ntp`], which every boot may use.
    ntp_port: u16,
    /// Of [`test_registry`], for the `ctr` boot.
    registry_port: u16,
    /// Disk image of `cargo xtask disk`, only read.
    image: &'a Path,
    /// OVMF code and the template of its variable store.
    firmware: (&'a Path, &'a Path),
}

fn boot(case: &Case, files: &Files<'_>, timeout: Duration) -> Result<()> {
    let log = files.work.join(format!("console-{}.log", case.name));
    let qmp = files.work.join(format!("qmp-{}.log", case.name));
    let _ = fs::remove_file(&log);
    let outside = test_net::Outside {
        nokctl: files.nokctl,
        pki: files.pki,
        port: test_net::free_port()?,
    };
    let guest = case.outside.map(|address| {
        let address = address.split('/').next().unwrap_or_default();
        format!("{address}:50443")
    });
    // `quiet` keeps informational kernel messages from interleaving with
    // nok-init's line on the shared console (seen on nokos-ci with KVM).
    // Warnings and panics are still printed.
    let audit = if case.name == "cri-apparmor" {
        " audit=1"
    } else {
        ""
    };
    let append = format!(
        "rdinit={} quiet nok.test={} nok.test.ntp={}{audit}",
        case.rdinit.unwrap_or("/init"),
        case.name,
        files.ntp_port
    );
    let vars = files.work.join(format!("vars-{}.fd", case.name));
    let config = DRIVES
        .iter()
        .find(|drive| drive.name == case.name)
        .map(|drive| -> Result<PathBuf> {
            // The test CA stands in for a cluster's, indented for `ca: |`.
            let ca: String = fs::read_to_string(files.pki.join("ca.crt"))?
                .lines()
                .map(|line| format!("    {line}\n"))
                .collect();
            let config = drive
                .config
                .replace("@NTP@", &files.ntp_port.to_string())
                .replace("@REG@", &files.registry_port.to_string())
                .replace("@CA@", &ca);
            config_drive(
                files.work,
                case.name,
                &config,
                drive.pki.then_some(files.pki),
            )
        })
        .transpose()?;
    // When a boot uses a data disk, attach its configuration drive second.
    // Keep the standalone configuration drives at their existing first slot.
    let disk = match case.image {
        Some(step) => {
            fs::copy(files.firmware.1, &vars)?;
            Some(disk_image(files.work, files.image, step)?)
        }
        None => case
            .state
            .map(|step| state_disk(files.work, step))
            .transpose()?,
    };
    let (drive, config) = match disk {
        Some(disk) => (Some(disk), config),
        None => (config, None),
    };
    let mut cmd = vm::direct_boot_command(&DirectBoot {
        arch: Arch::X86_64,
        kernel: case.image.is_none().then_some(files.kernel),
        firmware: case.image.map(|_| vm::Firmware {
            code: files.firmware.0,
            vars: &vars,
        }),
        initrd: Some(match case.name {
            "cri-stats" => files.cri_stats_initrd,
            "cri-apparmor" => files.apparmor_initrd,
            _ => files.initrd,
        }),
        disk: drive.as_deref(),
        config_drive: config.as_deref(),
        append: &append,
        // The public images and their unpacked layers live in `/var`, in
        // memory (#87: 2 GB, within the 2–3 GB per test VM).
        // kubelet next to nokd takes about 1 GB.
        memory_mb: match case.name {
            "apps" | "cri-apparmor" => 2048,
            "disk-kubelet" => 1024,
            _ => 512,
        },
        serial_log: Some(log.clone()),
        forward: guest.as_deref().map(|guest| Forward {
            host_port: outside.port,
            guest,
        }),
        ipv4_only: false,
        reboot: case.state == Some(StateDisk::Grow) || case.image == Some(DiskImage::Grown),
    });
    cmd.args(["-qmp", "stdio"])
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&qmp)?);
    eprintln!("+ {}", util::render(&cmd));
    let mut child = cmd.spawn().context("failed to start QEMU")?;
    // QMP sends events only after this. The pipe stays open in `child`. If QEMU
    // already exited, the loop below reports it.
    if let Some(stdin) = &mut child.stdin {
        let _ = stdin.write_all(b"{\"execute\":\"qmp_capabilities\"}\n");
    }

    let start = Instant::now();
    let mut to_check = case.outside;
    let mut checked = Ok(());
    let exited = loop {
        if child.try_wait()?.is_some() {
            break true;
        }
        if let Some(address) = to_check
            && missing_of(&[EXPECTED, case.service], &read_lossy(&log)).is_none()
        {
            to_check = None;
            checked = match case.name {
                "ctr" => outside.containers(),
                "apps" => outside.apps(),
                _ => outside.check(address),
            };
            if checked.is_err() {
                let _ = child.kill();
            }
        }
        let up = case.end.is_none() && {
            let console = read_lossy(&log);
            missing(case, &console_for_markers(case, &console)).is_none()
        };
        if up || start.elapsed() > timeout {
            if up {
                std::thread::sleep(SETTLE);
            }
            let exited = child.try_wait()?.is_some();
            let _ = child.kill();
            let _ = child.wait();
            break exited;
        }
        std::thread::sleep(Duration::from_millis(200));
    };

    let console = read_lossy(&log);
    let reason = exited.then(|| shutdown_reason(&read_lossy(&qmp)));
    let mut judged = judge(case, &console, reason.as_ref().map(|r| r.as_deref()));
    if judged.is_ok()
        && let (Some(StateDisk::Foreign), Some(disk)) = (case.state, &drive)
    {
        judged = check_foreign(disk);
    }
    if let Err(e) = checked.and(judged) {
        eprintln!("---- console (last 40 lines) ----");
        let lines: Vec<&str> = console.lines().collect();
        for l in &lines[lines.len().saturating_sub(40)..] {
            eprintln!("{l}");
        }
        return Err(e.context(format!("boot test {:?}", case.name)));
    }
    println!(
        "PASS {}: {} messages, {} ({:.1}s)",
        case.name,
        EXPECTED.len() + 1 + case.var.len() + case.service.len() + case.messages.len(),
        case.end.unwrap_or("pid 1 still running"),
        start.elapsed().as_secs_f64()
    );
    if case.image.is_some() {
        for line in boot_stages(&console) {
            println!("  {line}");
        }
    }
    Ok(())
}

/// The boot stages nokd logged, for the CI log (WBS 1.12). Says so if the
/// firmware gave no times.
fn boot_stages(console: &str) -> Vec<&str> {
    let mut stages: Vec<&str> = console
        .lines()
        .filter_map(|line| line.find("boot stage ").map(|at| &line[at..]))
        .collect();
    if !stages
        .iter()
        .any(|line| line.starts_with("boot stage firmware"))
    {
        stages.insert(0, "boot stage firmware: no ACPI FPDT times");
    }
    stages
}

/// `ended`: `None` if QEMU was still running, else the reason it reported.
fn judge(case: &Case, console: &str, ended: Option<Option<&str>>) -> Result<()> {
    let markers = console_for_markers(case, console);
    let forbidden = FORBIDDEN.iter().chain(case.absent);
    if let Some(text) = forbidden
        .into_iter()
        .find(|t| console.contains(**t) || markers.contains(**t))
    {
        bail!("console contains {text:?}");
    }
    if let Some(message) = missing(case, &markers) {
        bail!("missing or out of order: {message:?} (QEMU ended: {ended:?})");
    }
    if ended != case.end.map(Some) {
        bail!("QEMU ended: {ended:?}, expected {:?}", case.end);
    }
    Ok(())
}

/// Reason in the QMP SHUTDOWN event, such as `guest-reset`.
fn shutdown_reason(qmp: &str) -> Option<String> {
    let event = qmp.lines().find(|l| l.contains("\"SHUTDOWN\""))?;
    let value = event.split_once("\"reason\":")?.1;
    Some(value.split('"').nth(1)?.to_owned())
}

/// The certificates a node takes from `pki/` on the drive (nok-config `pki`).
const DRIVE_PKI: [&str; 3] = ["ca.crt", "node.crt", "node.key"];

/// Makes a 1 MiB FAT disk labelled NOKCONFIG with `config.yaml`, using
/// mkfs.fat and mtools. With `pki`, the node's certificates in that folder go
/// to `pki/` on the drive.
pub(crate) fn config_drive(
    work: &Path,
    name: &str,
    config: &str,
    pki: Option<&Path>,
) -> Result<PathBuf> {
    let image = work.join(format!("drive-{name}.img"));
    let text = work.join(format!("drive-{name}.yaml"));
    let _ = fs::remove_file(&image);
    fs::write(&text, config)?;
    let mut mkfs = Command::new("mkfs.fat");
    mkfs.args(["-C", "-n", "NOKCONFIG"]).arg(&image).arg("1024");
    util::run(mkfs)?;
    let mut copy = Command::new("mcopy");
    copy.arg("-i").arg(&image).arg(&text).arg("::config.yaml");
    util::run(copy)?;
    if let Some(dir) = pki {
        let mut mkdir = Command::new("mmd");
        mkdir.arg("-i").arg(&image).arg("::pki");
        util::run(mkdir)?;
        let mut copy = Command::new("mcopy");
        copy.arg("-i").arg(&image);
        for file in DRIVE_PKI {
            copy.arg(dir.join(file));
        }
        copy.arg("::pki/");
        util::run(copy)?;
    }
    Ok(image)
}

const MIB: u64 = 1 << 20;
const SECTOR: u64 = 512;
const DISK_MIB: u64 = 64;
const GROWN_MIB: u64 = 128;
const STATE_IMAGE: &str = "state.img";
const FOREIGN_IMAGE: &str = "state-foreign.img";

/// Gets a STATE disk fixture ready: raw images with a GPT made by
/// nok-state's own code, which the kernel in the VM reads on its own.
fn state_disk(work: &Path, step: StateDisk) -> Result<PathBuf> {
    let shared = work.join(STATE_IMAGE);
    match step {
        StateDisk::New(name) => {
            let path = work.join(name);
            let _ = fs::remove_file(&path);
            new_state_disk(&path)?;
            Ok(path)
        }
        StateDisk::Same | StateDisk::Grow => {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&shared)
                .with_context(|| format!("{} is made by the state-new boot", shared.display()))?;
            if step == StateDisk::Grow {
                file.set_len(GROWN_MIB * MIB)?;
            }
            Ok(shared)
        }
        StateDisk::Foreign => {
            let path = work.join(FOREIGN_IMAGE);
            let _ = fs::remove_file(&path);
            let (start, len) = new_state_disk(&path)?;
            fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .write_all_at(&foreign_data(len), start)?;
            Ok(path)
        }
    }
}

/// A [`DISK_MIB`] disk with an empty STATE partition from 1 MiB to the last
/// aligned sector. Returns where the partition is, in bytes.
pub(crate) fn new_state_disk(path: &Path) -> Result<(u64, u64)> {
    state_disk_with_size(path, DISK_MIB)
}

/// Fresh STATE disk of a size in MiB, for tests that store images on disk.
pub(crate) fn state_disk_with_size(path: &Path, mib: u64) -> Result<(u64, u64)> {
    let file = fs::File::create(path)?;
    file.set_len(mib * MIB)?;
    let sectors = mib * MIB / SECTOR;
    let (_, last) = gpt::new_usable(SECTOR, sectors).context("disk too small")?;
    let partition = NewPartition {
        type_guid: gpt::STATE_TYPE,
        unique: Guid([0x5a; 16]),
        name: gpt::STATE_NAME,
        first_lba: MIB / SECTOR,
        last_lba: gpt::aligned_end(last, SECTOR),
    };
    let start = partition.first_lba * SECTOR;
    let len = (partition.last_lba + 1) * SECTOR - start;
    for write in gpt::new_disk(SECTOR, sectors, Guid([0x4e; 16]), &[partition])? {
        file.write_all_at(&write.data, write.lba * SECTOR)?;
    }
    Ok((start, len))
}

/// Not a NokOS STATE filesystem: an XFS signature and a pattern.
fn foreign_data(len: u64) -> Vec<u8> {
    let mut data = vec![0xa5; len as usize];
    data[..4].copy_from_slice(b"XFSB");
    data
}

/// The partition with other data must be exactly as it was.
fn check_foreign(disk: &Path) -> Result<()> {
    let len = (DISK_MIB - 2) * MIB;
    let mut data = vec![0; len as usize];
    fs::File::open(disk)?.read_exact_at(&mut data, MIB)?;
    if data != foreign_data(len) {
        bail!("the STATE partition with other data was changed");
    }
    Ok(())
}

const OVERLAY: &str = "disk.qcow2";
/// How much the `disk-grow` boot adds to the disk.
const GROW_MIB: u64 = 64;

/// The qcow2 overlay on the disk image for a `disk-*` boot.
pub(crate) fn disk_image(work: &Path, image: &Path, step: DiskImage) -> Result<PathBuf> {
    let overlay = work.join(OVERLAY);
    let mut cmd = Command::new("qemu-img");
    match step {
        DiskImage::First => {
            let _ = fs::remove_file(&overlay);
            cmd.args(["create", "-q", "-f", "qcow2", "-F", "raw", "-b"])
                .arg(std::path::absolute(image)?)
                .arg(&overlay);
        }
        DiskImage::Again => {
            if !overlay.is_file() {
                bail!("{} is made by the disk-boot boot", overlay.display());
            }
            return Ok(overlay);
        }
        DiskImage::Grown => {
            cmd.args(["resize", "-q"])
                .arg(&overlay)
                .arg(format!("+{GROW_MIB}M"));
        }
    }
    util::run(cmd)?;
    Ok(overlay)
}

/// Most recently built NokOS kernel: built directly, or in the builder
/// container, which has its own target directory.
pub(crate) fn built_kernel(target: &Path) -> Result<PathBuf> {
    [target.to_path_buf(), target.join("builder")]
        .iter()
        .map(|dir| Profile::VirtX86_64.built_image(dir))
        .filter_map(|image| Some((fs::metadata(&image).ok()?.modified().ok()?, image)))
        .max()
        .map(|(_, image)| image)
        .context(
            "no NokOS kernel found. Build it with \
             `cargo xtask builder run cargo xtask kernel`, or pass --kernel",
        )
}

/// File contents so far; tolerates bytes that are not UTF-8.
pub(crate) fn read_lossy(path: &Path) -> String {
    fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// Repair printk interruptions only in the AppArmor marker view (#150).
fn console_for_markers<'a>(case: &Case, console: &'a str) -> Cow<'a, str> {
    const OVERFLOW: &str = "] audit: kauditd hold queue overflow";
    if case.name != "cri-apparmor" || !console.contains(OVERFLOW) {
        return Cow::Borrowed(console);
    }

    let without_interruption = |line: &'a str| -> Option<&'a str> {
        let body = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))?;
        let (before, stamp) = body.strip_suffix(OVERFLOW)?.rsplit_once('[')?;
        let (padded_seconds, micros) = stamp.split_once('.')?;
        let seconds = padded_seconds.trim_start_matches(' ');
        // printk uses [%5lu.%06lu]. Keep standalone records and line breaks.
        (!before.is_empty()
            && !seconds.is_empty()
            && padded_seconds.len() == seconds.len().max(5)
            && seconds.bytes().all(|b| b.is_ascii_digit())
            && micros.len() == 6
            && micros.bytes().all(|b| b.is_ascii_digit()))
        .then_some(before)
    };

    Cow::Owned(
        console
            .split_inclusive('\n')
            .map(|line| without_interruption(line).unwrap_or(line))
            .collect(),
    )
}

/// First expected message that is not on the console after the ones before it.
fn missing(case: &Case, console: &str) -> Option<&'static str> {
    missing_of(
        &[EXPECTED, case.root(), case.var, case.service, case.messages],
        console,
    )
}

impl Case {
    fn root(&self) -> &'static [&'static str] {
        match (self.image, self.rdinit) {
            (Some(_), _) => ROOT_DISK,
            (None, Some(_)) => ROOT_TMPFS,
            (None, None) => ROOT_INITRAMFS,
        }
    }
}

pub(crate) fn missing_of(groups: &[&[&'static str]], console: &str) -> Option<&'static str> {
    let mut rest = console;
    for message in groups.iter().copied().flatten() {
        match rest.split_once(message) {
            Some((_, after)) => rest = after,
            None => return Some(message),
        }
    }
    None
}

/// Builds an uncompressed newc cpio archive with `/dev/console` and `files`
/// (path, mode, contents).
///
/// `/dev/console` must exist in the initramfs: the kernel opens it to give
/// init its stdin/stdout/stderr, and devtmpfs is not mounted yet.
pub fn initramfs(files: &[(&str, u32, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut ino = 1;
    let mut entry = |name: &str, mode: u32, rdev: (u32, u32), data: &[u8]| -> Result<()> {
        let namesize = name.len() + 1;
        let filesize = u32::try_from(data.len()).context("file too large for cpio")?;
        let header = format!(
            "070701{ino:08x}{mode:08x}{:08x}{:08x}{:08x}{:08x}{filesize:08x}{:08x}{:08x}{:08x}{:08x}{namesize:08x}{:08x}",
            0, 0, 1, 0, 0, 0, rdev.0, rdev.1, 0
        );
        ino += 1;
        out.write_all(header.as_bytes())?;
        out.write_all(name.as_bytes())?;
        out.push(0);
        pad4(&mut out);
        out.write_all(data)?;
        pad4(&mut out);
        Ok(())
    };
    entry("dev", 0o040755, (0, 0), &[])?;
    entry("dev/console", 0o020600, (5, 1), &[])?;
    let mut dirs = BTreeSet::new();
    for (path, mode, data) in files {
        // The kernel needs every parent directory before the file.
        for (end, _) in path.match_indices('/') {
            if dirs.insert(&path[..end]) {
                entry(&path[..end], 0o040755, (0, 0), &[])?;
            }
        }
        if mode & 0o170000 == 0o040000 {
            if dirs.insert(path) {
                entry(path, *mode, (0, 0), &[])?;
            }
        } else {
            entry(path, 0o100000 | mode, (0, 0), data)?;
        }
    }
    entry("TRAILER!!!", 0, (0, 0), &[])?;
    Ok(out)
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_kernel_picks_the_newest_image() {
        let dir = std::env::temp_dir().join(format!("xtask-kernel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(built_kernel(&dir).is_err());

        let host = Profile::VirtX86_64.built_image(&dir);
        let builder = Profile::VirtX86_64.built_image(&dir.join("builder"));
        for (image, secs) in [(&host, 2), (&builder, 1)] {
            fs::create_dir_all(image.parent().unwrap()).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
            fs::File::create(image).unwrap().set_modified(time).unwrap();
        }
        assert_eq!(built_kernel(&dir).unwrap(), host);
        fs::remove_file(&host).unwrap();
        assert_eq!(built_kernel(&dir).unwrap(), builder);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn case(name: &str) -> &'static Case {
        CASES.iter().find(|c| c.name == name).unwrap()
    }

    fn good_console(case: &Case) -> String {
        [EXPECTED, case.root(), case.var, case.service, case.messages]
            .concat()
            .join("\n")
    }

    #[test]
    fn missing_reports_the_first_absent_message() {
        let case = case("supervise");
        assert_eq!(missing(case, ""), Some(EXPECTED[0]));
        assert_eq!(missing(case, EXPECTED[0]), Some(EXPECTED[1]));
        assert_eq!(missing(case, &EXPECTED.join("\n")), Some(ROOT_INITRAMFS[0]));
        let started = [EXPECTED, ROOT_INITRAMFS].concat().join("\n");
        assert_eq!(missing(case, &started), Some(IN_MEMORY[0]));
        let good = good_console(case);
        assert_eq!(missing(case, &good), None);
        let reversed: Vec<_> = good.lines().rev().collect();
        assert!(missing(case, &reversed.join("\n")).is_some());
    }

    const APPARMOR_ENFORCEMENT: &str = "cri-apparmor: profile requests and kernel enforcement ok";
    // The split marker from console.log lines 768–769 in #150.
    const INTERRUPTED_ENFORCEMENT: &str = "cri-apparmor: pr[    4.520089] audit: kauditd hold queue overflow\r\n\
         ofile requests and kernel enforcement ok";

    #[test]
    fn apparmor_accepts_the_marker_interrupted_by_audit_printk() {
        let case = case("cri-apparmor");
        let console = good_console(case).replace(APPARMOR_ENFORCEMENT, INTERRUPTED_ENFORCEMENT);
        judge(case, &console, None).unwrap();
    }

    #[test]
    fn apparmor_audit_noise_does_not_supply_a_missing_marker() {
        let case = case("cri-apparmor");
        for fragment in [
            "[    4.520089] audit: kauditd hold queue overflow",
            "cri-apparmor: pr\r\nofile requests and kernel enforcement ok",
            "cri-apparmor: pr\r\n[    4.520089] audit: kauditd hold queue overflow\r\n\
             ofile requests and kernel enforcement ok",
            "cri-apparmor: pr[    x.520089] audit: kauditd hold queue overflow\r\n\
             ofile requests and kernel enforcement ok",
            "cri-apparmor: pr[    4.520089] audit: kauditd hold queue overflow extra\r\n\
             ofile requests and kernel enforcement ok",
            "cri-apparmor: pr[    4.520089] audit: another message\r\n\
             ofile requests and kernel enforcement ok",
        ] {
            let console = good_console(case).replace(APPARMOR_ENFORCEMENT, fragment);
            let error = judge(case, &console, None).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("missing or out of order: {APPARMOR_ENFORCEMENT:?} (QEMU ended: None)"),
                "{fragment:?}"
            );
        }
    }

    #[test]
    fn apparmor_repaired_marker_still_has_to_precede_recovery() {
        let case = case("cri-apparmor");
        let recovered = "AppArmor policy bundle recovered";
        let console = good_console(case)
            .replace(APPARMOR_ENFORCEMENT, "")
            .replace(
                recovered,
                &format!("{recovered}\n{INTERRUPTED_ENFORCEMENT}"),
            );
        let error = judge(case, &console, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("missing or out of order: {recovered:?}"))
        );
    }

    #[test]
    fn apparmor_rejects_raw_and_interrupted_failures() {
        let case = case("cri-apparmor");
        let good = good_console(case);
        let repaired = good.replace(APPARMOR_ENFORCEMENT, INTERRUPTED_ENFORCEMENT);
        for (console, failure) in [
            (
                format!("{repaired}\ncri-apparmor: FAILED"),
                "cri-apparmor: FAILED",
            ),
            (format!("{repaired}\nKernel panic"), "Kernel panic"),
            (
                format!(
                    "{good}\ncri-apparmor: FA[    4.520089] audit: kauditd hold queue overflow\r\nILED"
                ),
                "cri-apparmor: FAILED",
            ),
        ] {
            let error = judge(case, &console, None).unwrap_err();
            assert_eq!(error.to_string(), format!("console contains {failure:?}"));
        }
    }

    #[test]
    fn state_disks_have_the_partition_the_cases_expect() {
        let dir = std::env::temp_dir().join(format!("xtask-state-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.img");
        assert_eq!(new_state_disk(&path).unwrap(), (MIB, 62 * MIB));
        let data = fs::read(&path).unwrap();
        let read = |lba: u64, len: usize| {
            let at = (lba * SECTOR) as usize;
            data.get(at..at + len).map(<[u8]>::to_vec)
        };
        let table = gpt::read_table(read, SECTOR, DISK_MIB * MIB / SECTOR).unwrap();
        assert!(table.entries[0].is_state());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn state_boots_come_in_order() {
        let steps: Vec<_> = CASES.iter().filter_map(|c| c.state).collect();
        assert_eq!(
            steps,
            [
                StateDisk::New("unpack-state.img"),
                StateDisk::New("cri-stats-state.img"),
                StateDisk::New(STATE_IMAGE),
                StateDisk::Same,
                StateDisk::Grow,
                StateDisk::Foreign
            ]
        );
    }

    #[test]
    fn disk_boots_come_in_order_after_the_others() {
        let images: Vec<_> = CASES.iter().filter_map(|c| c.image).collect();
        assert_eq!(
            images,
            [
                DiskImage::First,
                DiskImage::Again,
                DiskImage::Grown,
                DiskImage::Again,
                DiskImage::Again,
                DiskImage::Again
            ]
        );
        let first = CASES.iter().position(|c| c.image.is_some()).unwrap();
        assert!(CASES[first..].iter().all(|c| c.image.is_some()));
        assert!(CASES[first..].iter().all(|c| c.state.is_none()));
        // Initramfs boots must show the initramfs root, disk boots erofs.
        assert!(missing(&CASES[0], ROOT_DISK[0]).is_some());
    }

    #[test]
    fn every_drive_belongs_to_a_boot() {
        for drive in DRIVES {
            assert!(CASES.iter().any(|c| c.name == drive.name), "{}", drive.name);
        }
        // Only the disk image is booted with a drive that has certificates.
        for drive in DRIVES.iter().filter(|d| d.pki) {
            assert!(case(drive.name).image.is_some(), "{}", drive.name);
        }
    }

    #[test]
    fn each_case_accepts_only_its_own_ending() {
        let endings = [
            None,
            Some(Some("guest-reset")),
            Some(Some("guest-shutdown")),
        ];
        for case in CASES {
            let console = good_console(case);
            for ended in endings {
                let ok = judge(case, &console, ended).is_ok();
                assert_eq!(ok, ended == case.end.map(Some), "{} {ended:?}", case.name);
            }
            // QEMU ended without reporting why.
            assert!(judge(case, &console, Some(None)).is_err());
        }
    }

    #[test]
    fn kernel_panic_is_never_a_reboot() {
        let case = case("reboot");
        let console = good_console(case) + "\nKernel panic - not syncing";
        assert!(judge(case, &console, Some(Some("guest-reset"))).is_err());
    }

    #[test]
    fn shutdown_reason_comes_from_the_shutdown_event() {
        let qmp = "{\"QMP\": {}}\n{\"return\": {}}\n{\"timestamp\": {}, \"event\": \"SHUTDOWN\", \
                   \"data\": {\"guest\": true, \"reason\": \"guest-reset\"}}\n";
        assert_eq!(shutdown_reason(qmp).as_deref(), Some("guest-reset"));
        assert_eq!(shutdown_reason("{\"return\": {}}\n"), None);
    }

    #[test]
    fn initramfs_has_newc_entries_and_alignment() {
        let files = [
            ("init", 0o755, b"#!fake".to_vec()),
            ("usr/bin/nokd", 0o755, b"#!service".to_vec()),
            ("usr/bin/key", 0o600, b"key".to_vec()),
            ("etc/include.d", 0o040755, Vec::new()),
        ];
        let archive = initramfs(&files).unwrap();
        assert!(archive.starts_with(b"070701"));
        assert_eq!(archive.len() % 4, 0);
        let text = String::from_utf8_lossy(&archive);
        for name in [
            "dev\0",
            "dev/console\0",
            "init\0",
            "usr\0",
            "usr/bin\0",
            "usr/bin/nokd\0",
            "etc/include.d\0",
            "TRAILER!!!\0",
        ] {
            assert_eq!(text.matches(name).count(), 1, "{name:?}");
        }
        let pos = text.find("usr/bin/key").unwrap();
        assert_eq!(&text[pos - 110..pos][14..22], "00008180"); // mode 100600
        let pos = text.find("etc/include.d").unwrap();
        assert_eq!(&text[pos - 110..pos][14..22], "000041ed"); // mode 040755
        // dev/console is a character device 5:1.
        let pos = text.find("dev/console").unwrap();
        let header = &text[pos - 110..pos];
        assert_eq!(&header[14..22], "00002180"); // mode 020600
        assert_eq!(&header[78..86], "00000005"); // rdevmajor
        assert_eq!(&header[86..94], "00000001"); // rdevminor
    }

    #[test]
    fn boot_stages_are_taken_from_the_console() {
        let console = "\
[    1.0] nok-init: started as pid 1
2026-12-09T10:00:00Z INFO nokd::boot: boot stage state.done at 0.880 s (disk), recorded by nok-init
2026-12-09T10:00:01Z INFO nokd::boot: boot stage network.up at 1.950 s (eth0 10.0.2.15/24)
";
        assert_eq!(
            boot_stages(console),
            [
                "boot stage firmware: no ACPI FPDT times",
                "boot stage state.done at 0.880 s (disk), recorded by nok-init",
                "boot stage network.up at 1.950 s (eth0 10.0.2.15/24)",
            ]
        );
        let with_firmware =
            "INFO boot stage firmware (2.250 s from reset to the kernel (ACPI FPDT))\n";
        assert_eq!(boot_stages(with_firmware).len(), 1);
    }

    #[test]
    fn disk_boots_check_the_boot_stages() {
        let console = "node host: 4 mounts ok, 0 failed, mounts shared\n\
            nokd started\n\
            boot stage state.done at 0.880 s (disk), recorded by nok-init\n\
            machine id kept\n\
            network configured\n\
            boot stage network.up at 1.950 s (eth0 10.0.2.15/24)\n";
        assert_eq!(missing_of(&[DISK_NOKD], console), None);
        let in_memory = console.replace("(disk)", "(memory: no STATE partition)");
        assert!(missing_of(&[DISK_NOKD], &in_memory).is_some());
        let first = console.replace("kept", "created");
        assert_eq!(missing_of(&[DISK_NOKD_FIRST], &first), None);
        assert!(missing_of(&[DISK_NOKD], &first).is_some());
    }
}

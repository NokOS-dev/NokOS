//! Reading and writing `/sys/fs/cgroup`.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path};

use super::parse::{self, MAX_INPUT};
use super::{CONTROLLERS, CpuStats, MemoryEvents, MemoryStats, PidsStats, Stats};
use crate::config::Resources;

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Creates the parents of `cgroup` below `root` and turns on [`CONTROLLERS`]
/// along that path, so `cgroup` gets the limit files. Enables optional I/O
/// accounting when permitted by all parents, without setting an I/O policy.
/// Controllers already turned on by kubelet are preserved.
///
/// No process may sit in a parent other than the root ("no internal
/// processes"); turning a controller on there fails with `EBUSY`.
pub fn prepare_parents(root: &Path, cgroup: &Path) -> io::Result<()> {
    let relative = cgroup.strip_prefix(root).map_err(|_| {
        invalid(format!(
            "{} is not below {}",
            cgroup.display(),
            root.display()
        ))
    })?;
    let parts: Vec<_> = relative
        .components()
        .map(|c| match c {
            Component::Normal(part) => Ok(part),
            _ => Err(invalid(format!("{} is not a clean path", cgroup.display()))),
        })
        .collect::<Result<_, _>>()?;
    let Some((_, parents)) = parts.split_last() else {
        return Err(invalid("a container cannot use the root cgroup".to_owned()));
    };
    let mut dir = root.to_path_buf();
    let mut io_enabled = enable(&dir, true)?;
    for part in parents {
        dir.push(part);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(with_path(&dir, e)),
        }
        io_enabled = enable(&dir, io_enabled)?;
    }
    Ok(())
}

fn with_path(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

const IO_CONTROLLER: &str = "io";

/// Enables missing controllers and reports whether children can use I/O
/// accounting. Failure of the optional controller never masks a failure of a
/// required controller or makes previously supported container creation fail.
fn enable(dir: &Path, try_io: bool) -> io::Result<bool> {
    let control = dir.join("cgroup.subtree_control");
    let on = fs::read_to_string(&control).map_err(|e| with_path(&control, e))?;
    let io_already_on = on.split_whitespace().any(|name| name == IO_CONTROLLER);
    let try_io = try_io && !io_already_on;
    let missing: Vec<&str> = CONTROLLERS
        .iter()
        .copied()
        .filter(|c| !on.split_whitespace().any(|w| w == *c))
        .collect();
    if missing.is_empty() && !try_io {
        return Ok(io_already_on);
    }

    let available_path = dir.join("cgroup.controllers");
    let available = match fs::read_to_string(&available_path) {
        Ok(available) => available,
        // The original path does not require this read when the required
        // controllers are already enabled.
        Err(_) if missing.is_empty() => return Ok(io_already_on),
        Err(error) => return Err(with_path(&available_path, error)),
    };
    if let Some(absent) = missing
        .iter()
        .find(|c| !available.split_whitespace().any(|w| w == **c))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("controller {absent} is not available in {}", dir.display()),
        ));
    }
    let try_io = try_io
        && available
            .split_whitespace()
            .any(|name| name == IO_CONTROLLER);
    apply_controller_ops(&missing, try_io, |request| write(&control, request))
        .map(|io_added| io_already_on || io_added)
        .map_err(|error| with_path(&control, error))
}

fn apply_controller_ops(
    required: &[&str],
    try_io: bool,
    mut apply: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<bool> {
    let mut request: Vec<String> = required.iter().map(|name| format!("+{name}")).collect();
    if try_io {
        request.push(format!("+{IO_CONTROLLER}"));
        // cgroup.subtree_control applies all operations atomically. If the
        // optional one is rejected, keep the original required operations.
        if apply(&request.join(" ")).is_ok() {
            return Ok(true);
        }
        request.pop();
    }
    if !request.is_empty() {
        apply(&request.join(" "))?;
    }
    Ok(false)
}

/// Writes an existing file in one `write`, without creating it: cgroupfs
/// refuses to create files (`EACCES`), so a missing one must show as
/// `NotFound`.
fn write(path: &Path, value: &str) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(value.as_bytes())
}

/// Writes `files` (from [`super::limit_files`]) into `cgroup`, in order.
///
/// With kernels that lack `memory.swap.max`, 0 is the only accepted value:
/// those kernels cannot offer swap to this cgroup.
pub fn apply(cgroup: &Path, files: &[(String, String)]) -> io::Result<()> {
    for (name, value) in files {
        match write(&cgroup.join(name), value) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if name == "memory.swap.max" && value == "0" {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("{name}: the kernel has no such cgroup file"),
                ));
            }
            Err(e) => return Err(io::Error::new(e.kind(), format!("{name} = {value}: {e}"))),
        }
    }
    Ok(())
}

/// Plans a partial update from the current kernel values, then applies it.
/// Snapshot all targeted files before changing any of them. On a failed
/// write restore earlier writes in reverse order. A memory limit reduction
/// can reclaim memory or kill processes, so it goes last.
pub fn update(cgroup: &Path, resources: &Resources) -> io::Result<()> {
    let mut resources = resources.clone();
    if let Some(cpu) = &mut resources.cpu
        && (cpu.quota.is_some() != cpu.period.is_some())
    {
        let path = cgroup.join("cpu.max");
        let current = fs::read_to_string(&path)?;
        let fields: Vec<_> = current.split_whitespace().collect();
        let [quota, period] = fields.as_slice() else {
            return Err(invalid(format!("invalid cpu.max: {current:?}")));
        };
        if cpu.quota.is_none() {
            cpu.quota = Some(if *quota == "max" {
                -1
            } else {
                quota
                    .parse()
                    .map_err(|_| invalid("invalid cpu.max quota".into()))?
            });
        }
        if cpu.period.is_none() {
            cpu.period = Some(
                period
                    .parse()
                    .map_err(|_| invalid("invalid cpu.max period".into()))?,
            );
        }
    }
    let mut implied_memory_limit = false;
    if let Some(memory) = &mut resources.memory
        && memory.swap.is_some_and(|swap| swap > 0)
        && memory.limit.is_none()
    {
        memory.limit = Some(match value(cgroup, "memory.max")? {
            Some(limit) => {
                i64::try_from(limit).map_err(|_| invalid("memory.max exceeds i64".into()))?
            }
            None => -1,
        });
        implied_memory_limit = true;
    }
    let mut files =
        super::resource_files(Some(&resources), false).map_err(|e| invalid(e.to_string()))?;
    // The current limit is used only for calculating swap.max.
    if implied_memory_limit && !resources.unified.contains_key("memory.max") {
        files.retain(|(name, _)| name != "memory.max");
    }
    apply_update(cgroup, files)
}

fn apply_update(cgroup: &Path, mut files: Vec<(String, String)>) -> io::Result<()> {
    // These are settings whose read value can be written back. Command
    // files (e.g. memory.reclaim, memory.peak) cannot be rolled back.
    for (name, _) in &files {
        if !matches!(
            name.as_str(),
            "cpu.max"
                | "cpu.weight"
                | "cpu.max.burst"
                | "cpuset.cpus"
                | "cpuset.mems"
                | "memory.max"
                | "memory.low"
                | "memory.high"
                | "memory.min"
                | "memory.swap.max"
                | "memory.oom.group"
                | "pids.max"
        ) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{name}: unsupported resource update"),
            ));
        }
    }
    files.sort_by_key(|(name, _)| name == "memory.max");
    let mut changes = Vec::new();
    for (name, value) in files {
        let path = cgroup.join(&name);
        let old = match fs::read_to_string(&path) {
            Ok(old) => old.trim().to_owned(),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && name == "memory.swap.max"
                    && value == "0" =>
            {
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("{name}: the kernel has no such cgroup file"),
                ));
            }
            Err(e) => return Err(with_path(&path, e)),
        };
        if old != value {
            changes.push((path, old, value));
        }
    }
    for (index, (path, _, value)) in changes.iter().enumerate() {
        if let Err(error) = write(path, value) {
            let mut kind = error.kind();
            let mut message = format!("{} = {value}: {error}", path.display());
            for (path, old, _) in changes[..index].iter().rev() {
                // An empty cpuset is represented as a newline, not zero bytes.
                let old = if old.is_empty() { "\n" } else { old };
                if let Err(error) = write(path, old) {
                    kind = io::ErrorKind::Other;
                    use std::fmt::Write as _;
                    let _ = write!(message, "; rollback {}: {error}", path.display());
                }
            }
            return Err(io::Error::new(kind, message));
        }
    }
    Ok(())
}

/// Reads at most [`MAX_INPUT`] + 1 bytes, so the parser sees an overlong file.
fn read(path: &Path) -> io::Result<Vec<u8>> {
    fs::File::open(path)
        .and_then(read_bounded)
        .map_err(|error| with_path(path, error))
}

pub(super) fn read_bounded(file: fs::File) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(MAX_INPUT as u64 + 1).read_to_end(&mut data)?;
    Ok(data)
}

/// `None` if the file does not exist (an option the kernel lacks).
fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => read(path).map(Some),
    }
}

fn bad(path: &Path, e: parse::ParseError) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {e}", path.display()),
    )
}

fn value(cgroup: &Path, name: &str) -> io::Result<Option<u64>> {
    let path = cgroup.join(name);
    parse::value(&read(&path)?).map_err(|e| bad(&path, e))
}

fn number(cgroup: &Path, name: &str) -> io::Result<u64> {
    let path = cgroup.join(name);
    value(cgroup, name)?.ok_or_else(|| {
        bad(
            &path,
            parse::ParseError::Line {
                line: 1,
                reason: "max where a number belongs",
            },
        )
    })
}

fn keyed<T>(cgroup: &Path, name: &str, build: fn(&[(&str, u64)]) -> T) -> io::Result<T> {
    let path = cgroup.join(name);
    let data = read(&path)?;
    let pairs = parse::keyed(&data).map_err(|e| bad(&path, e))?;
    Ok(build(&pairs))
}

fn pressure(cgroup: &Path, name: &str) -> io::Result<Option<parse::Pressure>> {
    let path = cgroup.join(name);
    match read_optional(&path)? {
        None => Ok(None),
        Some(data) => parse::pressure(&data).map(Some).map_err(|e| bad(&path, e)),
    }
}

/// `memory.events` of `cgroup`.
pub fn read_events(cgroup: &Path) -> io::Result<MemoryEvents> {
    keyed(cgroup, "memory.events", MemoryEvents::from_keyed)
}

/// Reads the statistics of `cgroup`.
pub fn read_stats(cgroup: &Path) -> io::Result<Stats> {
    let stat = cgroup.join("memory.stat");
    let stat_data = read(&stat)?;
    let pairs = parse::keyed(&stat_data).map_err(|e| bad(&stat, e))?;
    let get = |key| super::get(&pairs, key);
    let peak_path = cgroup.join("memory.peak");
    let peak = match read_optional(&peak_path)? {
        None => None,
        Some(data) => parse::value(&data).map_err(|e| bad(&peak_path, e))?,
    };
    let memory = MemoryStats {
        current: number(cgroup, "memory.current")?,
        peak,
        limit: value(cgroup, "memory.max")?,
        anon: get("anon"),
        file: get("file"),
        kernel: get("kernel"),
        shmem: get("shmem"),
        inactive_file: get("inactive_file"),
        events: read_events(cgroup)?,
    };
    Ok(Stats {
        memory,
        cpu: keyed(cgroup, "cpu.stat", CpuStats::from_keyed)?,
        pids: PidsStats {
            current: number(cgroup, "pids.current")?,
            limit: value(cgroup, "pids.max")?,
        },
        memory_pressure: pressure(cgroup, "memory.pressure")?,
        cpu_pressure: pressure(cgroup, "cpu.pressure")?,
    })
}

/// Names of the cgroups directly below `parent`, for finding containers
/// nokd no longer knows (WBS 2.11). Empty if `parent` does not exist.
pub fn children(parent: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(with_path(parent, e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| with_path(parent, e))?;
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && let Some(name) = entry.file_name().to_str()
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A directory laid out like a cgroup, removed on drop.
    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("nok-runtime-cgroup-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self::level(&path, "cpuset cpu io memory hugetlb pids rdma misc", "");
            Self(path)
        }

        fn level(dir: &Path, controllers: &str, on: &str) {
            fs::write(dir.join("cgroup.controllers"), controllers).unwrap();
            fs::write(dir.join("cgroup.subtree_control"), on).unwrap();
        }

        fn control(&self, relative: &str) -> String {
            fs::read_to_string(self.0.join(relative).join("cgroup.subtree_control")).unwrap()
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parents_get_the_controllers_they_lack() {
        let tree = Tree::new("parents");
        // kubelet made this level and turned on some controllers itself.
        let pod = tree.0.join("kubepods/pod1");
        fs::create_dir_all(&pod).unwrap();
        Tree::level(
            &tree.0.join("kubepods"),
            "cpuset cpu memory pids",
            "cpu memory pids",
        );
        Tree::level(&pod, "cpuset cpu memory pids", "cpuset cpu memory pids");
        // A fake tree does not fill in these files for new directories.
        fs::create_dir_all(tree.0.join("nok")).unwrap();
        Tree::level(&tree.0.join("nok"), "cpuset cpu memory pids", "");

        prepare_parents(&tree.0, &tree.0.join("nok/ctr")).unwrap();
        assert_eq!(tree.control(""), "+cpuset +cpu +memory +pids +io");
        assert_eq!(tree.control("nok"), "+cpuset +cpu +memory +pids");
        assert!(
            !tree.0.join("nok/ctr").exists(),
            "the cgroup itself is not made"
        );

        Tree::level(&tree.0, "cpuset cpu memory pids", "cpuset cpu memory pids");
        prepare_parents(&tree.0, &pod.join("ctr")).unwrap();
        assert_eq!(tree.control(""), "cpuset cpu memory pids", "left alone");
        assert_eq!(tree.control("kubepods"), "+cpuset");
        assert_eq!(tree.control("kubepods/pod1"), "cpuset cpu memory pids");
    }

    #[test]
    fn optional_io_follows_availability_and_preserves_existing_policy() {
        let tree = Tree::new("optional-io");
        let managed = tree.0.join("nok");
        fs::create_dir(&managed).unwrap();
        Tree::level(
            &tree.0,
            "cpuset cpu io memory pids",
            "cpuset cpu io memory pids",
        );
        Tree::level(
            &managed,
            "cpuset cpu io memory pids",
            "cpuset cpu memory pids",
        );
        let limit = managed.join("io.weight");
        fs::write(&limit, "default 200").unwrap();

        prepare_parents(&tree.0, &managed.join("ctr")).unwrap();
        assert_eq!(tree.control(""), "cpuset cpu io memory pids");
        assert_eq!(tree.control("nok"), "+io");
        assert_eq!(fs::read_to_string(limit).unwrap(), "default 200");

        Tree::level(&tree.0, "cpuset cpu memory pids", "cpuset cpu memory pids");
        Tree::level(&managed, "cpuset cpu memory pids", "cpuset cpu memory pids");
        prepare_parents(&tree.0, &managed.join("ctr")).unwrap();
        assert_eq!(tree.control("nok"), "cpuset cpu memory pids");
    }

    #[test]
    fn io_rejection_retries_only_required_controller_ops() {
        let mut requests = Vec::new();
        let added = apply_controller_ops(&["cpu"], true, |request| {
            requests.push(request.to_owned());
            if request.ends_with("+io") {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert!(!added);
        assert_eq!(requests, ["+cpu +io", "+cpu"]);

        let error = apply_controller_ops(&["cpu"], true, |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn parents_fail_clearly() {
        let tree = Tree::new("fail");
        for bad in ["", "../x", "nok/../x"] {
            assert!(
                prepare_parents(&tree.0, &tree.0.join(bad)).is_err(),
                "{bad:?}"
            );
        }
        assert!(prepare_parents(&tree.0, Path::new("/elsewhere/x")).is_err());
        Tree::level(&tree.0, "cpu memory pids", "");
        let err = prepare_parents(&tree.0, &tree.0.join("ctr")).unwrap_err();
        assert!(err.to_string().contains("cpuset is not available"), "{err}");
    }

    #[test]
    fn limits_are_written_and_missing_swap_is_fine_only_at_zero() {
        let tree = Tree::new("apply");
        let files = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect()
        };
        for name in ["memory.max", "pids.max"] {
            fs::write(tree.0.join(name), "max").unwrap();
        }
        apply(
            &tree.0,
            &files(&[
                ("memory.max", "1024"),
                ("memory.swap.max", "0"),
                ("pids.max", "8"),
            ]),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(tree.0.join("memory.max")).unwrap(),
            "1024"
        );
        assert_eq!(fs::read_to_string(tree.0.join("pids.max")).unwrap(), "8");
        assert!(!tree.0.join("memory.swap.max").exists());
        let err = apply(&tree.0, &files(&[("memory.swap.max", "max")])).unwrap_err();
        assert!(err.to_string().contains("no such cgroup file"), "{err}");
    }

    #[test]
    fn update_preserves_unspecified_limits_and_validates_before_writing() {
        use crate::config::{Cpu, Memory};
        let tree = Tree::new("update");
        for (name, value) in [
            ("cpu.max", "50000 200000"),
            ("cpu.weight", "100"),
            ("memory.max", "67108864"),
            ("memory.oom.group", "0"),
        ] {
            fs::write(tree.0.join(name), value).unwrap();
        }
        let read = |name| fs::read_to_string(tree.0.join(name)).unwrap();
        update(&tree.0, &Resources::default()).unwrap();
        update(
            &tree.0,
            &Resources {
                cpu: Some(Cpu {
                    quota: Some(-1),
                    ..Default::default()
                }),
                memory: Some(Memory {
                    swap: Some(67108864),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(read("cpu.max"), "max 200000");
        assert_eq!(read("memory.max"), "67108864");
        assert_eq!(read("memory.oom.group"), "0");
        update(
            &tree.0,
            &Resources {
                cpu: Some(Cpu {
                    period: Some(100000),
                    ..Default::default()
                }),
                memory: Some(Memory {
                    limit: Some(-1),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(read("cpu.max"), "max 100000");
        assert_eq!(read("memory.max"), "max");
        for (name, value) in [
            ("memory.reclaim", "1"),
            ("pids.max", "10"),
            ("../cpu.max", "1"),
        ] {
            let bad = Resources {
                cpu: Some(Cpu {
                    shares: Some(2048),
                    ..Default::default()
                }),
                unified: [(name.to_owned(), value.to_owned())].into(),
                ..Default::default()
            };
            assert!(update(&tree.0, &bad).is_err(), "{name}");
            assert_eq!(read("cpu.weight"), "100");
        }
    }

    #[test]
    fn statistics_are_read_from_the_files() {
        let tree = Tree::new("stats");
        for (name, text) in [
            ("memory.current", "4096\n"),
            ("memory.peak", "8192\n"),
            ("memory.max", "max\n"),
            (
                "memory.stat",
                "anon 1000\nfile 3000\ninactive_file 2000\nkernel 96\n",
            ),
            (
                "memory.events",
                "low 0\nhigh 0\nmax 4\noom 1\noom_kill 1\noom_group_kill 1\n",
            ),
            ("cpu.stat", "usage_usec 50\nuser_usec 20\nsystem_usec 30\n"),
            ("pids.current", "3\n"),
            ("pids.max", "8\n"),
            (
                "cpu.pressure",
                "some avg10=0.10 avg60=0.00 avg300=0.00 total=12\n",
            ),
        ] {
            fs::write(tree.0.join(name), text).unwrap();
        }
        let stats = read_stats(&tree.0).unwrap();
        assert_eq!(stats.memory.current, 4096);
        assert_eq!(stats.memory.peak, Some(8192));
        assert_eq!(stats.memory.limit, None);
        assert_eq!(stats.memory.working_set(), 2096);
        assert!(stats.memory.events.oom_killed());
        assert_eq!(stats.cpu.usage_usec, 50);
        assert_eq!((stats.pids.current, stats.pids.limit), (3, Some(8)));
        assert_eq!(stats.memory_pressure, None);
        assert_eq!(stats.cpu_pressure.map(|p| p.some.avg10), Some(10));

        fs::write(tree.0.join("pids.current"), "max\n").unwrap();
        assert!(read_stats(&tree.0).is_err());
        fs::remove_file(tree.0.join("pids.current")).unwrap();
        assert!(read_stats(&tree.0).is_err(), "a required file is missing");
    }

    #[test]
    fn children_lists_directories_only() {
        let tree = Tree::new("children");
        for dir in ["b", "a"] {
            fs::create_dir(tree.0.join(dir)).unwrap();
        }
        assert_eq!(children(&tree.0).unwrap(), ["a", "b"]);
        assert_eq!(
            children(&tree.0.join("none")).unwrap(),
            Vec::<String>::new()
        );
    }
}

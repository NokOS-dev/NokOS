//! Reading and writing `/sys/fs/cgroup`.

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path};

use super::CONTROLLERS;

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Creates the parents of `cgroup` below `root` and turns on [`CONTROLLERS`]
/// in `root` and in each of them, so `cgroup` gets the limit files. Leaves
/// controllers that are already on alone (kubelet manages its own levels).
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
    enable(&dir)?;
    for part in parents {
        dir.push(part);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(with_path(&dir, e)),
        }
        enable(&dir)?;
    }
    Ok(())
}

fn with_path(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// Turns on the [`CONTROLLERS`] that are not on yet for `dir`'s children.
fn enable(dir: &Path) -> io::Result<()> {
    let control = dir.join("cgroup.subtree_control");
    let on = fs::read_to_string(&control).map_err(|e| with_path(&control, e))?;
    let missing: Vec<&str> = CONTROLLERS
        .iter()
        .copied()
        .filter(|c| !on.split_whitespace().any(|w| w == *c))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let available_path = dir.join("cgroup.controllers");
    let available =
        fs::read_to_string(&available_path).map_err(|e| with_path(&available_path, e))?;
    if let Some(absent) = missing
        .iter()
        .find(|c| !available.split_whitespace().any(|w| w == **c))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("controller {absent} is not available in {}", dir.display()),
        ));
    }
    let request: Vec<String> = missing.iter().map(|c| format!("+{c}")).collect();
    write(&control, &request.join(" ")).map_err(|e| with_path(&control, e))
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
/// The kernel has no swap (#68 decision 6), so `memory.swap.max` does not
/// exist: a `0` there is what the container gets anyway and is skipped; any
/// other value is an error.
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
        assert_eq!(tree.control(""), "+cpuset +cpu +memory +pids");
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
}

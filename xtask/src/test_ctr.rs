//! The `ctr` boot of `cargo xtask test vm` (WBS 2.13): debug containers
//! through the management API, with nokctl from outside the VM and the image
//! of [`test_registry`]. Container logs come with WBS 2.12.

use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};

use crate::test_net::Outside;
use crate::test_registry::{REGISTRY, REPOSITORY, TAG};

/// For a container to end.
const PATIENCE: Duration = Duration::from_secs(60);

impl Outside<'_> {
    /// pull → run → ps → stop → rm, as admin; readers and operators change
    /// nothing. The VM keeps running.
    pub fn containers(&self) -> Result<()> {
        self.wait_for_version()?;
        let image = format!("{REGISTRY}/{REPOSITORY}:{TAG}");
        let image = image.as_str();
        self.expect_exit("reader", &["pull", image], 4)?;
        self.expect_exit("operator", &["run", image], 4)?;
        self.expect_log("nokd", "refused")?;

        let pulled = self.expect_exit("admin", &["pull", image], 0)?;
        ensure!(pulled.contains("pulled sha256:"), "pull printed {pulled:?}");
        // Its Cmd sleeps for a minute and ignores SIGTERM (PID 1).
        let id = self.expect_exit("admin", &["run", "--name", "sleeper", image], 0)?;
        ensure!(id.trim() == "sleeper", "run printed {id:?}");
        let exit7 = ["/bin/check", "payload", "exit7"];
        let limited = ["--memory", "64m", "--cpus", "0.5", "--pids", "64"];
        let args = [&["run", "--name", "seven"][..], &limited, &[image], &exit7].concat();
        self.expect_exit("admin", &args, 0)?;
        self.wait_for_status("seven", "exited (7)")?;
        let args = [
            &["run", "--name", "hostnet", "--network", "host", image][..],
            &exit7,
        ]
        .concat();
        self.expect_exit("admin", &args, 0)?;
        self.wait_for_status("hostnet", "exited (7)")?;
        self.wait_for_status("sleeper", "running")?;
        self.expect_exit("admin", &["run", "--name", "seven", image], 1)?;

        // Still running: refused.
        self.expect_exit("admin", &["rm", "sleeper"], 1)?;
        let stopped = self.expect_exit("admin", &["stop", "--timeout", "2", "sleeper"], 0)?;
        ensure!(
            stopped.contains("exited (signal 9)"),
            "stop printed {stopped:?}"
        );
        for id in ["sleeper", "seven", "hostnet"] {
            self.expect_exit("reader", &["rm", id], 4)?;
            self.expect_exit("admin", &["rm", id], 0)?;
        }
        let ps = self.expect_exit("reader", &["ps"], 0)?;
        ensure!(ps.lines().count() == 1, "containers left:\n{ps}");
        println!("containers: pull, run, ps, stop and rm passed");
        Ok(())
    }

    /// Waits until `ps` shows `status` for container `id`.
    fn wait_for_status(&self, id: &str, status: &str) -> Result<()> {
        let start = Instant::now();
        loop {
            let ps = self.expect_exit("reader", &["ps"], 0)?;
            let line = ps.lines().find(|l| l.split_whitespace().next() == Some(id));
            if line.is_some_and(|l| l.contains(status)) {
                return Ok(());
            }
            if start.elapsed() > PATIENCE {
                bail!("{id} is not {status}:\n{ps}");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

//! The `apps` boot of `cargo xtask test vm` (WBS 2.14, #87): public images
//! of [`test_images`] through nokctl from outside, their limits, and nokd
//! killed while they run. It checks three of the four completion criteria of
//! Phase 2: representative images run, containers and logs outlive a killed
//! nokd, memory and CPU limits hold.
//!
//! The servers use the host network; a client of the same image, in a
//! container of its own, asks them (the management API has no exec).

use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};

use crate::test_images::{self, Pinned};
use crate::test_net::Outside;
use crate::test_registry::REGISTRY;

/// For a server to answer: the first start of postgres runs initdb.
const READY: Duration = Duration::from_secs(180);
/// For a container to end.
const PATIENCE: Duration = Duration::from_secs(120);
/// Lines `counter` prints while nokd is killed.
const LINES: usize = 3000;
/// The memory limit of `hog`.
const MEMORY: &str = "33554432";

fn image(pinned: &Pinned) -> String {
    format!("{REGISTRY}/{}@{}", pinned.repository, pinned.index)
}

impl Outside<'_> {
    /// pull → run the three servers → ask them → limits → kill nokd → ask
    /// again → stop and rm. The VM keeps running.
    pub fn apps(&self) -> Result<()> {
        self.wait_for_version()?;
        let [nginx, redis, postgres] = test_images::IMAGES.map(image);
        for image in [&nginx, &redis, &postgres] {
            let pulled = self.expect_exit("admin", &["pull", image], 0)?;
            ensure!(pulled.contains("pulled sha256:"), "pull printed {pulled:?}");
        }
        let host = ["--network", "host"];
        let trust = ["-e", "POSTGRES_HOST_AUTH_METHOD=trust"];
        self.expect_exit(
            "admin",
            &[&["run", "--name", "web"][..], &host, &[&nginx]].concat(),
            0,
        )?;
        let args = [&["run", "--name", "cache"][..], &host, &[&redis]].concat();
        self.expect_exit("admin", &args, 0)?;
        let args = [&["run", "--name", "db"][..], &host, &trust, &[&postgres]].concat();
        self.expect_exit("admin", &args, 0)?;
        for id in ["web", "cache", "db"] {
            self.wait_for_status(id, "running")?;
        }

        let http = ["sh", "-c", "wget -S -O /dev/null http://127.0.0.1/ 2>&1"];
        self.ask("http", &nginx, &http, &["HTTP/1.1 200 OK"])?;
        let set = "redis-cli -h 127.0.0.1 PING && redis-cli -h 127.0.0.1 SET nokos phase2 \
                   && redis-cli -h 127.0.0.1 GET nokos";
        self.ask(
            "redis",
            &redis,
            &["sh", "-c", set],
            &["PONG", "OK", "phase2"],
        )?;
        let select = [
            "psql",
            "-h",
            "127.0.0.1",
            "-U",
            "postgres",
            "-tAc",
            "SELECT 1",
        ];
        self.ask("psql", &postgres, &select, &["1"])?;
        let pids = self.server_pids()?;

        self.limits(&nginx)?;
        self.kill_nokd(&nginx)?;

        // Still the same processes, still answering, still holding data.
        ensure!(
            self.server_pids()? == pids,
            "the servers were started again"
        );
        self.ask("http-after", &nginx, &http, &["HTTP/1.1 200 OK"])?;
        let get = ["redis-cli", "-h", "127.0.0.1", "GET", "nokos"];
        self.ask("redis-after", &redis, &get, &["phase2"])?;
        self.ask("psql-after", &postgres, &select, &["1"])?;
        self.counted()?;

        for id in ["web", "cache", "db"] {
            let stopped = self.expect_exit("admin", &["stop", "--timeout", "10", id], 0)?;
            ensure!(stopped.contains("exited"), "stop printed {stopped:?}");
        }
        for id in ["web", "cache", "db", "counter"] {
            self.expect_exit("admin", &["rm", id], 0)?;
        }
        // nokd can die before starting the trigger container. If it was
        // adopted, stop it before removing it, even if it never ran.
        let ps = self.expect_exit("reader", &["ps"], 0)?;
        if ps
            .lines()
            .any(|line| line.split_whitespace().next() == Some("kill-nokd"))
        {
            self.expect_exit("admin", &["stop", "--timeout", "1", "kill-nokd"], 0)?;
            self.expect_exit("admin", &["rm", "kill-nokd"], 0)?;
        }
        let ps = self.expect_exit("reader", &["ps"], 0)?;
        ensure!(ps.lines().count() == 1, "containers left:\n{ps}");
        println!(
            "apps: nginx, redis and postgres ran, limits held, nokd was killed and the rest stayed"
        );
        Ok(())
    }

    /// Runs `command` in `image` on the host network until it ends with code
    /// 0 and prints every line of `expected`; removes its containers.
    fn ask(&self, id: &str, image: &str, command: &[&str], expected: &[&str]) -> Result<()> {
        let start = Instant::now();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let name = format!("{id}-{attempt}");
            let args = [
                &["run", "--name", &name, "--network", "host", image][..],
                command,
            ]
            .concat();
            self.expect_exit("admin", &args, 0)?;
            let status = self.wait_for_exit(&name)?;
            let logs = self.expect_exit("reader", &["logs", &name, "--tail", "100"], 0)?;
            self.expect_exit("admin", &["rm", &name], 0)?;
            let lines: Vec<&str> = logs.lines().map(str::trim).collect();
            if status == "exited (0)" && expected.iter().all(|e| lines.contains(e)) {
                println!("apps: {id} answered ({attempt} tries)");
                return Ok(());
            }
            if start.elapsed() > READY {
                bail!("{id}: {status}, expected {expected:?}:\n{logs}");
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// Memory: over the limit, the kernel kills the container. CPU: a busy
    /// loop is held back to the quota.
    fn limits(&self, image: &str) -> Result<()> {
        let grow = "cat /sys/fs/cgroup/memory.max; x=0123456789; while :; do x=$x$x; done";
        let args = [
            "run", "--name", "hog", "--memory", "32m", image, "sh", "-c", grow,
        ];
        self.expect_exit("admin", &args, 0)?;
        let status = self.wait_for_exit("hog")?;
        ensure!(
            status == "exited (signal 9, out of memory)",
            "hog: {status}"
        );
        let logs = self.expect_exit("reader", &["logs", "hog"], 0)?;
        ensure!(logs.lines().any(|l| l == MEMORY), "hog printed {logs:?}");

        let spin = "cat /sys/fs/cgroup/cpu.max; timeout 3 sh -c 'while :; do :; done'; \
                    cat /sys/fs/cgroup/cpu.stat";
        let args = [
            "run", "--name", "spin", "--cpus", "0.2", image, "sh", "-c", spin,
        ];
        self.expect_exit("admin", &args, 0)?;
        let status = self.wait_for_exit("spin")?;
        let logs = self.expect_exit("reader", &["logs", "spin"], 0)?;
        ensure!(status == "exited (0)", "spin: {status}:\n{logs}");
        ensure!(
            logs.lines().any(|l| l == "20000 100000"),
            "spin printed {logs:?}"
        );
        let throttled = logs
            .lines()
            .find_map(|l| l.strip_prefix("nr_throttled "))
            .and_then(|n| n.parse::<u64>().ok());
        ensure!(throttled.is_some_and(|n| n > 0), "not held back:\n{logs}");
        for id in ["hog", "spin"] {
            self.expect_exit("admin", &["rm", id], 0)?;
        }
        println!("apps: memory limit killed hog, CPU limit held spin back");
        Ok(())
    }

    /// Starts `counter`, then asks for nokd to be killed (a container named
    /// `kill-nokd`, which the test's helper in the VM waits for) and waits
    /// until nok-init has started it again.
    fn kill_nokd(&self, image: &str) -> Result<()> {
        let count = format!(
            "i=0; while [ $i -lt {LINES} ]; do echo \"line $i\"; i=$((i+1)); \
             [ $((i % 100)) -eq 0 ] && sleep 0.5; done"
        );
        let args = ["run", "--name", "counter", image, "sh", "-c", &count];
        self.expect_exit("admin", &args, 0)?;
        self.wait_for_status("counter", "running")?;
        // nokd may die before it answers.
        let _ = self.nokctl("admin", &["run", "--name", "kill-nokd", image, "true"]);
        self.wait_for_log("nok-init", "nokd was killed by signal 9")?;
        self.wait_for_version()?;
        for id in ["web", "cache", "db"] {
            self.wait_for_status(id, "running")?;
        }
        println!("apps: nokd was killed and started again");
        Ok(())
    }

    /// Every line of `counter`, in order: none was lost while nokd was down.
    fn counted(&self) -> Result<()> {
        let status = self.wait_for_exit("counter")?;
        ensure!(status == "exited (0)", "counter: {status}");
        let tail = (LINES + 10).to_string();
        let logs = self.expect_exit("reader", &["logs", "counter", "--tail", &tail], 0)?;
        let got: Vec<&str> = logs.lines().collect();
        let want: Vec<String> = (0..LINES).map(|i| format!("line {i}")).collect();
        if got != want {
            let first = got.iter().zip(&want).position(|(g, w)| g != w);
            bail!(
                "counter: {} lines, first difference at {first:?}",
                got.len()
            );
        }
        println!("apps: counter kept all {LINES} lines");
        Ok(())
    }

    /// The PIDs of the three servers, from `ps`.
    fn server_pids(&self) -> Result<Vec<String>> {
        let ps = self.expect_exit("reader", &["ps"], 0)?;
        ["web", "cache", "db"]
            .iter()
            .map(|id| {
                let words: Option<Vec<&str>> = ps
                    .lines()
                    .map(|l| l.split_whitespace().collect::<Vec<_>>())
                    .find(|w| w.first() == Some(id));
                match words.as_deref() {
                    Some([_, _, "running", pid, ..]) => Ok((*pid).to_owned()),
                    _ => bail!("{id} is not running:\n{ps}"),
                }
            })
            .collect()
    }

    /// Waits until container `id` has ended; returns its status, such as
    /// `exited (0)`.
    fn wait_for_exit(&self, id: &str) -> Result<String> {
        let start = Instant::now();
        loop {
            let ps = self.expect_exit("reader", &["ps"], 0)?;
            let line = ps.lines().find(|l| l.split_whitespace().next() == Some(id));
            if let Some(at) = line.and_then(|l| l.find("exited (")) {
                let rest = &line.unwrap_or_default()[at..];
                let end = rest.find(')').map_or(rest.len(), |e| e + 1);
                return Ok(rest[..end].to_owned());
            }
            if start.elapsed() > PATIENCE {
                bail!("{id} has not ended:\n{ps}");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_are_asked_for_by_digest_from_the_test_registry() {
        let nginx = image(&test_images::NGINX);
        assert!(
            nginx.starts_with("test.local/library/nginx@sha256:"),
            "{nginx}"
        );
        assert!(!nginx.contains("docker.io"), "never the public registry");
    }
}

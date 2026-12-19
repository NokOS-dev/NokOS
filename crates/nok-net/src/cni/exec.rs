//! Running one CNI plugin: find it, give it its stdin and environment, and
//! read what it prints, within a time limit.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::result::{PluginError, parse_error};

/// The most a plugin may print on stdout or stderr.
const OUTPUT_LIMIT: u64 = 1 << 20;
/// Plugins that run other programs (iptables in older images) find them here.
const PATH: &str = "/usr/bin:/usr/sbin";

/// Where plugins are and how long one may run.
#[derive(Debug, Clone)]
pub struct Exec {
    /// Searched in order (ADR-020: `/opt/cni/bin`, then `/usr/libexec/cni`).
    pub dirs: Vec<PathBuf>,
    pub timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("plugin {0} not found")]
    NotFound(String),
    #[error("cannot run plugin {0}: {1}")]
    Spawn(String, io::Error),
    #[error("plugin {0} did not finish in {1} s and was killed")]
    Timeout(String, u64),
    #[error("plugin {0} printed more than {OUTPUT_LIMIT} bytes")]
    TooLarge(String),
    #[error("plugin {0}: {1}")]
    Plugin(String, PluginError),
    #[error("plugin {kind} failed ({status}): {stderr}")]
    Failed {
        kind: String,
        status: ExitStatus,
        stderr: String,
    },
}

impl Exec {
    /// `CNI_PATH`: the folders joined by `:`.
    pub fn cni_path(&self) -> String {
        self.dirs
            .iter()
            .map(|d| d.to_string_lossy())
            .collect::<Vec<_>>()
            .join(":")
    }

    /// The first file named `kind` in the folders.
    pub fn find(&self, kind: &str) -> Option<PathBuf> {
        self.dirs.iter().map(|d| d.join(kind)).find(|p| p.is_file())
    }

    /// Runs plugin `kind` and returns its stdout. A plugin that fails and
    /// prints a CNI error gives [`ExecError::Plugin`].
    pub async fn run(
        &self,
        kind: &str,
        env: &[(String, String)],
        stdin: &[u8],
    ) -> Result<Vec<u8>, ExecError> {
        let path = self
            .find(kind)
            .ok_or_else(|| ExecError::NotFound(kind.to_owned()))?;
        let (status, stdout, stderr) = self.spawn(kind, &path, env, stdin).await?;
        let too_large = |out: &[u8]| out.len() as u64 > OUTPUT_LIMIT;
        if too_large(&stdout) || too_large(&stderr) {
            return Err(ExecError::TooLarge(kind.to_owned()));
        }
        let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
        if !stderr.is_empty() {
            tracing::debug!(plugin = kind, "{stderr}");
        }
        if status.success() {
            return Ok(stdout);
        }
        Err(match parse_error(&stdout) {
            Some(error) => ExecError::Plugin(kind.to_owned(), error),
            None => ExecError::Failed {
                kind: kind.to_owned(),
                status,
                stderr,
            },
        })
    }

    async fn spawn(
        &self,
        kind: &str,
        path: &Path,
        env: &[(String, String)],
        stdin: &[u8],
    ) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), ExecError> {
        let mut child = tokio::process::Command::new(path)
            .env_clear()
            .env("PATH", PATH)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ExecError::Spawn(kind.to_owned(), e))?;
        let input = child.stdin.take();
        let out = child.stdout.take();
        let err = child.stderr.take();
        let work = async {
            let write = async {
                if let Some(mut input) = input {
                    // A plugin may exit without reading; that is its answer.
                    let _ = input.write_all(stdin).await;
                }
            };
            let (_, stdout, stderr, status) =
                tokio::join!(write, read(out), read(err), child.wait());
            (status, stdout, stderr)
        };
        match tokio::time::timeout(self.timeout, work).await {
            Ok((Ok(status), stdout, stderr)) => Ok((status, stdout, stderr)),
            Ok((Err(e), _, _)) => Err(ExecError::Spawn(kind.to_owned(), e)),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                Err(ExecError::Timeout(kind.to_owned(), self.timeout.as_secs()))
            }
        }
    }
}

/// Reads up to one byte past the limit, so that too much shows.
async fn read(pipe: Option<impl AsyncRead + Unpin>) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(pipe) = pipe {
        let _ = pipe.take(OUTPUT_LIMIT + 1).read_to_end(&mut out).await;
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A folder with shell scripts as plugins.
    fn plugins(tag: &str, scripts: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nok-cni-exec-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (name, body) in scripts {
            let path = dir.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    fn exec(dirs: Vec<PathBuf>) -> Exec {
        Exec {
            dirs,
            timeout: Duration::from_secs(5),
        }
    }

    fn env() -> Vec<(String, String)> {
        vec![("CNI_COMMAND".into(), "ADD".into())]
    }

    #[tokio::test]
    async fn gives_stdin_and_environment_and_reads_stdout() {
        let dir = plugins("echo", &[("echo", r#"printf '%s:' "$CNI_COMMAND"; cat"#)]);
        let out = exec(vec![dir]).run("echo", &env(), b"{}").await.unwrap();
        assert_eq!(out, b"ADD:{}");
    }

    #[tokio::test]
    async fn earlier_folders_win() {
        let first = plugins("first", &[("p", "echo first")]);
        let second = plugins("second", &[("p", "echo second"), ("q", "echo q")]);
        let exec = exec(vec![first, second]);
        assert_eq!(exec.run("p", &env(), b"").await.unwrap(), b"first\n");
        assert_eq!(exec.run("q", &env(), b"").await.unwrap(), b"q\n");
        assert!(matches!(
            exec.run("missing", &env(), b"").await,
            Err(ExecError::NotFound(_))
        ));
        assert!(exec.cni_path().contains(':'));
    }

    #[tokio::test]
    async fn failures_carry_the_plugin_error_or_stderr() {
        let dir = plugins(
            "fail",
            &[
                ("cni", r#"echo '{"code":7,"msg":"bad config"}'; exit 1"#),
                ("crash", "echo boom >&2; exit 2"),
            ],
        );
        let exec = exec(vec![dir]);
        match exec.run("cni", &env(), b"").await {
            Err(ExecError::Plugin(_, e)) => assert_eq!(e.code, 7),
            other => panic!("{other:?}"),
        }
        match exec.run("crash", &env(), b"").await {
            Err(ExecError::Failed { stderr, .. }) => assert_eq!(stderr, "boom"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn slow_plugins_are_killed() {
        let dir = plugins("slow", &[("slow", "sleep 30")]);
        let exec = Exec {
            dirs: vec![dir],
            timeout: Duration::from_millis(200),
        };
        let started = std::time::Instant::now();
        assert!(matches!(
            exec.run("slow", &env(), b"").await,
            Err(ExecError::Timeout(..))
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn too_much_output_is_refused() {
        let dir = plugins("big", &[("big", "head -c 1100000 /dev/zero")]);
        assert!(matches!(
            exec(vec![dir]).run("big", &env(), b"").await,
            Err(ExecError::TooLarge(_))
        ));
    }
}

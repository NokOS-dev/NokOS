//! Candidate A: youki's libcontainer as a library, inside nokd.
//!
//! libcontainer is built without libseccomp (a C library, not for musl), so
//! seccomp comes from seccompiler in a custom executor, right before exec.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use libcontainer::container::Container;
use libcontainer::container::builder::ContainerBuilder;
use libcontainer::oci_spec::runtime::{
    Capability, LinuxBuilder, LinuxCapabilitiesBuilder, LinuxCpuBuilder, LinuxMemoryBuilder,
    LinuxNamespaceBuilder, LinuxNamespaceType, LinuxPidsBuilder, LinuxResourcesBuilder,
    ProcessBuilder, RootBuilder, Spec,
};
use libcontainer::syscall::syscall::SyscallType;
use libcontainer::workload::{Executor, ExecutorError, ExecutorValidationError};
use rustix::process::Pid;

use super::{CGROUP, PAYLOAD, ROOT, ROOTFS, Request};

pub const NAME: &str = "A (libcontainer 0.8.0)";

#[derive(Debug)]
pub struct Created {
    container: Container,
    bundle: PathBuf,
}

/// Docker's default capabilities, as names.
const CAPS: &[Capability] = &[
    Capability::Chown,
    Capability::DacOverride,
    Capability::Fsetid,
    Capability::Fowner,
    Capability::Mknod,
    Capability::NetRaw,
    Capability::Setgid,
    Capability::Setuid,
    Capability::Setfcap,
    Capability::Setpcap,
    Capability::NetBindService,
    Capability::SysChroot,
    Capability::Kill,
    Capability::AuditWrite,
];

/// Seccomp from seccompiler, then libcontainer's own exec.
#[derive(Clone)]
struct SeccompExecutor;

impl Executor for SeccompExecutor {
    fn exec(&self, spec: &Spec) -> Result<(), ExecutorError> {
        let filter = super::seccomp_filter().map_err(|e| ExecutorError::Other(e.to_string()))?;
        seccompiler::apply_filter(&filter).map_err(|e| ExecutorError::Other(e.to_string()))?;
        libcontainer::workload::default::get_executor().exec(spec)
    }

    fn validate(&self, spec: &Spec) -> Result<(), ExecutorValidationError> {
        libcontainer::workload::default::get_executor().validate(spec)
    }
}

fn spec(request: &Request) -> Result<Spec> {
    let mut spec = Spec::default();
    let caps: std::collections::HashSet<Capability> = CAPS.iter().copied().collect();
    let process = ProcessBuilder::default()
        .args(vec![
            PAYLOAD.to_owned(),
            "proto-payload".to_owned(),
            request.mode.to_owned(),
        ])
        .env(vec!["PATH=/".to_owned()])
        .cwd("/")
        .no_new_privileges(true)
        .capabilities(
            LinuxCapabilitiesBuilder::default()
                .bounding(caps.clone())
                .effective(caps.clone())
                .permitted(caps.clone())
                .inheritable(caps)
                .build()?,
        )
        .build()?;
    spec.set_process(Some(process));
    spec.set_root(Some(
        RootBuilder::default().path(ROOTFS).readonly(true).build()?,
    ));
    spec.set_hostname(Some(request.id.clone()));
    let namespaces = [
        LinuxNamespaceType::Pid,
        LinuxNamespaceType::Network,
        LinuxNamespaceType::Ipc,
        LinuxNamespaceType::Uts,
        LinuxNamespaceType::Mount,
        LinuxNamespaceType::Cgroup,
    ]
    .into_iter()
    .map(|typ| LinuxNamespaceBuilder::default().typ(typ).build())
    .collect::<Result<Vec<_>, _>>()?;
    let resources = LinuxResourcesBuilder::default()
        .memory(
            LinuxMemoryBuilder::default()
                .limit(request.memory_max)
                .swap(request.memory_max)
                .build()?,
        )
        .pids(
            LinuxPidsBuilder::default()
                .limit(request.pids_max)
                .build()?,
        )
        .cpu(
            LinuxCpuBuilder::default()
                .quota(request.cpu_quota)
                .period(100_000u64)
                .build()?,
        )
        .build()?;
    let default_linux = spec.linux().clone().unwrap_or_default();
    let linux = LinuxBuilder::default()
        .namespaces(namespaces)
        .resources(resources)
        .cgroups_path(PathBuf::from(format!(
            "{}/{}",
            CGROUP.trim_start_matches("/sys/fs/cgroup"),
            request.id
        )))
        .masked_paths(vec!["/proc/kmsg".to_owned()])
        .readonly_paths(vec!["/proc/sys".to_owned()])
        .devices(default_linux.devices().clone().unwrap_or_default())
        .build()?;
    spec.set_linux(Some(linux));
    Ok(spec)
}

pub fn create(request: Request) -> Result<Created> {
    let bundle = PathBuf::from(format!("{ROOT}/a/{}", request.id));
    fs::create_dir_all(&bundle)?;
    spec(&request)?
        .save(bundle.join("config.json"))
        .context("config.json")?;
    let (container, _console) = ContainerBuilder::new(request.id.clone(), SyscallType::Linux)
        .with_root_path(format!("{ROOT}/a-state"))?
        .with_executor(SeccompExecutor)
        .with_stdin(fs::File::open("/dev/null")?)
        .with_stdout(request.stdout)
        .with_stderr(request.stderr)
        .as_init(&bundle)
        .with_systemd(false)
        .with_detach(true)
        .build()
        .context("libcontainer create")?;
    Ok(Created { container, bundle })
}

pub fn start(created: &mut Created) -> Result<Pid> {
    created.container.start().context("libcontainer start")?;
    let pid = created
        .container
        .pid()
        .context("no pid after start")?
        .as_raw();
    Pid::from_raw(pid).context("pid 0")
}

pub fn remove(mut created: Created) {
    if let Err(e) = created.container.delete(true) {
        tracing::info!("proto: delete failed: {e}");
    }
    let _ = fs::remove_dir_all(&created.bundle);
}

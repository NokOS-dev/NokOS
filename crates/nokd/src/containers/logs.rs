//! Where the output of a debug container goes, and where `ContainerLogs`
//! reads it (issue #82 §4).
//!
//! WBS 2.12 writes container output in the CRI log format under
//! `/var/log/pods`. Until it is merged, output goes to `/dev/null`: a pipe
//! that nobody reads would stop the container once it is full, and the
//! service answers `ContainerLogs` with UNIMPLEMENTED. Joining 2.12 changes
//! only this file and that answer.

/// Standard input, output and error of container `id`.
pub fn stdio(_id: &str) -> nok_runtime::Stdio {
    nok_runtime::Stdio::default()
}

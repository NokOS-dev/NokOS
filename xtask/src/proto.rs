//! `cargo xtask proto`: generate the gRPC code from the proto files.
//!
//! Two crates have committed generated code: the management API (`nok-api`)
//! and the CRI server (`nok-cri`).
//!
//! The CRI `api.proto` is a copy of cri-api with one change: `debug_redact` is
//! dropped from `AuthConfig`, because the builder's protoc (Debian) predates
//! that option (protobuf 22+). It only hides values in protobuf's text output
//! and does not change the wire format. See `crates/nok-cri/proto/README.md`.

use std::fs;

use anyhow::{Context, Result, bail};

use crate::util;

/// One proto file and the code generated from it.
struct Target {
    /// Crate directory under the workspace root.
    krate: &'static str,
    /// Proto file under the crate's `proto/`.
    proto: &'static str,
    /// File name the generator writes, after the proto package.
    output: &'static str,
    /// The CRI server answers `Unimplemented` for every RPC it does not
    /// implement, and needs no client.
    server_only: bool,
    messages_only: bool,
}

const TARGETS: &[Target] = &[
    Target {
        krate: "crates/nok-api",
        proto: "nok/management/v1/management.proto",
        output: "nok.management.v1.rs",
        server_only: false,
        messages_only: false,
    },
    Target {
        krate: "crates/nok-cri",
        proto: "runtime/v1/api.proto",
        output: "runtime.v1.rs",
        server_only: true,
        messages_only: false,
    },
    Target {
        krate: "crates/nok-cri",
        proto: "nri/api.proto",
        output: "nri.pkg.api.v1alpha1.rs",
        server_only: false,
        messages_only: true,
    },
];

/// Writes the generated code, or with `check` only compares it. Needs protoc,
/// which is in the builder image.
pub fn run(check: bool) -> Result<()> {
    if !util::which("protoc") && std::env::var_os("PROTOC").is_none() {
        bail!("protoc not found. Run: cargo xtask builder run cargo xtask proto");
    }
    for target in TARGETS {
        generate(target, check)?;
    }
    if check {
        println!("generated code is up to date");
    }
    Ok(())
}

fn generate(target: &Target, check: bool) -> Result<()> {
    let krate = util::workspace_root().join(target.krate);
    let protos = krate.join("proto");
    let work = util::target_dir()
        .join("xtask")
        .join("proto-out")
        .join(target.output);
    fs::create_dir_all(&work)?;
    let mut builder = tonic_prost_build::configure()
        .build_transport(false)
        .emit_rerun_if_changed(false)
        .out_dir(&work);
    if target.messages_only {
        builder = builder.build_client(false).build_server(false);
    } else if target.server_only {
        builder = builder.build_client(false).generate_default_stubs(true);
    }
    builder.compile_protos(&[protos.join(target.proto)], &[protos])?;

    let new = fs::read_to_string(work.join(target.output))?;
    let generated = krate.join("src/generated");
    let committed = generated.join(target.output);
    if !check {
        fs::create_dir_all(&generated)?;
        fs::write(&committed, new)?;
        println!("{}", committed.display());
        return Ok(());
    }
    let old =
        fs::read_to_string(&committed).with_context(|| format!("read {}", committed.display()))?;
    if old != new {
        bail!(
            "{} is out of date. Run: cargo xtask proto",
            committed.display()
        );
    }
    Ok(())
}

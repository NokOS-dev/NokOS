//! `cargo xtask proto`: generate the management API code from its proto file.

use std::fs;

use anyhow::{Context, Result, bail};

use crate::util;

const PROTO: &str = "nok/management/v1/management.proto";
const OUTPUT: &str = "nok.management.v1.rs";

/// Writes the generated code, or with `check` only compares it. Needs protoc,
/// which is in the builder image.
pub fn run(check: bool) -> Result<()> {
    if !util::which("protoc") && std::env::var_os("PROTOC").is_none() {
        bail!("protoc not found. Run: cargo xtask builder run cargo xtask proto");
    }
    let api = util::workspace_root().join("crates/nok-api");
    let protos = api.join("proto");
    let work = util::target_dir().join("xtask").join("proto");
    fs::create_dir_all(&work)?;
    tonic_prost_build::configure()
        .build_transport(false)
        .emit_rerun_if_changed(false)
        .out_dir(&work)
        .compile_protos(&[protos.join(PROTO)], &[protos])?;

    let new = fs::read_to_string(work.join(OUTPUT))?;
    let generated = api.join("src/generated");
    let committed = generated.join(OUTPUT);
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
    println!("generated code is up to date");
    Ok(())
}

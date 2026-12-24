use std::env;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-env-changed=NOK_NRI_SOURCE");
    let source = PathBuf::from(env::var("NOK_NRI_SOURCE")?);
    let schema = source.join("vendor/github.com/containerd/nri/pkg/api");
    let proto = schema.join("api.proto");
    println!("cargo:rerun-if-changed={}", proto.display());
    prost_build::compile_protos(&[proto], &[schema])?;
    Ok(())
}

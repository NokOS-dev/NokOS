//! Writes the starting corpus of every fuzz target to `<dir>/<target>/`:
//! test fixtures and small valid inputs, so fuzzing starts deep in the
//! parsers. `cargo xtask fuzz` runs it before fuzzing.

use std::path::Path;
use std::{env, fs, io};

const SHA256: &str = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn reference() -> Vec<Vec<u8>> {
    let mut seeds: Vec<String> = [
        "nginx",
        "nginx:1.27",
        "library/nginx",
        "bitnami/redis:7",
        "index.docker.io/nginx",
        "ghcr.io/org/app:v1",
        "localhost:5000/a/b:t",
        "registry.k8s.io/pause:3.10",
        "my-org/my_app__x.y",
        SHA256,
    ]
    .map(String::from)
    .to_vec();
    seeds.push(format!("nginx@{SHA256}"));
    seeds.push(format!("ghcr.io/a/b:v1@{SHA256}"));
    seeds.into_iter().map(String::into_bytes).collect()
}

fn write(dir: &Path, target: &str, seeds: Vec<Vec<u8>>) -> io::Result<()> {
    let dir = dir.join(target);
    fs::create_dir_all(&dir)?;
    for (i, seed) in seeds.iter().enumerate() {
        fs::write(dir.join(format!("seed-{i:03}")), seed)?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let Some(dir) = env::args_os().nth(1) else {
        eprintln!("usage: seeds <dir>");
        std::process::exit(2);
    };
    let dir = Path::new(&dir);
    write(dir, "reference", reference())?;
    Ok(())
}

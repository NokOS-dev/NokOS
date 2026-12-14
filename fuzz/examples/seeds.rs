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

/// The manifest fixtures of nok-image's tests.
const MANIFESTS: &[&[u8]] = &[
    include_bytes!("../../crates/nok-image/tests/fixtures/oci-manifest.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/oci-index.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/docker-manifest.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/docker-list.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/schema1.json"),
];

/// Every fixture with every claimed media type (the first byte, see
/// `fuzz_targets/manifest.rs`).
fn manifest() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for fixture in MANIFESTS {
        for pick in 0..5u8 {
            seeds.push([&[pick], *fixture].concat());
        }
    }
    seeds
}

fn config() -> Vec<Vec<u8>> {
    let docker = include_bytes!("../../crates/nok-image/tests/fixtures/docker-config.json");
    let oci = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"User":"1000:1000","Env":["PATH=/bin"],"Entrypoint":["/bin/sh"],"Cmd":null,"WorkingDir":"/","StopSignal":"SIGTERM","Labels":{{"a":"b"}}}},"rootfs":{{"type":"layers","diff_ids":["{SHA256}"]}}}}"#
    );
    vec![docker.to_vec(), oci.into_bytes()]
}

/// First byte: 0 challenge, 1 token response, 2 `Retry-After`.
fn registry_auth() -> Vec<Vec<u8>> {
    let seeds: [(u8, &str); 8] = [
        (
            0,
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#,
        ),
        (
            0,
            r#"bearer  Realm = "https://r/t" , SCOPE=repository:a:pull,error="insufficient_scope""#,
        ),
        (0, r#"Bearer realm="https://r/t?a=\"b\"""#),
        (0, r#"Basic realm="registry""#),
        (
            1,
            r#"{"token": "abc", "expires_in": 300, "issued_at": "x"}"#,
        ),
        (1, r#"{"token": "", "access_token": "g", "expires_in": 5}"#),
        (2, "30"),
        (2, " 120 "),
    ];
    seeds
        .iter()
        .map(|(pick, text)| [&[*pick], text.as_bytes()].concat())
        .collect()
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
    write(dir, "manifest", manifest())?;
    write(dir, "config", config())?;
    write(dir, "registry_auth", registry_auth())?;
    Ok(())
}

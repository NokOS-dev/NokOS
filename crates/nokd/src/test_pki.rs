//! Test certificates, made with the openssl command. The tests of nokctl include
//! this file too.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

fn openssl(dir: &Path, args: &[&str]) {
    let status = Command::new("openssl")
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("the openssl command is needed for this test");
    assert!(status.success(), "openssl {args:?}");
}

/// LibreSSL (macOS) needs the last option to write keys that rustls can read.
const NEW_KEY: [&str; 7] = [
    "-newkey",
    "ec",
    "-nodes",
    "-pkeyopt",
    "ec_paramgen_curve:P-256",
    "-pkeyopt",
    "ec_param_enc:named_curve",
];

pub fn make_ca(dir: &Path, name: &str) {
    let config = "[req]\ndistinguished_name=dn\nprompt=no\nx509_extensions=v3\n\
                  [dn]\nCN=test ca\n[v3]\nbasicConstraints=critical,CA:TRUE\n";
    fs::write(dir.join("ca.cnf"), config).unwrap();
    let (key, cert) = (format!("{name}.key"), format!("{name}.crt"));
    let mut args = vec!["req", "-x509", "-days", "1", "-config", "ca.cnf"];
    args.extend(NEW_KEY);
    args.extend(["-keyout", &key, "-out", &cert]);
    openssl(dir, &args);
}

/// Makes `<name>.crt` and `<name>.key`, signed by the CA called `ca`.
pub fn make_cert(dir: &Path, ca: &str, name: &str, usage: &str, san: &str) {
    let mut ext = format!("basicConstraints=CA:FALSE\nextendedKeyUsage={usage}\n");
    if !san.is_empty() {
        ext += &format!("subjectAltName={san}\n");
    }
    let (key, csr, crt) = (
        format!("{name}.key"),
        format!("{name}.csr"),
        format!("{name}.crt"),
    );
    let (ext_file, ca_crt, ca_key) = (
        format!("{name}.ext"),
        format!("{ca}.crt"),
        format!("{ca}.key"),
    );
    fs::write(dir.join(&ext_file), ext).unwrap();
    let mut args = vec!["req", "-new", "-subj", "/CN=test", "-config", "ca.cnf"];
    args.extend(NEW_KEY);
    args.extend(["-keyout", &key, "-out", &csr]);
    openssl(dir, &args);
    let sign = [
        "x509 -req -days 1 -sha256 -CAcreateserial -in",
        &csr,
        "-CA",
        &ca_crt,
        "-CAkey",
        &ca_key,
        "-extfile",
        &ext_file,
        "-out",
        &crt,
    ]
    .join(" ");
    openssl(dir, &sign.split(' ').collect::<Vec<_>>());
    // openssl versions differ in the mode of new keys.
    fs::set_permissions(dir.join(key), Permissions::from_mode(0o600)).unwrap();
}

pub fn client_san(role: &str) -> String {
    format!("URI:urn:nokos:user:{role}-user,URI:urn:nokos:role:{role}")
}

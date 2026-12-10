//! Reading the certificates of the management API.

use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use nok_config::pki::{self as drive, PkiFiles};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};

/// Far larger than any real certificate chain.
const MAX_FILE: u64 = drive::MAX_FILE;

/// Where the certificates are kept on the node; the defaults of nokd.
pub const DIR: &str = "/var/lib/nok/pki";
pub const DEFAULT_CA: &str = "/var/lib/nok/pki/ca.crt";
pub const DEFAULT_CERT: &str = "/var/lib/nok/pki/node.crt";
pub const DEFAULT_KEY: &str = "/var/lib/nok/pki/node.key";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// CA that signs client certificates.
    pub ca: PathBuf,
    /// Certificate and private key of this node.
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Paths {
    /// The files in `dir`, named as on the configuration drive.
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            ca: dir.join(drive::CA),
            cert: dir.join(drive::CERT),
            key: dir.join(drive::KEY),
        }
    }

    /// The defaults of nokd, in [`DIR`].
    pub fn system() -> Self {
        Self::in_dir(Path::new(DIR))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PkiError {
    #[error("cannot read {path}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{0} is larger than {MAX_FILE} bytes")]
    TooLarge(PathBuf),
    #[error("{0} must be readable by its owner only (mode 0600)")]
    KeyMode(PathBuf),
    #[error("cannot use the certificate or key: {0}")]
    Unusable(String),
    #[error("cannot keep the certificates: {0}")]
    Write(String),
}

/// What [`install`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    /// The files were written.
    Written,
    /// The files were already there, with the same contents.
    Unchanged,
}

/// Keeps `files` in `dir`, if they make a working TLS setup; else changes
/// nothing. The CA and the certificate get mode 0644, the key 0600, the folder
/// 0700. Each file is replaced atomically.
pub fn install(dir: &Path, files: &PkiFiles) -> Result<Installed, PkiError> {
    let key = files.key.expose().as_bytes();
    tls_config(files.ca.clone(), files.cert.clone(), key.to_vec())?;
    let paths = Paths::in_dir(dir);
    let same = |path: &Path, data: &[u8]| fs::read(path).is_ok_and(|old| old == data);
    if same(&paths.ca, &files.ca)
        && same(&paths.cert, &files.cert)
        && same(&paths.key, key)
        && read(&paths.key, true).is_ok()
    {
        return Ok(Installed::Unchanged);
    }
    let write_error = |e: &dyn std::fmt::Display| PkiError::Write(e.to_string());
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| write_error(&format!("{}: {e}", dir.display())))?;
    // The key first: an old certificate with a new key is refused by the TLS
    // check, never used.
    nok_common::fs::write_atomic_private(&paths.key, key).map_err(|e| write_error(&e))?;
    nok_common::fs::write_atomic(&paths.cert, &files.cert).map_err(|e| write_error(&e))?;
    nok_common::fs::write_atomic(&paths.ca, &files.ca).map_err(|e| write_error(&e))?;
    Ok(Installed::Written)
}

/// Explains the most likely cause when rustls cannot read a private key.
pub fn key_hint(error: &str) -> String {
    if !error.contains("failed to parse private key") {
        return error.to_owned();
    }
    format!(
        "{error}. An EC key made by LibreSSL (the openssl of macOS) is refused \
         about once in 256 keys; make a new key, preferably with OpenSSL 3"
    )
}

/// TLS settings that accept only clients with a certificate signed by our CA.
pub fn load(paths: &Paths) -> Result<ServerTlsConfig, PkiError> {
    let ca = read(&paths.ca, false)?;
    let cert = read(&paths.cert, false)?;
    let key = read(&paths.key, true)?;
    tls_config(ca, cert, key)
}

/// Checks the PEM data by making the TLS settings from it.
fn tls_config(ca: Vec<u8>, cert: Vec<u8>, key: Vec<u8>) -> Result<ServerTlsConfig, PkiError> {
    let config = ServerTlsConfig::new()
        .client_ca_root(Certificate::from_pem(ca))
        .client_auth_optional(false)
        .identity(Identity::from_pem(cert, key));
    // Reads the files now, so that problems are reported here and not only when
    // the server starts.
    Server::builder()
        .tls_config(config.clone())
        .map_err(|e| PkiError::Unusable(key_hint(&chain(&e))))?;
    Ok(config)
}

/// The error and its causes.
fn chain(error: &dyn std::error::Error) -> String {
    let mut out = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        out = format!("{out}: {cause}");
        next = cause.source();
    }
    out
}

fn read(path: &Path, private: bool) -> Result<Vec<u8>, PkiError> {
    let error = |source| PkiError::Read {
        path: path.to_owned(),
        source,
    };
    let file = File::open(path).map_err(error)?;
    // Checked on the open file, so it cannot be swapped in between.
    if private && file.metadata().map_err(error)?.mode() & 0o077 != 0 {
        return Err(PkiError::KeyMode(path.to_owned()));
    }
    let mut data = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut data)
        .map_err(error)?;
    if data.len() as u64 > MAX_FILE {
        return Err(PkiError::TooLarge(path.to_owned()));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn missing_large_and_exposed_files_are_refused() {
        let dir = std::env::temp_dir().join(format!("nokd-pki-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file");
        let _ = fs::remove_file(&path);
        assert!(matches!(read(&path, false), Err(PkiError::Read { .. })));

        fs::write(&path, b"data").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        assert!(read(&path, false).is_ok());
        assert!(matches!(read(&path, true), Err(PkiError::KeyMode(_))));
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read(&path, true).unwrap(), b"data");

        fs::write(&path, vec![0; 64 * 1024 + 1]).unwrap();
        assert!(matches!(read(&path, true), Err(PkiError::TooLarge(_))));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_keys_are_refused_with_a_hint() {
        let dir = std::env::temp_dir().join(format!("nokd-pki-key-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["ca.crt", "node.crt", "node.key"] {
            fs::write(dir.join(name), b"not a pem file").unwrap();
        }
        fs::set_permissions(dir.join("node.key"), Permissions::from_mode(0o600)).unwrap();
        let paths = Paths {
            ca: dir.join("ca.crt"),
            cert: dir.join("node.crt"),
            key: dir.join("node.key"),
        };
        assert!(matches!(load(&paths), Err(PkiError::Unusable(_))));
        fs::remove_dir_all(&dir).unwrap();
    }

    fn files_of(dir: &Path, ca: &str, node: &str) -> PkiFiles {
        PkiFiles {
            ca: fs::read(dir.join(format!("{ca}.crt"))).unwrap(),
            cert: fs::read(dir.join(format!("{node}.crt"))).unwrap(),
            key: nok_config::Secret::new(
                fs::read_to_string(dir.join(format!("{node}.key"))).unwrap(),
            ),
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn good_certificates_are_kept_once() {
        use crate::test_pki::{make_ca, make_cert};
        let made = std::env::temp_dir().join(format!("nokd-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&made);
        fs::create_dir_all(&made).unwrap();
        make_ca(&made, "ca");
        make_cert(&made, "ca", "node", "serverAuth", "IP:127.0.0.1");
        make_cert(&made, "ca", "other", "serverAuth", "IP:127.0.0.1");
        let dir = made.join("var-lib-nok").join("pki");
        let files = files_of(&made, "ca", "node");

        // Wrong ones change nothing, not even the folder.
        let mut mixed = files.clone();
        mixed.key = files_of(&made, "ca", "other").key;
        assert!(matches!(install(&dir, &mixed), Err(PkiError::Unusable(_))));
        let mut broken = files.clone();
        broken.cert = b"not a certificate".to_vec();
        assert!(install(&dir, &broken).is_err());
        assert!(!dir.exists());

        assert_eq!(install(&dir, &files).unwrap(), Installed::Written);
        let paths = Paths::in_dir(&dir);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&paths.key), 0o600);
        assert_eq!(fs::read(&paths.cert).unwrap(), files.cert);
        assert!(load(&paths).is_ok());
        assert_eq!(install(&dir, &files).unwrap(), Installed::Unchanged);

        // A key with a wrong mode is written again.
        fs::set_permissions(&paths.key, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(install(&dir, &files).unwrap(), Installed::Written);
        assert_eq!(mode(&paths.key), 0o600);

        // A wrong replacement keeps the ones that work.
        assert!(install(&dir, &mixed).is_err());
        assert_eq!(fs::read(&paths.key).unwrap(), files.key.expose().as_bytes());

        let replaced = files_of(&made, "ca", "other");
        assert_eq!(install(&dir, &replaced).unwrap(), Installed::Written);
        assert_eq!(fs::read(&paths.cert).unwrap(), replaced.cert);
        fs::remove_dir_all(&made).unwrap();
    }

    #[test]
    fn system_paths_are_the_defaults_of_nokd() {
        let system = Paths::system();
        assert_eq!(system.ca, Path::new(DEFAULT_CA));
        assert_eq!(system.cert, Path::new(DEFAULT_CERT));
        assert_eq!(system.key, Path::new(DEFAULT_KEY));
    }

    #[test]
    fn hint_is_added_only_for_key_errors() {
        let key = "failed to parse private key as RSA, ECDSA, or EdDSA";
        assert!(key_hint(key).contains("LibreSSL"));
        assert_eq!(key_hint("no certificate"), "no certificate");
    }
}

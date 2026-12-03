//! Reading the certificates of the management API.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use tonic::transport::{Certificate, Identity, ServerTlsConfig};

/// Far larger than any real certificate chain.
const MAX_FILE: u64 = 64 * 1024;

#[derive(Debug, Clone)]
pub struct Paths {
    /// CA that signs client certificates.
    pub ca: PathBuf,
    /// Certificate and private key of this node.
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum PkiError {
    #[error("cannot read {path}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{0} is larger than {MAX_FILE} bytes")]
    TooLarge(PathBuf),
    #[error("{0} must be readable by its owner only (mode 0600)")]
    KeyMode(PathBuf),
}

/// TLS settings that accept only clients with a certificate signed by our CA.
pub fn load(paths: &Paths) -> Result<ServerTlsConfig, PkiError> {
    let ca = read(&paths.ca, false)?;
    let cert = read(&paths.cert, false)?;
    let key = read(&paths.key, true)?;
    Ok(ServerTlsConfig::new()
        .client_ca_root(Certificate::from_pem(ca))
        .client_auth_optional(false)
        .identity(Identity::from_pem(cert, key)))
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
}

//! Certificates of the management API on the configuration drive (#48):
//! `pki/ca.crt`, `pki/node.crt` and `pki/node.key`, all three or none.
//!
//! The files come from a disk and are not trusted. Only their size is checked
//! here; nokd checks that they make a working TLS setup before it uses them.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::secret::Secret;

/// The folder on the drive.
pub const DIR: &str = "pki";
/// CA that signs the client certificates.
pub const CA: &str = "ca.crt";
/// Certificate and private key of the node.
pub const CERT: &str = "node.crt";
pub const KEY: &str = "node.key";
/// Far larger than any real certificate chain; the same limit as nokd's.
pub const MAX_FILE: u64 = 64 * 1024;

/// The three files, as read.
#[derive(Clone, PartialEq, Eq)]
pub struct PkiFiles {
    pub ca: Vec<u8>,
    pub cert: Vec<u8>,
    pub key: Secret,
}

impl fmt::Debug for PkiFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkiFiles")
            .field("ca", &format_args!("{} bytes", self.ca.len()))
            .field("cert", &format_args!("{} bytes", self.cert.len()))
            .field("key", &self.key)
            .finish()
    }
}

/// Never holds the contents of a file.
#[derive(Debug, thiserror::Error)]
pub enum PkiFilesError {
    #[error("cannot read {DIR}/{file}: {source}")]
    Read {
        file: &'static str,
        source: io::Error,
    },
    #[error("{DIR}/{file} is larger than {MAX_FILE} bytes")]
    TooLarge { file: &'static str },
    #[error("{DIR}/{file} is not a PEM text file")]
    NotText { file: &'static str },
    #[error("{DIR}/{file} is missing: give all of {CA}, {CERT} and {KEY}, or none")]
    Missing { file: &'static str },
}

/// The files in `dir`, the `pki` folder of a mounted drive. `None` if none of
/// them is there, also if the folder is missing.
pub fn read(dir: &Path) -> Result<Option<PkiFiles>, PkiFilesError> {
    let ca = read_one(dir, CA)?;
    let cert = read_one(dir, CERT)?;
    let key = read_one(dir, KEY)?;
    match (ca, cert, key) {
        (None, None, None) => Ok(None),
        (Some(ca), Some(cert), Some(key)) => {
            let key = String::from_utf8(key).map_err(|_| PkiFilesError::NotText { file: KEY })?;
            Ok(Some(PkiFiles {
                ca,
                cert,
                key: Secret::new(key),
            }))
        }
        (ca, cert, _) => {
            let file = if ca.is_none() {
                CA
            } else if cert.is_none() {
                CERT
            } else {
                KEY
            };
            Err(PkiFilesError::Missing { file })
        }
    }
}

fn read_one(dir: &Path, file: &'static str) -> Result<Option<Vec<u8>>, PkiFilesError> {
    let error = |source| PkiFilesError::Read { file, source };
    let opened = match File::open(dir.join(file)) {
        Ok(opened) => opened,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(e)),
    };
    let mut data = Vec::new();
    opened
        .take(MAX_FILE + 1)
        .read_to_end(&mut data)
        .map_err(error)?;
    if data.len() as u64 > MAX_FILE {
        return Err(PkiFilesError::TooLarge { file });
    }
    Ok(Some(data))
}

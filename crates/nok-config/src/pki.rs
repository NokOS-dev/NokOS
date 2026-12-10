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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nok-config-pki-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_all(dir: &Path) {
        fs::write(dir.join(CA), b"ca").unwrap();
        fs::write(dir.join(CERT), b"cert").unwrap();
        fs::write(dir.join(KEY), b"k3y").unwrap();
    }

    #[test]
    fn all_three_files_are_read() {
        let dir = dir("all");
        write_all(&dir);
        let files = read(&dir).unwrap().unwrap();
        assert_eq!(files.ca, b"ca");
        assert_eq!(files.cert, b"cert");
        assert_eq!(files.key.expose(), "k3y");
        let shown = format!("{files:?}");
        assert!(
            shown.contains("ca: 2 bytes") && !shown.contains("k3y"),
            "{shown}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_files_and_no_folder_are_nothing() {
        let dir = dir("none");
        assert!(read(&dir).unwrap().is_none());
        assert!(read(&dir.join("missing")).unwrap().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn some_of_the_files_are_refused() {
        let dir = dir("some");
        for (gone, expected) in [(CA, CA), (CERT, CERT), (KEY, KEY)] {
            write_all(&dir);
            fs::remove_file(dir.join(gone)).unwrap();
            match read(&dir) {
                Err(PkiFilesError::Missing { file }) => assert_eq!(file, expected),
                other => panic!("{gone}: {other:?}"),
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn large_files_and_binary_keys_are_refused() {
        let dir = dir("bad");
        write_all(&dir);
        fs::write(dir.join(CERT), vec![b'a'; MAX_FILE as usize + 1]).unwrap();
        assert!(matches!(
            read(&dir),
            Err(PkiFilesError::TooLarge { file: CERT })
        ));
        write_all(&dir);
        fs::write(dir.join(KEY), [0xff, 0xfe]).unwrap();
        let error = read(&dir).unwrap_err();
        assert!(matches!(error, PkiFilesError::NotText { file: KEY }));
        assert_eq!(error.to_string(), "pki/node.key is not a PEM text file");
        fs::remove_dir_all(&dir).unwrap();
    }
}

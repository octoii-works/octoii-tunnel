//! Native key files containing a 32-byte Ed25519 seed in hexadecimal.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use zeroize::Zeroizing;

use crate::Keypair;

/// Loads an existing key file.
///
/// # Errors
/// Returns an error if the file cannot be read or is malformed.
pub fn load(path: &Path) -> io::Result<Keypair> {
    let text = Zeroizing::new(fs::read_to_string(path)?);
    let hex = text.trim();
    let mut bytes = Zeroizing::new([0; 32]);
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, format!("{} does not contain a key", path.display()));
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..][..2], 16).map_err(|_| invalid())?;
    }
    Ok(Keypair::from_bytes(*bytes))
}

/// Creates a key file atomically, with mode 0600 on Unix.
///
/// # Errors
/// Returns an error if the file cannot be created or already exists.
pub fn save(path: &Path, key: &Keypair) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    let mut text = Zeroizing::new(String::with_capacity(64));
    let bytes = Zeroizing::new(key.to_bytes());
    for byte in bytes.iter() {
        write!(text, "{byte:02x}").map_err(io::Error::other)?;
    }
    file.write_all(text.as_bytes())?;
    file.persist_noclobber(path).map(|_| ()).map_err(|error| error.error)
}

/// Loads the key at this path, generating it if absent.
///
/// # Errors
/// Returns an error if the key file is malformed or cannot be read or created.
pub fn load_or_make(path: &Path) -> io::Result<Keypair> {
    match load(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let key = Keypair::generate();
            match save(path, &key) {
                Ok(()) => Ok(key),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => load(path),
                Err(error) => Err(error),
            }
        }
        loaded => loaded,
    }
}

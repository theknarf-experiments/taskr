//! The store directory: its lock, which keeps it to one owner, and the identity key in it.

use std::{
    fs::{File, TryLockError},
    io::Write,
    path::Path,
};

use subduction_crypto::signer::memory::MemorySigner;

use crate::Error;

/// An exclusive advisory lock on a store directory, released on drop (from cricket).
///
/// Subduction's file storage assumes it is the only writer and has no safe concurrent reader,
/// so a directory belongs to one [`crate::Repo`] at a time. The lock is per open file, so it
/// also keeps two repos in one process apart, and the OS drops it when the process dies, so a
/// crash never leaves it stuck.
#[derive(Debug)]
pub(crate) struct DirLock {
    _file: File,
}

impl DirLock {
    pub(crate) fn acquire(dir: &Path) -> Result<Self, Error> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("repo.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(Error::Locked(dir.to_path_buf())),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

/// The store's Ed25519 key, from the hex seed in `path`, made (and written) on first use.
pub(crate) fn load_or_create_identity(path: &Path) -> Result<MemorySigner, Error> {
    Ok(MemorySigner::from_bytes(&load_or_create_seed(path)?))
}

/// A 32-byte secret kept as hex in `path` (readable by its owner only), made on first use.
pub(crate) fn load_or_create_seed(path: &Path) -> Result<[u8; 32], Error> {
    match std::fs::read_to_string(path) {
        Ok(hex_seed) => hex::decode(hex_seed.trim())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .ok_or_else(|| Error::Storage(format!("corrupt key file {}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed).map_err(|e| Error::Io(std::io::Error::other(e)))?;
            write_private(path, hex::encode(seed).as_bytes())?;
            Ok(seed)
        }
        Err(e) => Err(e.into()),
    }
}

/// Writes a new file readable by its owner only (where the platform has such modes).
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

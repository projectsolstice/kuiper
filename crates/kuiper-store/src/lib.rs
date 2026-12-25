pub mod catalog;
pub mod fetch;
pub mod gc;
mod nar;
mod narinfo;
pub mod tap;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

pub const STORE_DIR: &str = "/nix/store";
pub const STORE_LOCK: &str = ".kuiper-lock";

/// Exclusive file lock guarding mutations to a store directory (unpacks, GC,
/// profile registration) so concurrent runs and shared-store containers cannot
/// step on each other.
pub struct StoreLock {
    _file: File,
}

impl StoreLock {
    /// Create the store directory if needed and acquire an exclusive lock on
    /// `<store>/.kuiper-lock`.
    pub fn acquire(store: &Path) -> Result<Self> {
        fs::create_dir_all(store)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(store.join(STORE_LOCK))?;
        file.lock()?;
        Ok(Self { _file: file })
    }

    /// Acquire an exclusive lock on `<store>/.kuiper-lock` if the store
    /// directory already exists; returns `Ok(None)` when the store does not
    /// exist yet.
    pub fn acquire_existing(store: &Path) -> Result<Option<Self>> {
        match fs::metadata(store) {
            Ok(_) => Ok(Some(Self::acquire(store)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Http(#[from] Box<ureq::Error>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn store_name(path: &str) -> Result<&str> {
    path.strip_prefix("/nix/store/")
        .filter(|name| valid_name(name))
        .ok_or_else(|| Error::Invalid(format!("invalid store path {path:?}")))
}

fn valid_name(name: &str) -> bool {
    let Some((hash, name)) = name.split_at_checked(32) else {
        return false;
    };
    hash.bytes().all(|b| nar::NIX32.contains(&b))
        && name.strip_prefix('-').is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
        })
}

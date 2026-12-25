use crate::{Result, STORE_DIR, nar::unseal, store_name, valid_name};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(crate) const MANAGED: &str = ".kuiper-managed";

/// The closure in each lockfile was computed from verified narinfos on install.
/// Only collect paths kuiper created, leaving any pre-existing store content alone.
pub fn unreachable(
    store: &Path,
    closures: impl IntoIterator<Item = BTreeSet<String>>,
) -> Result<BTreeSet<String>> {
    let reachable: BTreeSet<_> = closures.into_iter().flatten().collect();
    let entries = match fs::read_dir(store.join(MANAGED)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e.into()),
    };
    let mut dead = BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(name) = entry.file_name().to_str().filter(|n| valid_name(n))
        {
            let path = format!("{STORE_DIR}/{name}");
            if !reachable.contains(&path) {
                dead.insert(path);
            }
        }
    }
    Ok(dead)
}

/// Total logical byte size of a file or directory tree (without following
/// symlinks, and deduplicating hard links by `(dev, ino)`).
pub fn path_size(path: &Path) -> Result<u64> {
    let mut seen_inodes = HashSet::new();
    path_size_dedup(path, &mut seen_inodes)
}

fn path_size_dedup(path: &Path, seen_inodes: &mut HashSet<(u64, u64)>) -> Result<u64> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    if meta.is_dir() {
        let mut total = 0u64;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            total = total.saturating_add(path_size_dedup(&entry.path(), seen_inodes)?);
        }
        Ok(total)
    } else if seen_inodes.insert((meta.dev(), meta.ino())) {
        Ok(meta.len())
    } else {
        Ok(0)
    }
}

/// Sum the deduplicated byte sizes of all store paths in `paths`.
pub fn measure(store: &Path, paths: &BTreeSet<String>) -> Result<u64> {
    let mut seen_inodes = HashSet::new();
    let mut total = 0u64;
    for path in paths {
        let name = store_name(path)?;
        total = total.saturating_add(path_size_dedup(&store.join(name), &mut seen_inodes)?);
    }
    Ok(total)
}

pub fn remove(store: &Path, dead: &BTreeSet<String>) -> Result<u64> {
    let mut seen_inodes = HashSet::new();
    let mut reclaimed = 0u64;
    for path in dead {
        let name = store_name(path)?;
        let target = store.join(name);
        reclaimed = reclaimed.saturating_add(path_size_dedup(&target, &mut seen_inodes)?);
        match target.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                unseal(&target)?;
                fs::remove_dir_all(&target)?;
            }
            Ok(_) => fs::remove_file(&target)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        match fs::remove_file(store.join(MANAGED).join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(reclaimed)
}

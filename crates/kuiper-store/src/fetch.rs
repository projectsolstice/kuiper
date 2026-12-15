use crate::{Error, Result, STORE_DIR, StoreLock, nar, narinfo::NarInfo, store_name};
use ed25519_dalek::VerifyingKey;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub use crate::narinfo::cache_key;

const CACHE: &str = "https://cache.nixos.org";

pub trait Fetcher: Sync {
    fn get(&self, url: &str) -> Result<Box<dyn Read>>;
}

pub fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .build()
        .into()
}

impl Fetcher for ureq::Agent {
    fn get(&self, url: &str) -> Result<Box<dyn Read>> {
        let response = ureq::Agent::get(self, url)
            .call()
            .map_err(|e| Error::Http(Box::new(e)))?;
        Ok(Box::new(
            response
                .into_body()
                .into_with_config()
                .limit(u64::MAX)
                .reader(),
        ))
    }
}

pub fn store_dir() -> PathBuf {
    std::env::var_os("KUIPER_STORE")
        .filter(|p| !p.is_empty())
        .map_or_else(|| STORE_DIR.into(), PathBuf::from)
}

/// Realise the roots and return every verified path in their closure,
/// acquiring the store lock automatically so concurrent unpacks cannot collide.
pub fn install(
    fetcher: &impl Fetcher,
    key: &VerifyingKey,
    store: &Path,
    roots: impl IntoIterator<Item = String>,
) -> Result<BTreeSet<String>> {
    let lock = StoreLock::acquire(store)?;
    install_locked(fetcher, key, store, roots, &lock)
}

/// Realise the roots while the caller already holds [`StoreLock`].
pub fn install_locked(
    fetcher: &impl Fetcher,
    key: &VerifyingKey,
    store: &Path,
    roots: impl IntoIterator<Item = String>,
    _lock: &StoreLock,
) -> Result<BTreeSet<String>> {
    let mut wave = Vec::new();
    let mut seen = BTreeSet::new();
    for path in roots {
        let name = store_name(&path)?;
        if seen.insert(path.clone()) {
            wave.push(name.to_owned());
        }
    }
    let managed = store.join(crate::gc::MANAGED);
    let mut archives = Vec::new();
    while !wave.is_empty() {
        let infos = parallel(&wave, |name| {
            let text = match fs::read_to_string(managed.join(name)) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let url = format!("{CACHE}/{}.narinfo", &name[..32]);
                    let mut text = String::new();
                    fetcher
                        .get(&url)?
                        .take(1024 * 1024)
                        .read_to_string(&mut text)?;
                    text
                }
                Err(e) => return Err(e.into()),
            };
            Ok((NarInfo::verified(&text, name, key)?, text))
        })?;

        wave.clear();
        for (info, text) in infos {
            for path in &info.references {
                if seen.insert(path.clone()) {
                    wave.push(store_name(path)?.to_owned());
                }
            }
            match store.join(store_name(&info.path)?).symlink_metadata() {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => archives.push((info, text)),
                Err(e) => return Err(e.into()),
            }
        }
    }

    if !archives.is_empty() {
        use std::io::Write;
        fs::create_dir_all(&managed)?;
        parallel(&archives, |(info, text)| {
            let url = format!("{CACHE}/{}", info.url);
            let mut metadata = tempfile::NamedTempFile::new_in(&managed)?;
            metadata.write_all(text.as_bytes())?;
            nar::realise(store, info, fetcher.get(&url)?)?;
            metadata
                .persist(managed.join(store_name(&info.path)?))
                .map_err(|e| e.error)?;
            Ok(())
        })?;
    }
    Ok(seen)
}

fn parallel<T: Sync, R: Send>(items: &[T], run: impl Fn(&T) -> Result<R> + Sync) -> Result<Vec<R>> {
    let jobs = 8.min(items.len().max(1));
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs)
            .map(|offset| {
                let run = &run;
                scope.spawn(move || {
                    items
                        .iter()
                        .skip(offset)
                        .step_by(jobs)
                        .map(run)
                        .collect::<Result<Vec<_>>>()
                })
            })
            .collect();
        let results: Result<Vec<_>> = workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .map_err(|_| Error::Invalid("cache worker panicked".into()))?
            })
            .collect();
        Ok(results?.into_iter().flatten().collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::io::Cursor;

    struct MemCache(BTreeMap<String, Vec<u8>>);

    impl Fetcher for MemCache {
        fn get(&self, url: &str) -> Result<Box<dyn Read>> {
            self.0
                .get(url)
                .cloned()
                .map(|b| Box::new(Cursor::new(b)) as Box<dyn Read>)
                .ok_or_else(|| Error::Invalid(format!("missing {url}")))
        }
    }

    fn field(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u64).to_le_bytes());
        out.extend(bytes);
        out.resize(out.len().next_multiple_of(8), 0);
    }

    #[test]
    fn concurrent_installs_share_store_cleanly() -> Result<()> {
        let mut nar = Vec::new();
        for part in [
            b"nix-archive-1".as_slice(),
            b"(",
            b"type",
            b"directory",
            b"entry",
            b"(",
            b"name",
            b"hello",
            b"node",
            b"(",
            b"type",
            b"regular",
            b"contents",
            b"world",
            b")",
            b")",
            b")",
        ] {
            field(&mut nar, part);
        }
        let path = "/nix/store/00000000000000000000000000000000-concurrent-1";
        let name = store_name(path)?;
        let hash = format!("sha256:{}", nar::nix32(&Sha256::digest(&nar)));
        let size = nar.len();
        let key = SigningKey::from_bytes(&[3; 32]);
        let verified = key.verifying_key();
        let fp = format!("1;{path};{hash};{size};");
        let sig = STANDARD.encode(key.sign(fp.as_bytes()).to_bytes());
        let url = format!("nar/{name}.nar");
        let narinfo = format!(
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences:\nSig: cache.nixos.org-1:{sig}\n"
        );
        let cache = MemCache(BTreeMap::from([
            (format!("{CACHE}/{url}"), nar),
            (
                format!("{CACHE}/{}.narinfo", &name[..32]),
                narinfo.into_bytes(),
            ),
        ]));

        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        std::thread::scope(|scope| -> Result<()> {
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let cache = &cache;
                    let store = &store;
                    scope.spawn(move || install(cache, &verified, store, [path.to_owned()]))
                })
                .collect();
            for handle in handles {
                let closure = handle
                    .join()
                    .map_err(|_| Error::Invalid("worker panicked".into()))??;
                assert!(closure.contains(path));
            }
            Ok(())
        })?;
        assert!(store.join(crate::STORE_LOCK).is_file());
        assert_eq!(fs::read(store.join(name).join("hello"))?, b"world");
        nar::unseal(&store.join(name))?;
        Ok(())
    }
}

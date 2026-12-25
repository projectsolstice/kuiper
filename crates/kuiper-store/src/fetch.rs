use crate::{Error, Result, STORE_DIR, StoreLock, nar, narinfo::NarInfo, store_name};
use ed25519_dalek::VerifyingKey;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub use crate::narinfo::{cache_key, parse_public_key};

pub const DEFAULT_CACHE_URL: &str = "https://cache.nixos.org";

/// Configuration for a signed Nix-compatible binary cache.
#[derive(Clone, Debug)]
pub struct BinaryCache {
    pub url: String,
    pub key_name: String,
    pub public_key: VerifyingKey,
}

impl BinaryCache {
    /// The default upstream `cache.nixos.org` binary cache.
    pub fn nixos() -> Self {
        Self {
            url: DEFAULT_CACHE_URL.to_owned(),
            key_name: crate::narinfo::DEFAULT_KEY_NAME.to_owned(),
            public_key: cache_key(),
        }
    }

    pub fn new(
        url: impl Into<String>,
        key_name: impl Into<String>,
        public_key: VerifyingKey,
    ) -> Result<Self> {
        let url = normalize_cache_url(url)?;
        let key_name = key_name.into();
        if key_name.is_empty() {
            return Err(Error::Invalid(
                "binary cache key name cannot be empty".into(),
            ));
        }
        Ok(Self {
            url,
            key_name,
            public_key,
        })
    }

    pub fn with_url(mut self, url: impl Into<String>) -> Result<Self> {
        self.url = normalize_cache_url(url)?;
        Ok(self)
    }

    pub fn with_public_key_spec(mut self, spec: &str) -> Result<Self> {
        let (key_name, public_key) = parse_public_key(spec)?;
        self.key_name = key_name;
        self.public_key = public_key;
        Ok(self)
    }
}

fn normalize_cache_url(url: impl Into<String>) -> Result<String> {
    let url = url.into().trim().trim_end_matches('/').to_owned();
    if url.is_empty() {
        return Err(Error::Invalid("binary cache URL cannot be empty".into()));
    }
    Ok(url)
}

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
    cache: &BinaryCache,
    store: &Path,
    roots: impl IntoIterator<Item = String>,
) -> Result<BTreeSet<String>> {
    let lock = StoreLock::acquire(store)?;
    install_locked(fetcher, cache, store, roots, &lock)
}

/// Realise the roots while the caller already holds [`StoreLock`].
pub fn install_locked(
    fetcher: &impl Fetcher,
    cache: &BinaryCache,
    store: &Path,
    roots: impl IntoIterator<Item = String>,
    _lock: &StoreLock,
) -> Result<BTreeSet<String>> {
    let base = cache.url.trim_end_matches('/');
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
    let mut refreshed_metadata = Vec::new();
    while !wave.is_empty() {
        let infos = parallel(&wave, |name| {
            let cached = match fs::read_to_string(managed.join(name)) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            if let Some(text) = cached
                && let Ok(info) = NarInfo::verified(&text, name, &cache.key_name, &cache.public_key)
            {
                return Ok((info, text, false));
            }
            let url = format!("{base}/{}.narinfo", &name[..32]);
            let mut text = String::new();
            fetcher
                .get(&url)?
                .take(1024 * 1024)
                .read_to_string(&mut text)?;
            let info = NarInfo::verified(&text, name, &cache.key_name, &cache.public_key)?;
            Ok((info, text, true))
        })?;

        wave.clear();
        for (info, text, fetched_fresh) in infos {
            for path in &info.references {
                if seen.insert(path.clone()) {
                    wave.push(store_name(path)?.to_owned());
                }
            }
            match store.join(store_name(&info.path)?).symlink_metadata() {
                Ok(_) => {
                    if fetched_fresh && managed.join(store_name(&info.path)?).is_file() {
                        refreshed_metadata.push((info.path, text));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => archives.push((info, text)),
                Err(e) => return Err(e.into()),
            }
        }
    }

    if !refreshed_metadata.is_empty() {
        use std::io::Write;
        fs::create_dir_all(&managed)?;
        for (path, text) in refreshed_metadata {
            let mut metadata = tempfile::NamedTempFile::new_in(&managed)?;
            metadata.write_all(text.as_bytes())?;
            metadata
                .persist(managed.join(store_name(&path)?))
                .map_err(|e| e.error)?;
        }
    }

    if !archives.is_empty() {
        use std::io::Write;
        fs::create_dir_all(&managed)?;
        parallel(&archives, |(info, text)| {
            let url = format!("{base}/{}", info.url);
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
        let mirror = "https://mirror.example.org/nix";
        let key_name = "mirror.example.org-1";
        let fp = format!("1;{path};{hash};{size};");
        let sig = STANDARD.encode(key.sign(fp.as_bytes()).to_bytes());
        let url = format!("nar/{name}.nar");
        let narinfo = format!(
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences:\nSig: {key_name}:{sig}\n"
        );
        let cache = MemCache(BTreeMap::from([
            (format!("{mirror}/{url}"), nar),
            (
                format!("{mirror}/{}.narinfo", &name[..32]),
                narinfo.into_bytes(),
            ),
        ]));
        let binary_cache = BinaryCache::new(mirror, key_name, verified)?;

        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        std::thread::scope(|scope| -> Result<()> {
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let cache = &cache;
                    let binary_cache = &binary_cache;
                    let store = &store;
                    scope.spawn(move || install(cache, binary_cache, store, [path.to_owned()]))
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

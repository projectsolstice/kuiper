use crate::{Error, Result, STORE_DIR, nar, narinfo::NarInfo, store_name};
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

/// One store path missing from the store, as its verified narinfo describes it.
#[derive(Debug)]
pub struct Download {
    /// The store path, `/nix/store/<hash>-<name>`.
    pub path: String,
    /// Bytes to download (the compressed archive).
    pub file_size: u64,
    /// Bytes once unpacked.
    pub nar_size: u64,
    info: NarInfo,
    text: String,
}

/// What realising some roots takes: their whole closure, and the part of
/// it the store lacks.
#[derive(Debug, Default)]
pub struct Plan {
    pub closure: BTreeSet<String>,
    pub downloads: Vec<Download>,
}

impl Plan {
    /// Bytes to download.
    pub fn file_size(&self) -> u64 {
        self.downloads.iter().map(|d| d.file_size).sum()
    }

    /// Bytes once unpacked.
    pub fn nar_size(&self) -> u64 {
        self.downloads.iter().map(|d| d.nar_size).sum()
    }
}

/// Walk the roots' closure through verified narinfos (the kept copy when
/// there is one, else the cache's) and list the paths the store lacks.
/// Changes nothing, so a dry run can call it on a store that doesn't
/// exist yet.
pub fn resolve(
    fetcher: &impl Fetcher,
    key: &VerifyingKey,
    store: &Path,
    roots: impl IntoIterator<Item = String>,
) -> Result<Plan> {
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
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => archives.push(Download {
                    path: info.path.clone(),
                    file_size: info.file_size,
                    nar_size: info.nar_size,
                    info,
                    text,
                }),
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(Plan {
        closure: seen,
        downloads: archives,
    })
}

/// Download and unpack every path in `plan.downloads`, eight at a time.
/// `progress(i, n)` hears of `n` more archive bytes for download `i`, from
/// whichever worker thread read them. A path is kept as soon as it is
/// complete, so a failed run loses only the paths still in flight. The
/// caller holds the store directory lock.
pub fn realise(
    fetcher: &impl Fetcher,
    store: &Path,
    plan: &Plan,
    progress: &(dyn Fn(usize, u64) + Sync),
) -> Result<()> {
    use std::io::Write;
    if plan.downloads.is_empty() {
        return Ok(());
    }
    let managed = store.join(crate::gc::MANAGED);
    fs::create_dir_all(&managed)?;
    let jobs: Vec<_> = plan.downloads.iter().enumerate().collect();
    parallel(&jobs, |(i, d)| {
        let url = format!("{CACHE}/{}", d.info.url);
        let mut metadata = tempfile::NamedTempFile::new_in(&managed)?;
        metadata.write_all(d.text.as_bytes())?;
        let archive = Counted {
            inner: fetcher.get(&url)?,
            report: |n| progress(*i, n),
        };
        nar::realise(store, &d.info, archive)?;
        metadata
            .persist(managed.join(store_name(&d.info.path)?))
            .map_err(|e| e.error)?;
        Ok(())
    })?;
    Ok(())
}

/// A reader that reports how many bytes pass through it.
struct Counted<R, F> {
    inner: R,
    report: F,
}

impl<R: Read, F: Fn(u64)> Read for Counted<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            (self.report)(n as u64);
        }
        Ok(n)
    }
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

use crate::{profile, ui::Ui};
use anyhow::{Context, Result, bail};
use kuiper_store::catalog::Package;
use kuiper_store::fetch::{self, Fetcher};
use kuiper_store::gc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Installed {
    pub package: Package,
    pub force: bool,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Lock {
    pub packages: BTreeMap<String, Installed>,
    closure: BTreeSet<String>,
    store: PathBuf,
}

#[derive(Serialize)]
struct Manifest<'a> {
    packages: Vec<&'a String>,
}

pub fn data_dir() -> Result<PathBuf> {
    for (var, suffix) in [
        ("KUIPER_DATA_DIR", ""),
        ("XDG_DATA_HOME", "kuiper"),
        ("HOME", ".local/share/kuiper"),
    ] {
        if let Some(root) = std::env::var_os(var).filter(|s| !s.is_empty()) {
            let root = PathBuf::from(root);
            return Ok(if suffix.is_empty() {
                root
            } else {
                root.join(suffix)
            });
        }
    }
    bail!("Set KUIPER_DATA_DIR, XDG_DATA_HOME, or HOME");
}

pub fn directory_lock(dir: &Path, create: bool) -> Result<Option<File>> {
    if create {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = match File::open(dir) {
        Ok(file) => file,
        Err(e) if !create && e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("opening {}", dir.display())),
    };
    file.lock()
        .with_context(|| format!("locking {}", dir.display()))?;
    Ok(Some(file))
}

pub fn current(data: &Path) -> Result<Option<u64>> {
    match fs::read_link(data.join("current")) {
        Ok(target) => {
            let number = target
                .strip_prefix("generations")
                .ok()
                .and_then(|path| path.to_str())
                .and_then(|name| name.parse::<u64>().ok())
                .filter(|n| target == Path::new("generations").join(n.to_string()))
                .context("invalid current generation link")?;
            Ok(Some(number))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn generations(data: &Path) -> Result<BTreeSet<u64>> {
    let dir = data.join("generations");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e.into()),
    };
    let mut numbers = BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(name) = entry.file_name().to_str()
            && let Ok(n) = name.parse::<u64>()
            && n.to_string() == name
        {
            numbers.insert(n);
        }
    }
    Ok(numbers)
}

pub fn read_lock(data: &Path, n: u64) -> Result<Lock> {
    let path = data.join(format!("generations/{n}/lock.toml"));
    let lock = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&lock).with_context(|| format!("parsing {}", path.display()))
}

pub fn switch(data: &Path, n: u64) -> Result<()> {
    read_lock(data, n)?;
    let tmp = tempfile::tempdir_in(data)?;
    let staged = tmp.path().join("current");
    symlink(format!("generations/{n}"), &staged)?;
    fs::rename(staged, data.join("current"))?;
    Ok(())
}

/// A store locked for this run, and what its next generation needs from
/// the cache.
pub struct Staged {
    _guard: File,
    pub store: PathBuf,
    pub plan: fetch::Plan,
}

fn roots(packages: &BTreeMap<String, Installed>) -> impl Iterator<Item = String> + '_ {
    packages.values().flat_map(|p| p.package.outputs().cloned())
}

/// What `packages` would download, without locking or changing anything:
/// for dry runs.
pub fn resolve(
    store: &Path,
    packages: &BTreeMap<String, Installed>,
    fetcher: &impl Fetcher,
    key: &ed25519_dalek::VerifyingKey,
    ui: &mut Ui,
) -> Result<fetch::Plan> {
    ui.step("Resolving dependencies");
    Ok(fetch::resolve(fetcher, key, store, roots(packages))?)
}

/// Locks the store and works out what `packages` need from the cache, so
/// the change list can say how much each row downloads before it starts.
pub fn stage(
    data: &Path,
    store: &Path,
    packages: &BTreeMap<String, Installed>,
    fetcher: &impl Fetcher,
    key: &ed25519_dalek::VerifyingKey,
    ui: &mut Ui,
) -> Result<Staged> {
    let guard = directory_lock(store, true)?.context("locking the store")?;
    let store = store.canonicalize()?;
    ensure_store(data, &store)?;
    register_profile(data, &store)?;
    let plan = resolve(&store, packages, fetcher, key, ui)?;
    Ok(Staged {
        _guard: guard,
        store,
        plan,
    })
}

/// Builds the next generation from a staged store whose downloads are
/// in, and activates it.
pub fn publish(
    data: &Path,
    staged: Staged,
    packages: BTreeMap<String, Installed>,
    ui: &mut Ui,
) -> Result<u64> {
    let base = data.join("generations");
    fs::create_dir_all(&base)?;
    let last = generations(data)?.last().copied().unwrap_or(0);
    let n = last.checked_add(1).context("generation number overflow")?;
    let lock = Lock {
        packages,
        closure: staged.plan.closure,
        store: staged.store,
    };
    let tmp = tempfile::Builder::new().prefix(".tmp-").tempdir_in(base)?;
    let dest = tmp.path();
    let service = ui.err.style.cyan(crate::ui::SYM_SERVICE);
    ui.err
        .status(format_args!("{service} Building generation {n}"));
    profile::build(dest, &lock.store, &lock.packages, ui)?;
    let manifest = Manifest {
        packages: lock.packages.keys().collect(),
    };
    fs::write(dest.join("manifest.toml"), toml::to_string(&manifest)?)?;
    fs::write(dest.join("lock.toml"), toml::to_string(&lock)?)?;

    // Resolve both state files through the same atomic current link.
    let expected = Path::new("current/manifest.toml");
    let manifest = data.join("manifest.toml");
    match fs::read_link(&manifest) {
        Ok(target) if target == expected => {}
        Err(e) if e.kind() == ErrorKind::NotFound => symlink(expected, manifest)?,
        Ok(_) => bail!("{} has an unexpected target", manifest.display()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", manifest.display())),
    }

    let generation = data.join(format!("generations/{n}"));
    fs::rename(dest, &generation)?;
    if let Err(err) = switch(data, n) {
        fs::remove_dir_all(generation)?;
        return Err(err);
    }
    Ok(n)
}

fn ensure_store(data: &Path, store: &Path) -> Result<()> {
    if let Some(n) = current(data)? {
        let lock = read_lock(data, n)?;
        if lock.store != store {
            bail!("This profile uses {}", lock.store.display());
        }
    }
    Ok(())
}

/// Other kuiper profiles sharing this store are GC roots as well.
fn register_profile(data: &Path, store: &Path) -> Result<()> {
    let dir = store.join(".kuiper-profiles");
    fs::create_dir_all(&dir)?;
    let data = data.canonicalize()?;
    for entry in fs::read_dir(&dir)? {
        if fs::read_link(entry?.path()).is_ok_and(|path| path == data) {
            return Ok(());
        }
    }
    let slot = tempfile::tempdir_in(&dir)?;
    // Rename the temporary entry to publish a complete registration.
    let link = slot.path().join("profile");
    symlink(&data, &link)?;
    let name = slot
        .path()
        .file_name()
        .context("invalid profile registration name")?;
    fs::rename(
        &link,
        dir.join(format!("profile{}", name.to_string_lossy())),
    )?;
    Ok(())
}

pub fn collect(data: &Path, store: &Path, keep: usize, dry_run: bool, ui: &mut Ui) -> Result<()> {
    let _guard = directory_lock(store, false)?;
    if _guard.is_none() {
        if let Some(n) = current(data)? {
            let lock = read_lock(data, n)?;
            bail!(
                "Profile store {} is missing or inaccessible",
                lock.store.display()
            );
        }
        return Ok(());
    }
    let store = store.canonicalize()?;
    let data = if data.exists() {
        data.canonicalize()?
    } else {
        data.into()
    };
    ensure_store(&data, &store)?;
    let current = current(&data)?;
    let generations = generations(&data)?;
    let (kept, dead): (Vec<_>, Vec<_>) = generations
        .iter()
        .rev()
        .enumerate()
        .partition(|(i, n)| *i < keep || Some(**n) == current);
    let mut closures = Vec::new();
    for (_, n) in kept {
        closures.push(read_lock(&data, *n)?.closure);
    }
    match fs::read_dir(store.join(".kuiper-profiles")) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_symlink() {
                    continue;
                }
                let profile = fs::read_link(entry.path())?;
                if profile != data {
                    for n in self::generations(&profile)? {
                        let lock = read_lock(&profile, n)?;
                        if lock.store == store {
                            closures.push(lock.closure);
                        }
                    }
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let paths = gc::unreachable(&store, closures)?;
    let freed: u64 = paths
        .iter()
        .filter_map(|p| kuiper_store::nar_size(&store, p))
        .sum();
    let mut rows: Vec<(String, String)> = Vec::new();
    for (_, n) in dead {
        let count = read_lock(&data, *n)
            .map(|l| crate::ui::plural(l.packages.len(), "package"))
            .unwrap_or_default();
        if !dry_run {
            fs::remove_dir_all(data.join(format!("generations/{n}")))?;
        }
        rows.push((format!("generation {n}"), count));
    }
    if !paths.is_empty() {
        if !dry_run {
            ui.step(format_args!(
                "Removing {}",
                crate::ui::plural(paths.len(), "store path")
            ));
            gc::remove(&store, &paths)?;
        }
        if ui.out.verbose {
            for path in &paths {
                let name = kuiper_store::store_name(path).map_or(path.as_str(), |n| &n[33..]);
                let size = kuiper_store::nar_size(&store, path)
                    .map(crate::ui::bytes)
                    .unwrap_or_default();
                rows.push((name.to_owned(), size));
            }
        }
        rows.push((
            crate::ui::plural(paths.len(), "store path"),
            crate::ui::bytes(freed),
        ));
    }
    let st = ui.out.style;
    if dry_run && !rows.is_empty() {
        ui.out.line(st.dim("Would remove:"));
    }
    let w = rows.iter().map(|(n, _)| n.len()).max().unwrap_or(0).max(12) + 2;
    for (name, detail) in &rows {
        ui.out.line(
            format_args!(
                "{} {}{}",
                st.red(crate::ui::SYM_REMOVED),
                crate::ui::pad(&st.bold(name), w),
                st.dim(detail)
            )
            .to_string()
            .trim_end(),
        );
    }
    if paths.is_empty() {
        ui.done("No unreferenced store paths");
    } else if !dry_run {
        ui.done(format_args!("Freed {}", crate::ui::bytes(freed)));
    }
    Ok(())
}

impl Lock {
    /// The store this generation's paths live in.
    pub fn store(&self) -> &Path {
        &self.store
    }

    /// Bytes kuiper realised for the whole closure, from the narinfos it
    /// kept. Paths that were in the store before aren't counted.
    pub fn disk_size(&self) -> u64 {
        self.closure
            .iter()
            .filter_map(|p| kuiper_store::nar_size(&self.store, p))
            .sum()
    }

    /// What changed since `prev`: `+ jq  - htop  ↑ bat, fd, +2`.
    pub fn diff(&self, prev: &Lock, st: crate::ui::Style) -> String {
        use crate::ui::{SYM_ADDED, SYM_REMOVED, SYM_UPGRADED};
        let names = |from: &Lock, keep: &dyn Fn(&str) -> bool| -> Vec<String> {
            from.packages.keys().filter(|n| keep(n)).cloned().collect()
        };
        let groups = [
            (SYM_ADDED, names(self, &|n| !prev.packages.contains_key(n))),
            (
                SYM_REMOVED,
                names(prev, &|n| !self.packages.contains_key(n)),
            ),
            (
                SYM_UPGRADED,
                names(self, &|n| {
                    let new = self.packages.get(n).map(|p| &p.package);
                    prev.packages
                        .get(n)
                        .is_some_and(|old| Some(&old.package) != new)
                }),
            ),
        ];
        groups
            .iter()
            .filter(|(_, names)| !names.is_empty())
            .map(|(sym, names)| {
                let sym = match *sym {
                    SYM_REMOVED => st.red(sym),
                    SYM_UPGRADED => st.yellow(sym),
                    _ => st.green(sym),
                };
                let list = if names.len() <= 3 {
                    names.join(", ")
                } else {
                    format!("{}, +{}", names[..2].join(", "), names.len() - 2)
                };
                format!("{sym} {list}")
            })
            .collect::<Vec<_>>()
            .join("  ")
    }
}

/// How long ago generation `n` was built, from its directory's mtime.
pub fn age(data: &Path, n: u64) -> Option<String> {
    let built = fs::metadata(data.join(format!("generations/{n}")))
        .and_then(|m| m.modified())
        .ok()?;
    let secs = built.elapsed().map_or(0, |d| d.as_secs());
    Some(crate::ui::ago(secs))
}

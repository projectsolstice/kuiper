use crate::{profile, ui::Ui};
use anyhow::{Context, Result, bail};
use kuiper_store::StoreLock;
use kuiper_store::catalog::{DEFAULT_URL as DEFAULT_CATALOG_URL, Package};
use kuiper_store::fetch::{self, BinaryCache, Fetcher};
use kuiper_store::gc;
use kuiper_store::tap::{self, TapPackage};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

pub const MANIFEST_FILE: &str = "packages.toml";
pub const CONFIG_FILE: &str = "config.toml";
pub const PIN_FILE: &str = "pin.toml";
const EPHEMERAL_ROOTS: &str = ".kuiper-ephemeral";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub catalog_url: Option<String>,
    #[serde(default)]
    pub cache_url: Option<String>,
    #[serde(default)]
    pub cache_public_key: Option<String>,
}

pub fn read_config(config_dir: &Path) -> Result<Config> {
    let path = config_dir.join(CONFIG_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Resolve the catalog URL and binary cache configuration from environment
/// variables (`KUIPER_CATALOG_URL`, `KUIPER_CACHE_URL`,
/// `KUIPER_CACHE_PUBLIC_KEY`), falling back to `$KUIPER_CONFIG_DIR/config.toml`
/// and finally the provided defaults.
pub fn resolve_sources(
    config_dir: &Path,
    default_cache: &BinaryCache,
) -> Result<(String, BinaryCache)> {
    let cfg = read_config(config_dir)?;
    let env_non_empty = |var: &str| {
        std::env::var(var)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let catalog_url = env_non_empty("KUIPER_CATALOG_URL")
        .or_else(|| {
            cfg.catalog_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| DEFAULT_CATALOG_URL.to_owned());

    let mut cache = default_cache.clone();
    if let Some(url) = env_non_empty("KUIPER_CACHE_URL").or_else(|| {
        cfg.cache_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }) {
        cache = cache.with_url(url).context("invalid binary cache URL")?;
    }
    if let Some(spec) = env_non_empty("KUIPER_CACHE_PUBLIC_KEY").or_else(|| {
        cfg.cache_public_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }) {
        cache = cache
            .with_public_key_spec(&spec)
            .context("invalid binary cache public key")?;
    }
    Ok((catalog_url, cache))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TapOrigin {
    pub tap: String,
    pub name: String,
    pub spec: TapPackage,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Installed {
    pub package: Package,
    pub force: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap: Option<TapOrigin>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Lock {
    pub packages: BTreeMap<String, Installed>,
    closure: BTreeSet<String>,
    store: PathBuf,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub packages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub force: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Pin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct EphemeralClosure {
    closure: BTreeSet<String>,
}

/// Live GC root for an ephemeral `kuiper run` or `kuiper shell` invocation.
/// Holds an exclusive flock on a file under `<store>/.kuiper-ephemeral/` so
/// concurrent `kuiper gc` skips its closure and cleans up any stale roots left
/// by crashed processes.
pub struct EphemeralRoot {
    path: PathBuf,
    _file: File,
}

impl EphemeralRoot {
    pub fn register(
        store: &Path,
        closure: &BTreeSet<String>,
        _store_lock: &StoreLock,
    ) -> Result<Self> {
        let dir = store.join(EPHEMERAL_ROOTS);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let body = toml::to_string(&EphemeralClosure {
            closure: closure.clone(),
        })?;
        let tmp = tempfile::Builder::new()
            .prefix("root-")
            .suffix(".toml")
            .tempfile_in(&dir)
            .with_context(|| format!("creating ephemeral GC root in {}", dir.display()))?;
        let (mut file, path) = tmp
            .keep()
            .map_err(|e| e.error)
            .with_context(|| format!("persisting ephemeral GC root in {}", dir.display()))?;
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        file.write_all(body.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
        file.flush()?;
        Ok(Self { path, _file: file })
    }
}

impl Drop for EphemeralRoot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn config_dir() -> Result<PathBuf> {
    for (var, suffix) in [
        ("KUIPER_CONFIG_DIR", ""),
        ("XDG_CONFIG_HOME", "kuiper"),
        ("HOME", ".config/kuiper"),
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
    bail!("Set KUIPER_CONFIG_DIR, XDG_CONFIG_HOME, or HOME");
}

pub fn manifest_path(config: &Path) -> PathBuf {
    config.join(MANIFEST_FILE)
}

pub fn read_manifest(path: &Path) -> Result<Manifest> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let raw: Manifest =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut packages = BTreeSet::new();
    for entry in raw.packages {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            bail!("{} contains an empty package entry", path.display());
        }
        packages.insert(trimmed.to_owned());
    }
    let mut force = BTreeSet::new();
    for entry in raw.force {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            bail!("{} contains an empty force entry", path.display());
        }
        force.insert(trimmed.to_owned());
    }
    Ok(Manifest {
        packages: packages.into_iter().collect(),
        force: force.into_iter().collect(),
    })
}

pub fn write_manifest(path: &Path, packages: &BTreeMap<String, Installed>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let manifest = Manifest {
        packages: packages.keys().cloned().collect(),
        force: packages
            .iter()
            .filter(|(_, installed)| installed.force)
            .map(|(attr, _)| attr.clone())
            .collect(),
    };
    let body = toml::to_string(&manifest)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("staging {}", path.display()))?;
    file.as_file_mut().write_all(body.as_bytes())?;
    file.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

pub fn snapshot_manifest(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn restore_manifest(path: &Path, previous: Option<&[u8]>) -> Result<()> {
    match previous {
        Some(bytes) => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut file = tempfile::NamedTempFile::new_in(parent)
                .with_context(|| format!("staging {}", path.display()))?;
            file.as_file_mut().write_all(bytes)?;
            file.persist(path)
                .map_err(|e| e.error)
                .with_context(|| format!("restoring {}", path.display()))?;
        }
        None => match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        },
    }
    Ok(())
}

pub fn read_pin(data: &Path, n: u64) -> Result<Option<Pin>> {
    let path = data.join(format!("generations/{n}/{PIN_FILE}"));
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let pin: Pin = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(pin))
}

pub fn pin(data: &Path, n: u64, note: Option<String>) -> Result<()> {
    read_lock(data, n)?;
    let gen_dir = data.join(format!("generations/{n}"));
    let note = note.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    let body = toml::to_string(&Pin { note })?;
    let path = gen_dir.join(PIN_FILE);
    let mut file = tempfile::NamedTempFile::new_in(&gen_dir)
        .with_context(|| format!("staging {}", path.display()))?;
    std::io::Write::write_all(file.as_file_mut(), body.as_bytes())?;
    file.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

pub fn unpin(data: &Path, n: u64) -> Result<bool> {
    read_lock(data, n)?;
    let path = data.join(format!("generations/{n}/{PIN_FILE}"));
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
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

/// Realise both nixpkgs closures and tap payloads into `store` while the
/// caller holds `store_lock`, returning the full set of store paths in the closure.
pub fn realise_locked(
    fetcher: &impl Fetcher,
    cache: &BinaryCache,
    store: &Path,
    packages: &BTreeMap<String, Installed>,
    store_lock: &StoreLock,
) -> Result<BTreeSet<String>> {
    let nix_roots: Vec<String> = packages
        .values()
        .filter(|p| p.tap.is_none())
        .flat_map(|p| p.package.outputs().cloned())
        .collect();
    let mut closure = if nix_roots.is_empty() {
        BTreeSet::new()
    } else {
        fetch::install_locked(fetcher, cache, store, nix_roots, store_lock)?
    };
    for installed in packages.values() {
        if let Some(origin) = &installed.tap {
            let path = tap::install_locked(
                fetcher,
                store,
                &origin.tap,
                &origin.name,
                &origin.spec,
                store_lock,
            )?;
            closure.insert(path);
        }
    }
    Ok(closure)
}

#[allow(clippy::too_many_arguments)]
pub fn publish(
    data: &Path,
    store: &Path,
    packages: BTreeMap<String, Installed>,
    manifest: Option<&Path>,
    pin_spec: Option<Option<String>>,
    fetcher: &impl Fetcher,
    cache: &BinaryCache,
    ui: &mut Ui,
) -> Result<u64> {
    let store_lock = StoreLock::acquire(store)?;
    let store = store.canonicalize()?;
    ensure_store(data, &store)?;
    register_profile(data, &store)?;

    let base = data.join("generations");
    fs::create_dir_all(&base)?;
    let last = generations(data)?.last().copied().unwrap_or(0);
    let n = last.checked_add(1).context("generation number overflow")?;
    ui.err.fetched("Fetching the package closure", "");
    let closure = realise_locked(fetcher, cache, &store, &packages, &store_lock)?;
    let lock = Lock {
        packages,
        closure,
        store,
    };
    let tmp = tempfile::Builder::new().prefix(".tmp-").tempdir_in(base)?;
    let dest = tmp.path();
    let service = ui.err.style.cyan(crate::ui::SYM_SERVICE);
    ui.err
        .status(format_args!("{service} Building generation {n}"));
    profile::build(dest, &lock.store, &lock.packages, ui)?;
    fs::write(dest.join("lock.toml"), toml::to_string(&lock)?)?;
    if let Some(note) = pin_spec {
        let note = note.and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        fs::write(dest.join(PIN_FILE), toml::to_string(&Pin { note })?)?;
    }

    let generation = data.join(format!("generations/{n}"));
    fs::rename(dest, &generation)?;
    let previous_manifest = match manifest {
        Some(path) => {
            let previous = snapshot_manifest(path)?;
            if let Err(err) = write_manifest(path, &lock.packages) {
                let _ = fs::remove_dir_all(&generation);
                return Err(err);
            }
            Some((path, previous))
        }
        None => None,
    };
    if let Err(err) = switch(data, n) {
        if let Some((path, previous)) = previous_manifest {
            let _ = restore_manifest(path, previous.as_deref());
        }
        let _ = fs::remove_dir_all(generation);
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
    let _guard = StoreLock::acquire_existing(store)?;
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
    let mut pinned = BTreeSet::new();
    for &n in &generations {
        if read_pin(&data, n)?.is_some() {
            pinned.insert(n);
        }
    }
    let (kept, dead): (Vec<_>, Vec<_>) = generations
        .iter()
        .rev()
        .enumerate()
        .partition(|(i, n)| *i < keep || Some(**n) == current || pinned.contains(*n));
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
    match fs::read_dir(store.join(EPHEMERAL_ROOTS)) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let file = match OpenOptions::new().read(true).write(true).open(&path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
                };
                match file.try_lock() {
                    Err(TryLockError::WouldBlock) => {
                        let text = fs::read_to_string(&path)
                            .with_context(|| format!("reading {}", path.display()))?;
                        let root: EphemeralClosure = toml::from_str(&text)
                            .with_context(|| format!("parsing {}", path.display()))?;
                        closures.push(root.closure);
                    }
                    Ok(()) => {
                        if !dry_run {
                            let _ = fs::remove_file(&path);
                        }
                    }
                    Err(TryLockError::Error(e)) => {
                        return Err(e).with_context(|| format!("checking {}", path.display()));
                    }
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let paths = gc::unreachable(&store, closures)?;
    let action = if dry_run { "Would remove" } else { "Removed" };
    let mut reclaimed_bytes = 0u64;
    let dead_gens = dead.len();
    for (_, n) in dead {
        let gen_dir = data.join(format!("generations/{n}"));
        reclaimed_bytes = reclaimed_bytes.saturating_add(gc::path_size(&gen_dir)?);
        if !dry_run {
            fs::remove_dir_all(&gen_dir)?;
        }
        ui.out.symbol(
            crate::ui::SYM_REMOVED,
            format_args!("{action} generation {n}"),
        );
    }
    let store_bytes = if dry_run {
        gc::measure(&store, &paths)?
    } else {
        gc::remove(&store, &paths)?
    };
    reclaimed_bytes = reclaimed_bytes.saturating_add(store_bytes);
    if ui.out.verbose {
        for path in &paths {
            ui.out
                .symbol(crate::ui::SYM_REMOVED, format_args!("{action} {path}"));
        }
    }
    if dead_gens == 0 && paths.is_empty() {
        ui.done("Nothing to collect");
    } else {
        let verb = if dry_run {
            "Would reclaim"
        } else {
            "Reclaimed"
        };
        let mut parts = Vec::new();
        if !paths.is_empty() {
            parts.push(crate::ui::plural(paths.len(), "store path"));
        }
        if dead_gens > 0 {
            parts.push(crate::ui::plural(dead_gens, "generation"));
        }
        ui.done(format_args!(
            "{verb} {} ({})",
            format_bytes(reclaimed_bytes),
            parts.join(", ")
        ));
    }
    Ok(())
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

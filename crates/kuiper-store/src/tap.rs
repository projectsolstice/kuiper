use crate::catalog::Package;
use crate::fetch::Fetcher;
use crate::{Error, Result, STORE_DIR, StoreLock, nar, store_name};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SYMLINK_HOPS: usize = 40;

/// Supported upstream payload formats for tap packages.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TapFormat {
    #[serde(alias = "tar.gz", alias = "tgz")]
    TarGz,
    #[serde(alias = "tar.zst", alias = "tzst")]
    TarZst,
    Binary,
    #[serde(alias = "AppImage")]
    AppImage,
}

impl TapFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
            Self::Binary => "binary",
            Self::AppImage => "appimage",
        }
    }

    pub fn detect(url: &str) -> Self {
        let lower = url.to_ascii_lowercase();
        let path = lower.split(['?', '#']).next().unwrap_or(&lower);
        if path.ends_with(".tar.zst") || path.ends_with(".tzst") {
            Self::TarZst
        } else if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
            Self::TarGz
        } else if path.ends_with(".appimage") {
            Self::AppImage
        } else {
            Self::Binary
        }
    }
}

/// Optional desktop entry metadata for tap GUI applications (e.g. AppImages or tarballs).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TapDesktop {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default)]
    pub terminal: bool,
}

/// A single Renovate-friendly package definition inside `tap.toml`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TapPackage {
    /// Optional upstream repository (`owner/repo`) for Renovate datasources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub url: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<TapFormat>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub strip_components: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bin: BTreeMap<String, String>,
    /// Optional resource mappings from archive-relative source paths into
    /// `share/<dest>` (e.g. icons, `.desktop` files, shell completions).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub share: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<TapDesktop>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl TapPackage {
    pub fn resolved_format(&self) -> TapFormat {
        self.format.unwrap_or_else(|| TapFormat::detect(&self.url))
    }

    pub fn validate(&self, pkg_name: &str) -> Result<()> {
        if !valid_identifier(pkg_name) {
            return Err(Error::Invalid(format!(
                "invalid tap package name {pkg_name:?}"
            )));
        }
        if self.version.trim().is_empty() {
            return Err(Error::Invalid(format!("{pkg_name}: version is empty")));
        }
        if self.url.trim().is_empty() {
            return Err(Error::Invalid(format!("{pkg_name}: url is empty")));
        }
        validate_sha256(&self.sha256).map_err(|e| Error::Invalid(format!("{pkg_name}: {e}")))?;
        for (bin_name, rel_path) in &self.bin {
            if !valid_bin_name(bin_name) {
                return Err(Error::Invalid(format!(
                    "{pkg_name}: invalid binary name {bin_name:?}"
                )));
            }
            validate_rel_path(Path::new(rel_path)).map_err(|e| {
                Error::Invalid(format!("{pkg_name}: invalid bin target {rel_path:?}: {e}"))
            })?;
        }
        for (dest_rel, src_rel) in &self.share {
            validate_rel_path(Path::new(dest_rel)).map_err(|e| {
                Error::Invalid(format!("{pkg_name}: invalid share dest {dest_rel:?}: {e}"))
            })?;
            validate_rel_path(Path::new(src_rel)).map_err(|e| {
                Error::Invalid(format!("{pkg_name}: invalid share source {src_rel:?}: {e}"))
            })?;
        }
        Ok(())
    }

    /// Compute the deterministic `/nix/store/<hash>-tap-<tap>-<pkg>-<version>` path.
    pub fn store_path(&self, tap_name: &str, pkg_name: &str) -> Result<String> {
        if !valid_identifier(tap_name) {
            return Err(Error::Invalid(format!("invalid tap name {tap_name:?}")));
        }
        self.validate(pkg_name)?;
        let mut hasher = Sha256::new();
        hasher.update(b"kuiper-tap-v1\0");
        hasher.update(tap_name.as_bytes());
        hasher.update(b"\0");
        hasher.update(pkg_name.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.version.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.sha256.to_ascii_lowercase().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.resolved_format().as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.strip_components.to_le_bytes());
        for (k, v) in &self.bin {
            hasher.update(b"\0bin:");
            hasher.update(k.as_bytes());
            hasher.update(b"=");
            hasher.update(v.as_bytes());
        }
        for (k, v) in &self.share {
            hasher.update(b"\0share:");
            hasher.update(k.as_bytes());
            hasher.update(b"=");
            hasher.update(v.as_bytes());
        }
        if let Some(desktop) = &self.desktop {
            hasher.update(b"\0desktop:");
            hasher.update(desktop.name.as_bytes());
            if let Some(exec) = &desktop.exec {
                hasher.update(b"\0exec:");
                hasher.update(exec.as_bytes());
            }
            if let Some(icon) = &desktop.icon {
                hasher.update(b"\0icon:");
                hasher.update(icon.as_bytes());
            }
            if let Some(comment) = &desktop.comment {
                hasher.update(b"\0comment:");
                hasher.update(comment.as_bytes());
            }
            for cat in &desktop.categories {
                hasher.update(b"\0cat:");
                hasher.update(cat.as_bytes());
            }
            hasher.update(b"\0terminal:");
            hasher.update([u8::from(desktop.terminal)]);
        }
        let digest = hasher.finalize();
        // 20 bytes -> 32 nix32 characters, matching Nix's store hash length.
        let hash = nar::nix32(&digest[..20]);
        let label = sanitize_store_label(&format!("tap-{tap_name}-{pkg_name}-{}", self.version));
        let path = format!("{STORE_DIR}/{hash}-{label}");
        store_name(&path)?;
        Ok(path)
    }

    /// Convert to a [`Package`] for unified profile building, listing, and diffing.
    pub fn to_catalog_package(&self, tap_name: &str, pkg_name: &str) -> Result<Package> {
        let path = self.store_path(tap_name, pkg_name)?;
        let bins: Vec<String> = if !self.bin.is_empty() {
            self.bin.keys().cloned().collect()
        } else {
            vec![pkg_name.to_owned()]
        };
        let main_program = bins.first().cloned();
        Ok(Package {
            version: self.version.clone(),
            description: self.description.clone(),
            main_program,
            bin: bins,
            paths: vec![path],
            dev: None,
        })
    }
}

/// A parsed `tap.toml` manifest.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TapManifest {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub packages: BTreeMap<String, TapPackage>,
}

impl TapManifest {
    pub fn parse(text: &str) -> Result<Self> {
        let manifest: Self =
            toml::from_str(text).map_err(|e| Error::Invalid(format!("invalid tap.toml: {e}")))?;
        for (name, pkg) in &manifest.packages {
            pkg.validate(name)?;
        }
        Ok(manifest)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)?;
        Self::parse(&text)
    }

    pub fn refresh(fetcher: &impl Fetcher, url: &str, cache_path: Option<&Path>) -> Result<Self> {
        let mut bytes = Vec::new();
        fetcher
            .get(url)?
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(Error::Invalid(format!(
                "tap manifest from {url} exceeds {MAX_MANIFEST_BYTES} bytes"
            )));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::Invalid(format!("tap manifest from {url} is not valid UTF-8")))?;
        let manifest = Self::parse(&text)?;
        if let Some(path) = cache_path {
            save_manifest_text(path, &text)?;
        }
        Ok(manifest)
    }

    pub fn save_raw(path: &Path, manifest: &Self) -> Result<()> {
        let text = toml::to_string(manifest)
            .map_err(|e| Error::Invalid(format!("serializing tap manifest: {e}")))?;
        save_manifest_text(path, &text)
    }
}

fn save_manifest_text(path: &Path, text: &str) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(text.as_bytes())?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Realise a tap package into the immutable store while the caller holds [`StoreLock`].
/// Returns the realised `/nix/store/...` path.
pub fn install_locked(
    fetcher: &impl Fetcher,
    store: &Path,
    tap_name: &str,
    pkg_name: &str,
    pkg: &TapPackage,
    _lock: &StoreLock,
) -> Result<String> {
    let store_path = pkg.store_path(tap_name, pkg_name)?;
    let name = store_name(&store_path)?;
    let managed = store.join(crate::gc::MANAGED);
    let dest = store.join(name);

    match dest.symlink_metadata() {
        Ok(_) if managed.join(name).is_file() => return Ok(store_path),
        Ok(_) => {
            return Err(Error::Invalid(format!(
                "{tap_name}/{pkg_name}: unmanaged store path already exists at {}",
                dest.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    // Stream payload into a temporary file while hashing SHA-256.
    let mut download = tempfile::tempfile_in(store)?;
    let mut reader = fetcher.get(&pkg.url)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        download.write_all(&buf[..n])?;
    }
    let got_hex = hex_lower(&hasher.finalize());
    let expected_hex = pkg.sha256.trim().to_ascii_lowercase();
    if got_hex != expected_hex {
        return Err(Error::Invalid(format!(
            "{tap_name}/{pkg_name}: sha256 mismatch (expected {expected_hex}, got {got_hex})"
        )));
    }
    download.rewind()?;

    let tmp = tempfile::Builder::new()
        .prefix(".tmp-tap-")
        .tempdir_in(store)?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;

    let result = (|| -> Result<()> {
        match pkg.resolved_format() {
            TapFormat::TarGz => {
                let decoder = flate2::read::GzDecoder::new(download);
                unpack_tar(decoder, tmp.path(), pkg.strip_components)?;
            }
            TapFormat::TarZst => {
                let decoder = zstd::stream::read::Decoder::new(download)?;
                unpack_tar(decoder, tmp.path(), pkg.strip_components)?;
            }
            TapFormat::Binary => {
                let bin_dir = tmp.path().join("bin");
                fs::create_dir_all(&bin_dir)?;
                let bin_names = effective_bin_names(pkg, pkg_name);
                let primary = &bin_names[0];
                let target = bin_dir.join(primary);
                let mut out = File::create_new(&target)?;
                io::copy(&mut download, &mut out)?;
                out.set_permissions(fs::Permissions::from_mode(0o555))?;
                for alias in &bin_names[1..] {
                    symlink(primary, bin_dir.join(alias))?;
                }
            }
            TapFormat::AppImage => {
                let appimage_dir = tmp.path().join("lib/appimage");
                let bin_dir = tmp.path().join("bin");
                fs::create_dir_all(&appimage_dir)?;
                fs::create_dir_all(&bin_dir)?;
                let payload_name = format!("{pkg_name}.AppImage");
                let payload_path = appimage_dir.join(&payload_name);
                let mut out = File::create_new(&payload_path)?;
                io::copy(&mut download, &mut out)?;
                out.set_permissions(fs::Permissions::from_mode(0o555))?;

                let bin_names = effective_bin_names(pkg, pkg_name);
                let primary = &bin_names[0];
                let wrapper_path = bin_dir.join(primary);
                let escaped_dest =
                    shell_single_quote(&dest.join("lib/appimage").join(&payload_name));
                let wrapper = format!(
                    "#!/bin/sh\nif [ ! -e /dev/fuse ] || [ ! -r /dev/fuse ] || [ ! -w /dev/fuse ]; then\n  export APPIMAGE_EXTRACT_AND_RUN=1\nfi\nexec {escaped_dest} \"$@\"\n"
                );
                let mut wrapper_file = File::create_new(&wrapper_path)?;
                wrapper_file.write_all(wrapper.as_bytes())?;
                wrapper_file.set_permissions(fs::Permissions::from_mode(0o555))?;
                for alias in &bin_names[1..] {
                    symlink(primary, bin_dir.join(alias))?;
                }
            }
        }

        if matches!(pkg.resolved_format(), TapFormat::TarGz | TapFormat::TarZst)
            && !pkg.bin.is_empty()
        {
            let bin_dir = tmp.path().join("bin");
            ensure_safe_dir(tmp.path(), Path::new("bin"))?;
            for (bin_name, rel_target) in &pkg.bin {
                let src =
                    resolve_contained_file(tmp.path(), Path::new(rel_target)).map_err(|e| {
                        Error::Invalid(format!(
                            "{tap_name}/{pkg_name}: mapped binary {rel_target:?}: {e}"
                        ))
                    })?;
                fs::set_permissions(&src, fs::Permissions::from_mode(0o555))?;
                let link_path = bin_dir.join(bin_name);
                if link_path != src {
                    if link_path.symlink_metadata().is_ok() {
                        fs::remove_file(&link_path)?;
                    }
                    let rel_from_bin = Path::new("..").join(rel_target);
                    symlink(rel_from_bin, &link_path)?;
                }
            }
        }

        if matches!(pkg.resolved_format(), TapFormat::TarGz | TapFormat::TarZst)
            && !pkg.share.is_empty()
        {
            for (dest_rel, src_rel) in &pkg.share {
                let src = resolve_contained_file(tmp.path(), Path::new(src_rel)).map_err(|e| {
                    Error::Invalid(format!(
                        "{tap_name}/{pkg_name}: mapped share resource {src_rel:?}: {e}"
                    ))
                })?;
                let share_rel = Path::new("share").join(dest_rel);
                if let Some(parent) = share_rel.parent() {
                    ensure_safe_dir(tmp.path(), parent)?;
                }
                let target = tmp.path().join(&share_rel);
                if target != src {
                    if target.symlink_metadata().is_ok() {
                        fs::remove_file(&target)?;
                    }
                    fs::copy(&src, &target)?;
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o444))?;
                }
            }
        }

        if let Some(desktop) = &pkg.desktop {
            ensure_safe_dir(tmp.path(), Path::new("share/applications"))?;
            let default_exec = effective_bin_names(pkg, pkg_name)
                .into_iter()
                .next()
                .unwrap_or_else(|| pkg_name.to_owned());
            let exec = desktop.exec.as_deref().unwrap_or(&default_exec);
            let mut body = String::from("[Desktop Entry]\nType=Application\n");
            body.push_str(&format!("Name={}\n", desktop.name));
            body.push_str(&format!("Exec={exec}\n"));
            if let Some(comment) = &desktop.comment {
                body.push_str(&format!("Comment={comment}\n"));
            }
            if let Some(icon) = &desktop.icon {
                body.push_str(&format!("Icon={icon}\n"));
            }
            if !desktop.categories.is_empty() {
                body.push_str(&format!("Categories={};\n", desktop.categories.join(";")));
            }
            body.push_str(&format!(
                "Terminal={}\n",
                if desktop.terminal { "true" } else { "false" }
            ));
            let desktop_file = tmp
                .path()
                .join("share/applications")
                .join(format!("{pkg_name}.desktop"));
            fs::write(&desktop_file, body)?;
            fs::set_permissions(&desktop_file, fs::Permissions::from_mode(0o444))?;
        }

        nar::seal(tmp.path())?;
        fs::create_dir_all(&managed)?;
        let mut marker = tempfile::NamedTempFile::new_in(&managed)?;
        writeln!(marker, "tap-v1 {tap_name}/{pkg_name} {}", pkg.version)?;
        fs::rename(tmp.path(), &dest)?;
        marker.persist(managed.join(name)).map_err(|e| e.error)?;
        Ok(())
    })();

    match result {
        Ok(()) => {
            let _ = tmp.keep();
            Ok(store_path)
        }
        Err(e) => {
            let _ = nar::unseal(tmp.path());
            Err(e)
        }
    }
}

fn effective_bin_names(pkg: &TapPackage, pkg_name: &str) -> Vec<String> {
    if pkg.bin.is_empty() {
        vec![pkg_name.to_owned()]
    } else {
        pkg.bin.keys().cloned().collect()
    }
}

fn shell_single_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn unpack_tar(reader: impl Read, dest: &Path, strip_components: usize) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut symlinks = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.into_owned();
        let Some(rel) = strip_and_validate_path(&raw_path, strip_components)? else {
            continue;
        };
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            ensure_safe_dir(dest, &rel)?;
        } else if entry_type.is_file() {
            if let Some(parent) = rel.parent() {
                ensure_safe_dir(dest, parent)?;
            }
            let target = dest.join(&rel);
            if let Ok(meta) = target.symlink_metadata() {
                if meta.file_type().is_symlink() || meta.is_dir() {
                    return Err(Error::Invalid(format!(
                        "tar entry {} conflicts with existing non-file entry",
                        rel.display()
                    )));
                }
                fs::remove_file(&target)?;
            }
            let mode = entry.header().mode().unwrap_or(0o644);
            let exec = mode & 0o111 != 0;
            let mut out = File::create_new(&target)?;
            io::copy(&mut entry, &mut out)?;
            out.set_permissions(fs::Permissions::from_mode(if exec { 0o555 } else { 0o444 }))?;
        } else if entry_type.is_symlink() {
            let Some(link_target) = entry.link_name()? else {
                return Err(Error::Invalid(format!(
                    "tar symlink {} missing target",
                    rel.display()
                )));
            };
            validate_symlink_within_root(&rel, &link_target)?;
            if let Some(parent) = rel.parent() {
                ensure_safe_dir(dest, parent)?;
            }
            let target = dest.join(&rel);
            if target.symlink_metadata().is_ok() {
                return Err(Error::Invalid(format!(
                    "tar symlink {} conflicts with existing entry",
                    rel.display()
                )));
            }
            symlink(&link_target, &target)?;
            symlinks.push(rel);
        } else if entry_type.is_hard_link() {
            let Some(link_target) = entry.link_name()? else {
                return Err(Error::Invalid(format!(
                    "tar hardlink {} missing target",
                    rel.display()
                )));
            };
            let Some(rel_target) = strip_and_validate_path(&link_target, strip_components)? else {
                return Err(Error::Invalid(format!(
                    "tar hardlink {} target escapes stripped root",
                    rel.display()
                )));
            };
            if let Some(parent) = rel_target.parent() {
                ensure_no_symlink_ancestors(dest, parent)?;
            }
            let src = dest.join(&rel_target);
            let src_meta = src.symlink_metadata().map_err(|_| {
                Error::Invalid(format!(
                    "tar hardlink {} references missing target {}",
                    rel.display(),
                    rel_target.display()
                ))
            })?;
            if !src_meta.is_file() {
                return Err(Error::Invalid(format!(
                    "tar hardlink {} must target a regular file",
                    rel.display()
                )));
            }
            if let Some(parent) = rel.parent() {
                ensure_safe_dir(dest, parent)?;
            }
            let target = dest.join(&rel);
            if target.symlink_metadata().is_ok() {
                return Err(Error::Invalid(format!(
                    "tar hardlink {} conflicts with existing entry",
                    rel.display()
                )));
            }
            fs::hard_link(&src, &target)?;
        } else if entry_type.is_block_special()
            || entry_type.is_character_special()
            || entry_type.is_fifo()
        {
            return Err(Error::Invalid(format!(
                "tar contains unsupported special entry {}",
                rel.display()
            )));
        }
    }

    // Verify no extracted symlink chain escapes `dest`.
    for link_rel in symlinks {
        verify_symlink_chain_contained(dest, &link_rel)?;
    }
    Ok(())
}

/// Walk each prefix component of `rel` inside `root`, rejecting any symlink or
/// non-directory component, and create missing directories safely.
fn ensure_safe_dir(root: &Path, rel: &Path) -> Result<()> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                cur.push(part);
                match cur.symlink_metadata() {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(Error::Invalid(format!(
                            "tar extraction encountered symlink directory {}",
                            rel.display()
                        )));
                    }
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => {
                        return Err(Error::Invalid(format!(
                            "tar extraction encountered non-directory ancestor {}",
                            rel.display()
                        )));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&cur)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            _ => {
                return Err(Error::Invalid(format!(
                    "unsafe directory path {}",
                    rel.display()
                )));
            }
        }
    }
    Ok(())
}

fn ensure_no_symlink_ancestors(root: &Path, rel: &Path) -> Result<()> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                cur.push(part);
                match cur.symlink_metadata() {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(Error::Invalid(format!(
                            "symlink ancestor not allowed: {}",
                            rel.display()
                        )));
                    }
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => {
                        return Err(Error::Invalid(format!(
                            "non-directory ancestor: {}",
                            rel.display()
                        )));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            _ => {
                return Err(Error::Invalid(format!("unsafe path {}", rel.display())));
            }
        }
    }
    Ok(())
}

/// Follow symlink chains starting at `root/start_rel` without letting any step
/// escape `root` or exceed `MAX_SYMLINK_HOPS`.
fn verify_symlink_chain_contained(root: &Path, start_rel: &Path) -> Result<()> {
    let mut cur_rel = start_rel.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        let mut resolved = PathBuf::new();
        let mut followed = false;
        let components: Vec<_> = cur_rel.components().collect();
        for (idx, comp) in components.iter().enumerate() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => {
                    resolved.push(part);
                    let disk_path = root.join(&resolved);
                    match disk_path.symlink_metadata() {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            let target = fs::read_link(&disk_path)?;
                            if target.is_absolute() {
                                return Err(Error::Invalid(format!(
                                    "symlink {} escapes archive root",
                                    start_rel.display()
                                )));
                            }
                            resolved.pop();
                            let mut next = resolved.clone();
                            for tcomp in target.components() {
                                match tcomp {
                                    Component::CurDir => {}
                                    Component::Normal(p) => next.push(p),
                                    Component::ParentDir => {
                                        if !next.pop() {
                                            return Err(Error::Invalid(format!(
                                                "chained symlink {} escapes archive root",
                                                start_rel.display()
                                            )));
                                        }
                                    }
                                    Component::RootDir | Component::Prefix(_) => {
                                        return Err(Error::Invalid(format!(
                                            "symlink {} has absolute target",
                                            start_rel.display()
                                        )));
                                    }
                                }
                            }
                            for rest in &components[idx + 1..] {
                                next.push(rest.as_os_str());
                            }
                            cur_rel = next;
                            followed = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                        Err(e) => return Err(e.into()),
                    }
                }
                Component::ParentDir => {
                    if !resolved.pop() {
                        return Err(Error::Invalid(format!(
                            "symlink {} escapes archive root",
                            start_rel.display()
                        )));
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(Error::Invalid(format!(
                        "symlink {} escapes archive root",
                        start_rel.display()
                    )));
                }
            }
        }
        if !followed {
            return Ok(());
        }
    }
    Err(Error::Invalid(format!(
        "symlink loop detected at {}",
        start_rel.display()
    )))
}

/// Resolve `rel` inside `root` and confirm the canonical target is a regular
/// file strictly contained inside canonical `root`.
fn resolve_contained_file(root: &Path, rel: &Path) -> Result<PathBuf> {
    validate_rel_path(rel)?;
    let canon_root = root.canonicalize()?;
    let candidate = root.join(rel);
    let canon_target = candidate
        .canonicalize()
        .map_err(|_| Error::Invalid("not found in archive".into()))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(Error::Invalid("target escapes archive root".into()));
    }
    if !canon_target.is_file() {
        return Err(Error::Invalid("target is not a regular file".into()));
    }
    Ok(canon_target)
}

fn strip_and_validate_path(path: &Path, strip_components: usize) -> Result<Option<PathBuf>> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(p) => parts.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::Invalid(format!(
                    "unsafe path in tar archive: {}",
                    path.display()
                )));
            }
        }
    }
    if parts.len() <= strip_components {
        return Ok(None);
    }
    let mut out = PathBuf::new();
    for part in &parts[strip_components..] {
        out.push(part);
    }
    Ok(Some(out))
}

fn validate_symlink_within_root(link_rel: &Path, target: &Path) -> Result<()> {
    if target.is_absolute() {
        return Err(Error::Invalid(format!(
            "tar symlink {} has absolute target {}",
            link_rel.display(),
            target.display()
        )));
    }
    let mut depth: isize = link_rel
        .parent()
        .map(|p| p.components().count() as isize)
        .unwrap_or(0);
    for comp in target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(Error::Invalid(format!(
                        "tar symlink {} escapes archive root via {}",
                        link_rel.display(),
                        target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(Error::Invalid(format!(
                    "tar symlink {} has unsafe target {}",
                    link_rel.display(),
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

fn validate_rel_path(path: &Path) -> Result<()> {
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            _ => return Err(Error::Invalid("path must be relative without '..'".into())),
        }
    }
    if !has_normal {
        return Err(Error::Invalid("path is empty".into()));
    }
    Ok(())
}

pub fn valid_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_bin_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\0', '\n', '\r'])
}

fn validate_sha256(hex: &str) -> Result<()> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Invalid(format!(
            "invalid sha256 {hex:?}: expected 64 hex characters"
        )));
    }
    Ok(())
}

fn sanitize_store_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"+-._?=".contains(&b) {
            out.push(b as char);
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "tap".to_owned()
    } else {
        out
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct MemFetcher(BTreeMap<String, Vec<u8>>);

    impl Fetcher for MemFetcher {
        fn get(&self, url: &str) -> Result<Box<dyn Read>> {
            self.0
                .get(url)
                .cloned()
                .map(|b| Box::new(Cursor::new(b)) as Box<dyn Read>)
                .ok_or_else(|| Error::Invalid(format!("missing {url}")))
        }
    }

    fn make_tar_gz(entries: &[(&str, &[u8], u32)]) -> Result<Vec<u8>> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            for (path, data, mode) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(*mode);
                header.set_cksum();
                builder.append_data(&mut header, path, *data)?;
            }
            builder.finish()?;
        }
        Ok(encoder.finish()?)
    }

    #[test]
    fn parses_tap_manifest_and_realises_tar_gz_share_and_appimage() -> Result<()> {
        let archive = make_tar_gz(&[
            ("mytool-1.0/mytool", b"#!/bin/sh\necho hi\n", 0o755),
            ("mytool-1.0/assets/mytool.png", b"PNG", 0o644),
        ])?;
        let archive_sha = hex_lower(&Sha256::digest(&archive));
        let appimage = b"#!/bin/sh\necho appimage\n".to_vec();
        let appimage_sha = hex_lower(&Sha256::digest(&appimage));

        let toml_text = format!(
            r#"
description = "Test tap"

[packages.mytool]
repo = "owner/mytool"
version = "1.0.0"
description = "A CLI tool"
url = "https://example.com/mytool-1.0.0.tar.gz"
sha256 = "{archive_sha}"
strip_components = 1
[packages.mytool.bin]
mytool = "mytool"
[packages.mytool.share]
"icons/hicolor/256x256/apps/mytool.png" = "assets/mytool.png"

[packages.antigravity]
repo = "owner/antigravity"
version = "2.0.0"
description = "Antigravity Desktop"
url = "https://example.com/Antigravity-2.0.0.AppImage"
sha256 = "{appimage_sha}"
[packages.antigravity.bin]
antigravity = "antigravity"
ag = "antigravity"
[packages.antigravity.desktop]
name = "Antigravity"
comment = "AI IDE"
categories = ["Development"]
terminal = false
"#
        );

        let manifest = TapManifest::parse(&toml_text)?;
        assert_eq!(manifest.packages.len(), 2);

        let fetcher = MemFetcher(BTreeMap::from([
            ("https://example.com/mytool-1.0.0.tar.gz".into(), archive),
            (
                "https://example.com/Antigravity-2.0.0.AppImage".into(),
                appimage,
            ),
        ]));

        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        let lock = StoreLock::acquire(&store)?;

        let p1 = install_locked(
            &fetcher,
            &store,
            "personal",
            "mytool",
            &manifest.packages["mytool"],
            &lock,
        )?;
        let n1 = store_name(&p1)?;
        assert!(store.join(n1).join("bin/mytool").exists());
        assert_eq!(
            fs::read(
                store
                    .join(n1)
                    .join("share/icons/hicolor/256x256/apps/mytool.png")
            )?,
            b"PNG"
        );
        assert!(store.join(crate::gc::MANAGED).join(n1).is_file());

        let p2 = install_locked(
            &fetcher,
            &store,
            "personal",
            "antigravity",
            &manifest.packages["antigravity"],
            &lock,
        )?;
        let n2 = store_name(&p2)?;
        assert!(
            store
                .join(n2)
                .join("lib/appimage/antigravity.AppImage")
                .is_file()
        );
        assert!(store.join(n2).join("bin/ag").exists());
        assert!(store.join(n2).join("bin/antigravity").exists());
        let wrapper = fs::read_to_string(store.join(n2).join("bin/ag"))?;
        assert!(wrapper.contains("APPIMAGE_EXTRACT_AND_RUN=1"));
        let desktop = fs::read_to_string(
            store
                .join(n2)
                .join("share/applications/antigravity.desktop"),
        )?;
        assert!(desktop.contains("Name=Antigravity\n"));
        assert!(desktop.contains("Comment=AI IDE\n"));

        // Changing desktop metadata changes the deterministic store path.
        let mut modified = manifest.packages["antigravity"].clone();
        if let Some(d) = &mut modified.desktop {
            d.comment = Some("Updated IDE".into());
        }
        assert_ne!(modified.store_path("personal", "antigravity")?, p2);

        // Verify GC can collect tap store paths cleanly.
        let dead = crate::gc::unreachable(&store, [])?;
        assert!(dead.contains(&p1));
        assert!(dead.contains(&p2));
        let reclaimed = crate::gc::remove(&store, &dead)?;
        assert!(reclaimed > 0);
        assert!(!store.join(n1).exists());
        assert!(!store.join(n2).exists());
        Ok(())
    }

    #[test]
    fn rejects_chained_symlink_escape_and_unmanaged_collision_and_oversized_manifest() -> Result<()>
    {
        // 1. Chained symlink escape in tar archive:
        // a/b/c -> ../.. (points to a)
        // escape -> a/b/c/../../outside (lexically depth >= 0, but resolves outside root!)
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let mut h1 = tar::Header::new_gnu();
            h1.set_entry_type(tar::EntryType::Symlink);
            h1.set_size(0);
            h1.set_cksum();
            builder.append_link(&mut h1, "a/b/c", "../..")?;

            let mut h2 = tar::Header::new_gnu();
            h2.set_entry_type(tar::EntryType::Symlink);
            h2.set_size(0);
            h2.set_cksum();
            builder.append_link(&mut h2, "a/b/c/escape", "payload")?;
            builder.finish()?;
        }
        let evil_tar = encoder.finish()?;
        let evil_sha = hex_lower(&Sha256::digest(&evil_tar));
        let evil_pkg = TapPackage {
            repo: None,
            version: "1.0".into(),
            description: String::new(),
            url: "https://example.com/evil.tar.gz".into(),
            sha256: evil_sha,
            format: Some(TapFormat::TarGz),
            strip_components: 0,
            bin: BTreeMap::new(),
            share: BTreeMap::new(),
            desktop: None,
        };
        let fetcher = MemFetcher(BTreeMap::from([
            ("https://example.com/evil.tar.gz".into(), evil_tar),
            (
                "https://example.com/huge.toml".into(),
                vec![b' '; (MAX_MANIFEST_BYTES + 16) as usize],
            ),
        ]));
        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        let lock = StoreLock::acquire(&store)?;
        assert!(install_locked(&fetcher, &store, "personal", "evil", &evil_pkg, &lock).is_err());

        // 2. Oversized manifest is rejected explicitly.
        assert!(TapManifest::refresh(&fetcher, "https://example.com/huge.toml", None).is_err());

        // 3. Unmanaged destination collision fails closed without marking managed.
        let good_bin = b"#!/bin/sh\n".to_vec();
        let good_pkg = TapPackage {
            repo: None,
            version: "1.0".into(),
            description: String::new(),
            url: "https://example.com/good".into(),
            sha256: hex_lower(&Sha256::digest(&good_bin)),
            format: Some(TapFormat::Binary),
            strip_components: 0,
            bin: BTreeMap::new(),
            share: BTreeMap::new(),
            desktop: None,
        };
        let dest_path = good_pkg.store_path("personal", "good")?;
        let dest_name = store_name(&dest_path)?;
        fs::create_dir_all(store.join(dest_name))?;
        let good_fetcher = MemFetcher(BTreeMap::from([(
            "https://example.com/good".into(),
            good_bin,
        )]));
        assert!(
            install_locked(&good_fetcher, &store, "personal", "good", &good_pkg, &lock).is_err()
        );
        assert!(!store.join(crate::gc::MANAGED).join(dest_name).exists());
        Ok(())
    }

    #[test]
    fn rejects_sha256_mismatch() -> Result<()> {
        let payload = b"tampered".to_vec();
        let pkg = TapPackage {
            repo: None,
            version: "1.0.0".into(),
            description: String::new(),
            url: "https://example.com/tool".into(),
            sha256: "0".repeat(64),
            format: Some(TapFormat::Binary),
            strip_components: 0,
            bin: BTreeMap::new(),
            share: BTreeMap::new(),
            desktop: None,
        };
        let fetcher = MemFetcher(BTreeMap::from([(
            "https://example.com/tool".into(),
            payload,
        )]));
        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        let lock = StoreLock::acquire(&store)?;
        assert!(install_locked(&fetcher, &store, "personal", "tool", &pkg, &lock).is_err());
        assert!(
            fs::read_dir(&store)?
                .filter_map(std::result::Result::ok)
                .all(|e| e.file_name() == crate::STORE_LOCK)
        );
        Ok(())
    }
}

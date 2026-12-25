use crate::state::TapOrigin;
use crate::ui::Problem;
use anyhow::{Context, Result, bail};
use kuiper_store::catalog::Package;
use kuiper_store::fetch::Fetcher;
use kuiper_store::tap::{TapManifest, TapPackage, valid_identifier};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub const TAPS_FILE: &str = "taps.toml";

/// A package resolved from either `nixpkgs` or a configured tap.
#[derive(Clone, Debug)]
pub struct ResolvedPackage {
    pub key: String,
    pub package: Package,
    pub tap: Option<TapOrigin>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TapEntry {
    pub url: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TapsConfig {
    #[serde(default)]
    pub taps: BTreeMap<String, TapEntry>,
}

pub fn config_path(config: &Path) -> PathBuf {
    config.join(TAPS_FILE)
}

pub fn cache_path(data: &Path, name: &str) -> PathBuf {
    data.join("taps").join(format!("{name}.toml"))
}

pub fn read_config(config: &Path) -> Result<TapsConfig> {
    let path = config_path(config);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(TapsConfig::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let cfg: TapsConfig =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    for name in cfg.taps.keys() {
        validate_tap_name(name)?;
    }
    Ok(cfg)
}

pub fn write_config(config: &Path, cfg: &TapsConfig) -> Result<()> {
    let path = config_path(config);
    fs::create_dir_all(config).with_context(|| format!("creating {}", config.display()))?;
    let body = toml::to_string(cfg)?;
    let mut file = tempfile::NamedTempFile::new_in(config)
        .with_context(|| format!("staging {}", path.display()))?;
    file.as_file_mut().write_all(body.as_bytes())?;
    file.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

pub fn validate_tap_name(name: &str) -> Result<()> {
    if !valid_identifier(name) || name.eq_ignore_ascii_case("nixpkgs") {
        bail!("invalid tap name {name:?}");
    }
    Ok(())
}

/// Parse `<owner>/<repo>[@<ref>]` or an explicit `http(s)://.../tap.toml` URL.
pub fn parse_spec(spec: &str, name_override: Option<&str>) -> Result<(String, String)> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("tap spec cannot be empty");
    }
    let (derived_name, url) = if spec.starts_with("https://") || spec.starts_with("http://") {
        let derived = spec
            .trim_end_matches('/')
            .rsplit('/')
            .find(|seg| !seg.is_empty() && !seg.ends_with(".toml"))
            .unwrap_or("custom")
            .to_ascii_lowercase();
        (sanitize_name(&derived), spec.to_owned())
    } else {
        let (repo_part, branch) = match spec.split_once('@') {
            Some((r, b)) if !b.trim().is_empty() => (r.trim(), b.trim()),
            Some(_) => bail!("invalid tap spec {spec:?}: empty ref after '@'"),
            None => (spec, "main"),
        };
        let Some((owner, repo)) = repo_part.split_once('/') else {
            bail!("invalid tap spec {spec:?}: expected <owner>/<repo> or an http(s) URL");
        };
        if owner.is_empty() || repo.is_empty() || repo.contains('/') {
            bail!("invalid tap spec {spec:?}: expected <owner>/<repo>");
        }
        let short = repo
            .strip_prefix("kuiper-tap-")
            .or_else(|| repo.strip_prefix("kuiper-"))
            .filter(|s| !s.is_empty())
            .unwrap_or(repo);
        let url = format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/tap.toml");
        (sanitize_name(&short.to_ascii_lowercase()), url)
    };
    let name = match name_override {
        Some(n) => n.trim().to_owned(),
        None => derived_name,
    };
    validate_tap_name(&name)?;
    Ok((name, url))
}

fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    cleaned.trim_matches(['-', '_', '.']).to_owned()
}

pub fn load_all(
    data: &Path,
    config: &Path,
    fetcher: &impl Fetcher,
    refresh: bool,
    save: bool,
) -> Result<BTreeMap<String, TapManifest>> {
    let cfg = read_config(config)?;
    let mut manifests = BTreeMap::new();
    for (name, entry) in cfg.taps {
        let cached = cache_path(data, &name);
        let manifest = if !refresh && cached.exists() {
            TapManifest::load(&cached).with_context(|| format!("loading tap {name}"))?
        } else {
            TapManifest::refresh(fetcher, &entry.url, save.then_some(cached.as_path()))
                .with_context(|| format!("refreshing tap {name} from {}", entry.url))?
        };
        manifests.insert(name, manifest);
    }
    Ok(manifests)
}

fn build_resolved(tap_name: &str, pkg_name: &str, spec: &TapPackage) -> Result<ResolvedPackage> {
    let package = spec.to_catalog_package(tap_name, pkg_name)?;
    Ok(ResolvedPackage {
        key: format!("{tap_name}/{pkg_name}"),
        package,
        tap: Some(TapOrigin {
            tap: tap_name.to_owned(),
            name: pkg_name.to_owned(),
            spec: spec.clone(),
        }),
    })
}

/// Resolve a package reference against configured taps.
/// Supports explicit `<tap>/<pkg>` as well as unqualified `<pkg>` or binary name.
pub fn resolve(
    taps: &BTreeMap<String, TapManifest>,
    query: &str,
) -> Result<Option<ResolvedPackage>> {
    if let Some((tap_name, pkg_query)) = query.split_once('/') {
        let Some(manifest) = taps.get(tap_name) else {
            let problem = Problem::new(format!("Unknown tap {tap_name:?}"))
                .fix("List configured taps:", "kuiper tap list");
            return Err(problem.into());
        };
        if let Some((pkg_name, spec)) = manifest.packages.get_key_value(pkg_query) {
            return Ok(Some(build_resolved(tap_name, pkg_name, spec)?));
        }
        let bin_matches: Vec<_> = manifest
            .packages
            .iter()
            .filter(|(_, spec)| spec.bin.contains_key(pkg_query))
            .collect();
        if let [(pkg_name, spec)] = bin_matches.as_slice() {
            return Ok(Some(build_resolved(tap_name, pkg_name, spec)?));
        }
        let problem = Problem::new(format!("No package {pkg_query:?} in tap {tap_name:?}")).fix(
            "Search available packages:",
            format!("kuiper search {pkg_query}"),
        );
        return Err(problem.into());
    }

    // Unqualified: check exact package name across taps first, then binary names.
    for exact in [true, false] {
        let mut matches = Vec::new();
        for (tap_name, manifest) in taps {
            for (pkg_name, spec) in &manifest.packages {
                let matched = if exact {
                    pkg_name == query
                } else {
                    spec.bin.contains_key(query)
                };
                if matched {
                    matches.push((tap_name, pkg_name, spec));
                }
            }
        }
        if matches.len() == 1 {
            let (tap_name, pkg_name, spec) = matches[0];
            return Ok(Some(build_resolved(tap_name, pkg_name, spec)?));
        }
        if matches.len() > 1 {
            let names: Vec<_> = matches
                .iter()
                .map(|(tap, pkg, _)| format!("{tap}/{pkg}"))
                .collect();
            let problem = Problem::new(format!(
                "{query} is ambiguous across taps: {}",
                names.join(", ")
            ))
            .fix(
                "Specify the tap explicitly:",
                format!("kuiper add {}", names[0]),
            );
            return Err(problem.into());
        }
    }
    Ok(None)
}

pub fn search(taps: &BTreeMap<String, TapManifest>, query: &str) -> Result<Vec<(String, Package)>> {
    let q = query.to_ascii_lowercase();
    let mut results = Vec::new();
    for (tap_name, manifest) in taps {
        for (pkg_name, spec) in &manifest.packages {
            let qualified = format!("{tap_name}/{pkg_name}");
            let matched = qualified.to_ascii_lowercase().contains(&q)
                || spec.description.to_ascii_lowercase().contains(&q)
                || spec.bin.keys().any(|b| b.to_ascii_lowercase().contains(&q));
            if matched {
                results.push((qualified, spec.to_catalog_package(tap_name, pkg_name)?));
            }
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_and_url_tap_specs() -> Result<()> {
        let (name, url) = parse_spec("projectsolstice/kuiper-tap-apps", None)?;
        assert_eq!(name, "apps");
        assert_eq!(
            url,
            "https://raw.githubusercontent.com/projectsolstice/kuiper-tap-apps/main/tap.toml"
        );

        let (name, url) = parse_spec("sid/my-tap@dev", Some("personal"))?;
        assert_eq!(name, "personal");
        assert_eq!(
            url,
            "https://raw.githubusercontent.com/sid/my-tap/dev/tap.toml"
        );

        let (name, url) = parse_spec("https://example.org/taps/gaming/tap.toml", None)?;
        assert_eq!(name, "gaming");
        assert_eq!(url, "https://example.org/taps/gaming/tap.toml");

        assert!(parse_spec("bad-spec", None).is_err());
        assert!(parse_spec("owner/repo", Some("nixpkgs")).is_err());
        Ok(())
    }
}

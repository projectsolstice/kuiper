use crate::state::Installed;
use crate::ui::Ui;
use anyhow::{Context, Result, bail};
use kuiper_store::{STORE_DIR, store_name};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

pub fn build(
    generation: &Path,
    store: &Path,
    packages: &BTreeMap<String, Installed>,
    ui: &mut Ui,
) -> Result<()> {
    for dir in [
        "bin",
        "shims",
        "include",
        "lib/pkgconfig",
        "share",
        "share/applications",
    ] {
        fs::create_dir_all(generation.join(dir))?;
    }
    for (attr, package) in packages {
        let runtime_lib = package
            .package
            .paths
            .iter()
            .map(|p| Ok(store.join(store_name(p)?).join("lib")))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .find(|p| p.is_dir());
        for output in package.package.outputs() {
            let name = store_name(output)?;
            let output = store.join(name);
            expose_bins(generation, &output, package.force, ui)?;
            if !blocked(attr) && !blocked(&name[33..]) {
                merge(&output.join("include"), &generation.join("include"))?;
                expose_libs(&output.join("lib"), &generation.join("lib"))?;
                for dir in ["lib/pkgconfig", "share/pkgconfig"] {
                    for pc in entries(&output.join(dir))? {
                        let name = pc.file_name();
                        let Some(stem) = pc
                            .path()
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::to_owned)
                        else {
                            continue;
                        };
                        let dest = generation.join("lib/pkgconfig").join(name);
                        if pc.path().extension().is_some_and(|ext| ext == "pc")
                            && pc.metadata().is_ok_and(|m| m.is_file())
                            && !blocked_pc(&stem)
                            && !dest.exists()
                        {
                            let text = fs::read_to_string(pc.path())?;
                            let fallback =
                                runtime_lib.clone().unwrap_or_else(|| output.join("lib"));
                            let text = rewrite_pc(&text, &output.join(dir), &fallback, store)
                                .with_context(|| format!("rewriting {}", pc.path().display()))?;
                            fs::write(dest, text)?;
                        }
                    }
                }
            }
            expose_desktop_entries(
                &output.join("share/applications"),
                &generation.join("share/applications"),
            )?;
            merge(&output.join("share"), &generation.join("share"))?;
        }
    }
    Ok(())
}

fn expose_bins(generation: &Path, output: &Path, force: bool, ui: &mut Ui) -> Result<()> {
    for entry in entries(&output.join("bin"))? {
        let name = entry.file_name();
        if name.as_bytes().starts_with(b".") || name.as_bytes().contains(&b'\n') {
            continue;
        }
        let path = entry.path();
        if !fs::metadata(&path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
            continue;
        }
        if !force && Path::new("/usr/bin").join(&name).exists() {
            ui.warn(format_args!(
                "Skipping {} because /usr/bin already provides it. Use --force to expose the kuiper copy.",
                name.to_string_lossy()
            ));
            continue;
        }
        let link = generation.join("bin").join(&name);
        if link.exists() {
            ui.warn(format_args!(
                "Skipping {} because another kuiper package provides it.",
                name.to_string_lossy()
            ));
            continue;
        }
        let local = generation.join(".shim");
        if !local.exists() {
            let shim = match std::env::var_os("KUIPER_SHIM") {
                Some(path) => PathBuf::from(path),
                None => std::env::current_exe()?.with_file_name("kuiper-shim"),
            };
            fs::copy(&shim, &local).with_context(|| format!("copying shim {}", shim.display()))?;
        }
        fs::hard_link(&local, link)?;
        let mut record = path.as_os_str().as_bytes().to_vec();
        record.push(b'\n');
        fs::write(generation.join("shims").join(name), record)?;
    }
    Ok(())
}

fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            let mut entries = entries.collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(fs::DirEntry::file_name);
            Ok(entries)
        }
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.display())),
    }
}

fn expose_desktop_entries(source: &Path, dest: &Path) -> Result<()> {
    for entry in entries(source)? {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "desktop")
            && fs::metadata(&path).is_ok_and(|m| m.is_file())
        {
            let target = dest.join(entry.file_name());
            if target.symlink_metadata().is_err() {
                symlink(path, target)?;
            }
        }
    }
    Ok(())
}

fn merge(source: &Path, dest: &Path) -> Result<()> {
    for entry in entries(source)? {
        let target = dest.join(entry.file_name());
        let existing = target.symlink_metadata();
        if entry.file_type()?.is_dir() {
            match existing {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => fs::create_dir(&target)?,
                Err(e) => return Err(e.into()),
            }
            merge(&entry.path(), &target)?;
        } else {
            match existing {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => symlink(entry.path(), target)?,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

fn expose_libs(source: &Path, dest: &Path) -> Result<()> {
    for entry in entries(source)? {
        if entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains(".so") || blocked_lib(name_str) {
            continue;
        }
        let target = dest.join(&name);
        if target.symlink_metadata().is_err() {
            symlink(entry.path(), target)?;
        }
    }
    Ok(())
}

fn blocked_lib(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "libc.so",
        "libm.so",
        "libdl.so",
        "libpthread.so",
        "librt.so",
        "libresolv.so",
        "ld-linux",
        "libgl.so",
        "libegl.so",
        "libglx.so",
        "libgles",
        "libopengl.so",
        "libgldispatch.so",
        "libvulkan.so",
        "libgbm.so",
        "libdrm.so",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn blocked(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["glibc", "ld-linux", "mesa", "libglvnd", "vulkan-loader"]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|tail| tail.is_empty() || tail.starts_with(['-', '.', '_']))
        })
}

fn blocked_pc(name: &str) -> bool {
    blocked(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "gl" | "egl" | "glx" | "glesv1_cm" | "glesv2" | "opengl" | "gbm" | "dri" | "vulkan"
        )
}

fn rewrite_pc(text: &str, original: &Path, fallback: &Path, store: &Path) -> Result<String> {
    let store = store
        .to_str()
        .context("pkg-config needs a UTF-8 store path")?;
    let original = original
        .to_str()
        .context("pkg-config needs a UTF-8 output path")?;
    let text = text
        .replace(&format!("{STORE_DIR}/"), &format!("{store}/"))
        .replace("${pcfiledir}", original);
    let vars: BTreeMap<_, _> = text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            (!key.contains(':')).then_some((key.trim(), value.trim()))
        })
        .collect();
    let mut libdir = vars.get("libdir").copied().unwrap_or("").to_owned();
    for _ in 0..vars.len() {
        let Some((before, variable)) = libdir.split_once("${") else {
            break;
        };
        let Some((name, after)) = variable.split_once('}') else {
            break;
        };
        let Some(value) = vars.get(name) else {
            break;
        };
        libdir = format!("{before}{value}{after}");
    }
    let use_fallback = !Path::new(&libdir).starts_with(store) || libdir.contains("${");
    if use_fallback {
        libdir = fallback
            .to_str()
            .context("pkg-config needs a UTF-8 library path")?
            .to_owned();
    }
    if libdir.contains([',', '\n', '\r']) {
        bail!("invalid pkg-config rpath {libdir:?}");
    }
    let libdir = libdir.replace('\\', "\\\\").replace(' ', "\\ ");
    let rpath = format!("-Wl,-rpath,{libdir}");
    let mut out = String::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        out.push_str(line);
        if line.starts_with("Libs:") {
            let mut line = line;
            while line.ends_with('\\') && lines.peek().is_some() {
                line = lines.next().unwrap_or_default();
                out.push('\n');
                out.push_str(line);
            }
            if use_fallback {
                out.push_str(&format!(" -L{libdir}"));
            }
            out.push(' ');
            out.push_str(&rpath);
        }
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_split_output_and_pcfiledir() -> Result<()> {
        let pc = "prefix=/nix/store/runtime\nlibdir=${prefix}/lib\nincludedir=${pcfiledir}/../../include\nLibs: -L${libdir} -lx\nLibs.private: -lm";
        let output = rewrite_pc(
            pc,
            Path::new("/tmp/store/dev/lib/pkgconfig"),
            Path::new("/fallback/lib"),
            Path::new("/tmp/store"),
        )?;
        assert!(output.contains("prefix=/tmp/store/runtime\n"));
        assert!(output.contains("includedir=/tmp/store/dev/lib/pkgconfig/../../include\n"));
        assert!(output.contains("Libs: -L${libdir} -lx -Wl,-rpath,/tmp/store/runtime/lib\n"));
        assert!(output.contains("Libs.private: -lm\n"));
        Ok(())
    }

    #[test]
    fn falls_back_to_runtime_lib() -> Result<()> {
        let pc = "Name: x\nLibs: -lx \\\n -lm\n";
        let output = rewrite_pc(
            pc,
            Path::new("/dev"),
            Path::new("/tmp/runtime lib"),
            Path::new("/nix/store"),
        )?;
        assert!(output.contains(" -lm -L/tmp/runtime\\ lib -Wl,-rpath,/tmp/runtime\\ lib\n"));
        Ok(())
    }

    #[test]
    fn blocks_host_abi_outputs_and_pc_aliases() {
        for name in [
            "glibc-2.42-dev",
            "ld-linux",
            "mesa.dev",
            "libglvnd",
            "vulkan-loader-1",
        ] {
            assert!(blocked(name), "{name}");
        }
        for name in ["gl", "egl", "vulkan", "mesa"] {
            assert!(blocked_pc(name), "{name}");
        }
        for name in ["vulkan-headers", "sdl3", "xkbcommon", "glib"] {
            assert!(!blocked_pc(name), "{name}");
        }
        assert!(blocked_lib("libc.so.6"));
        assert!(blocked_lib("libvulkan.so.1"));
        assert!(blocked_lib("libGL.so.1"));
        assert!(!blocked_lib("libxkbcommon.so.0"));
        assert!(!blocked_lib("libSDL3.so.0"));
    }

    #[test]
    fn exposes_desktop_entries_from_multiple_packages_and_symlinked_dirs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        let pkg_a = store.join("00000000000000000000000000000000-app-a-1");
        let pkg_b = store.join("11111111111111111111111111111111-app-b-1");
        let real_b_apps = tmp.path().join("real-b-apps");
        fs::create_dir_all(pkg_a.join("share/applications"))?;
        fs::create_dir_all(pkg_b.join("share"))?;
        fs::create_dir_all(&real_b_apps)?;
        fs::write(
            pkg_a.join("share/applications/a.desktop"),
            "[Desktop Entry]\nName=A\n",
        )?;
        fs::write(real_b_apps.join("b.desktop"), "[Desktop Entry]\nName=B\n")?;
        symlink(&real_b_apps, pkg_b.join("share/applications"))?;

        let generation = tmp.path().join("gen");
        let packages = BTreeMap::from([
            (
                "app-a".into(),
                Installed {
                    package: kuiper_store::catalog::Package {
                        version: "1".into(),
                        description: String::new(),
                        main_program: None,
                        bin: vec![],
                        paths: vec!["/nix/store/00000000000000000000000000000000-app-a-1".into()],
                        dev: None,
                    },
                    force: false,
                },
            ),
            (
                "app-b".into(),
                Installed {
                    package: kuiper_store::catalog::Package {
                        version: "1".into(),
                        description: String::new(),
                        main_program: None,
                        bin: vec![],
                        paths: vec!["/nix/store/11111111111111111111111111111111-app-b-1".into()],
                        dev: None,
                    },
                    force: false,
                },
            ),
        ]);
        let mut ui = Ui::plain(
            crate::ui::SharedBuf::default(),
            crate::ui::SharedBuf::default(),
        );
        build(&generation, &store, &packages, &mut ui)?;
        assert_eq!(
            fs::read_to_string(generation.join("share/applications/a.desktop"))?,
            "[Desktop Entry]\nName=A\n"
        );
        assert_eq!(
            fs::read_to_string(generation.join("share/applications/b.desktop"))?,
            "[Desktop Entry]\nName=B\n"
        );
        Ok(())
    }
}

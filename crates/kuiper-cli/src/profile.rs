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
        "lib/cmake",
        "share",
        "share/applications",
        "share/vulkan/explicit_layer.d",
        "share/vulkan/implicit_layer.d",
    ] {
        fs::create_dir_all(generation.join(dir))?;
    }
    for (attr, package) in packages {
        let runtime_libs: Vec<PathBuf> = package
            .package
            .paths
            .iter()
            .map(|p| Ok(store.join(store_name(p)?).join("lib")))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|p| p.is_dir())
            .collect();
        let runtime_lib = runtime_libs.first().cloned();
        let tap_blocked = package.tap.as_ref().is_some_and(|t| blocked(&t.name));
        for output in package.package.outputs() {
            let name = store_name(output)?;
            let output = store.join(name);
            expose_bins(generation, &output, package.force, ui)?;
            if !blocked(attr) && !tap_blocked && !blocked(&name[33..]) {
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
                for dir in ["lib/cmake", "share/cmake"] {
                    expose_cmake(
                        &output.join(dir),
                        &generation.join(dir),
                        store,
                        runtime_lib.as_deref(),
                    )?;
                }
                for dir in [
                    "share/vulkan/explicit_layer.d",
                    "share/vulkan/implicit_layer.d",
                ] {
                    expose_vulkan_layers(
                        &output.join(dir),
                        &generation.join(dir),
                        &output,
                        &runtime_libs,
                        store,
                        ui,
                    )?;
                }
            }
            expose_desktop_entries(
                &output.join("share/applications"),
                &generation.join("share/applications"),
            )?;
            merge_share(&output.join("share"), &generation.join("share"))?;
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

fn merge_share(source: &Path, dest: &Path) -> Result<()> {
    for entry in entries(source)? {
        let name = entry.file_name();
        if matches!(name.to_str(), Some("pkgconfig" | "cmake" | "vulkan")) {
            continue;
        }
        let target = dest.join(&name);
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

fn expose_cmake(
    source: &Path,
    dest: &Path,
    store: &Path,
    runtime_lib: Option<&Path>,
) -> Result<()> {
    if entries(source)?.is_empty() {
        return Ok(());
    }
    let store_str = store
        .to_str()
        .context("CMake metadata needs a UTF-8 store path")?;
    let runtime_lib_str = runtime_lib
        .map(|p| p.to_str().context("CMake runtime lib needs a UTF-8 path"))
        .transpose()?;
    expose_cmake_tree(source, dest, store_str, runtime_lib_str)
}

fn expose_cmake_tree(
    source: &Path,
    dest: &Path,
    store_str: &str,
    runtime_lib: Option<&str>,
) -> Result<()> {
    match dest.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => fs::create_dir_all(dest)?,
        Err(e) => return Err(e.into()),
    }
    for entry in entries(source)? {
        let name = entry.file_name();
        if name.to_str().is_some_and(blocked_cmake_entry) {
            continue;
        }
        let target = dest.join(&name);
        if entry.file_type()?.is_dir() {
            expose_cmake_tree(&entry.path(), &target, store_str, runtime_lib)?;
        } else if target.symlink_metadata().is_err() {
            expose_cmake_file(&entry.path(), &target, store_str, runtime_lib)?;
        }
    }
    Ok(())
}

fn expose_cmake_file(
    source: &Path,
    dest: &Path,
    store_str: &str,
    runtime_lib: Option<&str>,
) -> Result<()> {
    if source.extension().is_some_and(|ext| ext == "cmake")
        && fs::metadata(source).is_ok_and(|m| m.is_file())
    {
        let text = fs::read_to_string(source)?;
        let mut rewritten = text.replace(&format!("{STORE_DIR}/"), &format!("{store_str}/"));
        if let Some(lib_dir) = runtime_lib {
            let targets = imported_cmake_targets(&rewritten);
            if !targets.is_empty() {
                if !rewritten.ends_with('\n') {
                    rewritten.push('\n');
                }
                let escaped = lib_dir.replace('\\', "\\\\").replace('"', "\\\"");
                for target in targets {
                    rewritten.push_str(&format!(
                        "if(TARGET {target})\n  set_property(TARGET {target} APPEND PROPERTY INTERFACE_LINK_OPTIONS \"-Wl,-rpath,{escaped}\")\nendif()\n"
                    ));
                }
            }
        }
        fs::write(dest, rewritten)?;
    } else {
        symlink(source, dest)?;
    }
    Ok(())
}

fn imported_cmake_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("add_library(")
            .or_else(|| trimmed.strip_prefix("ADD_LIBRARY("))
        else {
            continue;
        };
        let body = rest.split(')').next().unwrap_or(rest);
        let tokens: Vec<&str> = body.split_whitespace().collect();
        if tokens.len() >= 2
            && tokens.iter().any(|t| t.eq_ignore_ascii_case("IMPORTED"))
            && !tokens
                .iter()
                .any(|t| t.eq_ignore_ascii_case("OBJECT") || t.eq_ignore_ascii_case("ALIAS"))
        {
            let name = tokens[0].trim_matches('"');
            if !name.is_empty()
                && !name.contains(['$', ';', '\n', '\r'])
                && !targets.iter().any(|existing| existing == name)
            {
                targets.push(name.to_owned());
            }
        }
    }
    targets
}

fn expose_vulkan_layers(
    source: &Path,
    dest: &Path,
    output: &Path,
    runtime_libs: &[PathBuf],
    store: &Path,
    ui: &mut Ui,
) -> Result<()> {
    let entries = entries(source)?;
    if entries.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    let store_str = store
        .to_str()
        .context("Vulkan layer manifest needs a UTF-8 store path")?;
    for entry in entries {
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "json")
            || !fs::metadata(&path).is_ok_and(|m| m.is_file())
        {
            continue;
        }
        let target = dest.join(entry.file_name());
        if target.symlink_metadata().is_ok() {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        match rewrite_vulkan_layer_json(&text, source, output, runtime_libs, store_str)
            .with_context(|| format!("rewriting {}", path.display()))?
        {
            Some(rewritten) => fs::write(target, rewritten)?,
            None => {
                ui.warn(format_args!(
                    "Skipping Vulkan layer {} because its library_path could not be resolved.",
                    entry.file_name().to_string_lossy()
                ));
            }
        }
    }
    Ok(())
}

fn rewrite_vulkan_layer_json(
    text: &str,
    manifest_dir: &Path,
    output: &Path,
    runtime_libs: &[PathBuf],
    store_str: &str,
) -> Result<Option<String>> {
    let mut value: serde_json::Value = serde_json::from_str(text)?;
    let mut unresolved = false;
    let mut rewrite_entry = |layer: &mut serde_json::Value| {
        let Some(lib_val) = layer.get_mut("library_path") else {
            return;
        };
        let Some(lib_str) = lib_val.as_str() else {
            return;
        };
        let replaced = lib_str.replace(&format!("{STORE_DIR}/"), &format!("{store_str}/"));
        let resolved = if Path::new(&replaced).is_absolute() {
            Some(PathBuf::from(replaced))
        } else if replaced.contains('/') {
            Some(normalize_path(&manifest_dir.join(&replaced)))
        } else {
            std::iter::once(output.join("lib"))
                .chain(runtime_libs.iter().cloned())
                .map(|dir| dir.join(&replaced))
                .find(|candidate| candidate.exists())
        };
        match resolved {
            Some(path) => {
                *lib_val = serde_json::Value::String(path.to_string_lossy().into_owned());
            }
            None => {
                unresolved = true;
            }
        }
    };
    if let Some(layer) = value.get_mut("layer") {
        rewrite_entry(layer);
    }
    if let Some(layers) = value
        .get_mut("layers")
        .and_then(serde_json::Value::as_array_mut)
    {
        for layer in layers {
            rewrite_entry(layer);
        }
    }
    if unresolved {
        return Ok(None);
    }
    Ok(Some(format!("{}\n", serde_json::to_string_pretty(&value)?)))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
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
        if !(name_str.contains(".so") || name_str.ends_with(".a")) || blocked_lib(name_str) {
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
        "libc.a",
        "libm.so",
        "libm.a",
        "libdl.so",
        "libdl.a",
        "libpthread.so",
        "libpthread.a",
        "librt.so",
        "librt.a",
        "libresolv.so",
        "libresolv.a",
        "ld-linux",
        "libgl.so",
        "libgl.a",
        "libegl.so",
        "libegl.a",
        "libglx.so",
        "libglx.a",
        "libgles",
        "libopengl.so",
        "libopengl.a",
        "libgldispatch.so",
        "libgldispatch.a",
        "libvulkan.so",
        "libvulkan.a",
        "libgbm.so",
        "libgbm.a",
        "libdrm.so",
        "libdrm.a",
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

fn blocked_cmake(name: &str) -> bool {
    blocked_pc(name) || matches!(name.to_ascii_lowercase().as_str(), "gles" | "vulkanloader")
}

fn blocked_cmake_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".cmake").unwrap_or(&lower);
    let base = stem
        .strip_suffix("configversion")
        .or_else(|| stem.strip_suffix("-config-version"))
        .or_else(|| stem.strip_suffix("config"))
        .or_else(|| stem.strip_suffix("-config"))
        .or_else(|| stem.strip_suffix("targets"))
        .or_else(|| stem.strip_suffix("-targets"))
        .unwrap_or(stem);
    blocked_cmake(stem) || blocked_cmake(base)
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
                    tap: None,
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
                    tap: None,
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

    #[test]
    fn exposes_cmake_and_vulkan_layers_while_blocking_host_abi_and_icds() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        let pkg_sdl = store.join("00000000000000000000000000000000-sdl3-3.2.0");
        let pkg_vvl = store.join("11111111111111111111111111111111-vulkan-validation-layers-1.4");
        let pkg_mesa = store.join("22222222222222222222222222222222-mesa-25.0");

        fs::create_dir_all(pkg_sdl.join("lib/cmake/SDL3"))?;
        fs::create_dir_all(pkg_sdl.join("lib/cmake/OpenGL"))?;
        fs::create_dir_all(pkg_sdl.join("share/cmake/VulkanHeaders"))?;
        fs::write(pkg_sdl.join("lib/libSDL3.a"), "static-sdl3")?;
        fs::write(pkg_sdl.join("lib/libc.a"), "host-abi-libc")?;
        fs::write(pkg_sdl.join("lib/libGLX.a"), "host-abi-glx")?;
        fs::write(
            pkg_sdl.join("lib/cmake/SDL3/SDL3Config.cmake"),
            "set(SDL3_PREFIX \"/nix/store/00000000000000000000000000000000-sdl3-3.2.0\")\nadd_library(SDL3::SDL3 SHARED IMPORTED)\n",
        )?;
        fs::write(
            pkg_sdl.join("lib/cmake/SDL3/OpenGLConfig.cmake"),
            "# nested blocked\n",
        )?;
        fs::write(
            pkg_sdl.join("lib/cmake/OpenGL/OpenGLConfig.cmake"),
            "# blocked\n",
        )?;
        fs::write(
            pkg_sdl.join("share/cmake/VulkanHeaders/VulkanHeadersConfig.cmake"),
            "# allowed\n",
        )?;

        fs::create_dir_all(pkg_vvl.join("lib"))?;
        fs::create_dir_all(pkg_vvl.join("share/vulkan/explicit_layer.d"))?;
        fs::create_dir_all(pkg_vvl.join("share/vulkan/icd.d"))?;
        fs::write(pkg_vvl.join("lib/libVkLayer_khronos_validation.so"), "so")?;
        fs::write(
            pkg_vvl.join("share/vulkan/explicit_layer.d/VkLayer_khronos_validation.json"),
            r#"{"file_format_version":"1.2.0","layer":{"name":"VK_LAYER_KHRONOS_validation","library_path":"../../../lib/libVkLayer_khronos_validation.so"}}"#,
        )?;
        fs::write(
            pkg_vvl.join("share/vulkan/explicit_layer.d/VkLayer_broken.json"),
            r#"{"file_format_version":"1.2.0","layer":{"name":"VK_LAYER_broken","library_path":"libMissingLayer.so"}}"#,
        )?;
        fs::write(
            pkg_vvl.join("share/vulkan/icd.d/sneaky_icd.json"),
            r#"{"ICD":{"library_path":"libvulkan_radeon.so"}}"#,
        )?;

        fs::create_dir_all(pkg_mesa.join("share/cmake/Mesa"))?;
        fs::create_dir_all(pkg_mesa.join("share/vulkan/explicit_layer.d"))?;
        fs::write(
            pkg_mesa.join("share/cmake/Mesa/MesaConfig.cmake"),
            "# mesa\n",
        )?;
        fs::write(
            pkg_mesa.join("share/vulkan/explicit_layer.d/mesa_layer.json"),
            r#"{"layer":{"library_path":"libVkLayer_MESA.so"}}"#,
        )?;

        let generation = tmp.path().join("gen");
        let mk = |p: &str| Installed {
            package: kuiper_store::catalog::Package {
                version: "1".into(),
                description: String::new(),
                main_program: None,
                bin: vec![],
                paths: vec![p.into()],
                dev: None,
            },
            force: false,
            tap: None,
        };
        let packages = BTreeMap::from([
            (
                "sdl3".into(),
                mk("/nix/store/00000000000000000000000000000000-sdl3-3.2.0"),
            ),
            (
                "vulkan-validation-layers".into(),
                mk("/nix/store/11111111111111111111111111111111-vulkan-validation-layers-1.4"),
            ),
            (
                "mesa".into(),
                mk("/nix/store/22222222222222222222222222222222-mesa-25.0"),
            ),
        ]);
        let mut ui = Ui::plain(
            crate::ui::SharedBuf::default(),
            crate::ui::SharedBuf::default(),
        );
        build(&generation, &store, &packages, &mut ui)?;

        let sdl_cmake = fs::read_to_string(generation.join("lib/cmake/SDL3/SDL3Config.cmake"))?;
        assert!(sdl_cmake.contains(&format!(
            "{}/00000000000000000000000000000000-sdl3-3.2.0",
            store.display()
        )));
        assert!(sdl_cmake.contains(&format!(
            "-Wl,-rpath,{}/00000000000000000000000000000000-sdl3-3.2.0/lib",
            store.display()
        )));
        assert!(
            generation
                .join("share/cmake/VulkanHeaders/VulkanHeadersConfig.cmake")
                .is_file()
        );
        assert!(!generation.join("lib/cmake/OpenGL").exists());
        assert!(
            !generation
                .join("lib/cmake/SDL3/OpenGLConfig.cmake")
                .exists()
        );
        assert!(!generation.join("share/cmake/Mesa").exists());

        assert!(generation.join("lib/libSDL3.a").exists());
        assert!(!generation.join("lib/libc.a").exists());
        assert!(!generation.join("lib/libGLX.a").exists());
        assert!(
            !generation
                .join("share/vulkan/explicit_layer.d/VkLayer_broken.json")
                .exists()
        );

        let layer_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(
            generation.join("share/vulkan/explicit_layer.d/VkLayer_khronos_validation.json"),
        )?)?;
        assert_eq!(
            layer_json["layer"]["library_path"].as_str(),
            Some(
                pkg_vvl
                    .join("lib/libVkLayer_khronos_validation.so")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert!(!generation.join("share/vulkan/icd.d").exists());
        assert!(
            !generation
                .join("share/vulkan/explicit_layer.d/mesa_layer.json")
                .exists()
        );
        Ok(())
    }
}

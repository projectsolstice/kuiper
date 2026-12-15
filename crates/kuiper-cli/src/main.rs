mod help;
mod notify;
mod preinstall;
mod profile;
mod state;
mod ui;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand, error::ErrorKind};
use kuiper_store::StoreLock;
use kuiper_store::catalog::{Catalog, DEFAULT_URL, Package};
use kuiper_store::fetch::{self, Fetcher, cache_key, http_agent};
use state::Installed;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;
use ui::{Problem, Ui, pad};

#[derive(Parser)]
#[command(name = "kuiper", version)]
struct Cli {
    /// Store directory (defaults to KUIPER_STORE or /nix/store)
    #[arg(long, global = true, value_name = "DIR")]
    store: Option<PathBuf>,
    /// Print every progress step
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Install packages
    #[command(aliases = ["i", "install"])]
    Add {
        #[arg(required = true)]
        package: Vec<String>,
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Expose binaries already provided by /usr/bin
        #[arg(long)]
        force: bool,
        /// Pin the new generation so gc does not prune it
        #[arg(long)]
        pin: bool,
        /// Optional note to attach when pinning (implies --pin)
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Remove installed packages
    #[command(aliases = ["rm", "uninstall"])]
    Remove {
        #[arg(required = true)]
        package: Vec<String>,
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Pin the new generation so gc does not prune it
        #[arg(long)]
        pin: bool,
        /// Optional note to attach when pinning (implies --pin)
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Refresh the catalog and upgrade installed packages
    #[command(aliases = ["up", "update"])]
    Upgrade {
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Pin the new generation so gc does not prune it
        #[arg(long)]
        pin: bool,
        /// Optional note to attach when pinning (implies --pin)
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Reconcile the active profile with packages.toml
    Sync {
        /// Manifest file to sync from (defaults to ~/.config/kuiper/packages.toml)
        #[arg(short = 'f', long, value_name = "FILE")]
        file: Option<PathBuf>,
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Refresh the catalog before syncing
        #[arg(long)]
        refresh: bool,
        /// Pin the new generation so gc does not prune it
        #[arg(long)]
        pin: bool,
        /// Optional note to attach when pinning (implies --pin)
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Run a command with temporary packages without mutating the active generation
    Run {
        /// Packages to make available
        #[arg(required = true)]
        package: Vec<String>,
        /// Command and arguments to run (after --)
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Start a shell with temporary packages without mutating the active generation
    Shell {
        /// Packages to make available
        #[arg(required = true)]
        package: Vec<String>,
    },
    /// Switch to a previous generation
    Rollback {
        /// Generation to activate (defaults to the previous generation)
        #[arg(value_name = "N")]
        generation: Option<u64>,
    },
    /// Show package changes between two generations
    Diff {
        /// Starting generation (defaults to the generation before the active one)
        #[arg(value_name = "FROM")]
        from: Option<u64>,
        /// Target generation (defaults to the active generation)
        #[arg(value_name = "TO")]
        to: Option<u64>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Pin a generation so gc does not prune it
    Pin {
        /// Generation to pin (defaults to the active generation)
        #[arg(value_name = "N")]
        generation: Option<u64>,
        /// Optional note describing why this generation is pinned
        #[arg(short = 'm', long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Unpin a pinned generation
    Unpin {
        /// Generation to unpin (defaults to the active generation)
        #[arg(value_name = "N")]
        generation: Option<u64>,
    },
    /// Search the package catalog
    #[command(aliases = ["s", "find"])]
    Search {
        query: String,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// List installed packages
    #[command(alias = "ls")]
    List {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Show package details
    Info {
        package: String,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// List profile generations
    #[command(aliases = ["history", "gen"])]
    Generations {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Prune generations and unreferenced store paths
    Gc {
        /// Keep this many recent generations, plus the active one if older
        #[arg(long, default_value_t = 3, value_name = "N")]
        keep: usize,
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Install packages declared in preinstall lists
    Preinstall {
        /// Directory of .toml preinstall lists (defaults to KUIPER_PREINSTALL_DIR or system preinstall.d)
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Reinstall declared packages even if previously applied and removed
        #[arg(long)]
        reapply: bool,
        /// Do not send a desktop notification when finished
        #[arg(long)]
        no_notify: bool,
    },
}

fn main() -> ExitCode {
    let mut ui = Ui::new();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => return parse_error(&mut ui, e),
    };
    ui.set_verbose(cli.verbose);
    let Some(command) = cli.command else {
        help::main(&mut ui.out);
        return ExitCode::SUCCESS;
    };
    let result = (|| {
        let data = state::data_dir()?;
        let config = state::config_dir()?;
        let store = cli.store.unwrap_or_else(kuiper_store::fetch::store_dir);
        run_with_notifier(
            command,
            &data,
            &config,
            &store,
            &http_agent(),
            &cache_key(),
            &mut ui,
            &mut notify_session,
        )
    })();
    match result {
        Ok(code) => code,
        Err(e) => {
            ui.problem(&Problem::from_error(&e));
            ExitCode::FAILURE
        }
    }
}

fn parse_error(ui: &mut Ui, e: clap::Error) -> ExitCode {
    match e.kind() {
        ErrorKind::DisplayHelp => {
            if let Some(name) = help::subcommand_from_args(std::env::args().skip(1)) {
                help::command(&mut ui.out, &name);
            } else {
                help::main(&mut ui.out);
            }
            ExitCode::SUCCESS
        }
        ErrorKind::DisplayVersion => {
            ui.out.raw(Cli::command().render_version());
            ExitCode::SUCCESS
        }
        _ => {
            let problem = help::missing(&e)
                .map(Problem::new)
                .unwrap_or_else(|| help::reword(&e.render().to_string()));
            ui.problem(&problem);
            ExitCode::from(2)
        }
    }
}

fn resolve_with_hint<'a>(catalog: &'a Catalog, name: &str) -> Result<(&'a str, &'a Package)> {
    match catalog.resolve(name) {
        Ok(found) => Ok(found),
        Err(err) => {
            let mut problem = Problem::new(err.to_string());
            if let Some(hint) = catalog.suggest(name) {
                problem = problem.fix(
                    format!("Did you mean {hint}?"),
                    format!("kuiper add {hint}"),
                );
            }
            problem = problem.fix("Browse matching packages:", format!("kuiper search {name}"));
            Err(problem.into())
        }
    }
}

fn pkg_summary(package: &Package) -> String {
    let mut parts = Vec::new();
    if !package.bin.is_empty() {
        let bins = if package.bin.len() <= 4 {
            package.bin.join(", ")
        } else {
            format!(
                "{}, +{}",
                package.bin[..3].join(", "),
                package.bin.len() - 3
            )
        };
        parts.push(format!("bin: {bins}"));
    }
    if package.dev.is_some() {
        parts.push("dev".into());
    }
    parts.join(" · ")
}

fn insert_package(
    lock: &mut state::Lock,
    changes: &mut Vec<(&'static str, String, String, String)>,
    attr: &str,
    package: &Package,
    force: bool,
) {
    if let Some(installed) = lock.packages.get_mut(attr) {
        if force && !installed.force {
            installed.force = true;
            changes.push((
                ui::SYM_ADDED,
                attr.into(),
                installed.package.version.clone(),
                "--force".into(),
            ));
        }
    } else {
        lock.packages.insert(
            attr.into(),
            Installed {
                package: package.clone(),
                force,
            },
        );
        changes.push((
            ui::SYM_ADDED,
            attr.into(),
            package.version.clone(),
            pkg_summary(package),
        ));
    }
}

fn pin_spec(pin: bool, note: Option<String>) -> Option<Option<String>> {
    if pin || note.is_some() {
        Some(note)
    } else {
        None
    }
}

fn print_changes(changes: &[(&'static str, String, String, String)], ui: &mut Ui) {
    let st = ui.out.style;
    let name_w = changes
        .iter()
        .map(|(_, a, _, _)| a.len())
        .max()
        .unwrap_or(0)
        .max(12)
        + 2;
    let ver_w = changes
        .iter()
        .map(|(_, _, v, _)| v.len())
        .max()
        .unwrap_or(0)
        .max(6)
        + 2;
    for (symbol, attr, ver, detail) in changes {
        let colored = if *symbol == ui::SYM_REMOVED {
            st.red(symbol)
        } else if *symbol == ui::SYM_UPGRADED {
            st.yellow(symbol)
        } else {
            st.green(symbol)
        };
        let detail = if detail.is_empty() {
            String::new()
        } else {
            st.dim(detail)
        };
        ui.out.symbol(
            &colored,
            format_args!(
                "{}{}{detail}",
                pad(&st.bold(attr), name_w),
                pad(&st.dim(ver), ver_w)
            ),
        );
    }
}

fn prepend_env_path(var: &str, dir: &Path, default_tail: Option<&str>) -> OsString {
    let mut value = OsString::from(dir.as_os_str());
    if let Some(existing) = std::env::var_os(var).filter(|s| !s.is_empty()) {
        value.push(":");
        value.push(existing);
    } else if let Some(fallback) = default_tail {
        value.push(":");
        value.push(fallback);
    }
    value
}

fn status_to_exit_code(status: std::process::ExitStatus) -> ExitCode {
    if let Some(code) = status.code() {
        ExitCode::from((code & 0xff) as u8)
    } else if let Some(sig) = status.signal() {
        ExitCode::from(((128 + sig) & 0xff) as u8)
    } else {
        ExitCode::FAILURE
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ephemeral(
    packages: Vec<String>,
    command: Vec<String>,
    interactive_shell: bool,
    data: &Path,
    store: &Path,
    fetcher: &impl Fetcher,
    key: &ed25519_dalek::VerifyingKey,
    ui: &mut Ui,
) -> Result<ExitCode> {
    let catalog = {
        let _guard = state::directory_lock(data, true)?;
        let cached = data.join("catalog.json.zst");
        match Catalog::load(&cached) {
            Ok(catalog) => catalog,
            Err(kuiper_store::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                let url =
                    std::env::var("KUIPER_CATALOG_URL").unwrap_or_else(|_| DEFAULT_URL.into());
                Catalog::refresh(fetcher, &url, Some(cached.as_path()))
                    .context("refreshing the catalog")?
            }
            Err(e) => return Err(e).context("loading the catalog"),
        }
    };

    let mut ephemeral = BTreeMap::new();
    let mut first_pkg: Option<Package> = None;
    for name in &packages {
        let (attr, pkg) = resolve_with_hint(&catalog, name)?;
        if first_pkg.is_none() {
            first_pkg = Some(pkg.clone());
        }
        ephemeral.insert(
            attr.to_owned(),
            Installed {
                package: pkg.clone(),
                force: true,
            },
        );
    }

    let (program, args, inferred): (OsString, Vec<OsString>, bool) = if interactive_shell {
        let shell = std::env::var_os("SHELL")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OsString::from("/bin/sh"));
        (shell, Vec::new(), false)
    } else if let Some((first, rest)) = command.split_first() {
        (
            OsString::from(first),
            rest.iter().map(OsString::from).collect(),
            false,
        )
    } else if packages.len() == 1
        && let Some(pkg) = first_pkg
        && let Some(bin) = pkg.main_program.or_else(|| pkg.bin.first().cloned())
    {
        (OsString::from(bin), Vec::new(), true)
    } else {
        let problem = Problem::new("No command specified").fix(
            "Pass a command after --:",
            "kuiper run <packages>... -- <command>",
        );
        return Err(problem.into());
    };

    let roots = ephemeral
        .values()
        .flat_map(|p| p.package.outputs().cloned());
    ui.err.fetched("Fetching ephemeral package closure", "");
    let (store, _ephemeral_root) = {
        let store_lock = StoreLock::acquire(store)?;
        let store = store.canonicalize()?;
        let closure = fetch::install_locked(fetcher, key, &store, roots, &store_lock)?;
        let root = state::EphemeralRoot::register(&store, &closure, &store_lock)?;
        (store, root)
    };

    let tmp = tempfile::Builder::new().prefix("kuiper-run-").tempdir()?;
    profile::build(tmp.path(), &store, &ephemeral, ui)?;

    let bin_dir = tmp.path().join("bin");
    let resolved_program = if inferred {
        let candidate = bin_dir.join(&program);
        if candidate.exists() {
            candidate.into_os_string()
        } else {
            let problem = Problem::new(format!(
                "Package did not expose '{}' in its temporary profile",
                program.to_string_lossy()
            ))
            .fix(
                "Pass an explicit command after --:",
                "kuiper run <packages>... -- <command>",
            );
            return Err(problem.into());
        }
    } else if !program.to_string_lossy().contains('/') {
        let candidate = bin_dir.join(&program);
        if candidate.exists() {
            candidate.into_os_string()
        } else {
            program
        }
    } else {
        program
    };

    let status = std::process::Command::new(&resolved_program)
        .args(&args)
        .env("PATH", prepend_env_path("PATH", &bin_dir, None))
        .env(
            "PKG_CONFIG_PATH",
            prepend_env_path("PKG_CONFIG_PATH", &tmp.path().join("lib/pkgconfig"), None),
        )
        .env(
            "CPATH",
            prepend_env_path("CPATH", &tmp.path().join("include"), None),
        )
        .env(
            "XDG_DATA_DIRS",
            prepend_env_path(
                "XDG_DATA_DIRS",
                &tmp.path().join("share"),
                Some("/usr/local/share:/usr/share"),
            ),
        )
        .env("KUIPER_EPHEMERAL", tmp.path())
        .status()
        .with_context(|| {
            format!(
                "running {}",
                OsStr::new(&resolved_program).to_string_lossy()
            )
        })?;

    drop(tmp);
    Ok(status_to_exit_code(status))
}

fn ensure_manifest_in_sync(
    manifest_file: &Path,
    installed: &BTreeMap<String, Installed>,
    catalog: Option<&Catalog>,
) -> Result<()> {
    if !manifest_file.exists() {
        return Ok(());
    }
    let manifest = state::read_manifest(manifest_file)?;
    let resolve_name = |name: &str| -> String {
        catalog
            .and_then(|cat| cat.resolve(name).ok().map(|(attr, _)| attr.to_owned()))
            .unwrap_or_else(|| name.to_owned())
    };
    let manifest_pkgs: BTreeSet<String> = manifest
        .packages
        .iter()
        .chain(manifest.force.iter())
        .map(|name| resolve_name(name))
        .collect();
    let manifest_force: BTreeSet<String> = manifest
        .force
        .iter()
        .map(|name| resolve_name(name))
        .collect();
    let active_pkgs: BTreeSet<String> = installed.keys().cloned().collect();
    let active_force: BTreeSet<String> = installed
        .iter()
        .filter(|(_, p)| p.force)
        .map(|(attr, _)| attr.clone())
        .collect();
    if manifest_pkgs != active_pkgs || manifest_force != active_force {
        let problem = Problem::new(format!("{} has unsynced changes", manifest_file.display()))
            .reason("Refusing to overwrite manual edits in packages.toml.")
            .fix(
                "Reconcile your profile with packages.toml first:",
                "kuiper sync",
            );
        return Err(problem.into());
    }
    Ok(())
}

fn notify_session(msg: &notify::Message, ui: &mut Ui) {
    match notify::try_send(msg) {
        Ok(true) => {
            if ui.err.verbose {
                ui.step("Sent desktop notification");
            }
        }
        Ok(false) => {
            if ui.err.verbose {
                ui.step("Skipped desktop notification (no notification service on session bus)");
            }
        }
        Err(e) => {
            if ui.err.verbose {
                ui.step(format_args!("Skipped desktop notification ({e})"));
            }
        }
    }
}

#[cfg(test)]
fn run(
    command: Command,
    data: &Path,
    config: &Path,
    store: &Path,
    fetcher: &impl Fetcher,
    key: &ed25519_dalek::VerifyingKey,
    ui: &mut Ui,
) -> Result<ExitCode> {
    run_with_notifier(
        command,
        data,
        config,
        store,
        fetcher,
        key,
        ui,
        &mut |_, _| {},
    )
}

#[allow(clippy::too_many_arguments)]
fn run_with_notifier(
    command: Command,
    data: &Path,
    config: &Path,
    store: &Path,
    fetcher: &impl Fetcher,
    key: &ed25519_dalek::VerifyingKey,
    ui: &mut Ui,
    on_notify: &mut dyn FnMut(&notify::Message, &mut Ui),
) -> Result<ExitCode> {
    match command {
        Command::Run { package, command } => {
            return run_ephemeral(package, command, false, data, store, fetcher, key, ui);
        }
        Command::Shell { package } => {
            return run_ephemeral(package, Vec::new(), true, data, store, fetcher, key, ui);
        }
        _ => {}
    }

    let started = Instant::now();
    let write = matches!(
        command,
        Command::Add { dry_run: false, .. }
            | Command::Remove { dry_run: false, .. }
            | Command::Upgrade { dry_run: false, .. }
            | Command::Sync { dry_run: false, .. }
            | Command::Preinstall { dry_run: false, .. }
            | Command::Rollback { .. }
            | Command::Pin { .. }
            | Command::Unpin { .. }
            | Command::Search { .. }
            | Command::Info { .. }
    );
    let _guard = state::directory_lock(data, write)?;
    let active = state::current(data)?;
    let cached = data.join("catalog.json.zst");
    let manifest_file = state::manifest_path(config);
    let load = |refresh: bool, save: bool| -> Result<Catalog> {
        if !refresh {
            match Catalog::load(&cached) {
                Ok(catalog) => return Ok(catalog),
                Err(kuiper_store::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("loading the catalog"),
            }
        }
        let url = std::env::var("KUIPER_CATALOG_URL").unwrap_or_else(|_| DEFAULT_URL.into());
        Catalog::refresh(fetcher, &url, save.then_some(cached.as_path()))
            .context("refreshing the catalog")
    };

    let mut changes: Vec<(&'static str, String, String, String)> = Vec::new();
    let mut record_applied: Option<BTreeSet<String>> = None;
    let mut notify_preinstall = false;
    let mut update_manifest = false;
    let mut publish_pin: Option<Option<String>> = None;
    let mut lock = active
        .map(|n| state::read_lock(data, n))
        .transpose()?
        .unwrap_or_default();
    let dry_run = match command {
        Command::Run { .. } | Command::Shell { .. } => unreachable!(),
        Command::Add {
            package,
            dry_run,
            force,
            pin,
            note,
        } => {
            let catalog = load(false, !dry_run)?;
            ensure_manifest_in_sync(&manifest_file, &lock.packages, Some(&catalog))?;
            for name in package {
                let (attr, package) = resolve_with_hint(&catalog, &name)?;
                insert_package(&mut lock, &mut changes, attr, package, force);
            }
            update_manifest = true;
            publish_pin = pin_spec(pin, note);
            dry_run
        }
        Command::Remove {
            package,
            dry_run,
            pin,
            note,
        } => {
            let installed = Catalog(
                lock.packages
                    .iter()
                    .map(|(attr, p)| (attr.clone(), p.package.clone()))
                    .collect(),
            );
            ensure_manifest_in_sync(&manifest_file, &lock.packages, Some(&installed))?;
            for name in package {
                let (attr, pkg) = installed
                    .resolve(&name)
                    .with_context(|| format!("{name} is not installed"))?;
                let version = pkg.version.clone();
                if lock.packages.remove(attr).is_some() {
                    changes.push((ui::SYM_REMOVED, attr.to_owned(), version, String::new()));
                }
            }
            update_manifest = true;
            publish_pin = pin_spec(pin, note);
            dry_run
        }
        Command::Upgrade { dry_run, pin, note } => {
            ui.step("Refreshing the catalog");
            let catalog = load(true, !dry_run)?;
            for (attr, old) in &mut lock.packages {
                let Some(new) = catalog.0.get(attr) else {
                    ui.warn(format_args!(
                        "{attr} is absent from the catalog. Keeping the installed version."
                    ));
                    continue;
                };
                if &old.package != new {
                    changes.push((
                        ui::SYM_UPGRADED,
                        attr.clone(),
                        format!("{} → {}", old.package.version, new.version),
                        String::new(),
                    ));
                    old.package = new.clone();
                }
            }
            publish_pin = pin_spec(pin, note);
            dry_run
        }
        Command::Sync {
            file,
            dry_run,
            refresh,
            pin,
            note,
        } => {
            let path = file.unwrap_or_else(|| manifest_file.clone());
            if !path.exists() {
                let problem = Problem::new(format!("No manifest found at {}", path.display()))
                    .fix("Install packages to create it:", "kuiper add <package>...");
                return Err(problem.into());
            }
            let manifest = state::read_manifest(&path)?;
            let mut desired = BTreeMap::new();
            let forced_names: BTreeSet<String> = manifest.force.into_iter().collect();
            let all_names: Vec<String> = manifest
                .packages
                .into_iter()
                .chain(forced_names.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            if !all_names.is_empty() {
                let had_cache = cached.exists();
                let mut catalog = if refresh {
                    ui.step("Refreshing the catalog");
                    load(true, !dry_run)?
                } else {
                    load(false, !dry_run)?
                };
                if !refresh
                    && had_cache
                    && all_names.iter().any(|name| catalog.resolve(name).is_err())
                {
                    ui.step("Refreshing the catalog");
                    catalog = load(true, !dry_run)?;
                }
                let mut forced_attrs = BTreeSet::new();
                for name in &forced_names {
                    let (attr, _) = resolve_with_hint(&catalog, name)?;
                    forced_attrs.insert(attr.to_owned());
                }
                for name in &all_names {
                    let (attr, pkg) = resolve_with_hint(&catalog, name)?;
                    let force = forced_attrs.contains(attr);
                    if let Some(old) = lock.packages.get(attr) {
                        if refresh && &old.package != pkg {
                            changes.push((
                                ui::SYM_UPGRADED,
                                attr.to_owned(),
                                format!("{} → {}", old.package.version, pkg.version),
                                String::new(),
                            ));
                            desired.insert(
                                attr.to_owned(),
                                Installed {
                                    package: pkg.clone(),
                                    force,
                                },
                            );
                        } else {
                            if old.force != force {
                                changes.push((
                                    ui::SYM_UPGRADED,
                                    attr.to_owned(),
                                    old.package.version.clone(),
                                    if force { "--force" } else { "no --force" }.into(),
                                ));
                            }
                            desired.insert(
                                attr.to_owned(),
                                Installed {
                                    package: old.package.clone(),
                                    force,
                                },
                            );
                        }
                    } else {
                        changes.push((
                            ui::SYM_ADDED,
                            attr.to_owned(),
                            pkg.version.clone(),
                            pkg_summary(pkg),
                        ));
                        desired.insert(
                            attr.to_owned(),
                            Installed {
                                package: pkg.clone(),
                                force,
                            },
                        );
                    }
                }
            }
            for (attr, old) in &lock.packages {
                if !desired.contains_key(attr) {
                    changes.push((
                        ui::SYM_REMOVED,
                        attr.clone(),
                        old.package.version.clone(),
                        String::new(),
                    ));
                }
            }
            lock.packages = desired;
            publish_pin = pin_spec(pin, note);
            dry_run
        }
        Command::Rollback { generation } => {
            let active = active.context("No active generation")?;
            let n = match generation {
                Some(n) => n,
                None => state::generations(data)?
                    .range(..active)
                    .next_back()
                    .copied()
                    .context("No earlier generation")?,
            };
            if n == active {
                ui.done(format_args!("Generation {n} is already active"));
            } else {
                let target_lock = state::read_lock(data, n)?;
                let previous = state::snapshot_manifest(&manifest_file)?;
                state::write_manifest(&manifest_file, &target_lock.packages)?;
                if let Err(err) = state::switch(data, n) {
                    let _ = state::restore_manifest(&manifest_file, previous.as_deref());
                    return Err(err);
                }
                ui.done(format_args!("Activated generation {n}"));
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Diff { from, to, json } => {
            let (from, to) = match (from, to) {
                (Some(a), Some(b)) => (a, b),
                (Some(a), None) => (a, active.context("No active generation")?),
                (None, Some(b)) => {
                    let prev = state::generations(data)?
                        .range(..b)
                        .next_back()
                        .copied()
                        .context("No earlier generation")?;
                    (prev, b)
                }
                (None, None) => {
                    let current = active.context("No active generation")?;
                    let prev = state::generations(data)?
                        .range(..current)
                        .next_back()
                        .copied()
                        .context("No earlier generation")?;
                    (prev, current)
                }
            };
            let from_lock = state::read_lock(data, from)?;
            let to_lock = state::read_lock(data, to)?;
            let mut added = Vec::new();
            let mut removed = Vec::new();
            let mut changed = Vec::new();
            for (attr, new) in &to_lock.packages {
                match from_lock.packages.get(attr) {
                    None => added.push((attr.clone(), new.package.version.clone())),
                    Some(old) if old != new => {
                        let kind = if old.package != new.package {
                            if old.package.version != new.package.version {
                                "upgraded"
                            } else {
                                "rebuilt"
                            }
                        } else {
                            "force"
                        };
                        changed.push((
                            attr.clone(),
                            kind,
                            old.package.version.clone(),
                            new.package.version.clone(),
                            old.force,
                            new.force,
                        ));
                    }
                    Some(_) => {}
                }
            }
            for (attr, old) in &from_lock.packages {
                if !to_lock.packages.contains_key(attr) {
                    removed.push((attr.clone(), old.package.version.clone()));
                }
            }
            if json {
                let value = serde_json::json!({
                    "from": from,
                    "to": to,
                    "added": added.iter().map(|(attr, version)| serde_json::json!({
                        "attr": attr,
                        "version": version,
                    })).collect::<Vec<_>>(),
                    "removed": removed.iter().map(|(attr, version)| serde_json::json!({
                        "attr": attr,
                        "version": version,
                    })).collect::<Vec<_>>(),
                    "changed": changed.iter().map(|(attr, kind, from_version, to_version, from_force, to_force)| serde_json::json!({
                        "attr": attr,
                        "kind": kind,
                        "from_version": from_version,
                        "to_version": to_version,
                        "from_force": from_force,
                        "to_force": to_force,
                    })).collect::<Vec<_>>(),
                });
                ui.out
                    .raw(format!("{}\n", serde_json::to_string_pretty(&value)?));
                return Ok(ExitCode::SUCCESS);
            }
            let st = ui.out.style;
            ui.out.line(st.dim(&format!("Generation {from} → {to}")));
            if added.is_empty() && removed.is_empty() && changed.is_empty() {
                ui.done(format_args!(
                    "No package changes between generation {from} and {to}"
                ));
                return Ok(ExitCode::SUCCESS);
            }
            let mut rows = Vec::new();
            for (attr, ver) in added {
                rows.push((ui::SYM_ADDED, attr, ver, String::new()));
            }
            for (attr, kind, old_ver, new_ver, _from_force, to_force) in changed {
                let (ver, detail) = match kind {
                    "force" => (
                        new_ver,
                        if to_force { "--force" } else { "no --force" }.into(),
                    ),
                    "rebuilt" => (new_ver, "rebuilt".into()),
                    _ => (format!("{old_ver} → {new_ver}"), String::new()),
                };
                rows.push((ui::SYM_UPGRADED, attr, ver, detail));
            }
            for (attr, ver) in removed {
                rows.push((ui::SYM_REMOVED, attr, ver, String::new()));
            }
            print_changes(&rows, ui);
            return Ok(ExitCode::SUCCESS);
        }
        Command::Pin { generation, note } => {
            let n = generation.or(active).context("No active generation")?;
            state::pin(data, n, note.clone())?;
            if let Some(note) = note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                ui.done(format_args!("Pinned generation {n} ({note})"));
            } else {
                ui.done(format_args!("Pinned generation {n}"));
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Unpin { generation } => {
            let n = generation.or(active).context("No active generation")?;
            if state::unpin(data, n)? {
                ui.done(format_args!("Unpinned generation {n}"));
            } else {
                ui.done(format_args!("Generation {n} was not pinned"));
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Search { query, json } => {
            let catalog = load(false, true)?;
            let matches: Vec<_> = catalog.search(&query).collect();
            if json {
                let items: Vec<_> = matches
                    .iter()
                    .map(|(attr, p)| {
                        serde_json::json!({
                            "attr": attr,
                            "version": p.version,
                            "description": p.description,
                            "bin": p.bin,
                            "dev": p.dev.is_some(),
                            "installed": lock.packages.contains_key(*attr),
                        })
                    })
                    .collect();
                ui.out
                    .raw(format!("{}\n", serde_json::to_string_pretty(&items)?));
                return Ok(ExitCode::SUCCESS);
            }
            let st = ui.out.style;
            let name_w = matches
                .iter()
                .map(|(a, _)| a.len())
                .max()
                .unwrap_or(0)
                .clamp(12, 28)
                + 2;
            let ver_w = matches
                .iter()
                .map(|(_, p)| p.version.len())
                .max()
                .unwrap_or(0)
                .clamp(6, 16)
                + 2;
            for (attr, package) in &matches {
                let dot = if lock.packages.contains_key(*attr) {
                    st.green("●")
                } else {
                    " ".into()
                };
                let tag = match (!package.bin.is_empty(), package.dev.is_some()) {
                    (true, true) => st.cyan("bin+dev"),
                    (false, true) => st.cyan("dev    "),
                    (true, false) => st.dim("bin    "),
                    (false, false) => st.dim("lib    "),
                };
                ui.out.line(format_args!(
                    "{dot} {}{} {tag}  {}",
                    pad(&st.bold(attr), name_w),
                    pad(&st.dim(&package.version), ver_w),
                    package.description
                ));
            }
            ui.out.line(st.dim(&ui::plural(matches.len(), "match")));
            return Ok(ExitCode::SUCCESS);
        }
        Command::List { json } => {
            if json {
                ui.out.raw(format!(
                    "{}\n",
                    serde_json::to_string_pretty(&lock.packages)?
                ));
                return Ok(ExitCode::SUCCESS);
            }
            if lock.packages.is_empty() {
                ui.out.line("No packages installed");
                return Ok(ExitCode::SUCCESS);
            }
            let st = ui.out.style;
            let name_w = lock
                .packages
                .keys()
                .map(String::len)
                .max()
                .unwrap_or(0)
                .max(12)
                + 2;
            let ver_w = lock
                .packages
                .values()
                .map(|p| p.package.version.len())
                .max()
                .unwrap_or(0)
                .max(6)
                + 2;
            for (attr, installed) in &lock.packages {
                let summary = pkg_summary(&installed.package);
                ui.out.line(format_args!(
                    "{}{}{}",
                    pad(&st.bold(attr), name_w),
                    pad(&st.dim(&installed.package.version), ver_w),
                    st.dim(&summary),
                ));
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Info { package, json } => {
            let catalog = load(false, true)?;
            let (attr, package) = resolve_with_hint(&catalog, &package)?;
            let installed = lock.packages.contains_key(attr);
            if json {
                let value = serde_json::json!({
                    "attr": attr,
                    "installed": installed,
                    "package": package,
                });
                ui.out
                    .raw(format!("{}\n", serde_json::to_string_pretty(&value)?));
                return Ok(ExitCode::SUCCESS);
            }
            let st = ui.out.style;
            ui.out.line(format_args!(
                "{} {}",
                st.bold(attr),
                st.dim(&package.version)
            ));
            if !package.description.is_empty() {
                ui.out.line(&package.description);
            }
            ui.out.blank();
            ui.out
                .row("Status", if installed { "installed" } else { "available" });
            if !package.bin.is_empty() {
                ui.out.row("Binaries", &package.bin.join(", "));
            }
            ui.out.row("Outputs", &package.paths.join(", "));
            if let Some(dev) = &package.dev {
                ui.out.row("Dev output", dev);
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Generations { json } => {
            let gens = state::generations(data)?;
            if json {
                let items: Vec<_> = gens
                    .iter()
                    .rev()
                    .map(|n| -> Result<_> {
                        let count = state::read_lock(data, *n)
                            .map(|l| l.packages.len())
                            .unwrap_or(0);
                        let pin = state::read_pin(data, *n)?;
                        Ok(serde_json::json!({
                            "generation": n,
                            "current": Some(*n) == active,
                            "packages": count,
                            "pinned": pin.is_some(),
                            "note": pin.and_then(|p| p.note),
                        }))
                    })
                    .collect::<Result<Vec<_>>>()?;
                ui.out
                    .raw(format!("{}\n", serde_json::to_string_pretty(&items)?));
                return Ok(ExitCode::SUCCESS);
            }
            let st = ui.out.style;
            for n in gens.iter().rev() {
                let count = state::read_lock(data, *n)?.packages.len();
                let pin = state::read_pin(data, *n)?;
                let dot = if Some(*n) == active {
                    st.green("●")
                } else {
                    " ".into()
                };
                let label = if Some(*n) == active {
                    st.bold(&n.to_string())
                } else {
                    n.to_string()
                };
                let pin_label = match pin {
                    Some(state::Pin { note: Some(note) }) => {
                        format!("  {} {}", st.cyan("pinned"), st.dim(&note))
                    }
                    Some(state::Pin { note: None }) => format!("  {}", st.cyan("pinned")),
                    None => String::new(),
                };
                ui.out.line(format_args!(
                    "{dot} {label}  {}{pin_label}",
                    st.dim(&ui::plural(count, "package"))
                ));
            }
            if active.is_none() {
                ui.out.line("No active generation");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::Gc { keep, dry_run } => {
            state::collect(data, store, keep, dry_run, ui)?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Preinstall {
            dir,
            dry_run,
            reapply,
            no_notify,
        } => {
            let declared = preinstall::declared(dir.as_deref())?;
            if declared.is_empty() {
                ui.done("Everything is up to date");
                return Ok(ExitCode::SUCCESS);
            }
            let mut applied = preinstall::read_applied(data)?;
            let candidates: Vec<String> = declared
                .into_iter()
                .filter(|p| reapply || !applied.contains(p))
                .collect();
            if candidates.is_empty() {
                ui.done("Everything is up to date");
                return Ok(ExitCode::SUCCESS);
            }
            let pending: Vec<&String> = candidates
                .iter()
                .filter(|p| !lock.packages.contains_key(p.as_str()))
                .collect();
            if !pending.is_empty() {
                let had_cache = cached.exists();
                let mut catalog = load(false, !dry_run)?;
                if had_cache && pending.iter().any(|name| catalog.resolve(name).is_err()) {
                    ui.step("Refreshing the catalog");
                    catalog = load(true, !dry_run)?;
                }
                for name in &pending {
                    let (attr, package) = resolve_with_hint(&catalog, name)?;
                    insert_package(&mut lock, &mut changes, attr, package, false);
                    applied.insert(attr.into());
                }
            }
            applied.extend(candidates);
            record_applied = Some(applied);
            notify_preinstall = !no_notify;
            update_manifest = true;
            dry_run
        }
    };

    if changes.is_empty() {
        if !dry_run && let Some(applied) = record_applied {
            preinstall::write_applied(data, &applied)?;
        }
        ui.done("Everything is up to date");
        return Ok(ExitCode::SUCCESS);
    }
    if dry_run {
        ui.out.line(ui.out.style.dim("Would apply:"));
    }
    print_changes(&changes, ui);
    if !dry_run {
        let packages = lock.packages;
        let n = state::publish(
            data,
            store,
            packages,
            update_manifest.then_some(manifest_file.as_path()),
            publish_pin,
            fetcher,
            key,
            ui,
        )?;
        if let Some(applied) = record_applied {
            preinstall::write_applied(data, &applied)?;
        }
        let elapsed = started.elapsed().as_secs_f32();
        ui.done(format_args!("Activated generation {n} ({elapsed:.1}s)"));
        drop(_guard);
        if notify_preinstall {
            let msg = notify::preinstall_message(changes.len());
            on_notify(&msg, ui);
        }
    }
    Ok(ExitCode::SUCCESS)
}

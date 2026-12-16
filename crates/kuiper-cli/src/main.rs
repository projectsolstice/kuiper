mod changes;
mod help;
mod preinstall;
mod profile;
mod state;
mod ui;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use changes::Change;
use clap::{CommandFactory, Parser, Subcommand, error::ErrorKind};
use kuiper_store::catalog::{Catalog, DEFAULT_URL, Package};
use kuiper_store::fetch::{Fetcher, cache_key, http_agent};
use state::Installed;
use std::collections::{BTreeMap, BTreeSet};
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
    },
    /// Remove installed packages
    #[command(aliases = ["rm", "uninstall"])]
    Remove {
        #[arg(required = true)]
        package: Vec<String>,
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Refresh the catalog and upgrade installed packages
    #[command(aliases = ["up", "update"])]
    Upgrade {
        /// Show changes without applying them
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Switch to a previous generation
    Rollback {
        /// Generation to activate (defaults to the previous generation)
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
        let store = cli.store.unwrap_or_else(kuiper_store::fetch::store_dir);
        run(command, &data, &store, &http_agent(), &cache_key(), &mut ui)
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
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
    changes: &mut Vec<Change>,
    attr: &str,
    package: &Package,
    force: bool,
) {
    if let Some(installed) = lock.packages.get_mut(attr) {
        if force && !installed.force {
            installed.force = true;
            changes.push(Change {
                sym: ui::SYM_ADDED,
                attr: attr.into(),
                version: installed.package.version.clone(),
                detail: "--force".into(),
                outputs: Vec::new(),
            });
        }
    } else {
        lock.packages.insert(
            attr.into(),
            Installed {
                package: package.clone(),
                force,
            },
        );
        changes.push(Change {
            sym: ui::SYM_ADDED,
            attr: attr.into(),
            version: package.version.clone(),
            detail: pkg_summary(package),
            outputs: package.outputs().cloned().collect(),
        });
    }
}

fn run(
    command: Command,
    data: &Path,
    store: &Path,
    fetcher: &impl Fetcher,
    key: &ed25519_dalek::VerifyingKey,
    ui: &mut Ui,
) -> Result<()> {
    let started = Instant::now();
    let write = matches!(
        command,
        Command::Add { dry_run: false, .. }
            | Command::Remove { dry_run: false, .. }
            | Command::Upgrade { dry_run: false }
            | Command::Preinstall { dry_run: false, .. }
            | Command::Search { .. }
            | Command::Info { .. }
    );
    let _guard = state::directory_lock(data, write)?;
    let active = state::current(data)?;
    let cached = data.join("catalog.json.zst");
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

    let mut changes: Vec<Change> = Vec::new();
    let mut record_applied: Option<BTreeSet<String>> = None;
    let mut lock = active
        .map(|n| state::read_lock(data, n))
        .transpose()?
        .unwrap_or_default();
    let dry_run = match command {
        Command::Add {
            package,
            dry_run,
            force,
        } => {
            let catalog = load(false, !dry_run)?;
            for name in package {
                let (attr, package) = resolve_with_hint(&catalog, &name)?;
                insert_package(&mut lock, &mut changes, attr, package, force);
            }
            dry_run
        }
        Command::Remove { package, dry_run } => {
            let installed = Catalog(
                lock.packages
                    .iter()
                    .map(|(attr, p)| (attr.clone(), p.package.clone()))
                    .collect(),
            );
            for name in package {
                let (attr, pkg) = installed
                    .resolve(&name)
                    .with_context(|| format!("{name} is not installed"))?;
                let version = pkg.version.clone();
                if lock.packages.remove(attr).is_some() {
                    changes.push(Change {
                        sym: ui::SYM_REMOVED,
                        attr: attr.to_owned(),
                        version,
                        detail: String::new(),
                        outputs: Vec::new(),
                    });
                }
            }
            dry_run
        }
        Command::Upgrade { dry_run } => {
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
                    changes.push(Change {
                        sym: ui::SYM_UPGRADED,
                        attr: attr.clone(),
                        version: format!("{} → {}", old.package.version, new.version),
                        detail: String::new(),
                        outputs: new.outputs().cloned().collect(),
                    });
                    old.package = new.clone();
                }
            }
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
                state::switch(data, n)?;
                ui.done(format_args!("Activated generation {n}"));
            }
            return Ok(());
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
                return Ok(());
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
            return Ok(());
        }
        Command::List { json } => {
            if json {
                ui.out.raw(format!(
                    "{}\n",
                    serde_json::to_string_pretty(&lock.packages)?
                ));
                return Ok(());
            }
            if lock.packages.is_empty() {
                ui.out.line("No packages installed");
                return Ok(());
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
            let rows: Vec<_> = lock
                .packages
                .iter()
                .map(|(attr, installed)| {
                    let size: u64 = installed
                        .package
                        .outputs()
                        .filter_map(|p| kuiper_store::nar_size(lock.store(), p))
                        .sum();
                    (attr, installed, pkg_summary(&installed.package), size)
                })
                .collect();
            let sum_w = rows
                .iter()
                .map(|(_, _, s, _)| s.chars().count())
                .max()
                .unwrap_or(0)
                + 2;
            for (attr, installed, summary, size) in &rows {
                let size = if *size > 0 {
                    ui::pad_left(&st.dim(&ui::bytes(*size)), 8)
                } else {
                    String::new()
                };
                let line = format!(
                    "{}{}{}{size}",
                    pad(&st.bold(attr), name_w),
                    pad(&st.dim(&installed.package.version), ver_w),
                    pad(&st.dim(summary), sum_w),
                );
                ui.out.line(line.trim_end());
            }
            let count = ui::plural(lock.packages.len(), "package");
            let footer = match lock.disk_size() {
                0 => count,
                disk => format!("{count} · {} on disk", ui::bytes(disk)),
            };
            ui.out.line(st.dim(&footer));
            return Ok(());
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
                return Ok(());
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
            return Ok(());
        }
        Command::Generations { json } => {
            let gens = state::generations(data)?;
            if json {
                let items: Vec<_> = gens
                    .iter()
                    .rev()
                    .map(|n| {
                        let count = state::read_lock(data, *n)
                            .map(|l| l.packages.len())
                            .unwrap_or(0);
                        serde_json::json!({
                            "generation": n,
                            "current": Some(*n) == active,
                            "packages": count,
                        })
                    })
                    .collect();
                ui.out
                    .raw(format!("{}\n", serde_json::to_string_pretty(&items)?));
                return Ok(());
            }
            let st = ui.out.style;
            let locks: BTreeMap<u64, state::Lock> = gens
                .iter()
                .map(|n| Ok((*n, state::read_lock(data, *n)?)))
                .collect::<Result<_>>()?;
            let num_w = gens.last().map_or(1, |n| n.to_string().len());
            let empty = state::Lock::default();
            for (n, lock) in locks.iter().rev() {
                let current = Some(*n) == active;
                let dot = if current { st.green("●") } else { " ".into() };
                let label = format!("{n:>num_w$}");
                let label = if current { st.bold(&label) } else { label };
                // The first generation's diff is everything in it; after a gc,
                // the oldest left has nothing to compare with.
                let prev = locks.range(..*n).next_back().map(|(_, l)| l);
                let diff = match prev {
                    Some(prev) => lock.diff(prev, st),
                    None if *n == 1 => lock.diff(&empty, st),
                    None => String::new(),
                };
                let age = state::age(data, *n).unwrap_or_default();
                let line = format!(
                    "{dot} {label}  {}{}{diff}",
                    pad(&st.dim(&age), 10),
                    pad(&st.dim(&ui::plural(lock.packages.len(), "package")), 13),
                );
                ui.out.line(line.trim_end());
            }
            if active.is_none() {
                ui.out.line("No active generation");
            }
            return Ok(());
        }
        Command::Gc { keep, dry_run } => return state::collect(data, store, keep, dry_run, ui),
        Command::Preinstall {
            dir,
            dry_run,
            reapply,
        } => {
            let declared = preinstall::declared(dir.as_deref())?;
            if declared.is_empty() {
                ui.done("Everything is up to date");
                return Ok(());
            }
            let mut applied = preinstall::read_applied(data)?;
            let candidates: Vec<String> = declared
                .into_iter()
                .filter(|p| reapply || !applied.contains(p))
                .collect();
            if candidates.is_empty() {
                ui.done("Everything is up to date");
                return Ok(());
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
            dry_run
        }
    };

    if changes.is_empty() {
        if !dry_run && let Some(applied) = record_applied {
            preinstall::write_applied(data, &applied)?;
        }
        ui.done("Everything is up to date");
        return Ok(());
    }
    if dry_run {
        // Sizes are a nicety here: offline, the list goes without them.
        let plan = state::resolve(store, &lock.packages, fetcher, key, ui).ok();
        changes::print(ui, &changes, plan.as_ref(), true);
        return Ok(());
    }
    let staged = state::stage(data, store, &lock.packages, fetcher, key, ui)?;
    changes::download(ui, &changes, fetcher, &staged.store, &staged.plan)
        .map_err(|e| interrupted(&e, active))?;
    let fetched = staged.plan.file_size();
    let n = state::publish(data, staged, lock.packages, ui)?;
    if let Some(applied) = record_applied {
        preinstall::write_applied(data, &applied)?;
    }
    let elapsed = started.elapsed().as_secs_f32();
    let took = if fetched > 0 {
        format!("({} in {elapsed:.1}s)", ui::bytes(fetched))
    } else {
        format!("({elapsed:.1}s)")
    };
    let took = ui.out.style.dim(&took);
    ui.done(format_args!("Activated generation {n} {took}"));
    Ok(())
}

/// A download that failed part way, said so that it's clear nothing
/// changed and running again resumes it.
fn interrupted(e: &anyhow::Error, active: Option<u64>) -> anyhow::Error {
    let cause = Problem::from_error(e);
    let unchanged = match active {
        Some(n) => format!("Nothing changed. Generation {n} is still active."),
        None => "Nothing changed.".to_owned(),
    };
    Problem::new("Could not download every package")
        .reason(cause.headline)
        .reasons(cause.reasons)
        .reason(unchanged)
        .reason("Finished downloads are kept, so running the command again resumes.")
        .into()
}

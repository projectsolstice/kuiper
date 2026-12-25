//! Exercise the command dispatcher against a signed offline binary cache.

use super::*;
use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use kuiper_store::catalog::Package;
use kuiper_store::{Error, store_name};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read};
use std::os::unix::fs::MetadataExt;

const OUT: &str = "/nix/store/00000000000000000000000000000000-kuipertest-1";
const DEV: &str = "/nix/store/11111111111111111111111111111111-kuipertest-1-dev";
const DEP: &str = "/nix/store/22222222222222222222222222222222-dependency";
const MESA: &str = "/nix/store/33333333333333333333333333333333-mesa-1-dev";
const FOREIGN: &str = "/nix/store/44444444444444444444444444444444-foreign";

#[derive(Default)]
struct Cache(BTreeMap<String, Vec<u8>>);

impl Fetcher for Cache {
    fn get(&self, url: &str) -> kuiper_store::Result<Box<dyn Read>> {
        self.0
            .get(url)
            .cloned()
            .map(|bytes| Box::new(Cursor::new(bytes)) as Box<dyn Read>)
            .ok_or_else(|| Error::Invalid(format!("Unexpected request {url}")))
    }
}

enum Node<'a> {
    Directory(&'a [(&'a str, Node<'a>)]),
    File(&'a str),
    Executable,
}

impl Node<'_> {
    fn encode(&self, out: &mut Vec<u8>) {
        field(out, b"(");
        field(out, b"type");
        match self {
            Self::Directory(entries) => {
                field(out, b"directory");
                for (name, child) in *entries {
                    for token in ["entry", "(", "name", name, "node"] {
                        field(out, token.as_bytes());
                    }
                    child.encode(out);
                    field(out, b")");
                }
            }
            Self::File(data) => {
                field(out, b"regular");
                field(out, b"contents");
                field(out, data.as_bytes());
            }
            Self::Executable => {
                for token in ["regular", "executable", "", "contents", "#!/bin/sh\n"] {
                    field(out, token.as_bytes());
                }
            }
        }
        field(out, b")");
    }
}

fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_le_bytes());
    out.extend(bytes);
    out.resize(out.len().next_multiple_of(8), 0);
}

fn mock_hash(nar: &[u8]) -> String {
    let digest = Sha256::digest(nar);
    let digits: String = (0..52)
        .rev()
        .map(|i| {
            let value = (0..5)
                .filter(|j| {
                    let bit = i * 5 + j;
                    bit < 256 && digest[bit / 8] & (1 << (bit % 8)) != 0
                })
                .map(|j| 1 << j)
                .sum::<usize>();
            b"0123456789abcdfghijklmnpqrsvwxyz"[value] as char
        })
        .collect();
    format!("sha256:{digits}")
}

impl Cache {
    fn insert_at(
        &mut self,
        base_url: &str,
        key_name: &str,
        key: &SigningKey,
        path: &str,
        references: &[&str],
        node: Node<'_>,
    ) -> Result<()> {
        let mut nar = Vec::new();
        field(&mut nar, b"nix-archive-1");
        node.encode(&mut nar);
        let hash = mock_hash(&nar);
        let size = nar.len();
        let name = store_name(path)?;
        let filenames = references
            .iter()
            .map(|path| store_name(path))
            .collect::<kuiper_store::Result<Vec<_>>>()?;
        let fingerprint = format!("1;{path};{hash};{size};{}", references.join(","));
        let signature = STANDARD.encode(key.sign(fingerprint.as_bytes()).to_bytes());
        let url = format!("nar/{name}.nar");
        let narinfo = format!(
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: {}\nSig: {key_name}:{signature}\n",
            filenames.join(" ")
        );
        let base = base_url.trim_end_matches('/');
        self.0.insert(format!("{base}/{url}"), nar);
        self.0.insert(
            format!("{base}/{}.narinfo", &name[..32]),
            narinfo.into_bytes(),
        );
        Ok(())
    }

    fn insert(
        &mut self,
        key: &SigningKey,
        path: &str,
        references: &[&str],
        node: Node<'_>,
    ) -> Result<()> {
        self.insert_at(
            kuiper_store::fetch::DEFAULT_CACHE_URL,
            "cache.nixos.org-1",
            key,
            path,
            references,
            node,
        )
    }
}

fn test_cache(key: &SigningKey) -> Result<BinaryCache> {
    Ok(BinaryCache::new(
        kuiper_store::fetch::DEFAULT_CACHE_URL,
        "cache.nixos.org-1",
        key.verifying_key(),
    )?)
}

fn exec(
    command: Command,
    data: &Path,
    config: &Path,
    store: &Path,
    fetcher: &impl Fetcher,
    cache: &BinaryCache,
    ui: &mut Ui,
) -> Result<()> {
    assert_eq!(
        run(command, data, config, store, fetcher, cache, ui)?,
        ExitCode::SUCCESS
    );
    Ok(())
}

#[test]
fn install_remove_rollback_and_collect() -> Result<()> {
    use Node::{Directory as Dir, File as Text};
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    let config = tmp.path().join("config");
    let other = tmp.path().join("other");
    let other_config = tmp.path().join("other-config");
    fs::create_dir(&store)?;
    fs::create_dir(&data)?;
    fs::create_dir(&other)?;
    fs::create_dir(store.join(store_name(FOREIGN)?))?;
    let key = SigningKey::from_bytes(&[7; 32]);
    let verified = test_cache(&key)?;
    let mut cache = Cache::default();
    cache.insert(
        &key,
        OUT,
        &[DEP, OUT],
        Dir(&[
            ("bin", Dir(&[("sh", Node::Executable)])),
            ("lib", Dir(&[("libx.so", Text("fixture"))])),
        ]),
    )?;
    let pc = format!("libdir={OUT}/lib\nName: x\nLibs: -L${{libdir}} -lx\n");
    cache.insert(
        &key,
        DEV,
        &[OUT],
        Dir(&[
            ("include", Dir(&[("x.h", Text("/* fixture */"))])),
            (
                "lib",
                Dir(&[(
                    "pkgconfig",
                    Dir(&[("glibc.pc", Text(&pc)), ("x.pc", Text(&pc))]),
                )]),
            ),
            (
                "share",
                Dir(&[("doc", Dir(&[("README", Text("fixture"))]))]),
            ),
        ]),
    )?;
    cache.insert(&key, DEP, &[], Dir(&[]))?;
    cache.insert(
        &key,
        MESA,
        &[],
        Dir(&[
            ("include", Dir(&[("unsafe.h", Text("host ABI"))])),
            (
                "lib",
                Dir(&[("pkgconfig", Dir(&[("innocent.pc", Text(&pc))]))]),
            ),
        ]),
    )?;
    let package = |path: &str, dev: Option<&str>| Package {
        version: "1".into(),
        description: "A fixture".into(),
        main_program: (path == OUT).then_some("fixture".into()),
        bin: vec![],
        paths: vec![path.into()],
        dev: dev.map(str::to_owned),
    };
    let catalog = Catalog(BTreeMap::from([
        ("kuipertest".into(), package(OUT, Some(DEV))),
        ("gpu".into(), package(MESA, None)),
    ]));
    catalog.save(&data.join("catalog.json.zst"))?;
    catalog.save(&other.join("catalog.json.zst"))?;
    let out = ui::SharedBuf::default();
    let err = ui::SharedBuf::default();
    let mut ui = Ui::plain(out, err.clone());
    let add = |dry_run: bool, force: bool| Command::Add {
        package: vec!["fixture".into(), "gpu".into()],
        dry_run,
        force,
        pin: false,
        note: None,
    };
    exec(
        add(true, false),
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert!(!data.join("generations").exists());
    assert!(!config.join("packages.toml").exists());
    exec(
        add(false, false),
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));
    for path in [OUT, DEV, DEP, MESA] {
        assert!(store.join(store_name(path)?).is_dir());
    }
    let current = data.join("current");
    assert!(current.join("share/applications").is_dir());
    assert!(!current.join("bin/sh").exists());
    assert!(err.text().contains("/usr/bin already provides"));
    assert_eq!(fs::read(current.join("include/x.h"))?, b"/* fixture */");
    assert_eq!(fs::read(current.join("share/doc/README"))?, b"fixture");
    assert!(!current.join("include/unsafe.h").exists());
    assert!(!current.join("lib/pkgconfig/glibc.pc").exists());
    assert!(!current.join("lib/pkgconfig/innocent.pc").exists());
    assert!(
        fs::read_to_string(current.join("lib/pkgconfig/x.pc"))?.contains(&format!(
            "-Wl,-rpath,{}/{}/lib",
            store.display(),
            store_name(OUT)?
        ))
    );
    assert!(!data.join("manifest.toml").exists());
    let manifest = fs::read_to_string(config.join("packages.toml"))?;
    assert!(manifest.contains("kuipertest"));

    // A second profile sharing the store protects its closure from the first's GC.
    let offline = Cache::default();
    exec(
        Command::Add {
            package: vec!["fixture".into()],
            dry_run: false,
            force: false,
            pin: false,
            note: None,
        },
        &other,
        &other_config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    let remove = |dry_run| Command::Remove {
        package: vec!["fixture".into(), "gpu".into()],
        dry_run,
        pin: false,
        note: None,
    };
    exec(
        remove(true),
        &data,
        &config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));
    exec(
        remove(false),
        &data,
        &config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(2));
    assert!(!fs::read_to_string(config.join("packages.toml"))?.contains("kuipertest"));
    assert!(!current.join("include/x.h").exists());
    let gc = |dry_run| Command::Gc { keep: 1, dry_run };
    exec(
        gc(true),
        &data,
        &config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    assert!(data.join("generations/1").is_dir());
    assert!(store.join(store_name(MESA)?).is_dir());
    exec(
        Command::Rollback { generation: None },
        &data,
        &config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));
    assert!(fs::read_to_string(config.join("packages.toml"))?.contains("kuipertest"));
    exec(
        gc(false),
        &data,
        &config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    assert!(data.join("generations/1").is_dir());
    assert!(current.join("include/x.h").exists());
    exec(
        Command::Rollback {
            generation: Some(2),
        },
        &data,
        &config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    exec(
        gc(false),
        &data,
        &config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    assert!(!data.join("generations/1").exists());
    assert!(!store.join(store_name(MESA)?).exists());
    for path in [OUT, DEV, DEP, FOREIGN] {
        assert!(store.join(store_name(path)?).is_dir());
    }
    exec(
        Command::Remove {
            package: vec!["fixture".into()],
            dry_run: false,
            pin: false,
            note: None,
        },
        &other,
        &other_config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    exec(
        gc(false),
        &other,
        &other_config,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    for path in [OUT, DEV, DEP] {
        assert!(!store.join(store_name(path)?).exists());
    }
    assert!(store.join(store_name(FOREIGN)?).is_dir());
    Ok(())
}

#[test]
fn forced_binary_is_a_hard_link_with_a_store_record() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let output = tmp.path().join(store_name(OUT)?);
    let bin = output.join("bin");
    fs::create_dir_all(&bin)?;
    fs::copy("/usr/bin/sh", bin.join("sh")).context("creating a host binary fixture")?;
    let generation = tmp.path().join("generation");
    // Supply a generation-local copy so this test needs no built kuiper-shim.
    fs::create_dir(&generation)?;
    fs::copy("/usr/bin/sh", generation.join(".shim"))?;
    let catalog = BTreeMap::from([(
        "test".into(),
        Installed {
            package: Package {
                version: "1".into(),
                description: String::new(),
                main_program: None,
                bin: vec![],
                paths: vec![OUT.into()],
                dev: None,
            },
            force: true,
            tap: None,
        },
    )]);
    let mut ui = Ui::plain(ui::SharedBuf::default(), ui::SharedBuf::default());
    profile::build(&generation, tmp.path(), &catalog, &mut ui)?;
    assert_eq!(
        generation.join(".shim").metadata()?.ino(),
        generation.join("bin/sh").metadata()?.ino()
    );
    assert_eq!(
        fs::read_to_string(generation.join("shims/sh"))?,
        format!("{}/bin/sh\n", output.display())
    );
    Ok(())
}

#[test]
fn preinstall_respects_user_removals_reapply_and_failed_fetch_retry() -> Result<()> {
    use Node::{Directory as Dir, File as Text};
    const PKG_A: &str = "/nix/store/55555555555555555555555555555555-alpha-1";
    const PKG_B: &str = "/nix/store/66666666666666666666666666666666-beta-1";
    const PKG_C: &str = "/nix/store/77777777777777777777777777777777-gamma-1";

    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    let config = tmp.path().join("config");
    let lists = tmp.path().join("preinstall.d");
    fs::create_dir(&store)?;
    fs::create_dir(&data)?;
    fs::create_dir(&lists)?;

    let key = SigningKey::from_bytes(&[9; 32]);
    let verified = test_cache(&key)?;
    let mut cache = Cache::default();
    for path in [PKG_A, PKG_B, PKG_C] {
        cache.insert(
            &key,
            path,
            &[],
            Dir(&[("share", Dir(&[("ok", Text("1"))]))]),
        )?;
    }
    let pkg = |path: &str| Package {
        version: "1".into(),
        description: "Fixture".into(),
        main_program: None,
        bin: vec![],
        paths: vec![path.into()],
        dev: None,
    };
    let catalog = Catalog(BTreeMap::from([
        ("alpha".into(), pkg(PKG_A)),
        ("beta".into(), pkg(PKG_B)),
        ("gamma".into(), pkg(PKG_C)),
    ]));
    catalog.save(&data.join("catalog.json.zst"))?;

    let list_file = lists.join("mercury.toml");
    fs::write(&list_file, "packages = [\"alpha\", \"beta\"]\n")?;

    let mut ui = Ui::plain(ui::SharedBuf::default(), ui::SharedBuf::default());
    let mut notifications: Vec<notify::Message> = Vec::new();
    let pre = |dry_run: bool, reapply: bool, no_notify: bool| Command::Preinstall {
        dir: Some(lists.clone()),
        dry_run,
        reapply,
        no_notify,
    };

    // Dry run does not mutate generations, preinstall.toml, or notify.
    let code = run_with_notifier(
        pre(true, false, false),
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
        &mut |msg, _| notifications.push(msg.clone()),
    )?;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(state::current(&data)?, None);
    assert!(!data.join(preinstall::STATE_FILE).exists());
    assert!(notifications.is_empty());

    // Failed fetch leaves preinstall.toml unwritten and does not notify.
    let broken = run_with_notifier(
        pre(false, false, false),
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
        &mut |msg, _| notifications.push(msg.clone()),
    );
    assert!(broken.is_err());
    assert_eq!(state::current(&data)?, None);
    assert!(!data.join(preinstall::STATE_FILE).exists());
    assert!(notifications.is_empty());

    // Real preinstall creates generation 1, records both packages, and notifies.
    let code = run_with_notifier(
        pre(false, false, false),
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
        &mut |msg, _| notifications.push(msg.clone()),
    )?;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(state::current(&data)?, Some(1));
    let applied = preinstall::read_applied(&data)?;
    assert_eq!(applied, BTreeSet::from(["alpha".into(), "beta".into()]));
    assert_eq!(notifications, vec![notify::preinstall_message(2)]);
    notifications.clear();

    // Second run is a zero-network no-op and does not notify.
    let code = run_with_notifier(
        pre(false, false, false),
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
        &mut |msg, _| notifications.push(msg.clone()),
    )?;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(state::current(&data)?, Some(1));
    assert!(notifications.is_empty());

    // User removes alpha; subsequent preinstall leaves it removed and does not notify.
    exec(
        Command::Remove {
            package: vec!["alpha".into()],
            dry_run: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(2));
    let code = run_with_notifier(
        pre(false, false, false),
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
        &mut |msg, _| notifications.push(msg.clone()),
    )?;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(state::current(&data)?, Some(2));
    assert!(!state::read_lock(&data, 2)?.packages.contains_key("alpha"));
    assert!(notifications.is_empty());

    // Adding gamma with --no-notify installs only gamma and suppresses notification.
    fs::write(&list_file, "packages = [\"alpha\", \"beta\", \"gamma\"]\n")?;
    let code = run_with_notifier(
        pre(false, false, true),
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
        &mut |msg, _| notifications.push(msg.clone()),
    )?;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(state::current(&data)?, Some(3));
    let lock = state::read_lock(&data, 3)?;
    assert!(!lock.packages.contains_key("alpha"));
    assert!(lock.packages.contains_key("beta"));
    assert!(lock.packages.contains_key("gamma"));
    assert!(notifications.is_empty());

    // --reapply restores the user-removed package and notifies for 1 package.
    let code = run_with_notifier(
        pre(false, true, false),
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
        &mut |msg, _| notifications.push(msg.clone()),
    )?;
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(state::current(&data)?, Some(4));
    assert!(state::read_lock(&data, 4)?.packages.contains_key("alpha"));
    assert_eq!(notifications, vec![notify::preinstall_message(1)]);
    Ok(())
}

#[test]
fn sync_diff_pin_and_ephemeral_run() -> Result<()> {
    use Node::{Directory as Dir, File as Text};
    const PKG_A: &str = "/nix/store/55555555555555555555555555555555-alpha-1";
    const PKG_A2: &str = "/nix/store/88888888888888888888888888888888-alpha-2";
    const PKG_B: &str = "/nix/store/66666666666666666666666666666666-beta-1";
    const PKG_C: &str = "/nix/store/77777777777777777777777777777777-gamma-1";

    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    let config = tmp.path().join("config");
    fs::create_dir(&store)?;
    fs::create_dir(&data)?;
    fs::create_dir(&config)?;

    let key = SigningKey::from_bytes(&[11; 32]);
    let verified = test_cache(&key)?;
    let mut cache = Cache::default();
    cache.insert(
        &key,
        PKG_A,
        &[],
        Dir(&[
            ("include", Dir(&[("alpha.h", Text("/* alpha 1 */"))])),
            (
                "share",
                Dir(&[(
                    "applications",
                    Dir(&[("alpha.desktop", Text("[Desktop Entry]\nName=Alpha\n"))]),
                )]),
            ),
        ]),
    )?;
    cache.insert(
        &key,
        PKG_A2,
        &[],
        Dir(&[("include", Dir(&[("alpha.h", Text("/* alpha 2 */"))]))]),
    )?;
    cache.insert(
        &key,
        PKG_B,
        &[],
        Dir(&[("include", Dir(&[("beta.h", Text("/* beta */"))]))]),
    )?;
    cache.insert(
        &key,
        PKG_C,
        &[],
        Dir(&[("include", Dir(&[("gamma.h", Text("/* gamma */"))]))]),
    )?;

    let pkg = |path: &str, ver: &str| Package {
        version: ver.into(),
        description: "Fixture".into(),
        main_program: None,
        bin: vec![],
        paths: vec![path.into()],
        dev: None,
    };
    let catalog = Catalog(BTreeMap::from([
        ("alpha".into(), pkg(PKG_A, "1.0")),
        ("beta".into(), pkg(PKG_B, "1.0")),
        ("gamma".into(), pkg(PKG_C, "1.0")),
    ]));
    catalog.save(&data.join("catalog.json.zst"))?;

    // 1. Write packages.toml and sync -> generation 1 (pinned with note).
    fs::write(
        config.join("packages.toml"),
        "packages = [\"alpha\", \"beta\"]\n",
    )?;
    let out = ui::SharedBuf::default();
    let err = ui::SharedBuf::default();
    let mut ui = Ui::plain(out.clone(), err);
    exec(
        Command::Sync {
            file: None,
            dry_run: false,
            refresh: false,
            pin: true,
            note: Some("baseline".into()),
        },
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));
    assert_eq!(
        state::read_pin(&data, 1)?,
        Some(state::Pin {
            note: Some("baseline".into())
        })
    );
    assert_eq!(
        fs::read_to_string(data.join("current/share/applications/alpha.desktop"))?,
        "[Desktop Entry]\nName=Alpha\n"
    );

    // 2. Edit packages.toml to remove beta and add gamma, then sync -> generation 2.
    fs::write(
        config.join("packages.toml"),
        "packages = [\"alpha\", \"gamma\"]\n",
    )?;
    exec(
        Command::Sync {
            file: None,
            dry_run: false,
            refresh: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(2));
    let lock2 = state::read_lock(&data, 2)?;
    assert!(lock2.packages.contains_key("alpha"));
    assert!(!lock2.packages.contains_key("beta"));
    assert!(lock2.packages.contains_key("gamma"));

    // 3. Diff generation 1 -> 2 in JSON and text.
    let diff_out = ui::SharedBuf::default();
    let mut diff_ui = Ui::plain(diff_out.clone(), ui::SharedBuf::default());
    exec(
        Command::Diff {
            from: None,
            to: None,
            json: true,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut diff_ui,
    )?;
    let parsed: serde_json::Value = serde_json::from_str(&diff_out.text())?;
    assert_eq!(parsed["from"], 1);
    assert_eq!(parsed["to"], 2);
    assert_eq!(parsed["added"][0]["attr"], "gamma");
    assert_eq!(parsed["removed"][0]["attr"], "beta");

    // 4. GC with keep=1 must preserve pinned generation 1 and its store path (PKG_B).
    exec(
        Command::Gc {
            keep: 1,
            dry_run: false,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert!(data.join("generations/1").is_dir());
    assert!(store.join(store_name(PKG_B)?).is_dir());

    // 5. Unpin generation 1, then GC prunes generation 1 and PKG_B.
    exec(
        Command::Unpin {
            generation: Some(1),
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::read_pin(&data, 1)?, None);
    exec(
        Command::Gc {
            keep: 1,
            dry_run: false,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert!(!data.join("generations/1").exists());
    assert!(!store.join(store_name(PKG_B)?).exists());

    // 6. Ephemeral run fetches PKG_B and exposes its include/ without mutating generation 2 or packages.toml.
    let status = run(
        Command::Run {
            package: vec!["beta".into()],
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "test -f \"$KUIPER_EPHEMERAL/include/beta.h\"".into(),
            ],
        },
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
    )?;
    assert_eq!(status, ExitCode::SUCCESS);
    assert_eq!(state::current(&data)?, Some(2));
    assert!(!state::read_lock(&data, 2)?.packages.contains_key("beta"));

    // Ephemeral run propagates non-zero exit codes cleanly.
    let status = run(
        Command::Run {
            package: vec!["beta".into()],
            command: vec!["/bin/sh".into(), "-c".into(), "exit 7".into()],
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(status, ExitCode::from(7));

    // 7. Generations JSON includes pin metadata.
    exec(
        Command::Pin {
            generation: None,
            note: Some("good".into()),
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    let gen_out = ui::SharedBuf::default();
    let mut gen_ui = Ui::plain(gen_out.clone(), ui::SharedBuf::default());
    exec(
        Command::Generations { json: true },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut gen_ui,
    )?;
    let gens: serde_json::Value = serde_json::from_str(&gen_out.text())?;
    assert_eq!(gens[0]["generation"], 2);
    assert_eq!(gens[0]["pinned"], true);
    assert_eq!(gens[0]["note"], "good");

    // 8. Upgrade-style diff shows changed version.
    let catalog2 = Catalog(BTreeMap::from([
        ("alpha".into(), pkg(PKG_A2, "2.0")),
        ("beta".into(), pkg(PKG_B, "1.0")),
        ("gamma".into(), pkg(PKG_C, "1.0")),
    ]));
    catalog2.save(&data.join("catalog.json.zst"))?;
    let mut upgraded_lock = state::read_lock(&data, 2)?;
    upgraded_lock.packages.insert(
        "alpha".into(),
        Installed {
            package: pkg(PKG_A2, "2.0"),
            force: false,
            tap: None,
        },
    );
    state::publish(
        &data,
        &store,
        upgraded_lock.packages,
        None,
        None,
        &cache,
        &verified,
        &mut ui,
    )?;
    let diff2_out = ui::SharedBuf::default();
    let mut diff2_ui = Ui::plain(diff2_out.clone(), ui::SharedBuf::default());
    exec(
        Command::Diff {
            from: Some(2),
            to: Some(3),
            json: false,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut diff2_ui,
    )?;
    let text = diff2_out.text();
    assert!(text.contains("Generation 2 → 3"));
    assert!(text.contains("alpha") && text.contains("1.0 → 2.0"));
    Ok(())
}

#[test]
fn review_regressions_manifest_gc_roots_diff_and_ephemeral() -> Result<()> {
    use Node::{Directory as Dir, File as Text};
    const PKG_A: &str = "/nix/store/55555555555555555555555555555555-alpha-1";
    const PKG_B: &str = "/nix/store/66666666666666666666666666666666-beta-1";

    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    let config = tmp.path().join("config");
    fs::create_dir(&store)?;
    fs::create_dir(&data)?;
    fs::create_dir(&config)?;

    let key = SigningKey::from_bytes(&[13; 32]);
    let verified = test_cache(&key)?;
    let mut cache = Cache::default();
    cache.insert(
        &key,
        PKG_A,
        &[],
        Dir(&[("include", Dir(&[("alpha.h", Text("/* a */"))]))]),
    )?;
    cache.insert(
        &key,
        PKG_B,
        &[],
        Dir(&[("include", Dir(&[("beta.h", Text("/* b */"))]))]),
    )?;

    let catalog = Catalog(BTreeMap::from([
        (
            "alpha".into(),
            Package {
                version: "1.0".into(),
                description: "Alpha".into(),
                main_program: Some("sh".into()), // deliberately not in PKG_A/bin
                bin: vec![],
                paths: vec![PKG_A.into()],
                dev: None,
            },
        ),
        (
            "beta".into(),
            Package {
                version: "1.0".into(),
                description: "Beta".into(),
                main_program: None,
                bin: vec![],
                paths: vec![PKG_B.into()],
                dev: None,
            },
        ),
    ]));
    catalog.save(&data.join("catalog.json.zst"))?;
    let mut ui = Ui::plain(ui::SharedBuf::default(), ui::SharedBuf::default());

    // 1. Malformed manifests (unknown fields or missing `packages`) are rejected.
    fs::write(config.join("packages.toml"), "pakages = [\"alpha\"]\n")?;
    assert!(state::read_manifest(&config.join("packages.toml")).is_err());
    fs::write(config.join("packages.toml"), "")?;
    assert!(state::read_manifest(&config.join("packages.toml")).is_err());

    // 2. Unsynced packages.toml edits are not clobbered by `add` or `remove`.
    fs::write(config.join("packages.toml"), "packages = [\"alpha\"]\n")?;
    let err = run(
        Command::Add {
            package: vec!["beta".into()],
            dry_run: false,
            force: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
    );
    assert!(err.is_err());
    assert_eq!(state::current(&data)?, None);
    assert_eq!(
        fs::read_to_string(config.join("packages.toml"))?,
        "packages = [\"alpha\"]\n"
    );

    // Sync brings active generation into alignment, then `add --force` works.
    exec(
        Command::Sync {
            file: None,
            dry_run: false,
            refresh: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &cache,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));
    exec(
        Command::Add {
            package: vec!["alpha".into()],
            dry_run: false,
            force: true,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(2));

    // 3. Diff distinguishes force-only changes from actual rebuilds in text and JSON.
    let diff_json = ui::SharedBuf::default();
    let mut diff_json_ui = Ui::plain(diff_json.clone(), ui::SharedBuf::default());
    exec(
        Command::Diff {
            from: Some(1),
            to: Some(2),
            json: true,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut diff_json_ui,
    )?;
    let parsed: serde_json::Value = serde_json::from_str(&diff_json.text())?;
    assert_eq!(parsed["changed"][0]["kind"], "force");
    assert_eq!(parsed["changed"][0]["from_force"], false);
    assert_eq!(parsed["changed"][0]["to_force"], true);

    let diff_text = ui::SharedBuf::default();
    let mut diff_text_ui = Ui::plain(diff_text.clone(), ui::SharedBuf::default());
    exec(
        Command::Diff {
            from: Some(1),
            to: Some(2),
            json: false,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut diff_text_ui,
    )?;
    assert!(diff_text.text().contains("--force"));
    assert!(!diff_text.text().contains("rebuilt"));

    // 4. Unwritable config path leaves active generation unchanged on add and rollback.
    let bad_config = tmp.path().join("not-a-dir");
    fs::write(&bad_config, "blocker")?;
    let bad_rollback = run(
        Command::Rollback { generation: None },
        &data,
        &bad_config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    );
    assert!(bad_rollback.is_err());
    assert_eq!(state::current(&data)?, Some(2));

    // 5. Live EphemeralRoot protects unreferenced store paths from GC; dropping lets GC reclaim.
    let closure = {
        let store_lock = kuiper_store::StoreLock::acquire(&store)?;
        let canonical = store.canonicalize()?;
        let closure = kuiper_store::fetch::install_locked(
            &cache,
            &verified,
            &canonical,
            [PKG_B.into()],
            &store_lock,
        )?;
        let root = state::EphemeralRoot::register(&canonical, &closure, &store_lock)?;
        drop(store_lock);
        exec(
            Command::Gc {
                keep: 1,
                dry_run: false,
            },
            &data,
            &config,
            &store,
            &Cache::default(),
            &verified,
            &mut ui,
        )?;
        assert!(store.join(store_name(PKG_B)?).is_dir());
        drop(root);
        closure
    };
    assert!(closure.contains(PKG_B));
    exec(
        Command::Gc {
            keep: 1,
            dry_run: false,
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert!(!store.join(store_name(PKG_B)?).exists());

    // 6. Inferred `run` executable missing from temporary profile fails instead of running host `sh`.
    let inferred_err = run(
        Command::Run {
            package: vec!["alpha".into()],
            command: vec![],
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    );
    assert!(inferred_err.is_err());

    // 7. Ephemeral `run` does not leak ephemeral temp dir via LD_RUN_PATH, and clap parses `-- <cmd> --flag`.
    let parsed_cli = Cli::try_parse_from(["kuiper", "run", "alpha", "--", "sh", "-c", "true"])?;
    assert!(matches!(
        parsed_cli.command,
        Some(Command::Run { ref package, ref command })
            if package == &["alpha"] && command == &["sh", "-c", "true"]
    ));
    let status = run(
        Command::Run {
            package: vec!["alpha".into()],
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "case \":${LD_RUN_PATH:-}:\" in *\"$KUIPER_EPHEMERAL\"*) exit 1 ;; *) exit 0 ;; esac"
                    .into(),
            ],
        },
        &data,
        &config,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(status, ExitCode::SUCCESS);
    Ok(())
}

#[test]
fn config_toml_overrides_catalog_and_binary_cache_mirror() -> Result<()> {
    use Node::{Directory as Dir, File as Text};
    const MIRROR_PKG: &str = "/nix/store/55555555555555555555555555555555-mirrored-1.0";
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    let config = tmp.path().join("config");
    fs::create_dir_all(&store)?;
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&config)?;

    let mirror_url = "https://mirror.mercury.local/nix";
    let catalog_url = "https://mirror.mercury.local/catalog.json.zst";
    let mirror_key = SigningKey::from_bytes(&[21; 32]);
    let mirror_pub_b64 = STANDARD.encode(mirror_key.verifying_key().to_bytes());

    fs::write(
        config.join("config.toml"),
        format!(
            "catalog_url = \"{catalog_url}\"\ncache_url = \"{mirror_url}\"\ncache_public_key = \"mirror-1:{mirror_pub_b64}\"\n"
        ),
    )?;

    let mut cache = Cache::default();
    cache.insert_at(
        mirror_url,
        "mirror-1",
        &mirror_key,
        MIRROR_PKG,
        &[],
        Dir(&[("include", Dir(&[("mirror.h", Text("/* ok */"))]))]),
    )?;
    let cat = Catalog(BTreeMap::from([(
        "mirrored".into(),
        Package {
            version: "1.0".into(),
            description: "From custom mirror".into(),
            main_program: None,
            bin: vec![],
            paths: vec![MIRROR_PKG.into()],
            dev: None,
        },
    )]));
    let cat_tmp = tmp.path().join("cat.zst");
    cat.save(&cat_tmp)?;
    cache.0.insert(catalog_url.into(), fs::read(&cat_tmp)?);

    let out = ui::SharedBuf::default();
    let err = ui::SharedBuf::default();
    let mut ui = Ui::plain(out, err);
    exec(
        Command::Add {
            package: vec!["mirrored".into()],
            dry_run: false,
            force: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &cache,
        &BinaryCache::nixos(),
        &mut ui,
    )?;
    assert_eq!(
        fs::read_to_string(data.join("current/include/mirror.h"))?,
        "/* ok */"
    );
    Ok(())
}

#[test]
fn tap_lifecycle_add_upgrade_rollback_remove_and_gc() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    let config = tmp.path().join("config");
    fs::create_dir_all(&store)?;
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&config)?;

    // Empty nixpkgs catalog cached so tap tests don't need upstream catalog fetch.
    let empty_cat = Catalog(BTreeMap::new());
    empty_cat.save(&data.join("catalog.json.zst"))?;

    let v1_payload = b"#!/bin/sh\necho antigravity-v1\n".to_vec();
    let v2_payload = b"#!/bin/sh\necho antigravity-v2-upgraded\n".to_vec();
    let hex_sha = |bytes: &[u8]| -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let v1_sha = hex_sha(&v1_payload);
    let v2_sha = hex_sha(&v2_payload);

    let tap_url = "https://raw.githubusercontent.com/sid/kuiper-tap-personal/main/tap.toml";
    let tap_v1 = format!(
        r#"
description = "Personal Mercury tap"

[packages.antigravity]
version = "1.0.0"
description = "Antigravity Desktop"
url = "https://releases.example.com/Antigravity-1.0.0.AppImage"
sha256 = "{v1_sha}"
[packages.antigravity.desktop]
name = "Antigravity"
categories = ["Development"]
"#
    );
    let tap_v2 = format!(
        r#"
description = "Personal Mercury tap"

[packages.antigravity]
version = "2.0.0"
description = "Antigravity Desktop"
url = "https://releases.example.com/Antigravity-2.0.0.AppImage"
sha256 = "{v2_sha}"
[packages.antigravity.desktop]
name = "Antigravity"
categories = ["Development"]
"#
    );

    let mut fetcher = Cache::default();
    fetcher.0.insert(tap_url.into(), tap_v1.into_bytes());
    fetcher.0.insert(
        "https://releases.example.com/Antigravity-1.0.0.AppImage".into(),
        v1_payload,
    );
    fetcher.0.insert(
        "https://releases.example.com/Antigravity-2.0.0.AppImage".into(),
        v2_payload,
    );

    let out = ui::SharedBuf::default();
    let err = ui::SharedBuf::default();
    let mut ui = Ui::plain(out.clone(), err);

    // 1. Add tap and verify duplicate tap names are rejected without overwriting.
    exec(
        Command::Tap {
            action: TapCommand::Add {
                spec: "sid/kuiper-tap-personal".into(),
                name: None,
            },
        },
        &data,
        &config,
        &store,
        &fetcher,
        &BinaryCache::nixos(),
        &mut ui,
    )?;
    assert!(out.text().contains("Added tap personal (1 package)"));
    assert!(
        run(
            Command::Tap {
                action: TapCommand::Add {
                    spec: "other/kuiper-tap-personal".into(),
                    name: None,
                },
            },
            &data,
            &config,
            &store,
            &fetcher,
            &BinaryCache::nixos(),
            &mut ui,
        )
        .is_err()
    );

    exec(
        Command::Tap {
            action: TapCommand::List { json: false },
        },
        &data,
        &config,
        &store,
        &fetcher,
        &BinaryCache::nixos(),
        &mut ui,
    )?;
    assert!(out.text().contains("personal"));

    // 1b. Explicit `<tap>/<pkg>` works without any nixpkgs catalog cached or reachable.
    fs::remove_file(data.join("catalog.json.zst"))?;
    exec(
        Command::Info {
            package: "personal/antigravity".into(),
            json: false,
        },
        &data,
        &config,
        &store,
        &fetcher,
        &BinaryCache::nixos(),
        &mut ui,
    )?;
    empty_cat.save(&data.join("catalog.json.zst"))?;

    // 2. Search and add tap package (unqualified).
    exec(
        Command::Search {
            query: "antigravity".into(),
            json: false,
        },
        &data,
        &config,
        &store,
        &fetcher,
        &BinaryCache::nixos(),
        &mut ui,
    )?;
    assert!(out.text().contains("personal/antigravity"));

    // Ensure KUIPER_SHIM points to a dummy executable for profile::build.
    let fake_shim = tmp.path().join("fake-shim");
    fs::write(&fake_shim, b"#!/bin/sh\n")?;
    let key = SigningKey::from_bytes(&[31; 32]);
    let verified = test_cache(&key)?;

    // Build without relying on KUIPER_SHIM env race by using a package with no bin conflict:
    // Actually profile::build uses current_exe().with_file_name("kuiper-shim") or KUIPER_SHIM.
    // Let's verify tap package installation via publish using our test binary's shim path if present,
    // or check if kuiper-shim is already built next to test binary.
    // In `cargo test`, `forced_binary_is_a_hard_link_with_a_store_record` tests shim; let's check!
    let shim_bin = std::env::current_exe()?.with_file_name("kuiper-shim");
    if !shim_bin.exists() {
        let _ = fs::copy(&fake_shim, &shim_bin);
    }

    exec(
        Command::Add {
            package: vec!["antigravity".into()],
            dry_run: false,
            force: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &fetcher,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));
    assert!(data.join("current/bin/antigravity").exists());
    assert!(
        fs::read_to_string(data.join("current/share/applications/antigravity.desktop"))?
            .contains("Name=Antigravity")
    );
    assert!(fs::read_to_string(config.join("packages.toml"))?.contains("personal/antigravity"));

    // 3. Upgrade tap package to 2.0.0.
    let cat_tmp = tmp.path().join("cat2.zst");
    empty_cat.save(&cat_tmp)?;
    fetcher.0.insert(
        kuiper_store::catalog::DEFAULT_URL.into(),
        fs::read(&cat_tmp)?,
    );
    fetcher.0.insert(tap_url.into(), tap_v2.into_bytes());
    exec(
        Command::Upgrade {
            dry_run: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &fetcher,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(2));
    assert!(out.text().contains("1.0.0 → 2.0.0"));

    // 4. Rollback to 1.0.0, then remove and GC with reclaimed space reporting.
    exec(
        Command::Rollback {
            generation: Some(1),
        },
        &data,
        &config,
        &store,
        &fetcher,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));

    exec(
        Command::Remove {
            package: vec!["antigravity".into()],
            dry_run: false,
            pin: false,
            note: None,
        },
        &data,
        &config,
        &store,
        &fetcher,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(3));

    exec(
        Command::Gc {
            keep: 1,
            dry_run: false,
        },
        &data,
        &config,
        &store,
        &fetcher,
        &verified,
        &mut ui,
    )?;
    assert!(out.text().contains("Reclaimed "));
    assert!(out.text().contains("store path"));
    assert!(out.text().contains("generation"));
    Ok(())
}

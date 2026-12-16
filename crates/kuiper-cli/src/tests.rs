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
    fn insert(
        &mut self,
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
            "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: {}\nSig: cache.nixos.org-1:{signature}\n",
            filenames.join(" ")
        );
        self.0.insert(format!("https://cache.nixos.org/{url}"), nar);
        self.0.insert(
            format!("https://cache.nixos.org/{}.narinfo", &name[..32]),
            narinfo.into_bytes(),
        );
        Ok(())
    }
}

#[test]
fn install_remove_rollback_and_collect() -> Result<()> {
    use Node::{Directory as Dir, File as Text};
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    let other = tmp.path().join("other");
    fs::create_dir(&store)?;
    fs::create_dir(&data)?;
    fs::create_dir(&other)?;
    fs::create_dir(store.join(store_name(FOREIGN)?))?;
    let key = SigningKey::from_bytes(&[7; 32]);
    let verified = key.verifying_key();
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
    };
    run(
        add(true, false),
        &data,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert!(!data.join("generations").exists());
    run(add(false, false), &data, &store, &cache, &verified, &mut ui)?;
    assert_eq!(state::current(&data)?, Some(1));
    for path in [OUT, DEV, DEP, MESA] {
        assert!(store.join(store_name(path)?).is_dir());
    }
    let current = data.join("current");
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
    let manifest = fs::read_to_string(data.join("manifest.toml"))?;
    assert!(manifest.contains("kuipertest"));

    // A second profile sharing the store protects its closure from the first's GC.
    let offline = Cache::default();
    run(
        Command::Add {
            package: vec!["fixture".into()],
            dry_run: false,
            force: false,
        },
        &other,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    let remove = |dry_run| Command::Remove {
        package: vec!["fixture".into(), "gpu".into()],
        dry_run,
    };
    run(remove(true), &data, &store, &offline, &verified, &mut ui)?;
    assert_eq!(state::current(&data)?, Some(1));
    run(remove(false), &data, &store, &offline, &verified, &mut ui)?;
    assert_eq!(state::current(&data)?, Some(2));
    assert!(!fs::read_to_string(data.join("manifest.toml"))?.contains("kuipertest"));
    assert!(!current.join("include/x.h").exists());
    let gc = |dry_run| Command::Gc { keep: 1, dry_run };
    run(gc(true), &data, &store, &offline, &verified, &mut ui)?;
    assert!(data.join("generations/1").is_dir());
    assert!(store.join(store_name(MESA)?).is_dir());
    run(
        Command::Rollback { generation: None },
        &data,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));
    run(gc(false), &data, &store, &offline, &verified, &mut ui)?;
    assert!(data.join("generations/1").is_dir());
    assert!(current.join("include/x.h").exists());
    run(
        Command::Rollback {
            generation: Some(2),
        },
        &data,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    run(gc(false), &data, &store, &offline, &verified, &mut ui)?;
    assert!(!data.join("generations/1").exists());
    assert!(!store.join(store_name(MESA)?).exists());
    for path in [OUT, DEV, DEP, FOREIGN] {
        assert!(store.join(store_name(path)?).is_dir());
    }
    run(
        Command::Remove {
            package: vec!["fixture".into()],
            dry_run: false,
        },
        &other,
        &store,
        &offline,
        &verified,
        &mut ui,
    )?;
    run(gc(false), &other, &store, &offline, &verified, &mut ui)?;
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
    let lists = tmp.path().join("preinstall.d");
    fs::create_dir(&store)?;
    fs::create_dir(&data)?;
    fs::create_dir(&lists)?;

    let key = SigningKey::from_bytes(&[9; 32]);
    let verified = key.verifying_key();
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
    let pre = |dry_run: bool, reapply: bool| Command::Preinstall {
        dir: Some(lists.clone()),
        dry_run,
        reapply,
    };

    // Dry run does not mutate generations or preinstall.toml.
    run(
        pre(true, false),
        &data,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, None);
    assert!(!data.join(preinstall::STATE_FILE).exists());

    // Failed fetch leaves preinstall.toml unwritten so a later retry works.
    let broken = run(
        pre(false, false),
        &data,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    );
    assert!(broken.is_err());
    assert_eq!(state::current(&data)?, None);
    assert!(!data.join(preinstall::STATE_FILE).exists());

    // Real preinstall creates generation 1 and records both packages.
    run(pre(false, false), &data, &store, &cache, &verified, &mut ui)?;
    assert_eq!(state::current(&data)?, Some(1));
    let applied = preinstall::read_applied(&data)?;
    assert_eq!(applied, BTreeSet::from(["alpha".into(), "beta".into()]));

    // Second run is a zero-network no-op.
    run(
        pre(false, false),
        &data,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(1));

    // User removes alpha; subsequent preinstall leaves it removed.
    run(
        Command::Remove {
            package: vec!["alpha".into()],
            dry_run: false,
        },
        &data,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(2));
    run(
        pre(false, false),
        &data,
        &store,
        &Cache::default(),
        &verified,
        &mut ui,
    )?;
    assert_eq!(state::current(&data)?, Some(2));
    assert!(!state::read_lock(&data, 2)?.packages.contains_key("alpha"));

    // Adding gamma to the list installs only gamma, keeping alpha removed.
    fs::write(&list_file, "packages = [\"alpha\", \"beta\", \"gamma\"]\n")?;
    run(pre(false, false), &data, &store, &cache, &verified, &mut ui)?;
    assert_eq!(state::current(&data)?, Some(3));
    let lock = state::read_lock(&data, 3)?;
    assert!(!lock.packages.contains_key("alpha"));
    assert!(lock.packages.contains_key("beta"));
    assert!(lock.packages.contains_key("gamma"));

    // --reapply restores the user-removed package.
    run(pre(false, true), &data, &store, &cache, &verified, &mut ui)?;
    assert_eq!(state::current(&data)?, Some(4));
    assert!(state::read_lock(&data, 4)?.packages.contains_key("alpha"));
    Ok(())
}

#[test]
fn add_lists_download_sizes_and_summarises_listings() -> Result<()> {
    use Node::{Directory as Dir, File as Text};
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let data = tmp.path().join("state");
    fs::create_dir(&store)?;
    fs::create_dir(&data)?;
    let key = SigningKey::from_bytes(&[5; 32]);
    let verified = key.verifying_key();
    let mut cache = Cache::default();
    cache.insert(
        &key,
        OUT,
        &[DEP, OUT],
        Dir(&[("share", Dir(&[("a", Text("one"))]))]),
    )?;
    cache.insert(&key, DEP, &[], Dir(&[]))?;
    let catalog = Catalog(BTreeMap::from([(
        "kuipertest".into(),
        Package {
            version: "1".into(),
            description: "A fixture".into(),
            main_program: Some("fixture".into()),
            bin: vec![],
            paths: vec![OUT.into()],
            dev: None,
        },
    )]));
    catalog.save(&data.join("catalog.json.zst"))?;
    let add = |dry_run| Command::Add {
        package: vec!["fixture".into()],
        dry_run,
        force: false,
    };

    // A dry run says what it would download, and changes nothing.
    let (out, err) = (ui::SharedBuf::default(), ui::SharedBuf::default());
    let mut ui = Ui::plain(out.clone(), err.clone());
    run(add(true), &data, &store, &cache, &verified, &mut ui)?;
    let text = out.text();
    assert!(text.starts_with("  Would apply:\n"), "{text}");
    assert!(text.contains("  + kuipertest"), "{text}");
    assert!(text.contains("· 1 dependency"), "{text}");
    assert!(text.contains("Would download"), "{text}");
    assert!(text.contains("on disk"), "{text}");
    assert!(!data.join("generations").exists());

    // Without a terminal the download is one line, then the settled list.
    let (out, err) = (ui::SharedBuf::default(), ui::SharedBuf::default());
    let mut ui = Ui::plain(out.clone(), err.clone());
    run(add(false), &data, &store, &cache, &verified, &mut ui)?;
    assert!(
        err.text().contains("↓ Downloading 2 paths"),
        "{}",
        err.text()
    );
    let text = out.text();
    assert!(text.contains("  + kuipertest"), "{text}");
    assert!(text.contains("· 1 dependency"), "{text}");
    assert!(text.contains(" B\n"), "{text}");
    assert!(text.contains("✓ Activated generation 1 ("), "{text}");

    // Nothing left to download: no download line, and no size on the row.
    let (out, err) = (ui::SharedBuf::default(), ui::SharedBuf::default());
    let mut ui = Ui::plain(out.clone(), err.clone());
    run(add(false), &data, &store, &cache, &verified, &mut ui)?;
    assert!(out.text().contains("Everything is up to date"));
    assert!(!err.text().contains("Downloading"));

    // `list` and `generations` summarise from the kept narinfos.
    let (out, err) = (ui::SharedBuf::default(), ui::SharedBuf::default());
    let mut ui = Ui::plain(out.clone(), err);
    run(
        Command::List { json: false },
        &data,
        &store,
        &cache,
        &verified,
        &mut ui,
    )?;
    let text = out.text();
    assert!(text.contains("kuipertest"), "{text}");
    assert!(text.contains("1 package · "), "{text}");
    assert!(text.contains(" on disk"), "{text}");
    let (out, err) = (ui::SharedBuf::default(), ui::SharedBuf::default());
    let mut ui = Ui::plain(out.clone(), err);
    run(
        Command::Generations { json: false },
        &data,
        &store,
        &cache,
        &verified,
        &mut ui,
    )?;
    let text = out.text();
    assert!(text.contains("● 1  "), "{text}");
    assert!(text.contains("1 package"), "{text}");
    assert!(text.contains("+ kuipertest"), "{text}");

    // `remove` then `gc` reports one summary row and what it freed.
    let mut freed = false;
    for command in [
        Command::Remove {
            package: vec!["fixture".into()],
            dry_run: false,
        },
        Command::Gc {
            keep: 1,
            dry_run: false,
        },
        Command::Rollback {
            generation: Some(2),
        },
        Command::Gc {
            keep: 1,
            dry_run: false,
        },
    ] {
        let (out, err) = (ui::SharedBuf::default(), ui::SharedBuf::default());
        let mut ui = Ui::plain(out.clone(), err);
        run(command, &data, &store, &cache, &verified, &mut ui)?;
        if out.text().contains("Freed") {
            freed = true;
            let text = out.text();
            assert!(text.contains("- generation 1"), "{text}");
            assert!(text.contains("- 2 store paths"), "{text}");
            assert!(text.contains("✓ Freed "), "{text}");
        }
    }
    assert!(freed, "gc never reported what it freed");
    Ok(())
}

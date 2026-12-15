use kuiper_store::catalog::{Catalog, Package};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

fn kuiper(data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kuiper"));
    command
        .env("KUIPER_DATA_DIR", data)
        .env("KUIPER_CONFIG_DIR", data.join("config"))
        .env("KUIPER_CATALOG_URL", "offline://no-network")
        .env("NO_COLOR", "1");
    command
}

#[test]
fn cached_catalog_is_available_from_the_binary() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let data = tmp.path();
    let catalog = Catalog(BTreeMap::from([(
        "ripgrep".into(),
        Package {
            version: "15".into(),
            description: "Fast recursive search".into(),
            main_program: Some("rg".into()),
            bin: vec!["rg".into()],
            paths: vec!["/nix/store/00000000000000000000000000000000-ripgrep-15".into()],
            dev: None,
        },
    )]));
    catalog.save(&data.join("catalog.json.zst"))?;
    let output = kuiper(data).args(["search", "ReCurSive"]).output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("ripgrep") && stdout.contains("15"));
    let output = kuiper(data)
        .args(["search", "ReCurSive", "--json"])
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("\"attr\": \"ripgrep\""));
    let output = kuiper(data).args(["info", "ripgre"]).output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("Did you mean ripgrep?"));
    let output = kuiper(data).args(["info", "rg"]).output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("ripgrep"));
    let output = kuiper(data)
        .args(["add", "rg", "--dry-run", "--store"])
        .arg(data.join("test-store"))
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("Would apply"));
    assert!(!data.join("test-store").exists());
    assert!(!data.join("manifest.toml").exists());
    let output = kuiper(data).arg("--version").output()?;
    assert_eq!(String::from_utf8(output.stdout)?.trim(), "kuiper 2.0.0");

    let preinstall_dir = data.join("preinstall.d");
    std::fs::create_dir_all(&preinstall_dir)?;
    std::fs::write(
        preinstall_dir.join("test.toml"),
        "packages = [\"ripgrep\"]\n",
    )?;
    let output = kuiper(data)
        .args(["preinstall", "--dir"])
        .arg(&preinstall_dir)
        .args(["--dry-run", "--store"])
        .arg(data.join("test-store"))
        .output()?;
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("Would apply") && stdout.contains("ripgrep"));
    assert!(!data.join("preinstall.toml").exists());

    let output = kuiper(data).args(["help", "preinstall"]).output()?;
    assert!(output.status.success());
    let help_stdout = String::from_utf8(output.stdout)?;
    assert!(help_stdout.contains("kuiper preinstall") && help_stdout.contains("--no-notify"));

    // Sync dry-run reads ~/.config/kuiper/packages.toml without mutating state.
    let config = data.join("config");
    std::fs::create_dir_all(&config)?;
    std::fs::write(config.join("packages.toml"), "packages = [\"ripgrep\"]\n")?;
    let output = kuiper(data)
        .args(["sync", "--dry-run", "--store"])
        .arg(data.join("test-store"))
        .output()?;
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("Would apply") && stdout.contains("ripgrep"));
    assert!(!data.join("test-store").exists());

    for sub in ["sync", "diff", "pin", "unpin", "run", "shell"] {
        let output = kuiper(data).args(["help", sub]).output()?;
        assert!(output.status.success(), "help {sub} failed");
        assert!(
            String::from_utf8(output.stdout)?.contains(&format!("kuiper {sub}")),
            "help {sub} missing heading"
        );
    }
    Ok(())
}

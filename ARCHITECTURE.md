# kuiper Architecture & Non-Goals

> **Live roadmap & task tracking** live on the **[Project Solstice](https://github.com/orgs/projectsolstice/projects/1)** GitHub Project and [kuiper Issues](https://github.com/projectsolstice/kuiper/issues). This document captures `kuiper`'s architecture and explicit non-goals rather than a duplicate checklist.

`kuiper` (CLI shortcut `kpx`) is a fast, unprivileged package manager for [Mercury](https://github.com/projectsolstice/mercury), backed directly by `nixpkgs-unstable`'s binary cache (`cache.nixos.org`).

**Goal**: Homebrew done right — instant installs, zero reboots, zero Nix daemon, zero custom package maintenance — for both daily CLI tools (`kpx add ripgrep`) and C/Rust/gamedev libraries (`kpx add libxkbcommon sdl3 shaderc`).

## Architecture (one mechanism)

1. **Daily CI catalog (`nixpkgs-unstable`, `x86_64-linux`)**
   - Evaluates `nixpkgs-unstable` on GitHub Actions, probes `cache.nixos.org`, and publishes a compressed `catalog.json.zst` (attribute name, version, description, `mainProgram`, binary names, runtime output store paths, and optional `dev` output store path).
   - `nixpkgs-unstable` owns all versions and security patches.

2. **Pure-Rust `cache.nixos.org` client (`crates/kuiper-store`)**
   - Walks `.narinfo` closures in parallel, verifies Ed25519 signatures against `cache.nixos.org-1`, verifies `FileHash` and `NarHash`, and unpacks NARs atomically into `/nix/store` (or configurable `--store` / `$KUIPER_STORE` for tests) under a `.kuiper-lock` file lock so concurrent runs and shared-store containers cannot collide.
   - No Nix binary, no Nix daemon, no Nix language evaluation at install time.

3. **Atomic user profile (`crates/kuiper-cli` + `crates/kuiper-shim`)**
   - Declarative manifest lives at `$XDG_CONFIG_HOME/kuiper/packages.toml` (default `~/.config/kuiper/packages.toml`, override with `KUIPER_CONFIG_DIR`) — single source of truth for both `kpx add/rm` and `kpx sync`.
   - Derived state lives under `$XDG_DATA_HOME/kuiper` (default `~/.local/share/kuiper`):
     - `catalog.json.zst` — cached catalog + metadata
     - `generations/<N>/` — immutable profile tree (`bin/`, `shims/`, `include/`, `lib/pkgconfig/`, `share/applications/`, `lock.toml`, optional `pin.toml`)
     - `current` — atomic symlink to `generations/<N>`
   - **Binaries (`bin/`)**: hard-linked `kuiper-shim` entries pointing to `shims/<name>` (keeps `TERMINFO_DIRS` working for Ghostty, never leaks `LD_LIBRARY_PATH`). Host binaries in `/usr/bin` win by default (`PATH="$PATH:$KUIPER_CURRENT/bin"`).
   - **Dev libraries (`include/`, `lib/pkgconfig/`)**: when a package has a `dev` output, `kuiper` fetches it automatically, symlinks `include/` and `share/`, and writes rewritten `.pc` files into `lib/pkgconfig/` that append `-Wl,-rpath,<store-lib-dir>` to `Libs:` so `pkg-config` + `cargo build` / `cc` link and run natively without setting `LD_LIBRARY_PATH`.
   - **Host-ABI safety blocklist**: never expose `glibc`, `ld-linux`, `mesa`, `libglvnd`, or `vulkan-loader` in `lib/pkgconfig/` or `include/` so Mercury's host libc and AMD/Mesa Vulkan drivers are never shadowed.

4. **Shell wiring (`shell/kuiper.sh`)**
   - Sets `PATH` (appended after `/usr/bin`), `PKG_CONFIG_PATH`, `CPATH`, and `XDG_DATA_DIRS` pointing at `~/.local/share/kuiper/current`.

## Explicit non-goals (do NOT build)

- No Fedora / RPM / `libsolv` / `librpm` / scriptlets / COPR / `.spec` / Packit.
- No root daemon, polkit, or systemd build services.
- No `systemd-sysext`, `confext`, or host `/usr` layering.
- No Nix daemon, Nix flakes, or per-directory environments.
- No containers / Podman / Distrobox orchestration inside `kuiper`.
- No `aarch64` support (Mercury is `x86_64` only).

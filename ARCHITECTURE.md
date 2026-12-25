# kuiper Architecture & Non-Goals

> **Live roadmap & task tracking** live on the **[Project Solstice](https://github.com/orgs/projectsolstice/projects/1)** GitHub Project and [kuiper Issues](https://github.com/projectsolstice/kuiper/issues). This document captures `kuiper`'s architecture and explicit non-goals rather than a duplicate checklist.

`kuiper` (CLI shortcut `kpx`) is a fast, unprivileged package manager for [Mercury](https://github.com/projectsolstice/mercury), backed directly by `nixpkgs-unstable`'s binary cache (`cache.nixos.org`) and user-defined TOML taps.

**Goal**: Homebrew done right — instant installs, zero reboots, zero Nix daemon, zero custom package maintenance — for daily CLI tools (`kpx add ripgrep`), C/C++/Rust/gamedev libraries (`kpx add libxkbcommon sdl3 shaderc`), and GitHub-release / AppImage taps (`kpx tap add owner/repo`).

## Four-Ring Model (Mercury Userland Boundaries)

Mercury draws crisp, non-overlapping boundaries instead of forcing one primitive across every workload:

- **Ring 0 — `bootc` Base OS (`mercury`)**: owns kernel, firmware, Wayland compositor, PipeWire, XDG Portals, host `glibc`, host Mesa + Vulkan loader/ICDs, and provides `/nix/store` at the OS level so `kuiper` needs no per-exec `CLONE_NEWUSER` / `bwrap` shims.
- **Ring 0.5 — Surgical `systemd-sysext` (`mercury`, optional)**: used *only* for privileged, kernel-coupled optional OS subsystems built in the same CI pipeline as the `bootc` image (e.g. `qemu`/libvirt/KVM, `perf`/`bpftrace`, kernel headers).
- **Ring 1 — `kuiper` (Native `nixpkgs`-backed store + TOML Taps)**: unprivileged, daemonless ambient user profile for daily CLIs, native C/C++/Rust/graphics dev libraries, and user-defined TOML taps sharing the same immutable store and atomic generations.
- **Ring 2 — Flatpak (Flathub)**: primary delivery mechanism for sandboxed desktop GUI applications.
- **Ring 3 — Rootless Podman / Quadlets**: kept strictly outside `kuiper` for explicit container workloads (background services, foreign-distro build targets, vendor CUDA/ROCm images).

## `kuiper` Architecture

1. **Daily CI catalog (`nixpkgs-unstable`, `x86_64-linux`) & configurable mirrors**
   - Evaluates `nixpkgs-unstable` on GitHub Actions, probes `cache.nixos.org`, and publishes a compressed `catalog.json.zst` (attribute name, version, description, `mainProgram`, binary names, runtime output store paths, and optional `dev` output store path).
   - Catalog URL, binary cache URL, and Ed25519 cache public key (`<key-name>:<base64>`) are configurable via `$KUIPER_CONFIG_DIR/config.toml` or `KUIPER_CATALOG_URL`, `KUIPER_CACHE_URL`, and `KUIPER_CACHE_PUBLIC_KEY`.

2. **Pure-Rust verified store (`crates/kuiper-store`)**
   - **Nix binary cache (`fetch.rs`, `narinfo.rs`, `nar.rs`)**: walks `.narinfo` closures in parallel, verifies Ed25519 signatures plus `FileHash` and `NarHash`, and unpacks NARs atomically into `/nix/store` (or `--store` / `$KUIPER_STORE` for tests) under `.kuiper-lock`.
   - **TOML taps (`tap.rs`)**: fetches Renovate-friendly `tap.toml` manifests (`kpx tap add <owner/repo>[@<ref>]` or direct URL), verifies SHA-256 digests on `.tar.gz`, `.tar.zst`, standalone binaries, and AppImages, unpacks safely into deterministic sealed `/nix/store/<hash>-tap-<tap>-<pkg>-<version>` paths, and registers them in `.kuiper-managed` alongside nixpkgs closures.
   - **Store GC (`gc.rs`)**: tracks active, recent, pinned, multi-profile, and live ephemeral generation roots across both nixpkgs and tap store paths, reporting reclaimed disk space.
   - No Nix binary, no Nix daemon, no Nix language evaluation at install time.

3. **Atomic user profile (`crates/kuiper-cli` + `crates/kuiper-shim`)**
   - Declarative manifest lives at `$XDG_CONFIG_HOME/kuiper/packages.toml` (default `~/.config/kuiper/packages.toml`, override with `KUIPER_CONFIG_DIR`) — single source of truth for both `kpx add/rm` and `kpx sync`.
   - Tap registry lives at `$XDG_CONFIG_HOME/kuiper/taps.toml`; mirror overrides live at `$XDG_CONFIG_HOME/kuiper/config.toml`.
   - Derived state lives under `$XDG_DATA_HOME/kuiper` (default `~/.local/share/kuiper`):
     - `catalog.json.zst` — cached nixpkgs catalog
     - `taps/<name>.toml` — cached tap manifests
     - `generations/<N>/` — immutable profile tree (`bin/`, `shims/`, `include/`, `lib/`, `lib/pkgconfig/`, `lib/cmake/`, `share/applications/`, `share/vulkan/{explicit,implicit}_layer.d/`, `lock.toml`, optional `pin.toml`)
     - `current` — atomic symlink to `generations/<N>`
   - **Binaries (`bin/`)**: hard-linked `kuiper-shim` entries pointing to `shims/<name>` (keeps `TERMINFO_DIRS` working for Ghostty, never leaks `LD_LIBRARY_PATH`). Host binaries in `/usr/bin` win by default (`PATH="$PATH:$KUIPER_CURRENT/bin"`).
   - **Dev libraries (`include/`, `lib/`, `lib/pkgconfig/`, `lib/cmake/`, `share/vulkan/`)**:
     - Symlinks headers and non-blocked `.so*`/`.a` libraries.
     - Rewrites `.pc` files with `-Wl,-rpath,<store-lib-dir>` so `pkg-config` + `cargo build` / `cc` link and run natively without `LD_LIBRARY_PATH`.
     - Exposes rewritten CMake configs under `lib/cmake/` and `share/cmake/` for `CMAKE_PREFIX_PATH`.
     - Exposes Vulkan layer manifests under `share/vulkan/{explicit,implicit}_layer.d/` with resolved absolute `library_path` entries for `VK_ADD_LAYER_PATH`, while never exposing `share/vulkan/icd.d/`.
   - **Host-ABI safety blocklist**: never expose `glibc`, `ld-linux`, `mesa`, `libglvnd`, or `vulkan-loader` (or their `.pc`, CMake, `.so`/`.a`, or Vulkan ICD equivalents) so Mercury's host libc and AMD/Mesa Vulkan drivers are never shadowed.

4. **Shell wiring (`shell/kuiper.sh`)**
   - Sets `PATH` (appended after `/usr/bin`), `PKG_CONFIG_PATH`, `CPATH`, `LD_RUN_PATH`, `CMAKE_PREFIX_PATH`, `VK_ADD_LAYER_PATH`, and `XDG_DATA_DIRS` pointing at `~/.local/share/kuiper/current`.

## Explicit non-goals (do NOT build)

- No per-project environments (no `dev.toml` / `direnv` / Nix flakes / per-directory shells).
- No Fedora / RPM / `libsolv` / `librpm` / scriptlets / COPR / `.spec` / Packit.
- No root daemon, polkit, or systemd build services.
- No `systemd-sysext`, `confext`, or host `/usr` layering inside `kuiper`.
- No Nix daemon or Nix language evaluation.
- No containers / Flatpak / Podman / Distrobox orchestration inside `kuiper`.
- No `aarch64` support (Mercury is `x86_64` only).

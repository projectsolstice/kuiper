# kuiper

A fast, unprivileged `nixpkgs-unstable` package manager for [Mercury](https://github.com/projectsolstice/mercury).

`kuiper` (also available via the `kpx` shortcut) installs prebuilt binary closures directly from `cache.nixos.org` — no Nix daemon, no reboots, no containers — for both daily CLI tools and C/Rust/gamedev libraries.

```sh
kpx add ripgrep fd jq
kpx add libxkbcommon sdl3 shaderc
cargo build
```

Keep `kuiper` (with its `kpx` symlink) and `kuiper-shim` together and source `shell/kuiper.sh` from your shell
startup file. The store at `/nix/store` must be writable by your user.
Profile state defaults to `$XDG_DATA_HOME/kuiper` or `~/.local/share/kuiper` and
can be overridden with `KUIPER_DATA_DIR`. Configuration and manifests default to
`$XDG_CONFIG_HOME/kuiper/` (`packages.toml`, `taps.toml`, `config.toml`; override
with `KUIPER_CONFIG_DIR`). Mirror URLs and signing keys can be configured in
`config.toml` or via `KUIPER_CATALOG_URL`, `KUIPER_CACHE_URL`, and
`KUIPER_CACHE_PUBLIC_KEY`.

`--store` and `KUIPER_STORE` let you fetch and inspect profiles in test
directories. Running cached binaries through `kuiper-shim` requires the
canonical `/nix/store` paths embedded in those binaries.

`shell/kuiper.sh` exports `PKG_CONFIG_PATH`, `CPATH`, `LD_RUN_PATH`,
`CMAKE_PREFIX_PATH`, and `VK_ADD_LAYER_PATH` (never `LD_LIBRARY_PATH`), so
`cargo build`, `cc`, `cmake`, `meson`, and Vulkan validation layers work
automatically without affecting Mercury's host desktop binaries.

## Commands

```
kuiper add <pkg>…        install packages from nixpkgs or taps (aliases: i, install)
kuiper remove <pkg>…     remove packages (aliases: rm, uninstall)
kuiper upgrade           refresh catalog & taps and upgrade (aliases: up, update)
kuiper sync              reconcile the active profile with packages.toml
kuiper preinstall        install packages declared in preinstall.d/*.toml lists
kuiper run <pkg>… -- cmd run a command with temporary packages
kuiper shell <pkg>…      open a shell with temporary packages
kuiper tap add <spec>    add a TOML tap (<owner/repo>[@ref] or tap.toml URL)
kuiper tap list          list configured taps (alias: ls)
kuiper tap update [name] refresh tap manifests (alias: refresh)
kuiper tap remove <name> remove a configured tap (alias: rm)
kuiper rollback [N]      switch back to an earlier generation
kuiper diff [A] [B]      show package changes between two generations
kuiper pin [N]           pin a generation so gc does not prune it
kuiper unpin [N]         unpin a pinned generation
kuiper search <query>    search nixpkgs-unstable and taps (aliases: s, find)
kuiper list              list installed packages (alias: ls)
kuiper info <pkg>        show package details
kuiper generations       list profile generations (aliases: history, gen)
kuiper gc                prune old generations and unreferenced store paths
```

All commands can also be invoked with `kpx` (e.g., `kpx add ripgrep`).

## How it works

1. A daily GitHub Actions job evaluates `nixpkgs-unstable` (`x86_64-linux`) and publishes a compressed catalog of cached packages (binaries + `dev` outputs).
2. `kuiper` fetches `.narinfo` closures in parallel, verifies Ed25519 signatures against `cache.nixos.org-1` plus `FileHash` and `NarHash`, and unpacks NARs atomically into `/nix/store`.
3. Each change writes a new generation under `~/.local/share/kuiper/generations/<N>` and flips `~/.local/share/kuiper/current` atomically:
   - `bin/` exposes binaries through `kuiper-shim` (preserving host `TERMINFO_DIRS` for Ghostty, never hijacking `/usr/bin`).
   - `include/` and `lib/pkgconfig/` expose headers and rewritten `.pc` files with `-Wl,-rpath` so `pkg-config` and `cargo build` just work without touching `LD_LIBRARY_PATH` or shadowing Mercury's host glibc/Mesa/Vulkan drivers.

See [ARCHITECTURE.md](ARCHITECTURE.md) for architecture details and non-goals.

## Building

```sh
cargo build --release
cargo test
```

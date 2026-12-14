# kuiper

Fast, unprivileged `nixpkgs-unstable` package manager for Mercury (`x86_64-linux`), in Rust (also invoked via the `kpx` CLI shortcut). Live work tracking lives on the **[Project Solstice](https://github.com/orgs/projectsolstice/projects/1)** GitHub Project and repository Issues (architecture and non-goals in [ARCHITECTURE.md](ARCHITECTURE.md)).

## Stack boundaries

- **`kuiper` (this repo)** — unprivileged user package layer backed by `nixpkgs-unstable` (`cache.nixos.org`). Owns daily CLI tools and C/Rust/gamedev libraries.
- **`mercury` (`../mercury`)** — immutable bootc base OS: kernel, drivers, boot/Secure Boot, systemd services, portals, and core desktop/container plumbing.
- **`triton` (`../triton`)** — graphical desktop/UI layer: shell, panel, launcher, notifications, greeter, lock screen, settings, and system monitor.

## Hard rules

- **Keep it simple and flat**: 3 crates only (`kuiper-store`, `kuiper-shim`, `kuiper-cli`). Do not invent extra crates, traits, daemons, IPC protocols, or plugin systems.
- **No `unsafe`**: `unsafe_code = "deny"` workspace-wide.
- **No `unwrap()` / `expect()` outside tests**: `thiserror` in `kuiper-store`, `anyhow` + `ui::Problem` in `kuiper-cli` (clippy denies `unwrap_used` and `expect_used`).
- **No root, no daemon, no Nix binary, no RPM**: `kuiper` runs purely as the user, fetches verified closures directly from `cache.nixos.org`, and swaps `~/.local/share/kuiper/current` atomically.
- **Never leak `LD_LIBRARY_PATH`**: binaries run via `kuiper-shim`; C/Rust dev libraries work via rewritten `.pc` files (`-Wl,-rpath,<store-lib>`) + `PKG_CONFIG_PATH` + `CPATH`.
- **Host-ABI blocklist**: never link `glibc`, `ld-linux`, `mesa`, `libglvnd`, or `vulkan-loader` into `lib/pkgconfig/` or `include/`.
- **Keep the v1 CLI aesthetic**: preserve `ui.rs` / `help.rs` (`› ↑ + - ↓ ⚙ ✓ ! ✗`, two-space indent, `Problem` error rendering, `Ui::plain` tests).
- **Tests run offline & unprivileged**: inject store/state paths and a local HTTP/mock fetcher in tests.

## Gates

Run before every commit:
```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Commits & Tracking

- Conventional Commits (`feat`, `fix`, `chore`, `refactor`, `docs`, `test`) ending with `Assisted-by: <Model> via <Tool>`.
- Open `kuiper` bugs/features as GitHub Issues in this repo (or in `mercury` with `cross-repo` + sub-issues when spanning repos). Link `Closes #<n>` in PRs so **[Project Solstice](https://github.com/orgs/projectsolstice/projects/1)** auto-updates; do not duplicate live checklists in markdown.

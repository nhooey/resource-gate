# resource-gate

Native macOS-aware Rust resource coordination daemon, heavy-command gate CLI (`resource-gate`), and idle-gated maintenance runner (`idle-maintenance`).
`README.md` describes the CLI subcommands and exported Nix modules; `flake.nix` packages both binaries and exports the Darwin, NixOS, and Home Manager modules.

## Layout

- **`flake.nix`:** root `flake-parts` entrypoint exporting `packages`, `lib.mkShimDir`, `darwinModules`, `nixosModules`, and `homeManagerModules`, with `dev/` partitioned for `checks`, `devShells`, and `formatter`.
- **`dev/`:** partitioned development sub-flake (`dev/flake.nix` and `dev/flake-module.nix`) providing the dev shell, `treefmt-nix` formatting, Crane checks, Nix module evaluation checks, and the `mkShimDir` check.
- **`nix/crane.nix`:** shared Crane build and check definitions invoked by `flake.nix` and `dev/flake-module.nix`.
- **`nix/modules/`:** exported Nix modules and their shared helpers:
  - `darwin.nix` and `home-manager.nix`: `services.resource-gate` modules backed by `launchd-agent.nix`.
  - `darwin-idle-maintenance.nix`, `home-idle-maintenance.nix`, and `nixos-idle-maintenance.nix`: `services.idle-maintenance` modules backed by `idle-maintenance-common.nix`.
- **`src/`:** single-crate Rust implementation exposing two binaries:
  - `main.rs` and `bin/idle-maintenance.rs`: CLI entrypoints for `resource-gate` and `idle-maintenance`.
  - `lib.rs`, `core.rs`, `config.rs`, `protocol.rs`, `epoch.rs`, `paths.rs`, `shim.rs`, `idle.rs`, and `maintenance.rs`: pure domain logic, configuration validation, protocol types, and maintenance IR evaluation.
  - `daemon.rs`, `client.rs`, `jobserver.rs`, `process_tree.rs`, and `telemetry.rs`: Unix-socket admission daemon, GNU Make 4.4 FIFO jobserver, process-tree tracking, and platform telemetry edges.
- **`tests/`:** integration suites (`integration.rs`, `maintenance.rs`), shell check script (`tests/checks/mk-shim-dir-check.sh`), and YAML/shell fixtures under `tests/fixtures/`.
- **`plans/`:** declarative planning documents.

## Build and test

There is no hosted CI.
Stage new files before running Nix checks, because Nix evaluates only tracked files.

- `nix develop`: enters the dev shell with `cargo`, `cargo-nextest`, `clippy`, `rustc`, and `rustfmt`.
- `nix develop .#analysis`: enters the opt-in structural analysis shell with `ast-grep`, `cargo-machete`, `cargo-modules`, and `nix-tree`.
- `cargo test`: runs unit and integration tests.
- `cargo clippy --all-targets -- -D warnings`: runs Clippy with warnings denied.
- `nix fmt`: formats Nix (`nixfmt`) and Rust (`rustfmt`) via `treefmt-nix`.
- `nix flake check`: builds `resource-gate` and `idle-maintenance` and runs Crane checks, `nix-modules-eval`, `idle-maintenance-modules-eval`, `mk-shim-dir-check`, and formatting checks.

## Hygiene

- Keep domain logic pure and push filesystem, socket, process, and OS telemetry effects to thin edge modules.
- Keep scripts, configs, and test fixtures in standalone tracked files rather than inline strings or heredocs in `.nix` files.
- Keep public files, commits, and pull requests free of private repository names and local home-directory paths.

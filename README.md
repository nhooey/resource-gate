# resource-gate

Native macOS-aware Rust resource coordination daemon and heavy-command gate CLI.

## Subcommands

- `resource-gate daemon`: runs the background daemon serving:
  - GNU Make 4.4 FIFO jobserver (`--jobserver-auth=fifo:<path>`) with dynamic token sizing and dead-holder token recovery (`libproc`).
  - Unix domain socket FIFO heavy-command admission queue with memory-pressure (`dispatch2`), Mach unified-memory compressor/swap (`mach2`, `sysctl`), and Apple Silicon thermal (`objc2-foundation`) admission gates, instant slot release on `SIGKILL` via socket EOF, and dynamic cap overrides.
  - Atomic JSON status snapshot (`$XDG_STATE_HOME/resource-gate/status.json`).
- `resource-gate run [--] <command> [<args>...]`: acquires a heavy-command slot, streams structured wait reasons to stderr while queued, and executes `<command>` directly in the caller's environment/CWD/stdio under `taskpolicy -c utility` (or `taskpolicy -b` under elevated load/thermal state), falling back gracefully when the daemon is stopped.
- `resource-gate status [--json]`: reads and displays the daemon's atomic status snapshot (or an offline marker when stopped).
- `resource-gate cap [--heavy-slots <n>] [--jobserver-tokens <n>] [--reset]`: dynamically adjusts daemon slot/token caps at runtime.

## Development

```bash
nix develop
cargo test
cargo clippy --all-targets -- -D warnings
nix fmt
nix flake check
```

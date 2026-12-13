---
state: proposed
needs:
  - root-job-identity-and-protocol
touches:
  - src/client.rs
observed-commit: 328de46
---

# Client environment stamping and fallback

## Observed state

`run_gated_command` in `src/client.rs` sends `ClientRequest::Acquire { pid, command }` without reading or propagating any root-job environment variables.
`spawn_and_forward_signals` inherits the caller's environment verbatim without stamping a root job timestamp or identifier for nested `resource-gate run` invocations.

## Desired state

- `resource-gate run` resolves root-job metadata before sending `ClientRequest::Acquire`:
  1. **Primary (environment variables):** reads `RESOURCE_GATE_ROOT_TS` (epoch milliseconds `u64`) and `RESOURCE_GATE_ROOT_ID` (non-empty string) from the process environment.
  2. **Optional fallback (process tree):** when environment variables are absent, may optionally inspect ancestor process start time via OS `ppid` metadata if configured or available, without failing when unavailable or blocked by daemon boundaries.
  3. **Auto-stamping when unset:** if no `RESOURCE_GATE_ROOT_TS` is inherited, `resource-gate run` generates `root_ts_ms = now_ms()` and `root_id` (for example, `<pid>-<root_ts_ms>`) and exports both `RESOURCE_GATE_ROOT_TS` and `RESOURCE_GATE_ROOT_ID` into the spawned child process environment.
- When `RESOURCE_GATE_ROOT_TS` is already set in the environment, `resource-gate run` preserves the inherited value verbatim (never overwriting an ancestor's timestamp) and forwards it in `ClientRequest::Acquire`.
- Malformed or non-numeric `RESOURCE_GATE_ROOT_TS` values are ignored gracefully (falling back to auto-stamping) rather than aborting command execution.

## Transition

- Add a pure helper in `src/client.rs` to resolve `(root_ts_ms, root_id)` from environment variables, falling back to freshly stamped values when absent or malformed.
- Pass the resolved `root_ts_ms` and `root_id` into `acquire_slot` and `ClientRequest::Acquire`.
- Set `RESOURCE_GATE_ROOT_TS` and `RESOURCE_GATE_ROOT_ID` on the spawned `Command` in `spawn_and_forward_signals` (including when falling back to direct execution while the daemon is offline so nested invocations still share a root identity if the daemon starts later).
- Add unit tests covering fresh stamping, nested inheritance, and malformed environment values.

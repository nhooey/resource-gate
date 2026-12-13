---
state: proposed
touches:
  - src/protocol.rs
  - src/core.rs
observed-commit: 328de46
---

# Root job identity and protocol

## Observed state

`ClientRequest::Acquire` in `src/protocol.rs` carries only `pid: u32` and `command: String`.
`QueuedRequest` and `Holder` in `src/core.rs` record only `id`, `pid`, `command`, and request/acquisition timestamps (`enqueued_at_ms` / `acquired_at_ms`), with no notion of an ancestor job identity or root arrival timestamp.

## Desired state

- `ClientRequest::Acquire` accepts optional, backwards-compatible root-job metadata fields:
  - `root_ts_ms: Option<u64>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`.
  - `root_id: Option<String>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`.
- `QueuedRequest` and `Holder` in `src/core.rs` carry `root_ts_ms: Option<u64>` and `root_id: Option<String>` (with `#[serde(default, skip_serializing_if = "Option::is_none")]`) so active leases and queued waiters retain their root identity through admission and into `status.json`.
- `QueuedRequest::effective_root_ts_ms(&self) -> u64` returns `self.root_ts_ms.unwrap_or(self.enqueued_at_ms)`.
- Deserializing legacy `ClientRequest::Acquire` messages without `root_ts_ms` or `root_id` succeeds with `None` for both fields.

## Transition

- Add `root_ts_ms` and `root_id` to `ClientRequest::Acquire` in `src/protocol.rs` with serde defaults.
- Add `root_ts_ms`, `root_id`, and `effective_root_ts_ms` to `QueuedRequest`, and `root_ts_ms` and `root_id` to `Holder`, in `src/core.rs`.
- Thread the new fields through `DaemonCommand::Acquire` in `src/daemon.rs` and `GateState` holder construction in `src/core.rs`.
- Add unit tests verifying JSON round-trips and legacy payload deserialization without the optional fields.

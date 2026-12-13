---
state: proposed
needs:
  - client-environment-stamping-and-fallback
  - priority-queue-ordering
touches:
  - src/client.rs
  - tests/integration.rs
observed-commit: 328de46
---

# Status output and integration tests

## Observed state

`format_status` in `src/client.rs` displays aggregate heavy-slot counts without surfacing root-job identities, and `tests/integration.rs` tests only plain FIFO admission order without nested `resource-gate run` inheritance or work-conserving backfilling scenarios.

## Desired state

- `resource-gate status --json` includes `root_id` and `root_ts_ms` on every `Holder` and `QueuedRequest` that provided them, while remaining backwards-compatible for consumers that ignore unknown fields.
- Integration tests in `tests/integration.rs` exercise the end-to-end daemon and CLI flow for:
  - Auto-stamping `RESOURCE_GATE_ROOT_TS` and `RESOURCE_GATE_ROOT_ID` in a top-level `resource-gate run` child process.
  - Priority inheritance: a nested `resource-gate run` spawned by an older build acquires the next freed slot ahead of a younger build that queued earlier.
  - Work-conserving backfilling: with 2 slots, when build A (older) holds 1 slot during a serial phase, build B (younger) immediately backfills the idle 2nd slot; when build A spawns a second parallel sub-task while build C (younger than A) is also waiting, build A's sub-task wins the next released slot ahead of build C.
  - Legacy client compatibility: raw socket clients omitting `root_ts_ms` and `root_id` still queue and drain in FIFO order.

## Transition

- Update `format_status` in `src/client.rs` (if needed beyond automatic `StatusSnapshot` serialization) and ensure `Queued` stderr notices remain concise and readable.
- Add end-to-end integration tests in `tests/integration.rs` covering auto-stamping, nested priority inheritance, 2-slot work-conserving backfilling, and legacy wire compatibility.
- Verify `nix flake check` passes cleanly.

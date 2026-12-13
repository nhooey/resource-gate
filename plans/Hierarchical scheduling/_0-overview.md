---
state: proposed
needs:
  - root-job-identity-and-protocol
  - client-environment-stamping-and-fallback
  - priority-queue-ordering
  - status-output-and-integration-tests
---

# Hierarchical scheduling

Oldest-ancestor-first priority scheduling with work-conserving backfilling (job-arrival priority inheritance) for `resource-gate` heavy-command slots.

## Problem

When multiple top-level builds contend for a bounded number of heavy slots (for example, 4 concurrent builds sharing 2 slots), flat FIFO scheduling fails at both granularities:

- **Coarse-grained FIFO** (one slot held for an entire build) leaves slots idle whenever an admitted build enters a serial bottleneck such as linking, `nix eval`, or single-threaded tests.
- **Naive fine-grained FIFO** (each sub-task acquires a slot in plain arrival order) interleaves all 4 builds round-robin, multiplying live working-set memory across all build trees simultaneously and delaying every build's completion until the very end.

## Architecture

Each top-level build tree receives an inherited root arrival timestamp (`RESOURCE_GATE_ROOT_TS`) and root identifier (`RESOURCE_GATE_ROOT_ID`) that propagate into child processes and travel in `ClientRequest::Acquire`.
The daemon orders waiting heavy-command requests by `(effective_root_ts, enqueued_at_ms, id)` instead of plain `enqueued_at_ms`, where `effective_root_ts` defaults to `enqueued_at_ms` for legacy clients.

```mermaid
flowchart LR
  root["01 Root job identity and protocol"] --> client["02 Client environment stamping and fallback"]
  root --> queue["03 Priority queue ordering"]
  client --> tests["04 Status output and integration tests"]
  queue --> tests
```

As a result, the oldest active build tree always wins the next available slot as soon as it spawns parallel work, while younger builds automatically backfill idle slots during serial phases of older builds.
This keeps scheduling work-conserving, bounds the concurrent working set to the fewest active build trees needed to saturate available slots, and minimizes average job completion time.

See [`_1-decisions.md`](_1-decisions.md) for alternatives considered, daemon-boundary caveats, and starvation trade-offs.

## Non-Goals

- **Preempting or suspending running tasks:** active slot holders run to completion and are never `SIGSTOP`ed or evicted mid-execution.
- **Changing GNU Make jobserver token allocation:** the FIFO jobserver (`src/jobserver.rs`) remains unchanged by this plan.
- **Changing `--class idle` admission semantics:** single-flight idle-class admission (`evaluate_idle_admission`) remains gated only on zero active heavy slots and human-idle telemetry.
- **Cross-host or distributed scheduling:** root timestamps use local wall-clock epoch milliseconds on a single machine.

## Rabbit Holes

> [!WARNING]
> **Daemon boundaries break OS process trees:** `nix-daemon` and similar build daemons reparent worker processes outside the caller's `ppid` chain.
> Environment-variable propagation (`RESOURCE_GATE_ROOT_TS` and `RESOURCE_GATE_ROOT_ID`) is therefore the primary mechanism; OS process-tree inspection is strictly a best-effort fallback when environment variables are absent.
>
> **Non-preemptive reclaim latency:** because running tasks are not preempted, a younger backfill task holds its slot until it finishes.
> Keeping gated sub-tasks fine-grained (individual compiles, tests, or links rather than whole builds) bounds reclaim latency without adding preemption complexity.

## Desired state

- Top-level build wrappers or `resource-gate run` (automatically when unset) stamp `RESOURCE_GATE_ROOT_TS` and `RESOURCE_GATE_ROOT_ID` into the spawned child environment.
- Nested `resource-gate run` invocations inherit `RESOURCE_GATE_ROOT_TS` and `RESOURCE_GATE_ROOT_ID` and send them in `ClientRequest::Acquire`, with an optional best-effort OS `ppid` fallback when environment variables are unset.
- `GateState` orders waiting heavy-command requests by `(effective_root_ts, enqueued_at_ms, id)` (oldest ancestor first, FIFO tie-breaker), while remaining work-conserving so younger builds backfill idle slots during serial bottlenecks of older builds.
- Clients omitting root metadata remain wire-compatible and fall back to plain FIFO ordering (`effective_root_ts = enqueued_at_ms`).
- `resource-gate status` (both human-readable and `--json`) exposes root-job metadata for active holders and queued requests.

### Check

- `nix flake check` passes, including unit tests for priority ordering and integration tests covering nested priority inheritance, work-conserving backfilling, and legacy-client compatibility.
- `resource-gate status --json` includes `root_id` and `root_ts_ms` on holders and queued requests when present.

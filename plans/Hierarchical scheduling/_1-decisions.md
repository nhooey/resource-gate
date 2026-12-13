# Hierarchical scheduling decisions

Design rationale, alternatives considered, and operational trade-offs for oldest-ancestor-first scheduling in `resource-gate`.

## Alternatives considered

| Approach                                        | Why rejected or deferred                                                                                                                      |
| ----------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| Coarse-grained FIFO (one slot per whole build)  | Leaves heavy slots idle during serial phases (`nix eval`, linking, single-threaded tests), wasting hardware capacity.                         |
| Naive fine-grained FIFO (order by `request_ts`) | Interleaves all concurrent builds round-robin, multiplying live working-set RAM and delaying all job completions until the end.               |
| Preemptive scheduling (`SIGSTOP` / `SIGCONT`)   | Stopping a younger task mid-compile keeps its resident memory pinned in RAM and risks timeouts in child tools, defeating the working-set goal. |
| OS `ppid` process-tree walking as primary key   | Daemon boundaries such as `nix-daemon` reparent build workers under the daemon PID, severing the ancestor chain to the originating build.     |
| Explicit numeric priority flags (`--priority`)  | Requires every caller to coordinate static priority levels manually and still interleaves equal-priority builds instead of finishing older ones first. |

## Trade-offs and caveats

### Non-preemptive running tasks

`resource-gate` never preempts an active slot holder.
When an older build enters a serial phase and a younger build backfills an idle slot, the older build's next parallel sub-task waits until the younger sub-task finishes and releases its slot.
This trade-off is intentional:

- Preempting via `SIGSTOP` retains the stopped process's memory pages in RAM and swap, worsening memory pressure rather than relieving it.
- Fine-grained gating (wrapping individual compiler, linker, or test invocations) keeps each slot lease short, bounding reclaim latency naturally.

### Daemon boundaries and environment propagation

Environment variables (`RESOURCE_GATE_ROOT_TS`, `RESOURCE_GATE_ROOT_ID`) propagate cleanly through shells, build tools, and wrappers, and can be forwarded explicitly across tool boundaries.
Where a build crosses a daemon boundary such as `nix-daemon` (which strips caller environment variables and spawns builders under its own PID), neither implicit environment inheritance nor OS `ppid` walking crosses the boundary automatically.
Callers crossing such boundaries must propagate `RESOURCE_GATE_ROOT_TS` and `RESOURCE_GATE_ROOT_ID` explicitly (or stamp them at the wrapper that enters `resource-gate`).
OS `ppid` lookup is therefore strictly a secondary fallback for local process trees where an intermediate wrapper stripped environment variables without reparenting under a daemon.

### Starvation protection and fairness

Because `root_ts_ms` is fixed at the root job's start time, a strictly older build tree with continuous parallel work will always preempt younger builds in the wait queue until the older build finishes or enters a serial phase.
In practice, builds are finite and prioritizing the oldest build minimizes mean completion time and frees its working set fastest.

Two edge cases are worth noting:

- **Pressure starvation trickle:** `compute_budget` already includes a starvation trickle under `PressureState::Pressured` based on `queue_head_wait_ms`.
  Because the queue head is the highest-priority (oldest-ancestor) waiter, the trickle continues to unblock the oldest build first rather than letting a newer waiter bypass it.
- **Long-lived interactive shells or daemons:** a long-running wrapper that stamps `RESOURCE_GATE_ROOT_TS` once at startup and spawns unrelated jobs over hours would give all of its descendants an artificially ancient timestamp.
  Top-level wrappers should stamp a fresh `RESOURCE_GATE_ROOT_TS` per logical build or command invocation rather than exporting a single session-wide timestamp.
  If strict aging or per-root fairness budgets are ever needed, they can be added as an optional policy extension without changing the wire protocol.

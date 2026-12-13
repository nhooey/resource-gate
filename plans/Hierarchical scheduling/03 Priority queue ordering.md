---
state: proposed
needs:
  - root-job-identity-and-protocol
touches:
  - src/core.rs
  - src/daemon.rs
observed-commit: 328de46
---

# Priority queue ordering

## Observed state

`GateState::enqueue` in `src/core.rs` appends every incoming `QueuedRequest` to the back of `VecDeque<QueuedRequest>` (`next.queue.push_back(req)`), and `drain_admissible` pops strictly from the front in plain FIFO arrival order.
A nested sub-task from an older build tree queues behind all younger builds that arrived earlier, causing round-robin interleaving across concurrent builds.

## Desired state

- `GateState` maintains waiting requests ordered by the total key `(req.effective_root_ts_ms(), req.enqueued_at_ms, req.id)`:
  - Oldest ancestor (`effective_root_ts_ms`) is always admitted first.
  - Requests sharing the same `effective_root_ts_ms` (including sibling sub-tasks within the same build tree) break ties in FIFO order by `(enqueued_at_ms, id)`.
- Scheduling remains strictly **work-conserving**: whenever `active_holders.len() < budget.heavy_slot_limit` and admission is not blocked, the head of the priority queue is admitted immediately—even if it belongs to a younger build while an older build is in a serial phase.
- When an arriving request inserts ahead of existing waiters, `GateState::enqueue` emits updated `GateEvent::NotifyQueued` events for displaced waiters so their reported queue positions stay accurate.
- `queue_head_wait_ms` continues to measure the wait time of the highest-priority waiter at index `0`, keeping `PressureState::Pressured` starvation-trickle behavior consistent with priority order.

## Transition

- Replace `next.queue.push_back(req)` in `GateState::enqueue` (`src/core.rs`) with sorted insertion by `(effective_root_ts_ms(), enqueued_at_ms, id)`.
- Update `GateState::enqueue` notification logic so both the newly enqueued request and any displaced waiters receive accurate `1`-based queue positions.
- Wire `root_ts_ms` and `root_id` from `DaemonCommand::Acquire` into `QueuedRequest` in `src/daemon.rs`.
- Add pure unit tests in `src/core.rs` covering oldest-ancestor preemption in the wait queue, same-root FIFO tie-breaking, work-conserving backfilling during serial phases, displaced-waiter position notifications, and legacy requests without `root_ts_ms`.

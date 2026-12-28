# Goal admission on one host

This is an opt-in API for the trusted scheduler. Opening a room or creating a resident does not allocate a slot. Existing deployments have no higher default. The admission database is stored alongside the app's global configuration in `goal-admission.sqlite3`.

## Choose a budget

Call `AppRuntime::goal_scheduler` with a `Budget`. All connections using this global directory must agree on the same persisted budget. A second caller cannot silently raise it.

- Set `team` to the host's allocated share, between 1 and 50. The 50-worker preset requires one admission authority for the entire organization or disjoint host allocations whose sum is at most 50. Separate configuration directories do not coordinate automatically.
- Set `host`, `writers`, `verification`, `mounts` and `storage` independently. Storage is reserved in bytes. A host with four slots admits at most four units even with a team slice of 50. Mount headroom must come from provider measurements.
- Supply the maximum concurrency of each provider account in `pools`. Use a canonical profile identifier, never a credential. A missing or zero account limit blocks admission. Quota observations cannot grant capacity.
- Every unit occupies a worker slot. A verification worker also consumes verification capacity. Use the verification role for reviews, including retries and nested reviews. Any declared output consumes writer capacity.

## Submit and run

1. Acquire a workspace host using the same registered workspace identity that owns the goal. Submit a current goal snapshot and one or more units. Use normalized lowercase ASCII keys and slash-separated logical paths. Declare shared ports, physical devices, lockfiles and publication targets as global exclusive resources. All planned output paths must be inside the goal scope. Use distinct tree IDs only for genuinely isolated checkouts.
2. Call `reserve` with all active workspace handles on each scheduling turn. The least recently served eligible workspace runs first. An earlier blocked unit does not prevent a later eligible unit from starting. A successful return has already charged the worker, account, resource, storage and mount budgets. Dropping that permit does not refund anything.
3. For a text-only goal attempt, call `execute` with the pinned workspace ID as the project, the account pool as its profile and the matching operation. It consumes the ticket once and records the trace before any provider probe. Each concurrent caller can open its own scheduler connection. The SQLite write transaction ends before the adapter runs.
4. Inspect `entries` after interruption. Recover the original permit with `Entry::permit` and the trace with `attempt_trace`. Missing heartbeat, process loss, cancellation and failed unmounts all retain capacity. A successor workspace host must reconcile the old ticket as unconfirmed before settlement. An unconfirmed ticket cannot be launched again.
5. Call `settle` only after independent confirmation of termination, handoff, workspace cleanup, unmount and export completion. A successful recorded run also needs its matching terminal receipt and a digest. Retained results continue to consume storage. `references` reports queued, held and retained pins. It is an observation and cannot authorize deletion on its own.
6. A fully settled aborted writer can be split if its outputs are independent. Each child inherits the parent's constraints and must compete for capacity again. Existing downstream work waits for every child. Completed siblings keep their original evidence.

## Current integration boundary

Text execution is available through the scheduler API. The existing resident launch paths are not automatically converted to scheduled execution. Provider-backed allocation, mount inspection, release and garbage collection still need a reconciler. The host must never manufacture cleanup evidence from a timeout. No real mount or device is required by the scheduler tests.

Run the isolated checks with `cargo test --locked --offline -p airoom-core --lib runtime::scheduler`. The tests simulate reservations for 30 workers and 20 verifiers across projects, a nested 51st request, process and scheduler restarts, resource conflicts, rollback, failed unmounts and a real recorded attempt using an in-process transport.

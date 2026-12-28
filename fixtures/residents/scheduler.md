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
6. After an ordinary writer aborts and settles, call `split` with independent children that partition its declared outputs exactly once. Each child must fit the configured budget on its own and inherit the original constraints. The scheduler records the entire split in one transaction. Children compete for available capacity, so even a valid plan can run in waves. Existing dependents wait for every child. Completed siblings and the original trace keep their evidence.
7. For a supervised resident, recover the dispatch by its recorded trace even if the role is `Worker`. A timeout or cancellation grants no permission to split that assignment. Reconcile the result with its owner and use the bound replacement path when authorized. This preserves the complete resource declaration and the original retry chain across restarts.

## Choosing how many workers to request

For an ordinary aborted writer, the trusted host can call `split_adaptive` after settlement. Use this only when the outputs are independently verifiable. Supply the original permit, a list of fresh child IDs in preference order, one positive duration estimate in milliseconds for each output path, and the total coordination cost **per additional worker** in milliseconds. Update estimates from comparable completed work. Keep coupled changes together. The host remains responsible for semantic dependencies that are invisible in the declared paths.

The scheduler considers widths up to the smaller of the ID count and output count, within the current shared budget. It charges every child for the original pool, storage and mounts. Held attempts, including those with unknown termination, and retained storage still count. For each width it assigns the longest remaining output to the least loaded worker. Path order and then worker order break ties. The estimate adds coordination time to the slowest worker. This heuristic favors fewer workers on equal estimates.

For example, outputs estimated at 8, 7, 6 and 5 ms take 26 ms in sequence. With four slots and 3 ms per additional worker, two workers take an estimated 16 ms, compared with 17 ms for either three or four. At 13 ms of overhead, two workers tie the original and the queue stays unchanged.

- `CapacityLimited` leaves the ticket aborted. Reconsider on a capacity change.
- `NoGain` also leaves it aborted. New estimates or a different permitted width can justify reconsideration. Neither outcome starts a replacement.
- `Split` reports the worker count and both time estimates. The transaction appends the children and records the join. Actual admission still requires `reserve`, so a competing project can delay a child. Reopen the ledger to recover the committed assignments.
- Invalid estimates, overlapping paths, missing required design decisions or a supervised dispatch reject the operation. No worker inherits a new permission.

## Current integration boundary

Text execution is available through the scheduler API. Hosts opt in to scheduled engineering dispatch explicitly. Older direct entry points do not reserve capacity automatically. The supervised checkout path supports local Git and registered lease providers. Real mount inspection and physical garbage collection remain outside this API. The host must never manufacture cleanup evidence from a timeout. No real mount or device is required by the scheduler tests.

Run the isolated checks with `cargo test --locked --offline -p airoom-core --lib runtime::scheduler`. The tests simulate reservations for 30 workers and 20 verifiers across projects, a nested 51st request, process and scheduler restarts, resource conflicts, rollback, failed unmounts and a real recorded attempt using an in-process transport.

## Checkout and snapshot lifecycle

For a provider-backed job, reserve at least one workspace seat in `mounts` and a positive storage estimate in `bytes`. This deliberately charges a Git worktree as a logical seat even though Git creates no OS mount. The provider must use the registered workspace's lease database and an isolated checkout directory. A real mount provider would also need independent mount inspection and feasibility measurements.

1. Call `acquire_checkout` once. The scheduler records intent before calling the provider. The exact ticket determines the lease output and owner. The goal supplies the baseline. Wait for `start_checkout` before starting a writer. It revalidates the registered lease, generation, authority, provider and path. A plain `observe(Running)` cannot launch a reserved checkout.
2. Before exporting a reviewed checkpoint, call `begin_export` and persist the returned operation ID with the handoff. Confirm the exact operation and digest with `confirm_export` only after independently verifying durable handoff. An earlier acknowledgement for the same digest cannot settle another export.
3. Stop the writer, preserve its evidence and confirm exports. Call `release_checkout` with supervisor proof. The scheduler checks that the provider retired the same lease and removed the directory. A dirty, locked or missing checkout must be inspected. A failed release keeps its charge. Settle separately after confirming actual unmounts.
4. On interruption, inspect `checkout_status`. Fence the old process and its operations before recording `Unconfirmed` with the current host. Each successor must do this itself. Use `reconcile_checkout` to recover a lost lease or release acknowledgement. If acquisition left no lease record, inspect the pool for partial allocations and supply explicit cleanup evidence. No retry is implied by an empty database lookup.
5. Use immutable generation-specific keys in `refs`. Calling `retire_reference` commits a permanent tombstone only when this ledger has no queued, held or retained consumer. Submissions and splits cannot reuse the retired key. This operation never deletes files. Physical collection also requires checking external pins, pending exports and actual provider state.

## Engineering residents

For a text writer, call `dispatch_resident` with a fresh worker ticket, approved job, project policy and local transport. The existing mission, binding, supervisor and writer checks still apply. The scheduler pins the same trace used by the workspace claim before provider execution. Neither a refused claim nor a missing receipt frees the ticket. Inspect the ledger and workspace independently, then mark an interrupted attempt unconfirmed before aborting it with cleanup proof.

Submit a replacement only after the previous worker is confirmed stopped and its ticket is settled as aborted. Append a new unit with a new ID and the retry role. Preserve the previous declarations, including dependencies, exclusive locks and pool. Supply the supervisor's replacement proof. A successful retry satisfies dependents of the original unit. If the replacement never acquired a workspace claim, reconciling and aborting that unclaimed retry restores the previous link for a new attempt.

Do not mix scheduled and direct dispatch for the same resource pool. The scheduler does not automatically intercept existing direct calls or grant permissions for reviewed patch application.

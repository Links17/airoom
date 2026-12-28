# Engineering wakes on a local execution host

This API is opt-in. Its inputs are synthetic, preapproved local assignments. There is no live intake, automatic startup, outbound messaging or adapter call from a scan. Closing a room has no effect on an online host using the API.

## Host loop

1. A trusted editor calls `configure_engineering_wake` with the current engineering binding, the previous schedule version (or none for creation), a stable source key and the current UTC offset in minutes. The first scan is due immediately. To pause or resume, update the same schedule and cancel any sleeping turn. Rebind explicitly after editing the mission. The cursor and cadence survive restart.
2. Acquire execution authority. Read `resident_schedule` and use a dedicated scheduler handle for `wait_and_scan`. It waits for a trusted manual or event UUID, the scheduled time, or cancellation. With the event channel closed, the timer still works. Pass a pure local page reader. Concurrent reads can overlap, but only one commit may consume a schedule version. The lower-level `wake` accepts a trusted clock and an already prepared scan for deterministic tests.
3. After each turn reload state. Re-arm a future deadline after a duplicate notification. Park a paused, expired, edited or inactive binding until refreshed. On cancellation stop the loop. If a due turn returns no commit, check ownership, clock and schedule before retrying. Never spin on an unchanged, blocked state. Keep a trigger ID until committed. A recorded source failure consumes the ID but preserves the cursor. Use a new ID to retry early.
4. Recover admissions with `queue_pending_wakes` on startup and after intake. Each item has its own result. Only eligible initial work is considered. The stable goal key recovers an interrupted enqueue. Reconcile held, aborted or replaced tickets through the [admission ledger](scheduler.md) before further action. Queuing creates no permission or reservation. A host must separately reserve and dispatch with a current grant.
5. Read `pending_wakes` for updates. The source and item identify one goal across bindings. Changes retain the original owner and goal scope. Reassignment or revocation prevents future admissions and writer claims. It does not stop an already running process. Review changes separately and acknowledge updates against the current writer trace. An initial claim cannot erase a later revision.

## Timing and supervision

The anchor is a UTC instant. A scheduled scan coalesces missed 15-minute intervals into one run. An early manual or event scan leaves the anchor unchanged. The host supplies display offset changes including repeated local hours. There is no civil-time calendar scheduler.

Inspect the persisted dispatch with `watch_dispatch` and project `wake_status` on evidence, terminal notification, restart or deadline. Missing acknowledgements and stalled work are distinct. Evidence moves the work deadline. A trusted external wait can defer a progress alarm until a specific time. A known stop, missing acknowledgement or terminal result takes precedence. The recommendation is advisory. Recover persisted results before considering replacement. Only a proven stop can authorize the existing bounded recovery path. A leased run requires reconciliation. Split independent remaining work only after settlement. No timer releases capacity, decides acceptance or grants a retry.

## Supervise a resident without an open room

1. The execution host keeps a `tokio::sync::watch` channel for state changes. Subscribe before the first scan. Signal the channel after admissions, progress, external wait changes, results, control changes and interventions. The host owns this wiring.
2. Call `Scheduler::supervision_plan` with the workspace, live host, resident ID, current UTC milliseconds and a local inspection callback. The callback receives a due watch and returns its observed process state and an optional absolute end to a trusted external wait. Keep it local and bounded. A terminal result uses persisted evidence and does not need a provider probe.
3. Handle each entry in `due` independently. A concurrent update invalidates the previous observation. Reconcile an unknown process before attempting to stop or replace it. An inspection failure is reported against the dispatch ID in `failures`. Failed or inconclusive probes rearm after one acknowledgement interval, without spending a replacement or repair round.
4. An authorized host can pass the exact watch and observation to `intervene` with fresh evidence. Replan after a change. Only a committed intervention can trigger local cancellation or claim a reminder. A stop request does not establish that the process exited.
5. Await `plan.wait_for_change` between turns. A timer or coalesced change returns true for a fresh scan. Cancellation or closing the host channel ends the loop. No room, network call, model invocation or background service is created by planning.

Run `cargo test --offline --locked -p airoom-core --lib -- wake_tests:: intervention:: supervision::tests::` for local supervision coverage.

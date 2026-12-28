# Opt-in resident examples

Each folder contains a version 1 mission. The role identifies the reusable definition. A workspace can bind any subset, with a separate UUID and empty memory for each binding. Opening a workspace never imports these files or starts a model.

| Role | Owns | May hand off | Completion |
| --- | --- | --- | --- |
| Engineering | Unclaimed engineering work | One disposable implementation worker | Independent checks |
| Triage | Ranking project feedback | An engineering proposal | Ranked feedback |
| Ux | Preparing alternatives | An isolated prototype | Recorded design choice |
| ReleaseQuality | Inspecting integrated changes | Independent verification | Release report |

The last line of every mission excludes direct repository edits, tool grants, self-approval and delivery. Keep all six lines in order. To restrict a role further, change its handoff to `None`. Escalation can be `Blocked` or `RiskOrBlocked`. Extra prose, commands and unknown fields fail parsing. Only the engineering example has a writer path in this core implementation.

## Host contract

1. Authenticate the editor in the host and supply a stable actor UUID. Call `Mission::parse` and explicitly bind the result. Choose the workspace database, project, clock, approved input, execution policy and transport in trusted host code. None of these come from imported feedback.
2. Use `active_residents` to recover eligible bindings without a room. Edit by expected version. Memory accepts design preferences, local decision annotations and references to recorded evidence. A decision annotation grants no approval. Rollback copies mission and memory into a new revision and preserves activation and expiry.
3. Use `dispatch_bug` for one goal revision. The database atomically claims an owner and records the worker trace and binding revisions before the first probe. The text-only adapter has no tools. Failure or a lost receipt requires reconciliation. Do not replay a dispatch.
4. The host reviews the proposed change and prepares the local Git checkout independently. Call `pin_resident_candidate` once on a clean descendant of the baseline. Run an independent verifier, record each check, then supply its expected identity and report bytes to `review_resident_bug` in criterion order. Review rechecks the checkout and goal version. It never publishes changes.

Disabling a binding preserves its history. Deletion clears its stored snapshots and retains audit metadata and worker trace references. A deleted binding cannot be rolled back. Neither operation starts a new worker.

The fixtures exercise local Rust APIs. They do not install a scheduler or enable a live service.

## Discovering work at application startup

`AppRuntime::with_config_store` inspects each registered local workspace before anyone opens a room. Read `AppRuntime::goal_startup()` for the result. The scan uses one read-only SQLite transaction per Goals database. It does not create missing databases, migrate chat data, open a room, run a model or acknowledge a notification.

- A ready entry includes current revision controls, recovery checks, worker watches, pending dispatches, checkpoint requests, undelivered notices and unanswered interactions. A missing local worker handle means ownership is unknown.
- A registry error is separate from an unavailable workspace. Check for duplicate identities, mismatched directory metadata or a database read error before proceeding. One unavailable workspace does not discard the others. Chat-only workspaces stay in the usual workspace list.
- The startup inventory is a point-in-time observation. On a loaded workspace, use `WorkspaceDb::recovery_inventory()` to refresh it. Inspect each provider separately and validate the current watch before taking action. Do not publish the inventory to a room because it can include checkout paths and decision details.

Use `request_decision_until` with a host-supplied absolute deadline in Unix milliseconds for a time-limited interaction. The existing `answer_decision` path checks the deadline in its transaction. A pending response at or after that time is refused. A fresh request after expiry rotates the generation. Repeated requests cannot extend a live deadline or invalidate a recorded answer for the same context. Tool approvals remain outside this mechanism.

## Supervising a writer without an open room

Use `configure_supervision` with the current goal snapshot and supervision settings version to set budgets or pause, resume or cancel a revision. Cancellation is final for that revision. A new dispatch captures its budgets at claim time. Defaults are 60 seconds to acknowledge, 5 minutes between progress observations, 60 seconds for delivery and 10 minutes for owner verification.

1. The host records a dispatch ID, binding owner, trace and any repair lease generation in the writer transaction. First execution of the claimed task acknowledges local worker start before transport. A dropped, unpolled repair stays unacknowledged. Never infer that a model provider received a request from this local acknowledgement.
2. Read `pending_dispatches` at restart. Check the current goal revision and `supervision_settings` before acting. A pending row can be historical, paused or cancelled. Inspect `resident_dispatch` by trace for settled history. Use `Dispatch::inspect(now_ms)` to see the stage, deadline and overdue flag.
3. Supply a lowercase SHA-256 digest of each independently observed milestone through `record_worker_evidence`. Replaying any earlier digest cannot extend the deadline. Do not hash a heartbeat or a timestamp as evidence. Timeouts call for inspection of process ownership, logs or checks. They cannot grant a replacement writer. Late results from the same active claim can still arrive.
4. A terminal receipt and dispatch result commit together. Deliver the actual result to the bound owner, then call `confirm_owner_delivery`. Record its separate assessment through `decide_worker_output`. Use the same trace and owner to repeat a lost confirmation. A missing payload requires reconciliation. A failure cannot be accepted.
5. Accepting a worker output allows the host to consider the proposal for application and pinning. Independent review, lease validation and fresh verification evidence remain required. Existing claims that predate dispatch tracking need explicit reconciliation. No historical acknowledgements are invented.

Pause blocks new claims and application. Workers already in flight can still report progress while paused. A late terminal receipt survives pause or cancellation as history. The host must still signal active processes, reconcile any operation already in progress and confirm termination before reassignment. These local APIs do not start a watchdog, redeliver messages or kill processes.

## Intervening when a deadline passes

Read `current_worker_watches` on startup alongside the recovery queue. Use `watch_dispatch` to refresh a single trace. Each watch includes the last evidence, next deadline, owner, control version, intervention count and a key identifying one future in one host session. A missing local handle means ownership is unknown. A numeric process ID, heartbeat or elapsed deadline cannot establish termination.

1. Inspect the worker, test output or external wait outside the transaction. Record new milestone evidence first. A changed dispatch or control setting invalidates the watch. Re-read before acting.
2. Call `intervene` with the exact watch, a trusted observation, the digest of the inspection evidence and the current time. A stop request cancels only the matching local child token. The parent and other workers continue. A disconnected host still needs independent reconciliation.
3. Delivery and verification each allow two reminders with separate cooldowns. Each issued intervention needs a fresh inspection digest. The host owns message delivery. An escalation is recorded once per stage and remains visible after restart. Never start another worker to redeliver a result.
4. Use `retry_resident_bug` only for an unleased text task with a confirmed exit, unchanged approved input and the original owner, binding version, route and policy. A dropped task with no local handle still requires independent exit evidence. A requested stop requires a recorded cancellation and explicit owner rejection. Keep repairs with leases or unresolved effects in reconciliation.
5. Two replacements per chain are allowed. A replacement atomically retires the old writer and records a new trace. If registration fails, the old claim remains. Replaced traces retain their actual history, including missing receipts. A late callback cannot advance the replacement.

The host supplies the inspection loop and evidence. These APIs do not monitor OS processes, send messages or authorize external effects.

## Local repair after a failed check

When a pinned candidate fails, use the current plan to open a repair ledger for that criterion. The host controls the budget and re-derives the policy context on every dispatch.

- For a patch step, acquire a Git lease on the failed candidate. The first adapter accepts one existing text file whose exact relative path appears in the goal scope. Pass the current decision ticket, independently pinned failure report, active writer trace and repair sequence to `dispatch_repair`.
- The call reserves the slot synchronously. Await its result immediately. The journal records the previous writer, successor, lease generation, path and binding revisions. A dropped future or lost response needs reconciliation. The planner never starts a replacement on a poll.
- Inspect `RepairOutput::preview` and have a separate reviewer authorize the proposal digest. Applying it checks the lease and input again. Keep the returned `AppliedRepair` until the host has prepared a clean, single-parent verification commit on the previous candidate. Pass the proof and checkout to `pin_reviewed_repair`. Extra paths, mode changes and different file bytes invalidate the pin.
- Run independent verification, record results and settle the matching attempt. Only a completed check spends a round. Local review requires a successful ledger and matching current evidence for every criterion. The host still owns lease reconciliation and cleanup.

## Recovering a host interruption

Start with `WorkspaceDb::goal_recovery_queue` even when no room is open. This read-only inventory identifies attempts whose process, proposal, failure or candidate needs inspection. A pending operation takes precedence over a new dispatch. A completed repair receipt still needs a separate candidate pin.

- For an external operation, call `claim_goal_operation` with the trace, lease and input digest before contacting the provider. Only `Execute` authorizes a first call. Use the returned ID as the provider idempotency key. On `Reconcile`, look up the existing ID independently and pass the confirmed receipt digest to `finish_goal_operation`. If the outcome is unknown, retain the workspace and leave the operation pending. On `Finished`, reuse the receipt. Never infer success from transport status.
- For a reviewed repair, start from a clean, quiescent lease. The host records the intent before replacing the file. If the process exits after the rename, use `recover_resident_repair` with the same trace, registered provider and lease before pinning. Recovery checks the generation, baseline, tracked path, index, file metadata and expected bytes. It reconstructs the application proof only for the exact reviewed overlay. Preserve any divergent files for inspection. Never retry the write.
- Read pending notices in sequence and acknowledge delivery separately. Delivery does not certify a candidate. A local review still requires independent evidence and no unresolved operation.

## Saving and restoring Git checkpoints

Use a durable provider database for Git leases and artifacts. Keep it private and available across host restarts. It stores the actual binary patch and local checkout identity. The goal journal references the operation ID and digest. Do not put the provider database in a worktree or attach it to a room.

1. Quiesce the writer and call `begin_workspace_checkpoint` on its validated lease. This records one operation per trace, including the exact input digest. Call `resume_workspace_checkpoint` with the returned ID. The provider looks up the ID before creating anything. A changed source, missing acknowledged artifact or digest mismatch requires reconciliation. Preserve local edits.
2. On restart, read `pending_workspace_checkpoints` alongside the recovery queue. Resolve the provider using the trusted project registry. Resume a pending source check with the original ID. If a restore request is present, use its pinned output and owner. Never pass a managed checkpoint to the generic receipt API.
3. Call `restore_workspace_checkpoint` only with a fresh output and a confirmed base. The provider reserves one destination. A retry checks the exact same lease and working files. It never overwrites the source. If the host stopped before recording the allocated checkout identity, inspect the reservation and retained files. An uncertain application with different bytes stays blocked. A successful restore requires a new independent review before export.

A Git checkpoint covers the binary diff from the base, including trackable new files. It excludes ignored files, index staging state, process memory and approvals. The host still owns retention, process supervision and notification delivery. The startup scan never restores files automatically.

## Shared Goals commands and reconnects

A trusted host can call `AppRuntime::goal_frame(workspace_id, None)` to read an already initialized workspace without starting a room or a worker. Each state includes the current goal, supervision settings, context for this revision and the latest stored dispatch if present. A dispatch record alone cannot prove a worker is alive.

- Supply the current goal and control versions and a fresh UUID to `apply_goal_command`. A successful command, its events and its receipt commit together. On an uncertain response retry with the same UUID and payload. On a stale version refresh first. A changed request needs a new UUID.
- Appending context adds a note of up to 16 KiB and keeps the current evidence and scope. Revising creates a new revision with fresh criteria and preserves supervision deadlines. Pause and resume change supervision only. Cancel is terminal for the revision. These operations do not prove an active process has stopped.
- Keep the last **applied frame** cursor. A wakeup or a command receipt can skip unrelated updates. Fetch the next frame using that saved cursor, apply each changed goal once, then advance the cursor. Serialize reads or discard a response if its starting cursor has since changed. Events invalidate cached state and must never trigger execution.
- The latest 256 events are retained. Replace the entire cache on a reset, including a foreign stream, a cursor ahead of the host or missing history. Receipt replay remains available after event retention expires.

These local APIs require the normal workspace migrations to have run. Remote mutation permissions and execution host ownership must be established separately before exposing them to clients.

## Execution authority on a local workspace

A trusted embedded or headless scheduler calls `AppRuntime::acquire_goal_host` once and keeps the returned handle while serving the workspace. Clone that handle for concurrent work on independent goals. An ordinary database handle can acquire a temporary embedded lease for a recorded launch only if the workspace has no owner. Goal-bound attempts must use recorded execution or resident dispatch. A client reads frames and sends authorized commands without receiving the host handle.

Each frame samples `authority`, even when the cursor is unchanged. Refresh that field on reconnect and while idle. A UI can disconnect without releasing the headless scheduler's handle. The last host handle releases its generation on clean shutdown.

SQLite serializes claims. A separate local file lock tracks the owning process. Process loss leaves the exact generation and instance unconfirmed. Never steal ownership on a timeout. An operator or trusted recovery task may call `reconcile_goal_host` with the matching stamp after the lock becomes available. A missing or unreadable lock file must be investigated. Do not delete lock files to force takeover. Reconciliation preserves pending attempts and blocks new launches for their goals until completion or a verified replacement. Unrelated goals remain eligible.

This protocol assumes cooperating hosts with access to the same SQLite database and local filesystem locks. SSH clients must use the server's runtime. A lock proves ownership only. It cannot establish worker health or the outcome of an external action.

## Desktop, browser and SSH synchronization

The main desktop window invokes `goal_sync` with a workspace ID and request. Browser and SSH clients send the same request as JSON to `POST /api/workspaces/{id}/goal_sync`. The SSH window uses the existing account-private socket on the remote host. It must never invoke the local desktop command.

- `{"op":"read","after":null}` requests the current state. Supply the last applied cursor for a delta. The wire projection includes goal and control versions, revision, supervision stage, host status and ordered invalidations. Host handles, worker identities and traces stay on the host.
- `{"op":"submit","command":{...}}` applies one versioned command. Each accepted mutation returns a receipt. The API supports context, scope and lifecycle commands. It cannot acquire or reconcile an execution host, answer a tool prompt or launch a worker.
- The local main window and account-private SSH service can submit commands. Browser calls require the server's bearer or token authentication. The new browser endpoint defaults to observation only. A host operator may set `AIROOM_GOAL_CONTROL_WORKSPACES` to a comma-separated list of exact workspace IDs before starting the server. This grants all holders of that server token command access for those workspaces. No wildcard is recognized. Only controllers receive full specifications, context notes and pending questions through this endpoint.
- The progress view stays read-only. It listens for `goals_changed` wakeups and refreshes on reconnect. A five-second poll while open also catches writes by other processes, a lost host and expired decisions. Read attempts time out after 15 seconds. No transport retries a mutation automatically. Each question has a stable ID per goal, revision, criterion, question and decision generation.

For a local contract check run the core suites, `cargo test -p airoom-server --test ssh` on Unix and `node --test tests/*.test.mjs` in `ui`. With the UI development server, open `tests/goalProgress.html` and `tests/goalTransports.html?mode=desktop`, then repeat the transport page with `mode=web` and `mode=ssh`. Each fixture should show PASS. The browser fixtures substitute IPC and HTTP at the client boundary. The server tests use temporary workspaces and a private Unix socket.

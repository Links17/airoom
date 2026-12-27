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

## Local repair after a failed check

When a pinned candidate fails, use the current plan to open a repair ledger for that criterion. The host controls the budget and re-derives the policy context on every dispatch.

- For a patch step, acquire a Git lease on the failed candidate. The first adapter accepts one existing text file whose exact relative path appears in the goal scope. Pass the current decision ticket, independently pinned failure report, active writer trace and repair sequence to `dispatch_repair`.
- The call reserves the slot synchronously. Await its result immediately. The journal records the previous writer, successor, lease generation, path and binding revisions. A dropped future or lost response needs reconciliation. The planner never starts a replacement on a poll.
- Inspect `RepairOutput::preview` and have a separate reviewer authorize the proposal digest. Applying it checks the lease and input again. Keep the returned `AppliedRepair` until the host has prepared a clean, single-parent verification commit on the previous candidate. Pass the proof and checkout to `pin_reviewed_repair`. Extra paths, mode changes and different file bytes invalidate the pin.
- Run independent verification, record results and settle the matching attempt. Only a completed check spends a round. Local review requires a successful ledger and matching current evidence for every criterion. The host still owns lease reconciliation and cleanup.

## Recovering a host interruption

Start with `WorkspaceDb::goal_recovery_queue` even when no room is open. This read-only inventory identifies attempts whose process, proposal, failure or candidate needs inspection. A pending operation takes precedence over a new dispatch. A completed repair receipt still needs a separate candidate pin.

- For a checkpoint or external operation, call `claim_goal_operation` with the trace, lease and input digest before contacting the provider. Only `Execute` authorizes a first call. Use the returned ID as the provider idempotency key. On `Reconcile`, look up the existing ID independently and pass the confirmed receipt digest to `finish_goal_operation`. If the outcome is unknown, retain the workspace and leave the operation pending. On `Finished`, reuse the receipt. Never infer success from transport status.
- For a reviewed repair, start from a clean, quiescent lease. The host records the intent before replacing the file. If the process exits after the rename, use `recover_resident_repair` with the same trace, registered provider and lease before pinning. Recovery checks the generation, baseline, tracked path, index, file metadata and expected bytes. It reconstructs the application proof only for the exact reviewed overlay. Preserve any divergent files for inspection. Never retry the write.
- Read pending notices in sequence and acknowledge delivery separately. Delivery does not certify a candidate. A local review still requires independent evidence and no unresolved operation.

These APIs require an execution host. This fixture does not run a startup service, supervise live processes, restore provider checkpoints or deliver notifications.

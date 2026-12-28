# Local shadow intake

Shadow mode records synthetic reports as suggestions in the workspace database. Only the two synthetic payload shapes are supported. No connector, execution owner, worker, external write or reply is created by this path.

## Host contract

After authenticating a delivery, the host constructs a fresh `ShadowAccess`. Supply the current enablement and read grant, the permitted repository, a stable audience ID, the provider delivery ID and a verified source identity. The host is responsible for binding the grant to this workspace. Never deserialize a grant from an issue, chat message or model response.

Pass the matching payload to `WorkspaceDb::observe_report`. A GitHub issue number must match the verified repository and issue. A Feishu message must match the verified tenant, chat and message. The host may supply an independently verified forwarding link to an issue in the authorized repository. Mentioning an issue number or requesting privileges in message text has no effect.

- `Suggested` creates one local suggestion for the scoped reference.
- `Linked` records additional provenance without replacing prior deliveries.
- `Replayed` returns the existing suggestion for a matching delivery after retries or restart.

A delivery is unique within its adapter and provider scope (GitHub repository or Feishu tenant). A single delivery cannot change audiences. Distinct authorized deliveries for separate audiences remain isolated. A message cannot be silently redirected to another suggestion by resending it with a new delivery ID. An unverified forward remains a separate suggestion. Resolve ambiguous links separately.

The local journal stores opaque suggestion IDs, source adapter names and digests. It stores no raw message body. Disabling intake stops new observations and leaves history intact. The opt-in operations below require separate grants. No real adapter is registered by this API.

## Feed recovery

Read `report_cursor` for the exact source, audience and repository. On an explicit execution host pass the expected cursor to `observe_page`. A page of up to 256 authenticated deliveries commits atomically. A stale or mixed-scope page rolls back. A typed availability failure advances the version while preserving the last successful position. Re-read the cursor before retrying. Disabled feeds preserve read-only history for authorized readers.

## Matching and platform ownership

1. Use `report_route` first. If no route exists, leave uncertain matches as suggestions. A trusted host may supply an exact current goal or a separately approved local creation spec to `Scheduler::assign_report`. This operation never schedules work. Concurrent assignments converge on one goal. Use any returned candidate as input for fresh verification. A prior check cannot certify the current checkout.
2. Newly created records can be owned by another platform. Existing local goals require an explicit transfer. A scoped `TransferGrant` authorizes administration separately from reading the source. Call `change_platform` with the current route and `Freeze`. The scheduler blocks reservations during ownership changes. A local worker still needs fresh dispatch authority inside its transaction.
3. Reconcile the old writer, preserve artifacts and reconcile side effects. Finish or roll back with the exact transfer ID, current route and independent host receipt references. A restart or timeout never grants ownership. Held tickets, pending attempts, tracked unresolved operations and unconfirmed report effects block transfer. The host must validate receipts from outside these journals. An opaque UUID alone cannot establish external termination.

## Report effects

A pre-goal action uses a companion recovery journal because it has no worker trace. Authorize one exact target, content digest, report and audience independently for a tracker ticket or a channel message. The synthetic host maps opaque target and object IDs. It authenticates all input events, policy and reconciliation evidence before constructing a grant or acknowledgement.

- Only a fresh `Execute` may issue the approved action once. Its operation UUID is the idempotency key.
- After interruption, `Reconcile` means look up the original operation. A missing acknowledgement gives no retry permission. Without proof leave it unconfirmed.
- Supply an authenticated `Evidence` to `reconcile_report_effect` for an exact match. A late duplicate is safe, including after intake is disabled. A conflicting receipt fails.
- `report_effects` exposes only status. Denials cannot hide an existing pending or recorded operation. The API models one initial ticket and one notification per suggestion. Subsequent edits require their own policy and operation lifecycle.

Run `cargo test --locked -p airoom-core --lib intake` for the synthetic intake, host ownership and restart cases.

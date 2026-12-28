# Project room intake

Receiving a request records its owner. Launching a worker takes a separate, explicit host action. The ordinary chat path remains unchanged.

## Host contract

1. Authenticate the user in the selected workspace. Bind an existing group to a goal with the versioned goal-room operation. Keep human access grants separate from the group's list of agent IDs.
2. Construct a fresh `residents::rooms::Access` for the authenticated actor and exact workspace. Supply current membership, request permission and the resident roster selected for the room. A null actor denotes a trusted local user with a null sender ID. Never deserialize the grant from a remote request. The host supplies the current time in milliseconds and resolves explicit mentions to resident IDs.
3. Persist the user message once. Pass its stable ID, goal ID, revision and resolved mentions to `receive`. The local journal, system reply and search index update commit together. Retries must reuse the message ID. An edited message or another goal cannot redirect that ID.
4. Repeated mentions of one resident select one owner. An explicit mention outside the roster, disabled or expired fails. With no mentions, only active residents are eligible. Multiple eligible choices create one question in the source thread. Use `select_owner` with its question ID to select a single current candidate. Recheck permissions for each call.
5. Read `receipt` to recover history. It is safe to poll while work is running. A receipt can outlive the original revision or binding. It never proves a worker was dispatched, that a reply was delivered to the owner, or that the goal was accepted.

## Dispatch and acceptance

1. A trusted host reserves a worker under the shared scheduler. Supply a fresh `DispatchGrant` and call `dispatch_room` with the exact acknowledged request. The initial path accepts approved text without attachments. The scheduler records the ticket and trace before the workspace transaction commits the writer, dispatch and source link together. Never dispatch from a replayed receipt. A failed claim must be reconciled before the supervisor aborts the ticket.
2. For a lost worker, follow the scheduler's replacement procedure and supply fresh retry permission. The source, resident binding and supervision proof must still match. A direct unscheduled retry cannot inherit a room request. The reviewed patch path needs a separate room adapter.
3. Read `progress` to recover each dispatch ID, trace, ticket, requested model, observation status and evidence. A missing worker acknowledgement and overdue owner delivery are distinct from pending user decisions. Reading never starts a turn or sends a message. An authorized supervisor can call `publish_transition` to record a fixed, deduplicated reply in the original local thread.
4. Worker output approval permits the existing candidate workflow to proceed. Run `review_resident_bug` against the clean Git candidate with a complete independent report set. Then call `accept_verified` with the expected version, exact event ID, fresh action permission and the trusted checkout. A changed head, pending decision, changed revision or newer check prevents stale signoff. This records local acceptance only. Repository review and release remain separate.

Current scope is the trusted Rust host. No remote client should serialize these internal types directly. Client access, action-specific command authorization and decision cards require a dedicated adapter.

## Verification

Run `cargo test --offline --locked -p airoom-core --lib room`. These tests use temporary SQLite databases, synthetic user messages and local replies. They exercise contention between independent connections, transaction rollback, reconnects, changed messages, roster changes, revoked access, revision changes and room detachment.

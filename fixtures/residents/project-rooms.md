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
2. For a lost worker, follow the scheduler's replacement procedure and supply fresh retry permission. The source, resident binding and supervision proof must still match. A direct unscheduled retry cannot inherit a room request. A reviewed patch goes through `dispatch_room_repair` with a separate grant.
3. Read `progress` to recover each dispatch ID, trace, ticket, requested model, observation status and evidence. A missing worker acknowledgement and overdue owner delivery are distinct from pending user decisions. Reading never starts a turn or sends a message. An authorized supervisor can call `publish_transition` to record a fixed, deduplicated reply in the original local thread.
4. Worker output approval permits the existing candidate workflow to proceed. Run `review_resident_bug` against the clean Git candidate with a complete independent report set. Then call `accept_verified` with the expected version, exact event ID, fresh action permission and the trusted checkout. A changed head, pending decision, changed revision or newer check prevents stale signoff. This records local acceptance only. Repository review and release remain separate.

## Recover missed notices on the execution host

A trusted adapter can call `Scheduler::recover_room_notices` on a wake or after reconnecting. Pass the registered workspace, fresh supervisor access for the linked group, the resident ID, explicit permission to publish and the host clock. The caller must hold the live execution lease. A schedule, a dispatch ID and an open chat window do not provide that authority.

The scheduler checks current terminal attempts for that room and resident. Each write rechecks the host, actor permissions, room, original message fingerprint, owner binding, goal revision and latest dispatch. The supervisor can differ from the original author. A changed author or message cannot redirect a reply. A paused room or goal is skipped during discovery. A stale dispatch cannot publish for its successor.

Each returned item pairs a dispatch event ID with a new local message ID or an error. A repeated observation produces no message. An error while writing one notice rolls back its receipt, reply and search index together. Later attempts can still report independently. If a new question invalidates acceptance, the next verification notice may appear again. Earlier replies remain in the thread.

This opt-in operation starts no worker and makes no external delivery. A successful write only records a local thread update. It cannot confirm that the owner received the result or grant acceptance. The ordinary progress read never runs recovery.

## Read a request after reconnecting

Use `api.readRoomProgress(workspaceId, { room, goal, source, revision })` in the UI client. The desktop command, HTTP handler and SSH forwarding share the same `goal_sync` request. An example request for a synthetic thread follows.

```json
{"op":"room_progress","room":"project","goal":"goal","source":"user-message"}
```

The server requires workspace control access and an intact local user message that matches the original receipt in the linked group. It chooses the actor and the clock. A read-only observer, changed source, detached thread or superseded revision cannot recover these details. The client also checks the expected revision before using the response. This path is for the workspace operator's own local requests. It does not authenticate a remote chat identity.

The reply contains the source acknowledgement and owner, then an ordered list of attempts. `ResultRecorded` can still have `owner_delivery_overdue` set. The source acknowledgement is independent of the worker's `ack_overdue` flag. Neither deadline asks the user a question. Only a matching `Accepted` attempt has a current acceptance event. Check references are limited to matching SHA-256 artifact identifiers. Raw report bodies and workspace paths stay local.

Reading this projection opens SQLite read-only and cannot retry work, acknowledge an output or start a conversation. The API is available to clients. An interactive room card and its action permissions are separate work.

## Control a goal from the original request

A trusted adapter can call `Access::control` with the original message ID, its goal revision, a versioned command and a fresh `ControlGrant`. Check the authenticated requester's permission for the exact action every time. Never infer the grant from message text, the submitted command or a previous approval. The supported actions append context, pause a goal, resume a goal or cancel it. None authorizes a scope change, a retry, a decision or a tool invocation.

Use the same command ID and payload when the reply is lost. The host checks membership, the source fingerprint, room binding, revision and action permission under the same transaction as command replay. An identical retry returns the original receipt without reapplying the action. Another source cannot use that ID, even with identical text. A command sent directly through the workspace uses a separate scope.

Pausing the goal leaves the room available for a resume command. Pausing the room itself prevents all writes through that room, including retries, until the room is active again. The existing workspace controls remain independent. This host API does not expose a new remote action or chat button.

## Answer a business question

Only the prompt ID and answer come from the client. For each reply, authenticate the original requester and confirm that they may answer this specific question. Reconstruct a fresh `BusinessGrant` using the original source ID, the live goal snapshot, the issued ticket and the independently derived policy key. Pass it to `Access::answer_business`. This method is for a trusted host. It does not add a remote endpoint, choose a UX option, approve a tool or sign off a result.

Use the prompt ID from the pending list. Never infer it from the display text. A change to the policy for the same question retires its old generation. An expired, superseded or detached request cannot record a new choice. If the host loses the response, it may replay the same answer with the original ticket after checking permission again. An identical reply recovers the saved outcome without another event. A different answer is rejected. A declined answer is a recorded outcome, separate from an unanswered question.

A new decision after signoff invalidates that signoff for the current goal revision. Independent check evidence remains available. A reply clears the pending question, but only a fresh explicit acceptance can mark the candidate accepted again. Replaying the same question or answer leaves a later signoff intact.

## Recheck a request before delivery

Room acceptance is one prerequisite for delivery. The host checks the original user message, room link, revision, verified head and signoff before a platform lookup and again when recording a new operation. Editing the message or changing its sender, pausing the group, or removing the message blocks new operations. Restoring the exact request in the still-linked, active room allows the host to evaluate the other checks again. Unlinking permanently detaches the old request.

If a write was already claimed and the provider reply was lost, use `reconcile_delivery` with the existing operation ID. This looks up the original receipt even when the room no longer permits delivery. It cannot authorize the next write or retract an operation already in flight.

## Verification

Run `cargo test --offline --locked -p airoom-core --lib room`. These tests use temporary SQLite databases, synthetic user messages and local replies. They exercise contention between independent connections, transaction rollback, reconnects, changed messages, roster changes, revoked access, revision changes and room detachment.

Run `cargo test --offline --locked -p airoom-core --lib delivery_lost_replies` to simulate an edit during a platform lookup and recovery of a lost publication receipt. The provider is an in-memory fixture.

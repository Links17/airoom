# Project room intake

This host API records who owns a project request. It does not start an agent or grant permission to run a command. The ordinary chat path remains unchanged.

## Host contract

1. Authenticate the user in the selected workspace. Bind an existing group to a goal with the versioned goal-room operation. Keep human access grants separate from the group's list of agent IDs.
2. Construct a fresh `residents::rooms::Access` for the authenticated actor and exact workspace. Supply current membership, request permission and the resident roster selected for the room. A null actor denotes a trusted local user with a null sender ID. Never deserialize the grant from a remote request. The host supplies the current time in milliseconds and resolves explicit mentions to resident IDs.
3. Persist the user message once. Pass its stable ID, goal ID, revision and resolved mentions to `receive`. The local journal, system reply and search index update commit together. Retries must reuse the message ID. An edited message or another goal cannot redirect that ID.
4. Repeated mentions of one resident select one owner. An explicit mention outside the roster, disabled or expired fails. With no mentions, only active residents are eligible. Multiple eligible choices create one question in the source thread. Use `select_owner` with its question ID to select a single current candidate. Recheck permissions for each call.
5. Read `receipt` to recover history. It is safe to poll while work is running. A receipt can outlive the original revision or binding. It never proves a worker was dispatched, that a reply was delivered to the owner, or that the goal was accepted.

Keep dispatch, worker acknowledgement, evidence, independent verification and final acceptance separate. Do not start work from receipt replay. A consumer still needs an atomic claim for the live request and a valid execution grant. Client integration, supervisor progress and decision cards are separate follow-up work.

## Verification

Run `cargo test --offline --locked -p airoom-core --lib residents::rooms`. These tests use temporary SQLite databases, synthetic user messages and local replies. They exercise contention between independent connections, transaction rollback, reconnects, changed messages, roster changes, revoked access, revision changes and room detachment.

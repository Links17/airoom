# Local shadow intake

This first increment records synthetic reports as suggestions in the workspace database. Only the two synthetic payload shapes are supported. No connector, execution owner, worker, external write or reply is created by this path.

## Host contract

After authenticating a delivery, the host constructs a fresh `ShadowAccess`. Supply the current enablement and read grant, the permitted repository, a stable audience ID, the provider delivery ID and a verified source identity. The host is responsible for binding the grant to this workspace. Never deserialize a grant from an issue, chat message or model response.

Pass the matching payload to `WorkspaceDb::observe_report`. A GitHub issue number must match the verified repository and issue. A Feishu message must match the verified tenant, chat and message. The host may supply an independently verified forwarding link to an issue in the authorized repository. Mentioning an issue number or requesting privileges in message text has no effect.

- `Suggested` creates one local suggestion for the scoped reference.
- `Linked` records additional provenance without replacing prior deliveries.
- `Replayed` returns the existing suggestion for a matching delivery after retries or restart.

A delivery is unique within its adapter and provider scope (GitHub repository or Feishu tenant). A single delivery cannot change audiences. Distinct authorized deliveries for separate audiences remain isolated. A message cannot be silently redirected to another suggestion by resending it with a new delivery ID. An unverified forward remains a separate suggestion. Resolve ambiguous links separately.

The local journal stores opaque suggestion IDs, source adapter names and digests. It stores no raw message body. Disabling intake stops new observations and leaves history intact. Assignment, execution ownership transfer and outbound reconciliation are separate work.

Run `cargo test --locked -p airoom-core --lib goals::intake` for the synthetic cases.

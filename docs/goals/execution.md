# Text-only goal execution

This library boundary is separate from chat and BMAD. It returns proposal text to a trusted host. No process, model account, project update or approval is wired to it by default.

## Pin an attempt

The supervisor reads a project policy and chooses the assigned operation from trusted state. Requesting an operation through a message does not grant it. Pass the assignment and the requested operation separately to `Policy::pin`. The policy owns five explicit routes for planning, architecture, implementation, critique and formal review. All identifiers must be public names. Never put credentials, account details or configuration contents in the profile field.

For example a team could configure Codex 6.3 Astra for planning and architecture, Claude for implementation, and separately chosen routes for critique and formal review. This is an example policy only. Availability and canonical backend IDs must come from the configured adapter. A new policy revision creates a new attempt. An existing attempt keeps its original project, revision, operation, trace ID and requested route.

## Adapter obligations

1. Report the actual backend, model and public profile identifier. Use an absent observation when unverified. A CLI name, quota, configured alias or model-authored reply is insufficient evidence.
2. Probe with synthetic input. The probe receives only a trace ID and a route. It has no project ID, source text or tools. One transient probe failure permits one retry with the same pin. Authentication, quota and missing-model errors stop immediately.
3. Provide only the approved text to generation after successful admission. The host must use a trusted adapter that disables tools and MCP access and stops outstanding work on cancellation. Advertising either capability or a simulated backend blocks admission. A mismatch on the actual answer discards the output and retains the reported usage.
4. Record the requested route and the probe and answer observations separately. A failed generation cannot borrow the probe identity. Use the typed failure diagnostic without provider stderr. Receipts live in memory until the supervisor persists them.
5. Treat every accepted response as untrusted text. Route validation does not grant permission to write a file, execute a command or accept a delivery.

## Local verification

Run `cargo test --locked -p airoom-core --lib execution::tests`. Tests use an in-memory transport with synthetic identities. These checks do not verify a real CLI, external provider or device.

## Reviewed text proposal

The host may bind one existing tracked file to an implementation attempt through `db::goals::worktrees::provider::text_patch::Grant`. The trusted scheduler chooses the project, storage provider, lease and exact path before submitting any input. A proposal must be one JSON object. This example shows the required fields.

```json
{"version":1,"baseline":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","path":"src/label.txt","find":"Ready","replace":"Ready to start"}
```

Use the full pinned Git commit ID. The example uses a synthetic ID. Paths are relative, with ASCII letters, digits, underscores, hyphens and dots in components separated by forward slashes. The file must be UTF-8 text matching the baseline and index. The search string must occur exactly once, including overlapping matches. The file limit is 1 MiB before and after the edit. The response limit is 256 KiB. All strings are literal data. Extra fields, shell instructions outside the JSON, multiple edits and new files are unsupported.

1. Call `Grant::bind` with the assigned implementation attempt. The grant captures the lease and initial Git checkpoint.
2. Use the same attempt for execution. Pass its receipt to `Grant::preview`. Display the exact path, original text, proposed text and digest to the independent reviewer.
3. Supply the digest from that separate approval to `Preview::apply`. A digest copied directly from the preview is not proof of approval. The host is responsible for authenticating the decision. Recheck the result and obtain a separate checkpoint review before exporting.

Only use this path in a managed, quiescent Git checkout with a single supervised writer. The SQLite transaction fences lease reassignment. It cannot exclude unrelated filesystem writes. The host uses an atomic replacement with the original permissions. Extended attributes, ACLs and inode identity are outside this Git text contract. Do not use it on files that require such metadata. On Unix, multiple links, special mode bits and mismatched owner or group block replacement. A directory sync error after replacement returns `DurabilityUnknown`. Inspect the file before doing anything further.

The proposal tests use a synthetic transport and temporary Git repositories. Run `cargo test --locked -p airoom-core --lib worktrees::tests::proposals` and `cargo test --locked -p airoom-core --lib text_patch`.

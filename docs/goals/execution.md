# Text-only goal execution

This library boundary is separate from chat and BMAD. It returns proposal text to a trusted host. No process, model account, project update or approval is wired to it by default.

## Pin an attempt

The supervisor reads a project policy and chooses the assigned operation from trusted state. Requesting an operation through a message does not grant it. Pass the assignment and requested operation separately to `Policy::pin_goal` with the current goal snapshot. Use `Policy::pin` only for unrecorded transport checks. The policy owns five explicit routes for planning, architecture, implementation, critique and formal review. All identifiers must be public names. Never put credentials, account details or configuration contents in the profile field.

For example a team could configure Codex 6.3 Astra for planning and architecture, Claude for implementation, and separately chosen routes for critique and formal review. This is an example policy only. Availability and canonical backend IDs must come from the configured adapter. A new policy revision creates a new attempt. An existing attempt keeps its original project, revision, operation, trace ID and requested route.

## Adapter obligations

1. Report the actual backend, model and public profile identifier. Use an absent observation when unverified. A CLI name, quota, configured alias or model-authored reply is insufficient evidence.
2. Probe with synthetic input. The probe receives only a trace ID and a route. It has no project ID, source text or tools. One transient probe failure permits one retry with the same pin. Authentication, quota and missing-model errors stop immediately.
3. Provide only the approved text to generation after successful admission. The host must use a trusted adapter that disables tools and MCP access and stops outstanding work on cancellation. Advertising either capability or a simulated backend blocks admission. A mismatch on the actual answer discards the output and retains the reported usage.
4. Record the requested route and the probe and answer observations separately. A failed generation cannot borrow the probe identity. Use the typed failure diagnostic without provider stderr. Use the recorded entry points for supervised work.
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

## Opt-in CLI bridge

`execution::bridge::CliBridge` accepts an absolute path to an explicitly trusted, single-process adapter and a per-call timeout of at most one hour. The supervisor installs and protects the adapter outside all worker directories. It must keep the executable, interpreter and selected profile configuration stable throughout the attempt. AIroom checks the executable fingerprint at construction and before each invocation. This check does not attest a remote backend. A configured chat CLI is usable only if a trusted adapter can enforce and report the protocol below.

The bridge launches the executable directly in a fresh temporary directory with a cleared environment. It passes the phase and trace ID as the only two arguments. Stdin receives one UTF-8 JSON line followed by EOF. Only generation receives approved input. The requested route contains public identifiers. Any credential lookup must occur inside the trusted adapter using the assigned profile. No secrets belong in the arguments, response, trace or profile name.

A synthetic probe request looks like this.

```json
{"version":1,"phase":"probe","trace":"example","requested":{"provider":"fixture","model":"v1","profile":"default"},"tools":[],"mcp":false}
```

A successful probe returns one JSON object on stdout and exits successfully.

```json
{"version":1,"phase":"probe","trace":"example","status":"ok","route":{"provider":"fixture","model":"v1","profile":"default"},"tools":[],"mcp":false,"simulated":false}
```

The generation phase uses `generate` in both messages. Its request adds an `input` string and its response adds a `text` string and a `usage` object using AIroom's TokenUsage fields. The input string and raw response each have a 1 MiB limit. Report the independently observed route on each invocation. If the provider cannot establish the backend, return a null route. Only a fully identified, approved probe allows generation.

For a typed provider failure, return the same version, phase and trace with a status of `authentication`, `model_unavailable`, `quota` or `transient`. A correlated failure can still be recognized after an early stdin close or nonzero exit. Success requires a complete request write and a successful exit. Never return provider diagnostics or raw model errors. The bridge discards stderr. It requests termination of its direct child on cancellation or timeout. The adapter must not detach descendants.

Run `cargo test --locked -p airoom-core --lib execution::bridge` on Unix for disposable subprocess tests. They exercise the bridge with synthetic responses and do not verify any vendor CLI or account.


## Attempt history

Use `execution::run_recorded` or `CliBridge::execute_recorded` for a goal. Both persist the pinned trace, public project name, policy version, requested operation and requested route before probing. An unbound assignment or a stale snapshot fails before any adapter call. SQLite transactions do not stay open during execution.

`WorkspaceDb::goal_attempts` lists one revision in start order. Missing completion means the supervisor must reconcile the attempt. It does not authorize retrying a provider call. Each trace accepts at most one completion. Historical results remain attached to their original revision. If a revision changes during the call, the journal retains the result and the recorded entry point withholds the stale response. The supervisor still needs to recheck eligibility before applying a proposed edit.

The journal records timestamps, probe count, typed failure and numeric usage. Matching routes refer to the requested public identifiers. Mismatches record which fields differed, without storing unexpected provider strings. No input, generated answer or process diagnostics enter the journal. Keep arbitrary profile values and credentials out of trusted policy identifiers. A transport success does not satisfy a goal criterion or grant delivery approval.

Run `cargo test --locked -p airoom-core --lib db::goals::attempts` to verify history isolation, redaction and recovery of pending pins.

# Delivery eligibility and recovery

`WorkspaceDb::preview_delivery` evaluates a local candidate against a trusted policy and a separate synthetic observation. This API has no transport. It does not publish, create a pull request, request a review, merge, deliver a message or authorize a worker.

The default is local only. Only the exact opt-in goal boundaries `github-pr` and `github-merge` enter the evaluator. Even in merge mode the proposed action needs its own policy grant and observed repository permission. The policy pins the repository, dedicated source branch under `goals/`, target, base, head, risk, version, reviewer, check names and merge method. None of these values should be taken from a model answer.

Use the current clean Git checkout and verification batch. A different local revision, stale technical or independent review, missing visual evidence, pending room acceptance or unresolved operation prevents progress. A proposal is a display value. Re-read current records and repository facts before any future action.

An existing reviewable pull request with no review request proposes formal review. A platform outage, wrong reviewer, stale review head, protected-branch rejection, missing required checks or a different integration SHA cannot propose a merge. An authorized queue entry is pending. A change request indicates a repair is needed and grants no additional rounds.

## Decisions during delivery

An unanswered question on the candidate’s own goal revision blocks a new delivery operation. This also applies to a release child with no project room. A question on a different goal leaves that child eligible. Changing the decision scope requires a fresh answer. Answering a question never grants repository permissions.

A candidate can remain locally verified while the host waits for a new decision. The host checks again after observing the provider, in the transaction that records the next action. If a question arrives after a write was claimed, use `reconcile_delivery` with its operation ID to recover the original receipt. Do not repeat the write. The next action must pass the current checks independently.

## Release target recovery

Each release request has its own ID and a unique repository, integrated commit and target branch. An unanswered request can only trigger a lookup of that ID. A retry also checks the original merge operation and pull request. A tracker receipt identifies the request and carries a positive issue number. It confirms the request only.

Reads compare the stored request with its database key, goal and revision. A mismatched row fails the full list and that individual lookup. Other targets remain independently accessible by ID. A host should surface the error and preserve the row for investigation. Do not resend the request. These consistency checks assume trusted storage and an authenticated tracker.

Run `cargo test --locked -p airoom-core --lib -- backport_tests` for offline histories, isolated leases and recovery across a host restart.

## Host adapter

`WorkspaceDb::advance_delivery` takes a trusted `GitHub` implementation. The shipped tests supply a local fake. No network client, Git credential, webhook listener or background delivery service is installed. The host must supply the active policy independently of the observation. Bind the provider to the exact repository and restrict publication to the verified commit. Do not reconstruct a patch from a model response or stage files from a working directory.

- `observe` checks the dedicated source branch and searches for an existing pull against the exact target. Return `Draft` for a pull that cannot accept formal review. Never treat a lookup error as absence. The platform must attest current review status, all required checks on the actual integration SHA and branch protection eligibility.
- The workspace records the authorized action before `execute`. The operation pins the goal, revision, batch, decision and check digests, route, policy version and, for merge, formal approval and integration evidence. Enforce the expected ref and repository permissions again at the point of the provider write. Authenticate responses before returning their operation ID and fingerprint. The fingerprint is a correlation key, not proof of origin.
- A success causes a new observation before the next action. A lost response leaves the operation pending. Later calls use `lookup` with that same identity. A missing receipt never permits another write. Use `reconcile_delivery` for a pending operation after a policy change. An accepted queue entry stays pending until a terminal platform receipt arrives.
- Reopen the goal's `delivery_history` to inspect recorded actions, pull URL, approval, method, destination and confirmed merge SHA. An integration receipt says nothing about deployment or release.

## Handling change requests

Return a criterion and a SHA-256 finding reference from `finding`. The host can open `delivery_feedback` after a restart. A terminal, pending or exhausted repair ledger requires escalation. The remaining budget is recorded without resetting the ledger. A new criterion uses the existing three-round default. For a reproduction request, pass a new check definition through `Scheduler::begin_feedback_verification`. The method checks that the candidate and unrelated definitions stayed fixed and invalidates the previous verification generation. Only fresh technical evidence through the ordinary check and critique workflow can start a repair.

Run `cargo test --locked -p airoom-core --lib -- goals::delivery candidate_cycle` for local policy, journal, receipt and repaired Git candidate cases. The offline adapter deliberately loses all four write responses, checks recovery through a second database connection and exercises the queue until confirmation.

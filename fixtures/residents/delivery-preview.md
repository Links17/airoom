# Delivery eligibility preview

`WorkspaceDb::preview_delivery` evaluates a local candidate against a trusted policy and a separate synthetic observation. This API has no transport. It does not publish, create a pull request, request a review, merge, deliver a message or authorize a worker.

The default is local only. Only the exact opt-in goal boundaries `github-pr` and `github-merge` enter the evaluator. Even in merge mode the proposed action needs its own policy grant and observed repository permission. The policy pins the repository, dedicated source branch under `goals/`, target, base, head, risk, version, reviewer, check names and merge method. None of these values should be taken from a model answer.

Use the current clean Git checkout and verification batch. A different local revision, stale technical or independent review, missing visual evidence, pending room acceptance or unresolved operation prevents progress. A proposal is a display value. Re-read current records and repository facts before any future action.

An existing reviewable pull request with no review request proposes formal review. A platform outage, wrong reviewer, stale review head, protected-branch rejection, missing required checks or a different integration SHA cannot propose a merge. An authorized queue entry is pending. A change request indicates a repair is needed and grants no additional rounds.

Run `cargo test --locked -p airoom-core --lib -- goals::delivery candidate_cycle` for offline policy cases and local room acceptance on a repaired Git candidate. Durable action receipts, platform lookup, feedback dispatch and confirmed integration are separate work. This preview cannot report a merge, release or deployment.

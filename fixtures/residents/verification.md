# Technical verification on a local Git host

Use this API from the trusted [scheduler](scheduler.md). The host chooses the workspace, the integration checkout, the preparation manifest, one required check per criterion, and a runner outside the candidate. The host must control changes to the integration checkout while taking or using a decision.

1. Call `Plan::freeze` with a clean, full Git checkout of a new descendant of the baseline. Each check names the implementation unit, criterion, risk, environment and verifier version. Supply the SHA-256 of the trusted definition bytes. The manifest must identify all preparation inputs. Keep secrets out of these identifiers.
2. Call `Scheduler::begin_verification` with the current goal and the last observed batch ID, or `None` on first use. Reload the batch via `WorkspaceDb::verification_batch` after interruption. A change to the provider, snapshot, head, tree, manifest or export identity invalidates all checks. A change to one check invalidates that check. Only settled passes with matching digests can carry forward.
3. For each outstanding check, submit a distinct `Role::Verify` unit with no outputs. Include `batch.reference(criterion)` and the snapshot ID in its refs. Reserve mount, storage, provider, verifier and any shared resource capacity. Use separate scheduler connections and Git leases for parallel checks.
4. Call `run_verification` with the reserved permit and the original definition. The checker receives a fresh disposable checkout and an invocation ID. Return artifacts through a separate trusted channel. Clean up generated files before returning. The host uses `Invocation::attest` with the observed invocation ID, execution mode, report bytes, independently expected digest and artifact reference. Each invocation identifies the batch, plan, criterion, ticket and exact lease. The existing strict report importer validates the artifact contents.
5. Keep the lease and capacity charged until the supervisor confirms cleanup. Call `release_checkout` and then `settle`. Only the passing record's digest can satisfy a dependency. Failed, unavailable, interrupted and superseded work needs explicit reconciliation and abort. A lost callback cannot be reissued under the same claim. Start a new batch after reconciliation.
6. Use `verification_status` for diagnostics and `verified_candidate` to check the current tree, current generation and settled evidence. For an export, call `Plan::exported` against the actual Git head. A tree mismatch blocks verification. Install the export plan and rerun the mandatory checks, even when the initial export kept the same SHA.

Offline evidence cannot cover live runtime or device requirements. An unavailable check needs a zero-test report with a reason and remains missing. A technical pass grants no model verdict, platform approval or delivery permission.

This is a trusted-host API. A Git worktree isolates ordinary working files but shares repository metadata. Run untrusted code only with separate process and filesystem confinement. A receipt identifies the invocation and checks byte integrity. The runner and its observations still need to be trusted. No LayerFS or remote provider is enabled by this path.

## Repeat locally

```sh
cargo test --locked --offline -p airoom-core --lib verification
```

The fixtures create temporary repositories and use local callbacks. They cover concurrent private build files, a behavioral counterexample, a changed definition, unavailable runtime or device evidence, clean checkout checks, report replay, cleanup, ledger reopening and synthetic Git export.

## Strict first-pass critique

Use this path only when the policy requires an independent model family. The technical status remains available separately.

1. Pin the accepted resident writer's candidate through the existing resident handoff. Call `WorkspaceDb::initial_assessment` with that trace, the current batch, the owner's recommendation, risks in criterion order, predicted failures and an evidence digest. The host records the initial assessment once.
2. From trusted policy configuration, supply a unique canonical family and backend for each exact provider, model and profile. Use the same project and policy version for implementation and critique. Never infer identities from a display name or a model's answer.
3. Reserve a text-only `Role::Verify` job with only `batch.critique_ref()` in its refs. Give `Scheduler::critique` the clean checkout and the host-approved SHA-256 of the UTF-8 Git diff from baseline to candidate. Use `git diff --no-ext-diff --no-textconv --no-color BASE HEAD --` with trailing CR and LF removed. The host must approve the criteria and diff for this route. The prompt includes the batch, candidate, criteria, diff and response instructions. It excludes the owner's assessment, the writer transcript and other review results.
4. Read `candidate_critique` for the initial assessment, reviewer request and verdict. Unknown or shared identities block before a probe. A route mismatch or malformed response blocks the recommendation. The database stores structured findings referring to diff lines and a digest of the answer. Each finding indexes a required criterion and maps to the responsible unit in the plan.
5. Only an all-pass recommendation can settle this review job as complete, using its exact response digest. Abort blocked or rejected work after supervision. An interrupted request holds the generation until the supervisor reconciles and aborts the ticket. Another batch cannot clear a rejection for the same writer. Reproduce the failure independently and use the original repair budget and a newly pinned candidate for a correction.

The API does not trigger a repair, approve a repository change, or publish anything. A recommendation does not satisfy a missing technical check. The test adapter uses synthetic identities and local observations only.

## Rejection, repair and re-review

Use `Scheduler::reconcile_candidate` after all of the batch's checks and the independent review have settled. A successful check or positive recommendation must have a finished ticket with the matching digest. A failure or rejection must have a supervised abort. Missing evidence, an unsettled ticket, an obsolete plan or an unverified reviewer prevents reconciliation. The host commits the technical checks, the repair ledger updates and the joint assessment in one transaction. A retry after a lost reply returns the same result.

| Observation | Action |
| --- | --- |
| Both pass | Allow local inspection after every required criterion passes. |
| Reviewer finds a problem but the check passes | Reproduce the finding. No failed evidence or repair budget is fabricated. |
| Independent check fails and budget remains | Identify the affected unit, finding, diff line, exact report digest and the existing repair sequence. |
| Attempts exhausted or evidence inconsistent | Escalate with the ledger history and the next intervention. |

For a repair, reserve one writer with the exact approved output path, mount and storage capacity and the single ref `batch.repair_ref(criterion)`. Call `dispatch_candidate_repair` with the original artifact and the current decision and conditions. The scheduler pins the implementer trace to a new lease. Ordinary worker approval, reviewed preview application, transfer of the reviewed bytes, and `pin_reviewed_repair` are still required. Only settle after the checkout is released. The successful settlement digest must match the recorded reviewed write. If allocation or launch fails, inspect the reservation and explicitly reconcile the checkout and charge.

Freeze the resulting commit and collect new evidence and a new blind assessment. Only a fresh independent check of the exact pending attempt consumes a round. A different budget supplied on replay cannot enlarge the existing ledger. Once strict critique starts, creating a new batch or using a legacy repair or review call cannot bypass it for that goal revision.

The local scenarios in `candidate_cycle` run a fake implementer and reviewer against disposable Git repositories. They check the correction, a disagreement without independent reproduction, and escalation after two failed corrections. The test harness acts as the trusted supervisor for patch transfer and cleanup. Production intake, automatic patch approval and platform review remain outside this API.

## Room-bound repairs

For a writer claimed in a project room, use `dispatch_room_repair`. The host supplies the authenticated source, its original acknowledgement, current binding, explicit retry grant and repair permission. Preflight runs before lease allocation. The workspace transaction rechecks the original message and owner when it links the successor ticket. The implementation receives the original approved request with the structured repair context. Only the actual input digest enters the supervision ledger.

The room retains both run IDs. Only the current verified writer may receive local signoff. Beginning a replacement verification generation invalidates that signoff, including when the Git SHA is unchanged. The room test exercises rejection, a reviewed one-file correction, fresh technical checks and model critique, local signoff and later invalidation.

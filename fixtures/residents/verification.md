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

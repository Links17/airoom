# Goal workspace provider

The goal supervisor uses `db::goals::worktrees::provider::WorkspaceProvider` with a trusted source repository and a separate, managed checkout pool. Ordinary room paths and their fallback behavior are unchanged. This storage provider does not sandbox a process, authenticate a model, execute a worker or authorize a delivery.

## Supervisor sequence

1. Open the workspace database with its normal migrations. Call `acquire_for` with the capabilities required by the attempt, a full commit ID, a stable output key and a unique owner. Git rejects the prepared snapshot capability. The output key never becomes a filesystem path.
2. Call `validate` immediately before writing and again before accepting the result. A returned path is valid only for that observation. Stop on any mismatch. Keep the assigned branch at the pinned commit. Collect changes as working files.
3. Stop the writer and call `checkpoint`. Preserve the source identity, patch and digest in the supervisor's artifact store before cleanup. A checkpoint object lives in memory. Crash recovery and durable artifact storage belong to the supervisor.
4. Ask the independent reviewer to review the exact patch and digest. Supply the independently recorded digest to `export`. An export re-reads the working files and requires the current lease and patch to match. The digest comparison alone does not prove who approved it.
5. To retry, use `restore` with an available output key. A new worktree is created in the same pool and the reconstructed patch is compared byte for byte. The changed lease requires a new review. Failed restores leave the unclaimed checkout for inspection.
6. Call `release` only after confirming process exit and artifact preservation. Untracked, ignored, staged or hidden changes prevent removal. Git refuses locked worktrees. No forced removal is attempted. Generated branch refs are retained. A process crash between filesystem removal and the database commit requires reconciliation before reuse.

## Patch boundary

The checkpoint captures the final working files, including binary files, deletions and non-ignored new files. A temporary index leaves both real indexes untouched. Staging choices and ignored local files do not travel with the patch. A gitlink cannot describe nested changes, so submodules and embedded repositories are unsupported. Treat an unsupported checkpoint as a blocked attempt.

## Local tests

From the repository root run the following command with Git and the Rust toolchain installed.

```sh
cargo test --locked -p airoom-core --lib db::goals:: -- --test-threads=2
```

The Git tests use disposable repositories and synthetic commits. The fake snapshot provider exercises admission and mount loss without a LayerFS installation.

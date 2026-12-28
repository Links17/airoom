# Goal workspace feasibility

Keep Git worktrees as the default. On macOS the synthetic Git fixture passed, including a shared Cargo target used sequentially. LayerFS was unavailable. Linux has no measurements in this report. Neither platform has the correctness or performance evidence required to enable a LayerFS provider.

## Reproduce the Git experiment

The [version 2 sample](git-worktree-macos-v2.json) used macOS on APFS, an Apple M1 Pro with 32 GiB, Python 3.14.6, Git 2.50.1, Node 24.0.1 and Rust/Cargo 1.89.0. Use those versions for comparison. The script uses a temporary repository with a Node asset check, a mobile resource probe and a dependency-free Rust executable. It runs Cargo offline with one build job, a private Cargo home, a committed lockfile and no inherited compiler wrappers.

```sh
python3 -B -m unittest discover -s scripts/tests -v
python3 -B scripts/bench_goal_worktrees.py --samples 3 --concurrency 1 > report.json
```

Check the exit code and the report's `ok` field. Compare only reports with matching fixture version, source SHA, lock digest, host, tool versions, cache policy, checks and concurrency. Each clean checkout gets a fresh target directory. Cache-aware samples reuse a target directory sequentially. Both modes start from the same deterministic Git commit. The [earlier sample](git-worktree-macos.json) used a different fixture and workload. Its times cannot serve as a baseline for version 2.

Both the initial and modified Rust binaries must print the expected value and the current checkout's compiled manifest directory. The asset check and mobile probe must produce their expected output. The recovery step preserves and replays dirty tracked and untracked files in the disposable checkout before returning to the checkpoint. The isolation probe also watches two separate roots while both write distinct payloads at the same relative path. It requires an event from each watcher, checks both final payloads and the unchanged base, and verifies removal.

## Interpret the sample

| Git mode | Warm cycles | Median | p95 |
| --- | ---: | ---: | ---: |
| Clean checkout | 3 | 5.154 s | 5.573 s |
| Shared Cargo target | 3 | 4.803 s | 5.034 s |

Cycles include setup, the first result, an incremental build, checkpoint, recovery and removal. Cold primes are recorded separately. The p95 is the maximum for three samples. The measured ranges overlap. The cache break-even estimate of one use is specific to this small, noisy Git sample. No LayerFS break-even estimate is available. Child RSS is a process-wide high-water mark. Per-worktree disk growth excludes the shared cache, which has its own field.

Before running, allow at least 80 MiB per workspace plus 256 MiB free disk and 128 MiB available memory per workspace. Unknown memory limits admission to one. On this macOS host only one workspace ran in the sweep. The 10, 25 and 50 entries are simulated admission decisions. A failed measured level stops subsequent levels. Any failed measured sample blocks a break-even estimate.

## Check two provider roots separately

```sh
python3 scripts/probe_goal_isolation.py "$LEFT" "$RIGHT"
```

Use distinct, non-nested temporary roots prepared by the provider. This separate probe writes different payloads under one random relative name, checks link targets and executable bits, and removes the files it created. Its results cover only those filesystem operations.

## Remaining measurements

Repeat on Linux and supported LayerFS hosts with the same inputs and checks. Include snapshot creation and refresh, interrupted mounts, path relocation, resource isolation and cleanup failures. The Git refresh metric measures a local clone only. Reject a comparison if a mandatory check or equivalent output is missing. Keep the provider disabled until the host and workload pass.

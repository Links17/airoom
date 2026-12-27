# Goal workspace feasibility

This experiment measures Git worktrees only. The decision for now is to keep Git as the default. The sample below does not establish a performance advantage for any other backend.

## Reproduce locally

Use Python 3.9 or later with Git, Node, Cargo and rustc on PATH. The benchmark creates a throwaway repository and runs a dependency-free Rust build, a Node asset check and a Python mobile resource check. It does not need an AIroom workspace, model account or device.

```sh
python3 -B -m unittest discover -s scripts/tests -v
CARGO_BUILD_JOBS=1 python3 scripts/bench_goal_worktrees.py --samples 3 --concurrency 1 > report.json
```

The [macOS sample](git-worktree-macos.json) records tool versions, filesystem, hardware, fixture SHA, cold primes and per-run timings. The two modes share the fixture revision within each run. Each clean checkout has a fresh target directory. Cache-aware samples reuse a target directory sequentially. The benchmark isolates Cargo home and disables inherited compiler wrappers. Its cache policy does not model a shared Kache installation.

On this APFS host the three warm samples had a median full cycle of 0.387 s for clean checkouts and 0.400 s for cache-aware checkouts. Neither this sample size nor this tiny fixture supports a general speed claim. The full cycle includes preparation, checking, an incremental change, checkpoint, recovery and removal. Cold primes do not enter the warm median. Peak child RSS is a process-wide high-water mark, not a sum across workers.

Only a single workspace was admitted for the concurrency sweep. Entries for 10, 25 and 50 are simulated admission decisions. Do not report them as completed builds. Keep the concurrency cap at one on hosts without measured available memory. The script skips larger levels if available memory or disk is insufficient and stops after a failed measured level.

## Check two disposable roots

```sh
python3 scripts/probe_goal_isolation.py "$LEFT" "$RIGHT"
```

Use distinct, non-nested temporary roots prepared by the provider. The probe writes different payloads under one random relative name, checks link targets and executable bits, and removes the files it created. Its result covers those filesystem operations only.

## Remaining measurements

Repeat on Linux and on a supported LayerFS host with the same fixture, tool versions, checks and cache policy. Include snapshot creation and refresh, watcher behavior, stale absolute paths in prepared artifacts, interrupted mounts, recovery of unsaved work, output equivalence and cleanup failures. Reject a sample when checks are missing or output differs. Compare preparation cost against the savings per valid run. If the prepared workspace is no faster, there is no measured break-even point. Do not enable a provider from the Git sample alone.

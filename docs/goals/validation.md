# Goals integration checks

This branch combines the project room, scheduler, verification, delivery and test adapter work in one checkout. The workspace progress view is read-only. The runner and provider APIs require an explicit host. Opening a project does not enable intake, scheduled delivery, deployments or device access.

## Follow one request

1. Start with the [resident fixtures](../../fixtures/residents/README.md). Bind missions to a project. Separate the original room message from its acknowledgement, the assigned writer, the receipt and the acceptance decision.
2. Reserve a scheduler ticket for each independent unit. Verify the [Git lease](git-provider.md) and the pinned baseline. A room message, poll or timeout cannot free a writer.
3. Use the [execution bridge](execution.md) with a trusted fixture. Record a local assessment, verify the actual Git candidate and obtain an independent review. When a counterexample requires a repair, keep the original evidence and the remaining budget.
4. Reopen the workspace and read Goal progress. The [mobile fixture](../../fixtures/mobile/README.md) demonstrates why passing static checks can coexist with missing runtime evidence. A delayed prompt from an earlier revision cannot decide the new one.
5. Keep delivery local unless the host has an explicit policy and adapter. The delivery fixtures drop provider replies. They must recover the original receipt without executing the operation twice. Each backport requires its own authorization and evidence.

## Run offline checks

Use a disposable checkout with local dependencies already available. The macOS validation used Node 24, Python 3 with PyYAML, Git 2.50.1, the repository Rust toolchain and Rust 1.98.0 for the desktop and server. The desktop checks require the UI build output.

```sh
(cd ui && node --test tests/*.test.mjs && npm run build --offline)
python3 -B -m unittest discover -s scripts/tests -v
python3 -B fixtures/mobile/test_fixture.py -v
cargo test --locked --offline -j3 -p airoom-core --lib --test goals --test bmad -- --test-threads=2
cargo +1.98.0 check --locked --offline -j3 -p airoom-server -p airoom --bins
cargo +1.98.0 test --locked --offline -j3 -p airoom-server --test ssh -- --test-threads=1
```

For browser fixtures, serve the UI with its local Vite dev server on loopback. Open `/tests/goalProgress.html` and `/tests/goalTransports.html?mode=web`. Repeat the transport test with `mode=desktop` and `mode=ssh`. The pages use synthetic state. Each should show `PASS`. The private-service Rust tests separately exercise real local service restarts.

## Chat and approval compatibility

On Unix, the Goals suite uses a temporary workspace and a local Python 3 script that emits synthetic streaming replies. Two ordinary rooms have active turns while the test reads goal progress and a pending decision. Replacing and cancelling one turn leaves the other trace running. The dialog fixture separately closes a pending read and delivers the old result after reopening. These are separate runtime and browser tests.

Only a saved, pending tool request can receive a decision. The first saved answer is final. A second answer returns an error. If the initial request cannot be saved, the CLI receives a denial and the room reports the error. If saving an answer fails, the pending request can still be answered. The fixture uses a fictitious tool and never runs it.

Run the focused tests with Python 3 on the path. The two protocol cases exercise successful responses using local scripts.

```sh
cargo test --locked --offline -p airoom-core --test goals -- room_isolation
cargo test --locked --offline -p airoom-core --test core_tests -- --exact --test-threads=1 \
  bidirectional_codex_app_server_streams_and_handles_choice_and_approval \
  bidirectional_agy_acp_and_claude_stream_json_protocols
```

## What the evidence covers

| Work | Exercised here | Remaining boundary |
| --- | --- | --- |
| A1–A4 | Chat and BMAD isolation, evidence revisions, mobile checks and the bilingual progress view | The signed extension test needs a separate catalog. The mobile fixture has no generated Flutter package configuration. |
| B1–B3 | Git leases, constrained text patches, independent checks and bounded repair | The CLI fixtures exercise a protocol. They do not establish compatibility with every model vendor. |
| C1–C2 | Startup recovery, replay, command receipts, lost replies and access changes | Only a trusted host can reconcile ambiguous actions. |
| D1–D2 | Shared capacity, resource locks, parallel verification, candidate invalidation and review | The 50-slot test exercises admission with simulated work. It does not establish hardware capacity. |
| E1–E2 | Deduplicated intake, synthetic deployment observations and exclusive device reservations | No live external intake, deployment, rollback or serial writes. Synthetic results cannot authorize delivery. |
| F1–F3 | [Git feasibility measurements](workspace-benchmark.md) on macOS | Linux and LayerFS measurements are missing. The LayerFS provider and snapshot explorer remain gated. |
| G1–G3 | Resident missions, wake policies, project room ownership and acceptance | Host integration is explicit. A timer policy does not install a background service. |
| H1–H3 | Triage fixtures, UX decision gates and integration inspection | Synthetic feedback, clocks and reports do not establish live monitoring. |
| I1–I2 | Conditional delivery, review receipts, three integration strategies and per-target verification | Only local repositories and fake adapters are used by these tests. Ambiguous histories require review. |

A passing local run is evidence for this checkout only. Keep the earlier failing logs when investigating a retry. Do not treat missing capabilities or ignored tests as passes.

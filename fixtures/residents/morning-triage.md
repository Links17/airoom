# Morning feedback triage

This is an opt-in host API for a local preview. It uses synthetic inputs. No service starts automatically and no ticket, notification or worker is sent by the preview.

## Prepare a brief

1. Bind a Triage resident with the RankedFeedback completion rule. Configure a team timezone resolver on the host. On each tick pass the **current** UTC offset to `Morning`, plus the configured lead of 1–600 minutes before 10:00 local time. The host supplies the clock. The library does not ship a timezone database.
2. Read only approved sources through [shadow intake](shadow-intake.md). Use a separate feed and cursor per scope. Pass verified suggestion IDs and access metadata to the brief. Include a typed status for each configured source, including failures. GitHub issues and Feishu messages have synthetic input shapes. Slack, Linear and public search can report availability but have no live connectors here.
3. Supply normalized digests of the affected version, symptom and independent evidence. The host must verify these inputs. Missing signatures stay separate. Conflicting goal, owner or operation links require review. An existing goal or candidate is surfaced for follow-up or verification. An unconfirmed tracker operation must be reconciled before a message can be claimed.
4. Call `morning_triage` in the local window on the execution host. One daily marker per binding, repository and audience survives restart and repeated local time. A missed day does not create a backlog. The marker records a scheduled preview, never delivery. Use `preview_triage` to rebuild a lost preview or rerun after source recovery without consuming another slot.

## Rank and review

The default rubric awards four points for widespread impact, three for reproducibility, two for urgency and one for no workaround. The default P0 threshold is ten, P1 is six. A P0 also requires confirmation and all four conditions. Lowering the threshold cannot promote a lone unverified report. Each suggestion retains its own inputs, score and missing evidence. A group with incomplete evidence stays in review even when another source is confirmed.

## Authorized actions

Select one current engineering binding, an acknowledgement deadline and an escalation target for the brief. A missing owner or missed deadline yields a local escalation recommendation. It never sends a message by itself.

- Only an explicit engineering handoff policy can claim an action. Review the fixed text from `approved_text`. The tracker version contains priority and verification instructions only. The channel version includes the internal incident ID, owner and deadline. Map channel targets to authorized internal destinations only.
- Approve each exact target and digest separately. Call `claim_triage_action` on the active host with the original preview. The transaction rebuilds the preview, rejects stale decisions and claims the original report operation. The first operation pins the report for that incident. Later partial results cannot switch the anchor silently.
- Use the recovery protocol in [shadow intake](shadow-intake.md) for lost responses. A provider receipt is distinct from the selected owner's reply. Record the latter with `acknowledge_triage` and the authenticated owner, operation and object. Late replies remain distinguishable from on-time replies. Only the initial ticket and owner message are modeled. There is no ticket editing or automatic escalation transport.
- A separately approved engineering assignment may reuse the goal with `prepare_report_wake`, `Scan::Report` and the [wake API](wakes.md). This path accepts fresh local first revisions without attempts or candidates. Check the current route and renew approval after a platform transfer. Never convert a triage preview or message text directly into a worker request.

Run `cargo test --locked -p airoom-core --lib triage` for clock, grouping, recovery, owner acknowledgement and the handoff to an isolated synthetic worker.

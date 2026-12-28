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

## Following owner replies

The tracker claim, channel claim and owner reply are separate operations. A new claim commits only with its exact incident-to-report mapping. A channel claim also needs its durable owner, deadline and escalation target. If a write is skipped, the transaction rolls back before a caller can send anything.

| Preview action | Host behavior |
| --- | --- |
| `ReconcileTicket` | Look up the original tracker operation before notifying the owner. |
| `ReconcileMessage` | Look up the original channel operation. Do not send another message. |
| `AwaitOwner` | The provider confirmed delivery. Wait for a separately authenticated reply from the assigned owner. |
| `Acknowledged` or `LateAcknowledgement` | Keep the recorded reply and classify it against the original deadline. |
| `Escalate` | Present the saved local escalation target. A missing owner triggers this immediately while a reply is outstanding. Otherwise it applies at the original deadline, including when delivery remains unconfirmed. |
| `Review` | Resolve inconsistent evidence or a changed recipient. A replacement cannot inherit the original reply. |

Use `Preview::next_handoff_ms()` to arm one timer for the earliest pending handoff in the supplied reports. Run `preview_triage` again on receipt, ownership change, source recovery or expiry. A new brief cannot postpone an issued deadline or redirect its escalation. The preview does not poll, send messages or start work. The host must authenticate the actual reply before calling `acknowledge_triage`. A delivery callback must only reconcile the provider operation.

Run `cargo test --locked -p airoom-core --lib triage` for clock, grouping, recovery, owner acknowledgement and the handoff to an isolated synthetic worker.

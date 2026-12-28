import type { Prompt } from './goalSync.ts';

export interface RoomSource {
  room: string;
  goal: string;
  source: string;
  revision: number;
}

export interface RoomRun {
  trace: string;
  event: string;
  ticket: string;
  owner: string;
  phase: 'Claimed' | 'Running' | 'ResultRecorded' | 'Delivered' | 'Rejected' | 'OutputAccepted' | 'Verified' | 'Accepted';
  active_writer: boolean;
  ack_overdue: boolean;
  owner_delivery_overdue: boolean;
  result_success: boolean | null;
  requested_model: string;
  model_confirmed: boolean;
  candidate: string | null;
  evidence: {
    criterion: number;
    candidate: string;
    outcome: 'Passed' | 'Failed' | 'NotRun';
    digest: string;
    artifact: string | null;
  }[];
  acceptance: string | null;
}

export interface RoomProgress extends RoomSource {
  owner: string | null;
  acknowledgement: string | null;
  owner_question: string | null;
  runs: RoomRun[];
  pending: Prompt[];
}

// Reconnecting can finish after a room switch or revision. The server
// projects the source message, never a writable dispatch or an approval.
export function matchRoomProgress(expected: RoomSource, value: RoomProgress): RoomProgress {
  if (value?.room !== expected.room || value.goal !== expected.goal ||
      value.source !== expected.source || value.revision !== expected.revision ||
      !Array.isArray(value.runs) || !Array.isArray(value.pending)) {
    throw new Error('Room progress does not match the request');
  }
  const events = new Set<string>();
  for (const run of value.runs) {
    if (!run.event || events.has(run.event) || !value.owner || run.owner !== value.owner ||
        !value.acknowledgement || !Array.isArray(run.evidence)) {
      throw new Error('Uncorrelated room attempt');
    }
    events.add(run.event);
    for (const check of run.evidence) {
      if (check.artifact !== null && (!/^[a-f0-9]{64}$/i.test(check.digest) ||
          check.artifact !== 'artifact://sha256/' + check.digest)) {
        throw new Error('Mismatched artifact reference');
      }
    }
    if (run.phase === 'Accepted') {
      if (value.pending.length) throw new Error('Room acceptance conflicts with a pending decision');
      if (!run.acceptance || !run.candidate || run.result_success !== true || !run.evidence.length ||
          run.evidence.some(e => e.candidate !== run.candidate || e.outcome !== 'Passed')) {
        throw new Error('Missing room acceptance evidence');
      }
    } else if (run.acceptance !== null) {
      throw new Error('Premature room acceptance');
    }
  }
  return value;
}

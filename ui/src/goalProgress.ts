// Wire format shared by the read-only HTTP and Tauri commands.
type CheckStatus = 'passed' | 'failed' | 'not_run' | 'missing' | 'stale' | 'missing_artifact' | 'unconfirmed';
type Action =
  | 'all_verified'
  | 'add_criteria'
  | 'run'
  | 'refresh'
  | 'fix'
  | 'supply_artifacts'
  | 'confirm_artifacts';

export interface GoalProgress {
  goal_id: string;
  title: string;
  revision: number;
  version: number;
  candidate_sha: string | null;
  candidate_confirmed: boolean;
  all_verified: boolean;
  last_artifact: 'verified' | 'missing' | 'unconfirmed' | null;
  last_artifact_ref: string | null;
  next_action: { kind: Action; criteria?: number[] };
  checks: {
    index: number;
    name: string;
    status: CheckStatus;
    evidence: {
      criterion: number;
      candidate_sha: string;
      environment: string;
      verifier_version: string;
      digest: string;
      artifact_ref: string;
      outcome: 'Passed' | 'Failed' | 'NotRun';
      reason?: string | null;
    } | null;
  }[];
}

export function progressSummary(goal: GoalProgress) {
  const passed = goal.checks.filter((c) => c.status === 'passed').length;
  const success =
    goal.all_verified &&
    goal.candidate_confirmed &&
    !!goal.candidate_sha &&
    passed > 0 &&
    passed === goal.checks.length &&
    goal.checks.every(
      (c) => c.evidence?.candidate_sha === goal.candidate_sha && c.evidence?.outcome === 'Passed',
    );
  const { kind, criteria = [] } = goal.next_action;
  return {
    passed,
    success,
    action: kind === 'all_verified' && !success ? ('refresh' as const) : kind,
    criteria: criteria.map((index) => '#' + (index + 1)).join(', '),
  };
}

import test from 'node:test';
import assert from 'node:assert/strict';
import { progressSummary } from '../src/goalProgress.ts';

const candidate = 'a'.repeat(40);
const passed = {
  index: 0, name: 'Static', status: 'passed',
  evidence: { candidate_sha: candidate, outcome: 'Passed' },
};
const goal = {
  candidate_sha: candidate, candidate_confirmed: true, all_verified: true,
  checks: [passed], next_action: { kind: 'all_verified' },
};

test('preserve static pass with runtime missing and show one-based check numbers', () => {
  const mobile = {
    ...goal, candidate_confirmed: false, all_verified: false,
    checks: [passed, { index: 1, name: 'Mobile', status: 'not_run' }],
    next_action: { kind: 'run', criteria: [1] },
  };
  assert.deepEqual(progressSummary(mobile), { passed: 1, success: false, action: 'run', criteria: '#2' });
});

test('success requires a confirmed candidate and complete matching evidence', () => {
  assert.equal(progressSummary(goal).success, true);
  for (const change of [
    { candidate_confirmed: false }, { all_verified: false }, { candidate_sha: null },
    { candidate_sha: 'b'.repeat(40) }, { checks: [] }, { checks: [{ ...passed, evidence: null }] },
    ...['failed', 'stale', 'missing', 'not_run', 'missing_artifact', 'unconfirmed']
      .map(status => ({ checks: [{ ...passed, status }] })),
  ]) {
    const result = progressSummary({ ...goal, ...change });
    assert.equal(result.success, false);
    assert.equal(result.action, 'refresh');
  }
});

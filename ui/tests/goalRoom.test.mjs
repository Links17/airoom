import test from 'node:test';
import assert from 'node:assert/strict';
import { matchRoomProgress } from '../src/goalRoom.ts';

const source = { goal: 'goal', revision: 2, room: 'team', source: 'message' };
const candidate = 'a'.repeat(40);
const digest = 'b'.repeat(64);
const evidence = [{ criterion: 0, candidate, digest, artifact: 'artifact://sha256/' + digest, outcome: 'Passed' }];
const base = { ...source, acknowledgement: 'ack', owner: 'engineering', pending: [], owner_question: null };
const run = {
  event: 'event', trace: 'trace', ticket: 'ticket', owner: base.owner, phase: 'ResultRecorded',
  ack_overdue: false, owner_delivery_overdue: true, active_writer: true, model_confirmed: true,
  requested_model: 'fixture', result_success: true, candidate: null, evidence: [], acceptance: null,
};
const accepted = { ...run, phase: 'Accepted', owner_delivery_overdue: false, candidate, evidence, acceptance: 'approval' };
const read = r => matchRoomProgress(source, { ...base, runs: [r] });

test('a recovered result has independent owner deadlines and no implicit acceptance', () => {
  const state = read(run);
  assert.equal(state.runs[0].owner_delivery_overdue, true);
  assert.equal(state.runs[0].acceptance, null);
  assert.deepEqual(state.pending, []);
  assert.throws(() => read({ ...run, acceptance: 'approval' }));
  assert.equal(read(accepted).runs[0].acceptance, 'approval');
});

test('a stale room, revision, source or duplicate event cannot replace current state', () => {
  for (const field of Object.keys(source)) {
    assert.throws(() => matchRoomProgress(source, { ...base, [field]: 'other', runs: [] }));
  }
  assert.throws(() => read({ ...run, owner: 'other' }));
  assert.throws(() => matchRoomProgress(source, { ...base, runs: [run, run] }));
});

test('acceptance must identify the tested candidate and the matching evidence', () => {
  for (const change of [{ candidate: 'other' }, { outcome: 'NotRun' }, { artifact: 'other' }]) {
    assert.throws(() => read({ ...accepted, evidence: [{ ...evidence[0], ...change }] }));
  }
  assert.throws(() => read({ ...accepted, evidence: [] }));
  assert.throws(() => read({ ...accepted, acceptance: null }));
});

test('the source acknowledgement is distinct from a missing worker acknowledgement', () => {
  const claimed = { ...run, phase: 'Claimed', ack_overdue: true, owner_delivery_overdue: false, result_success: null };
  assert.equal(read(claimed).runs[0].ack_overdue, true);
  assert.throws(() => matchRoomProgress(source, { ...base, acknowledgement: null, runs: [claimed] }));
  assert.throws(() => read({ ...accepted, result_success: 'unknown' }));
});

test('a later question requires a fresh signoff even when the commit is unchanged', () => {
  const pending = [{ id: 'new', criterion: 0, question: 'Which market?', expires_ms: null }];
  const withQuestion = attempt => matchRoomProgress(source, { ...base, runs: [attempt], pending });
  const verified = { ...accepted, phase: 'Verified', acceptance: null };
  assert.equal(withQuestion(verified).pending[0].id, 'new');
  assert.throws(() => withQuestion(accepted), /acceptance/i);
  assert.equal(read(verified).runs[0].acceptance, null);
  assert.equal(read({ ...accepted, acceptance: 'fresh' }).runs[0].acceptance, 'fresh');
});

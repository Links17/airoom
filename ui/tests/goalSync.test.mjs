import test from 'node:test';
import assert from 'node:assert/strict';
import { createGoalSync, listenGoals, wakeGoals } from '../src/goalSync.ts';

const cursor = seq => ({ stream: 's', seq });
const goal = id => ({ id, prompts: [{ id: 'ticket-' + id, question: 'Ship?', expires_ms: 150 }] });
const frame = (seq, reset, goals, extra = {}) => ({
  cursor: cursor(seq), reset, goals, can_control: true, authority: 'headless', now_ms: 100,
  events: reset ? [] : [{ seq }], ...extra,
});

test('reconnect retries the applied cursor, coalesces wakeups and never repeats prompts', async () => {
  const views = [], calls = [];
  let failures = 0;
  const pending = Promise.withResolvers();
  const replies = [
    pending.promise,
    frame(5, false, [goal('b')]),
    null,
    frame(7, true, [goal('a'), goal('b')]),
    frame(7, false, [], { events: [], authority: 'unconfirmed', now_ms: 150 }),
  ];
  const sync = createGoalSync(async after => {
    calls.push(after);
    const next = replies.shift();
    if (!next) throw new Error('offline');
    return next;
  }, v => views.push(v), () => failures++);
  const first = sync.refresh();
  await Promise.resolve();
  sync.refresh();
  sync.refresh();
  pending.resolve(frame(4, true, [goal('a')]));
  await first;
  assert.equal(calls.length, 2);
  await sync.refresh();
  await sync.refresh();
  await sync.refresh();
  assert.deepEqual(calls, [null, cursor(4), cursor(5), cursor(5), cursor(7)]);
  assert.equal(failures, 1);
  assert.deepEqual(views.flatMap(v => v.newPrompts.map(p => p.id)), ['ticket-a', 'ticket-b']);
  assert.equal(views.at(-1).authority, 'unconfirmed');
  assert.deepEqual(views.at(-1).goals.map(g => g.prompts), [[], []]);
});

test('a privilege change clears cached notes before another snapshot', async () => {
  const replies = [
    frame(1, true, [{ ...goal('a'), context: ['sensitive'] }]),
    frame(1, false, [], { can_control: false, events: [] }),
    frame(1, true, [{ id: 'a', context: null, prompts: [] }], { can_control: false }),
  ];
  const views = [], calls = [];
  const sync = createGoalSync(async c => { calls.push(c); return replies.shift(); }, v => views.push(v), assert.fail);
  await sync.refresh();
  await sync.refresh();
  assert.deepEqual(calls, [null, cursor(1), null]);
  assert.equal(JSON.stringify(views.slice(1)).includes('sensitive'), false);
  assert.equal(views.at(-1).can_control, false);
});

test('unexpected gaps require a fresh snapshot and closed views discard late replies', async () => {
  const calls = [], views = [];
  const late = Promise.withResolvers();
  const replies = [frame(1, true, []), frame(4, false, [goal('bad')]), late.promise];
  let errors = 0;
  const sync = createGoalSync(async c => { calls.push(c); return replies.shift(); }, v => views.push(v), () => errors++);
  await sync.refresh();
  await sync.refresh();
  const active = sync.refresh();
  await Promise.resolve();
  sync.stop();
  late.resolve(frame(4, true, [goal('closed')]));
  await active;
  assert.equal(errors, 1);
  assert.deepEqual(calls, [null, cursor(1), null]);
  assert.equal(views.length, 1);
});

test('SSE notifications are scoped and reconnect wakes each mounted workspace', () => {
  let count = 0;
  const stop = listenGoals('a', () => count++);
  wakeGoals('other');
  wakeGoals('a');
  wakeGoals();
  stop();
  wakeGoals('a');
  assert.equal(count, 2);
});

test('older and duplicate batches do not roll back applied state or silence host loss', async () => {
  const frames = [
    frame(5, true, [goal('a')]),
    frame(5, false, [goal('duplicate')]),
    frame(4, false, [goal('older')]),
    frame(5, false, [], { events: [], authority: 'unconfirmed' }),
  ];
  const views = [], calls = [];
  const sync = createGoalSync(async c => { calls.push(c); return frames.shift(); }, v => views.push(v), assert.fail);
  for (let i = 0; i < 4; i++) await sync.refresh();
  assert.deepEqual(calls, [null, cursor(5), cursor(5), cursor(5)]);
  assert.deepEqual(views.map(v => v.authority), ['headless', 'unconfirmed']);
  assert.deepEqual(views.at(-1).goals.map(g => g.id), ['a']);
});

test('a hung transport times out and a late reply cannot overwrite the next read', async () => {
  const first = Promise.withResolvers();
  const replies = [first.promise, frame(3, true, [goal('current')])];
  const views = [];
  let errors = 0;
  let signal;
  const sync = createGoalSync(async (_, abort) => {
    signal ??= abort;
    return replies.shift();
  }, v => views.push(v), () => errors++, 15);
  await sync.refresh();
  assert.equal(signal.aborted, true);
  await sync.refresh();
  first.resolve(frame(2, true, [goal('stale')]));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(errors, 1);
  assert.deepEqual(views.map(v => v.goals[0].id), ['current']);
});

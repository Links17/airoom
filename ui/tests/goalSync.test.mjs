import test from 'node:test';
import assert from 'node:assert/strict';
import { createGoalSync, listenGoals, wakeGoals } from '../src/goalSync.ts';

const cursor = seq => ({ stream: 's', seq });
const goal = (id, version = 1) => ({
  id, title: id, version, revision: 1, control: 'Running', control_version: 1, stage: null,
  spec: null, context: null, prompts: [{ id: 'ticket-' + id, criterion: 0, question: 'Ship?', expires_ms: 150 }],
});
const frame = (seq, reset, goals, extra = {}) => ({
  cursor: cursor(seq), reset, goals, can_control: true, authority: 'headless', now_ms: 100,
  events: reset ? [] : [{ seq, goal: goals[0]?.id, version: goals[0]?.version }], ...extra,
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
    frame(1, true, [{ ...goal('a'), context: null, prompts: [] }], { can_control: false }),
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

test('a missing, duplicated or stale changed goal forces a full read before advancing', async () => {
  for (const goals of [[], [goal('other')], [goal('a'), goal('a', 2)], [goal('a', 1)]]) {
    const calls = [], views = [];
    let errors = 0;
    const frames = [
      frame(1, true, [goal('a')]),
      frame(2, false, goals, { events: [{ seq: 2, goal: 'a', version: 2 }] }),
      frame(2, true, [goal('a', 2)]),
    ];
    const sync = createGoalSync(async c => { calls.push(c); return frames.shift(); }, v => views.push(v), () => errors++);
    for (let i = 0; i < 3; i++) await sync.refresh();
    assert.deepEqual(calls, [null, cursor(1), null]);
    assert.equal(errors, 1);
    assert.deepEqual(views.map(v => v.goals[0].version), [1, 2]);
    assert.equal(views[1].newPrompts.length, 0);
  }
});

test('a coalesced delta may contain multiple events for a single current snapshot', async () => {
  const frames = [
    frame(1, true, []),
    frame(3, false, [goal('b', 3)], { events: [
      { seq: 2, goal: 'b', version: 2 }, { seq: 3, goal: 'b', version: 3 },
    ] }),
  ];
  const views = [];
  const sync = createGoalSync(async () => frames.shift(), v => views.push(v), assert.fail);
  await sync.refresh();
  await sync.refresh();
  assert.deepEqual(views.at(-1).goals, [goal('b', 3)]);
  assert.equal(views.at(-1).newPrompts.length, 1);
});

test('publish failure does not consume the prompt or leak a partial batch', async () => {
  const views = [], calls = [];
  const frames = [
    frame(1, true, [goal('a')]), frame(2, false, [goal('b')]), frame(2, false, [goal('b')]),
  ];
  let fail = true, errors = 0;
  const sync = createGoalSync(async c => { calls.push(c); return frames.shift(); }, view => {
    if (fail && view.goals.length === 2) { fail = false; throw new Error('render failed'); }
    views.push(view);
  }, () => errors++);
  for (let i = 0; i < 3; i++) await sync.refresh();
  assert.equal(errors, 1);
  assert.deepEqual(calls, [null, cursor(1), cursor(1)]);
  assert.deepEqual(views.flatMap(v => v.newPrompts.map(p => p.id)), ['ticket-a', 'ticket-b']);
});

test('malformed frames cannot suppress a subsequent valid decision', async () => {
  for (const broken of [
    frame(1, true, [goal('a')], { cursor: cursor(NaN) }),
    frame(1, true, [{ ...goal('a'), prompts: [null] }]),
    frame(1, true, [goal('a')], { can_control: 'false' }),
    frame(1, true, [goal('a')], { authority: 'missing' }),
  ]) {
    const frames = [broken, frame(1, true, [goal('a')])];
    const views = [];
    let errors = 0;
    const sync = createGoalSync(async () => frames.shift(), v => views.push(v), () => errors++);
    await sync.refresh();
    await sync.refresh();
    assert.equal(errors, 1);
    assert.equal(views.length, 1);
    assert.equal(views[0].newPrompts.length, 1);
  }
});

test('loss of control schedules one full refresh even if the redaction view fails', async () => {
  const calls = [], views = [];
  const frames = [
    frame(1, true, [{ ...goal('a'), context: ['old notes'] }]),
    frame(1, false, [], { can_control: false, events: [] }),
    frame(1, true, [{ ...goal('a'), prompts: [] }], { can_control: false }),
  ];
  let errors = 0;
  const sync = createGoalSync(async c => { calls.push(c); return frames.shift(); }, view => {
    if (!view.can_control && !view.goals.length) throw new Error('failed redaction render');
    views.push(view);
  }, () => errors++);
  await sync.refresh();
  await sync.refresh();
  assert.equal(errors, 1);
  assert.deepEqual(calls, [null, cursor(1), null]);
  assert.equal(views.at(-1).can_control, false);
  assert.equal(views.at(-1).goals[0].context, null);
});

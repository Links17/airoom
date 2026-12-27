import assert from 'node:assert/strict';
import test from 'node:test';
import { BmadSync, withBmadBadges } from '../src/bmadNotifications.ts';

const ev = (ws, status, version) => ({
  workspace_id: ws, room_id: 'room', task_id: 'task', version, status,
});

test('pending manual decisions stay independent for the same room and task', async () => {
  const sync = new BmadSync();
  let finish;
  const flight = sync.restore(() => new Promise((resolve) => {
    finish = () => resolve([ev('a', 'acceptance', 4), ev('b', 'confirm', 4)]);
  }));
  assert.equal(sync.record(ev('a', 'dropped', 5)), false);
  finish();
  const rooms = await flight;
  assert.equal(rooms.a.room.status, 'dropped');
  assert.equal(rooms.b.room.status, 'confirm');
  assert.equal(rooms.a.room.room_id, rooms.b.room.room_id);
  assert.equal(rooms.a.room.task_id, rooms.b.room.task_id);
  assert.deepEqual(withBmadBadges({}, rooms), { b: { room: 1 } });
  assert.equal(sync.record(ev('b', 'changes', 1)), false);
  assert.equal(sync.rooms.a.room.status, 'dropped');
  assert.equal(sync.rooms.b.room.status, 'confirm');
  assert.deepEqual(withBmadBadges({}, sync.rooms), { b: { room: 1 } });
});

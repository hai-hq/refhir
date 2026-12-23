import assert from 'node:assert/strict';
import { test } from 'node:test';
import { learn } from '../src/rules.ts';

test('records are matched by a known id first, and then in order', () => {
  // This database gives the two known tasks in the other order, and one new appointment.
  const swap = new Map([['t1', 'A'], ['t2', 'B']]);
  learn(swap, ['Task/t1@3', 'Task/t2@4', 'Appointment/x@9'], ['Appointment/N@70', 'Task/B@61', 'Task/A@60']);
  assert.equal(swap.get('Task/t1@3'), 'Task/A@60');
  assert.equal(swap.get('Task/t2@4'), 'Task/B@61');
  assert.equal(swap.get('Appointment/x@9'), 'Appointment/N@70');
  assert.equal(swap.get('x'), 'N');
});

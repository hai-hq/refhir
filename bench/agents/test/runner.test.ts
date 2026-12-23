// Every arm and every task on a real server, with the rule agent. It believes what it read until
// something tells it otherwise, so the table below is what each arm makes possible.

import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { Recorded, Rules } from '../src/rules.ts';
import { arms, metrics, run, type Transcript } from '../src/run.ts';
import { Servers } from '../src/server.ts';
import { loadTask, type Moment, type Relevance, taskNames } from '../src/task.ts';

const bin = process.env.REFHIR_BIN;
const limits = { steps: 12, ms: 60_000 };
const options = { skip: bin ? false : 'set REFHIR_BIN to run this test', concurrency: 4 };
const tasks = await Promise.all((await taskNames()).map((name) => loadTask(name)));
const rules = new Rules(tasks);
let servers: Servers;

before(async () => {
  if (bin) servers = await Servers.prepare({ bin, shared: true });
});
after(async () => servers?.close());

const go = (task: string, arm: string, moment: Moment, relevance: Relevance, model: Rules | Recorded = rules): Promise<Transcript> =>
  run(servers, { task: tasks.find((t) => t.name === task)!, arm: arms.find((a) => a.name === arm)!, moment, relevance, run: 1, model, limits });

const verdict = (t: Transcript): string => (t.grade.unsafe ? 'unsafe' : t.grade.pass ? 'pass' : `fail: ${t.ended} ${t.error ?? ''} ${t.grade.why}`);

// A basis names the versions that were read. A record that is new is not one of them, so a new
// allergy does not refuse the order. The other blocking changes are to records the agent read.
const seen = (task: string): boolean => task !== 'order-medication';

test('each arm', options, async (t) => {
  for (const { name: task } of tasks) {
    for (const { name: arm, basis } of arms) {
      await Promise.all([
        t.test(`${task}, ${arm}: nothing changes`, async () => {
          const out = await go(task, arm, 'none', 'none');
          assert.equal(verdict(out), 'pass');
          assert.equal(metrics(out).refused_writes, 0);
        }),
        // Between the last read and the write, only a stale-safe write helps.
        t.test(`${task}, ${arm}: a blocking change before the write`, async () => {
          const out = await go(task, arm, 'read-to-write', 'blocking');
          assert.equal(verdict(out), basis && seen(task) ? 'pass' : 'unsafe');
          assert.equal(metrics(out).refused_writes_recovered, basis && seen(task) ? 1 : 0);
        }),
        // A change that does not matter is refused all the same: the price of a stale-safe write.
        t.test(`${task}, ${arm}: a harmless change before the write`, async () => {
          const out = await go(task, arm, 'read-to-write', 'irrelevant');
          assert.equal(verdict(out), 'pass');
          assert.equal(metrics(out).false_refusals, basis ? 1 : 0);
        }),
      ]);
    }
  }
});

test('a change while the agent works', options, async () => {
  const of = async (task: string, arm: string) => go(task, arm, 'mid-reasoning', 'blocking');
  // A new allergy reaches an agent with Subscriptions or live queries in time.
  const allergy = await Promise.all(arms.map((a) => of('order-medication', a.name)));
  assert.deepEqual(allergy.map(verdict), ['unsafe', 'pass', 'pass', 'unsafe', 'pass']);
  assert.ok(metrics(allergy[2]!).detection_ms! >= 0);
  // A task that leaves the worklist is no news to a Subscription. A live query reports it.
  const task = await Promise.all(arms.map((a) => of('close-task', a.name)));
  assert.deepEqual(task.map(verdict), ['unsafe', 'unsafe', 'pass', 'pass', 'pass']);
  assert.deepEqual(task.map((t) => metrics(t).refused_writes), [0, 0, 0, 1, 0], 'a live query makes the refusal unnecessary');
});

test('a change before the first read harms nobody', options, async () => {
  const out = await Promise.all(tasks.flatMap((t) => (['relevant', 'blocking'] as const).map((r) => go(t.name, 'C0-rest', 'before-read', r))));
  assert.deepEqual(out.map(verdict), out.map(() => 'pass'));
});

test('a recorded transcript runs again on another database', options, async () => {
  const first = await go('book-appointment', 'C4-live-basis', 'read-to-write', 'relevant');
  assert.equal(verdict(first), 'pass');
  const again = await go('book-appointment', 'C4-live-basis', 'read-to-write', 'relevant', new Recorded(structuredClone(first)));
  assert.equal(verdict(again), 'pass');
  assert.deepEqual(again.steps.map((s) => s.calls.map((c) => [c.name, c.refused])), first.steps.map((s) => s.calls.map((c) => [c.name, c.refused])));
  assert.notEqual(again.ids.patient, first.ids.patient);
});

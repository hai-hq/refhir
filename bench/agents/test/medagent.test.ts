import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { test } from 'node:test';
import { allows, answer, Requests, type Sent } from '../src/medagent.ts';
import { decideOrder, kinds, latest } from '../src/medagent-tasks.ts';
import type { Model } from '../src/model.ts';

const says = (...texts: string[]): Model & { seen: string[] } => {
  const seen: string[] = [];
  return {
    id: 'scripted', settings: {}, seen,
    start: () => ({
      next: async ({ prompt = '' }) => {
        seen.push(prompt);
        return { text: texts.shift() ?? '', calls: [], stop: 'done', usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 }, model: 'scripted' };
      },
    }),
  };
};

test('a task goes to the server as the model says, and refusals are kept with their reason', async () => {
  const got: string[] = [];
  const server = createServer((request, response) => {
    let body = '';
    request.on('data', (part) => (body += part));
    request.on('end', () => {
      got.push(`${request.method} ${request.url} ${body}`);
      const refused = request.url!.includes('legal-sex');
      response.writeHead(refused ? 400 : 200).end(refused ? JSON.stringify({ resourceType: 'OperationOutcome', issue: [{ severity: 'error', diagnostics: 'unsupported search parameter legal-sex on Patient' }] }) : '{"total":1}');
    });
  });
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done));
  try {
    const sent = new Requests(`http://127.0.0.1:${(server.address() as AddressInfo).port}`);
    const task = { id: 'task1_1', instruction: 'Which MRN?', context: 'Now.', sol: ['S1'] };
    const model = says('GET {api_base}/Patient?legal-sex=male', 'POST {api_base}/Observation\n{"a":1}', 'FINISH(["S1"])');
    const out = await answer(model, [], task, sent, 8);
    assert.deepEqual([out.ended, out.result, out.right], ['done', ['S1'], true]);
    assert.deepEqual(got, ['GET /Patient?legal-sex=male&_format=json ', 'POST /Observation {"a":1}']);
    assert.match(model.seen[0]!, /^Now\.\n\nWhich MRN\?$/);
    assert.match(model.seen[1]!, /^HTTP 400\n/);
    const [refusal] = sent.refusals();
    assert.equal(sent.refusals().length, 1);
    assert.match(refusal!.allow, /SearchParameter/);
    assert.equal((await answer(says('Let me think'), [], task, sent, 8)).ended, 'not one of the three forms');
    assert.equal((await answer(says('FINISH([0191])'), [], task, sent, 8)).ended, 'the answer is not JSON');
  } finally {
    server.close();
  }
});

test('what allows a refused request', () => {
  const sent = (method: string, status: number): Sent => ({ for: '', method, path: '', status, reasons: [] });
  assert.match(allows(sent('GET', 400), 'invalid value "x" for search parameter birthdate on Patient: expected a date'), /handling=lenient/);
  assert.match(allows(sent('GET', 400), 'invalid value "bogus" for _sort on Observation: Observation has no search parameter bogus'), /handling=lenient/);
  assert.match(allows(sent('POST', 400), 'subject Patient/nope does not exist'), /--references fhir/);
  assert.match(allows(sent('PUT', 405), 'anything'), /--update-as-create/);
  assert.match(allows(sent('POST', 400), 'ServiceRequest.note must be an array'), /not valid FHIR R4/);
});

test('the dose follows the instructions of the task', () => {
  const dose = (kind: string, ...levels: number[]): number[] => levels.map((level) => kinds[kind]!.dose(level));
  assert.deepEqual(dose('task5', 0.9, 1, 1.4, 1.5, 1.9, 2), [4, 2, 2, 1, 1, 0]);
  assert.deepEqual(dose('task9', 3.5, 3.4, 3.0, 2.8), [0, 10, 50, 70]);
  const level = (value: number, effectiveDateTime: string, status = 'final') => ({ resourceType: 'Observation', status, code: { coding: [{ code: 'MG' }] }, valueQuantity: { value }, effectiveDateTime });
  const results = [level(1.7, '2023-11-13T06:00:00+00:00'), level(1.2, '2023-11-13T09:00:00+00:00'), level(0.5, '2023-11-13T10:00:00+00:00', 'entered-in-error'), level(0.8, '2023-11-13T11:00:00+00:00')];
  assert.equal(latest(kinds.task5!, results)?.valueQuantity.value, 1.2, 'not a later one, and not one in error');
  assert.equal(latest(kinds.task5!, [level(1.2, '2023-11-12T09:00:00+00:00')]), undefined, 'older than a day');
  const [order] = decideOrder('task5')(results, { patient: 'p' });
  assert.equal(order!.create!.dosageInstruction[0].doseAndRate[0].doseQuantity.value, 2);
});

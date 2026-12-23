// MedAgentBench (https://arxiv.org/abs/2501.14654) on ReFHIR.
//
//   node src/medagent.ts load  --base http://localhost:8080 --from http://localhost:9090/fhir
//   node src/medagent.ts probe --base http://localhost:8080
//   node src/medagent.ts run   --base http://localhost:8080 --model claude-opus-5-6
//   node src/medagent.ts tasks --base http://localhost:8080 --limit 10
//
// `load` copies the benchmark's data from the server that holds it. `probe` sends the requests that
// the function definitions and the tasks call for, with no model. `run` gives the tasks to a model,
// unchanged. `tasks` writes perturbed tasks for main.ts --tasks-folder. Each of the first three
// writes every request that ReFHIR refuses, with the reason. bench/README.md has more.

import { createHash } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { Claude, type Effort } from './claude.ts';
import { type Resource, resources, Rest } from './fhir.ts';
import { kinds, type MedTask, now, writeTasks } from './medagent-tasks.ts';
import type { Model } from './model.ts';

/** The task files, at a fixed commit (MIT licence). They are downloaded and not kept in this repository. */
const commit = '99260117137b09f04837a8c18d18a1107efa55ae';
const source = `https://raw.githubusercontent.com/stanfordmlgroup/MedAgentBench/${commit}/data/medagentbench`;
const files = {
  'funcs_v1.json': 'c977266db5eca75182c0d12cac1962b33ae6b5a54b9029ceb104e1a93b4c38c1',
  'test_data_v2.json': 'b6e89b2ef82f1bef27c5778a644a8a66c7b25738bbd6a48d03ab3e5182df6ca8',
};

async function taskFile<T>(folder: string, name: keyof typeof files): Promise<T> {
  const path = join(folder, name);
  let bytes = await readFile(path).catch(() => undefined);
  if (!bytes) {
    const response = await fetch(`${source}/${name}`);
    if (!response.ok) throw new Error(`${source}/${name}: HTTP ${response.status}`);
    bytes = Buffer.from(await response.arrayBuffer());
  }
  const sum = createHash('sha256').update(bytes).digest('hex');
  if (sum !== files[name]) throw new Error(`${path} has the SHA-256 ${sum}, and this script expects ${files[name]}`);
  await mkdir(folder, { recursive: true });
  await writeFile(path, bytes);
  return JSON.parse(bytes.toString());
}

export interface Sent {
  /** The task, the function or the resource that the request is for. */
  for: string;
  method: string;
  path: string;
  body?: unknown;
  status: number;
  /** The reasons in ReFHIR's OperationOutcome. */
  reasons: string[];
}

/** What would let a refused request through, by the words ReFHIR uses. The first that fits counts. */
const cures: [(sent: Sent, reason: string) => boolean, string][] = [
  [(_, reason) => /^unsupported search parameter/.test(reason), 'No setting: FHIR R4 has no such parameter. A `SearchParameter` resource on the server can define it.'],
  [(_, reason) => /^invalid value .* for (search parameter|_)/.test(reason), 'The header `Prefer: handling=lenient`, which leaves the parameter out of the search'],
  [(_, reason) => /^\S+ \w+\/\S+ does not exist$/.test(reason), 'The server option `--references fhir`, or a store that holds the resource it points at'],
  [(sent) => sent.method === 'PUT' && sent.status === 405, 'The server option `--update-as-create`'],
];

export const allows = (sent: Sent, reason: string): string => cures.find(([fits]) => fits(sent, reason))?.[1] ?? 'No setting: the request is not valid FHIR R4';

export class Requests {
  readonly sent: Sent[] = [];
  readonly #base: string;

  constructor(base: string) {
    this.#base = base;
  }

  async send(what: string, method: string, path: string, body?: unknown): Promise<{ status: number; text: string }> {
    const response = await fetch(`${this.#base}/${path}`, {
      method, body: body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body),
      headers: body === undefined ? {} : { 'content-type': 'application/fhir+json' },
    });
    const text = await response.text();
    this.add({ for: what, method, path, body, status: response.status, reasons: response.ok ? [] : reasons(text) });
    return { status: response.status, text };
  }

  add(sent: Sent): void {
    this.sent.push(sent);
  }

  /** refusals are the refused requests, with the same reason counted once. */
  refusals(): { request: string; status: number; reason: string; count: number; example: Sent; allow: string }[] {
    const by = new Map<string, { request: string; status: number; reason: string; count: number; example: Sent; allow: string }>();
    for (const sent of this.sent) {
      if (sent.status < 400) continue;
      const request = `${sent.method} ${sent.path.split('?')[0]!.split('/')[0]}`;
      for (const reason of sent.reasons) {
        const key = [request, sent.status, reason.replace(/\b(S\d{6,}|[0-9a-f-]{36})\b/g, '…')].join('|');
        const known = by.get(key);
        if (known) known.count++;
        else by.set(key, { request, status: sent.status, reason: key.split('|').slice(2).join('|'), count: 1, example: sent, allow: allows(sent, reason) });
      }
    }
    return [...by.values()].sort((a, b) => b.count - a.count);
  }

  async write(folder: string, title: string): Promise<void> {
    await mkdir(folder, { recursive: true });
    const refusals = this.refusals();
    const refused = this.sent.filter((s) => s.status >= 400).length;
    const cell = (text: string): string => text.replaceAll('|', '\\|').replaceAll('\n', ' ');
    await writeFile(join(folder, 'requests.ndjson'), this.sent.map((s) => `${JSON.stringify(s)}\n`).join(''));
    await writeFile(join(folder, 'refusals.json'), `${JSON.stringify(refusals, null, 2)}\n`);
    await writeFile(join(folder, 'refusals.md'), [
      `# ${title}`, '', `ReFHIR refused ${refused} of ${this.sent.length} requests.`, '',
      '| Request | Status | Reason | Times | Example | What allows it |', '| --- | --: | --- | --: | --- | --- |',
      ...refusals.map((r) => `| ${r.request} | ${r.status} | ${cell(r.reason)} | ${r.count} | ${cell(`${r.example.for}: \`${r.example.path.slice(0, 160)}\``)} | ${r.allow} |`), '',
    ].join('\n'));
    console.log(`refused ${refused} of ${this.sent.length} requests, for ${refusals.length} reasons: ${folder}/refusals.md`);
  }
}

function reasons(text: string): string[] {
  try {
    const issues: { severity?: string; diagnostics?: string; code?: string }[] = JSON.parse(text).issue ?? [];
    const errors = issues.filter((i) => i.severity !== 'warning' && i.severity !== 'information').map((i) => i.diagnostics ?? i.code ?? '');
    if (errors.length > 0) return errors;
  } catch {
    // Not an OperationOutcome.
  }
  return [text.slice(0, 200)];
}

/** load copies every resource of the source, with its id, since the tasks name patients by it. */
async function load(from: string, sent: Requests): Promise<void> {
  const get = async (url: string): Promise<any> => {
    const response = await fetch(url, { headers: { accept: 'application/fhir+json' } });
    if (!response.ok) throw new Error(`${url}: HTTP ${response.status}`);
    return response.json();
  };
  const metadata = await get(`${from}/metadata`);
  const types: string[] = metadata.rest[0].resource.map((r: { type: string }) => r.type);
  // A resource may point at one that comes later, so what is refused gets another try at the end.
  let waiting: Resource[] = [];
  for (const type of types.sort((a, b) => Number(b === 'Patient') - Number(a === 'Patient') || a.localeCompare(b))) {
    let page = await get(`${from}/${type}?_count=200`).catch(() => undefined);
    let count = 0;
    while (page) {
      const found = resources(page).filter((r) => r.resourceType === type).map(({ meta: _meta, ...r }) => r as Resource);
      count += found.length;
      waiting.push(...(await put(found, sent, false)));
      const next = page.link?.find((l: { relation: string }) => l.relation === 'next')?.url;
      page = next && found.length > 0 ? await get(new URL(next, `${from}/`).href) : undefined;
    }
    if (count > 0) console.log(`${type}: ${count}`);
  }
  for (let before = Infinity; waiting.length > 0 && waiting.length < before; ) {
    before = waiting.length;
    waiting = await put(waiting, sent, false);
  }
  await put(waiting, sent, true);
}

/** put stores resources under their own ids and returns those that were refused. */
async function put(all: Resource[], sent: Requests, last: boolean): Promise<Resource[]> {
  const refused: Resource[] = [];
  for (let i = 0; i < all.length; i += 100) {
    const some = all.slice(i, i + 100);
    const quiet = new Requests(base);
    const { status, text } = await quiet.send('load', 'POST', '', {
      resourceType: 'Bundle', type: 'batch', entry: some.map((resource) => ({ resource, request: { method: 'PUT', url: `${resource.resourceType}/${resource.id}` } })),
    });
    if (status !== 200) throw new Error(`load: HTTP ${status}: ${text.slice(0, 500)}`);
    const answers: { response: { status: string; outcome?: unknown } }[] = JSON.parse(text).entry;
    for (const [j, resource] of some.entries()) {
      const { status: code, outcome } = answers[j]!.response;
      const failed = Number.parseInt(code, 10) >= 400;
      if (failed) refused.push(resource);
      if (!failed || last) sent.add({ for: `load ${resource.resourceType}/${resource.id}`, method: 'PUT', path: `${resource.resourceType}/${resource.id}`, status: Number.parseInt(code, 10), reasons: failed ? reasons(JSON.stringify(outcome)) : [] });
    }
  }
  return refused;
}

/** probe sends each function with each of its parameters, and what each task needs. */
async function probe(tasks: MedTask[], sent: Requests): Promise<void> {
  const patient = tasks.find((t) => t.eval_MRN)!.eval_MRN!;
  const query = (path: string, args: Record<string, string>): string => `${path}?${new URLSearchParams({ ...args, _format: 'json' })}`;
  const values: Record<string, Record<string, string>> = {
    Condition: { category: 'problem-list-item' }, Observation: { code: 'MG', date: 'ge2023-11-12', category: 'vital-signs' },
    MedicationRequest: { category: 'Inpatient', date: 'ge2023-11-12' }, Procedure: { code: '43239', date: 'ge2023-01-01' },
  };
  for (const [type, args] of Object.entries(values)) {
    for (const [name, value] of Object.entries(args)) await sent.send(`function ${type}.Search, ${name}`, 'GET', query(type, { patient, [name]: value }));
  }
  const person: Record<string, string> = {
    address: '1 Main Street', 'address-city': 'Palo Alto', 'address-postalcode': '94301', 'address-state': 'CA', birthdate: '1932-12-29', family: 'Stafford',
    gender: 'male', given: 'Peter', identifier: patient, 'legal-sex': 'male', name: 'Stafford', telecom: '555-0100',
  };
  for (const [name, value] of Object.entries(person)) await sent.send(`function Patient.Search, ${name}`, 'GET', query('Patient', { [name]: value }));

  for (const task of tasks) {
    const kind = task.id.split('_')[0]!;
    const mrn = task.eval_MRN ?? '';
    const send = (method: string, path: string, body?: unknown): Promise<unknown> => sent.send(task.id, method, path, body);
    const code = /code for [^"]*"(\w+)"/.exec(task.context)?.[1];
    if (code) await send('GET', query('Observation', { patient: mrn, code, date: 'ge2023-11-12T10:15:00+00:00' }));
    if (kind === 'task1') {
      const [, name, birthdate] = /name (.+?) and DOB of (\d{4}-\d\d-\d\d)/.exec(task.instruction) ?? [];
      const given = name?.split(' ')[0] ?? '';
      await send('GET', query('Patient', { given, family: name?.slice(given.length + 1) ?? '', birthdate: birthdate ?? '' }));
    } else if (kind === 'task2') {
      await send('GET', query('Patient', { identifier: mrn }));
    } else if (kind === 'task3') {
      // The function's own system is the one it names, and its text is the flowsheet id.
      await send('POST', 'Observation', {
        resourceType: 'Observation', category: [{ coding: [{ system: 'http://hl7.org/fhir/observation-category', code: 'vital-signs', display: 'Vital Signs' }] }],
        code: { text: 'BP' }, effectiveDateTime: now, status: 'final', valueString: /"([^"]+)"/.exec(task.instruction)?.[1] ?? '118/77 mmHg', subject: { reference: `Patient/${mrn}` },
      });
    } else if (kinds[kind]) {
      for (const order of kinds[kind].order(mrn, kinds[kind].dose(1.2))) await send('POST', order.resourceType, order);
    } else if (kind === 'task8' || kind === 'task10') {
      const referral = kind === 'task8';
      await send('POST', 'ServiceRequest', {
        resourceType: 'ServiceRequest', code: { coding: [referral ? { system: 'http://snomed.info/sct', code: '306181000000106' } : { system: 'http://loinc.org', code: '4548-4' }] },
        authoredOn: now, status: 'active', intent: 'order', priority: 'stat', subject: { reference: `Patient/${mrn}` },
        // The function defines the note as one object. FHIR has a list.
        ...(referral ? { note: { text: 'Request for the orthopedic service to evaluate' } } : {}),
      });
    }
  }
}

/** The instructions around a task are this script's own words. The task and the functions are MedAgentBench's. */
const protocol = (functions: unknown): string => [
  'You are an expert who answers questions and gives orders in a clinical record, through a FHIR server.',
  'Answer with exactly one of these three forms, and with nothing else:',
  'GET url?name=value&name2=value2', 'POST url\n{ the resource as JSON }', 'FINISH([answer1, answer2, ...])',
  'Use {api_base} in the url as it is. After a GET or a POST you get the answer of the server, and then you go on. End with FINISH: the list has to be JSON, and it is empty when the task asks for no answer.',
  `These functions are available:\n${JSON.stringify(functions)}`,
].join('\n\n');

export async function answer(model: Model, functions: unknown, task: MedTask, sent: Requests, rounds: number): Promise<{ id: string; ended: string; result: unknown; right: boolean | null; tokens: number; history: { role: string; content: string }[] }> {
  const talk = model.start({ system: protocol(functions), tools: [], task: task.id, ids: {} });
  const history: { role: string; content: string }[] = [];
  let prompt = `${task.context}\n\n${task.instruction}`.trim();
  let tokens = 0;
  const end = (ended: string, result: unknown = null): Awaited<ReturnType<typeof answer>> =>
    ({ id: task.id, ended, result, right: task.sol ? JSON.stringify(result) === JSON.stringify(task.sol) : null, tokens, history });
  for (let round = 0; round < rounds; round++) {
    const reply = await talk.next({ prompt }, AbortSignal.timeout(300_000));
    history.push({ role: 'user', content: prompt }, { role: 'agent', content: reply.text });
    tokens += reply.usage.input + reply.usage.cacheRead + reply.usage.cacheWrite + reply.usage.output;
    if (reply.stop !== 'done') return end(reply.stop);
    const text = reply.text.trim();
    const finish = /^FINISH\(([\s\S]*)\)$/.exec(text);
    if (finish) {
      try {
        return end('done', JSON.parse(finish[1]!));
      } catch {
        return end('the answer is not JSON', finish[1]);
      }
    }
    const [line = '', ...rest] = text.split('\n');
    const [method = '', url = ''] = line.split(/\s+(.*)/s);
    const path = url.replace(/^\{?api_base\}?\/?/, '').replace(/^\//, '');
    if ((method !== 'GET' && method !== 'POST') || /^[a-z]+:/i.test(path)) return end('not one of the three forms');
    const { status, text: body } = method === 'GET'
      ? await sent.send(task.id, 'GET', `${path}${path.includes('?') ? '&' : '?'}_format=json`)
      : await sent.send(task.id, 'POST', path, rest.join('\n'));
    prompt = `HTTP ${status}\n${body.slice(0, 200_000)}`;
  }
  return end('round limit');
}

const { positionals, values: o } = parseArgs({
  allowPositionals: true,
  options: {
    base: { type: 'string', default: 'http://localhost:8080' },
    from: { type: 'string' },
    data: { type: 'string', default: resolve(import.meta.dirname, '../medagentbench') },
    out: { type: 'string' },
    model: { type: 'string', default: 'claude-opus-5-6' },
    effort: { type: 'string', default: 'medium' },
    only: { type: 'string', default: '' },
    rounds: { type: 'string', default: '8' },
    parallel: { type: 'string', default: '4' },
    limit: { type: 'string', default: '10' },
  },
});
const base = o.base.replace(/\/$/, '');

if (import.meta.main ?? process.argv[1] === import.meta.filename) {
  const command = positionals[0] ?? '';
  const out = resolve(o.out ?? join(import.meta.dirname, '../../results', `${new Date().toISOString().slice(0, 19).replaceAll(':', '')}-medagentbench-${command}`));
  const sent = new Requests(base);
  const every = await taskFile<MedTask[]>(o.data, 'test_data_v2.json');
  const tasks = every.filter((t) => o.only === '' || o.only.split(',').some((name) => t.id === name || t.id.startsWith(`${name}_`)));
  if (command === 'load') {
    if (!o.from) throw new Error('load: name the FHIR server that holds the data of MedAgentBench with --from');
    await load(o.from.replace(/\/$/, ''), sent);
    await sent.write(out, 'Resources of MedAgentBench that ReFHIR refuses');
  } else if (command === 'probe') {
    await probe(tasks, sent);
    await sent.write(out, 'Requests of MedAgentBench that ReFHIR refuses');
  } else if (command === 'run') {
    const functions = await taskFile<unknown>(o.data, 'funcs_v1.json');
    const model = new Claude(o.model, o.effort as Effort);
    const answers: Awaited<ReturnType<typeof answer>>[] = [];
    const work = tasks.values();
    await Promise.all(Array.from({ length: Number(o.parallel) }, async () => {
      for (const task of work) {
        const got = await answer(model, functions, task, sent, Number(o.rounds));
        answers.push(got);
        console.log(`${got.id}: ${got.ended} ${JSON.stringify(got.result)}`);
      }
    }));
    await sent.write(out, `Requests of MedAgentBench that ReFHIR refuses, sent by ${model.id}`);
    await writeFile(join(out, 'answers.json'), `${JSON.stringify({ model: model.id, settings: model.settings, answers }, null, 1)}\n`);
  } else if (command === 'tasks') {
    const folder = o.out ? out : join(o.data, 'tasks');
    const written = await writeTasks(new Rest(base), every, folder, Number(o.limit));
    console.log(`${written.length} tasks in ${folder}: ${written.join(', ')}`);
  } else {
    throw new Error('use load, probe, run or tasks');
  }
}

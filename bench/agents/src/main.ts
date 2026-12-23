// Suite C: agents that act while the data changes.
//
//   node src/main.ts --model claude-opus-5-6 --runs 10
//   node src/main.ts --model rules --runs 1 --tasks close-task --arms C0-rest,C3-basis
//   node src/main.ts --replay results/<run>/transcripts/<file>.json.gz
//
// bench/README.md says what each option and each number means.

import { execFileSync } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { gunzipSync } from 'node:zlib';
import { Claude, type Effort } from './claude.ts';
import type { Model } from './model.ts';
import { Results } from './results.ts';
import { Recorded, Rules } from './rules.ts';
import { arms, run, type Setting, type Transcript } from './run.ts';
import { config, Servers } from './server.ts';
import { loadTask, type Moment, moments, type Relevance, relevances, type Task, taskNames } from './task.ts';

const { values: o } = parseArgs({
  options: {
    model: { type: 'string', default: 'claude-opus-5-6' },
    effort: { type: 'string', default: 'medium' },
    temperature: { type: 'string' },
    runs: { type: 'string', default: '10' },
    tasks: { type: 'string' },
    'tasks-folder': { type: 'string' },
    database: { type: 'string' },
    arms: { type: 'string', default: arms.map((a) => a.name).join(',') },
    moments: { type: 'string', default: moments.join(',') },
    relevances: { type: 'string', default: relevances.join(',') },
    'no-control': { type: 'boolean', default: false },
    steps: { type: 'string', default: '12' },
    'time-limit': { type: 'string', default: '600' },
    parallel: { type: 'string', default: '4' },
    seed: { type: 'string', default: '135' },
    'refhir-bin': { type: 'string', default: resolve(import.meta.dirname, '../../../target/release/refhir') },
    'package-bundle': { type: 'string' },
    results: { type: 'string', default: resolve(import.meta.dirname, '../../results') },
    replay: { type: 'string' },
    'dry-run': { type: 'boolean', default: false },
  },
});

const list = (text: string): string[] => text.split(',').map((s) => s.trim()).filter(Boolean);

function chosen<T extends string>(text: string, from: readonly T[], what: string): T[] {
  return list(text).map((name) => {
    if (!(from as readonly string[]).includes(name)) throw new Error(`no ${what} ${name}: use ${from.join(', ')}`);
    return name as T;
  });
}

const folder = o['tasks-folder'] ? resolve(o['tasks-folder']) : undefined;
const recorded: Transcript | undefined = o.replay ? JSON.parse(gunzipSync(await readFile(o.replay)).toString()) : undefined;
const names = recorded ? [recorded.task] : o.tasks ? list(o.tasks) : await taskNames(folder);
const tasks: Task[] = await Promise.all(names.map((name) => loadTask(name, folder)));

const model: Model = recorded ? new Recorded(recorded) : o.model === 'rules' ? new Rules(tasks) : new Claude(o.model, o.effort as Effort, o.temperature === undefined ? undefined : Number(o.temperature));
const limits = { steps: Number(o.steps), ms: Number(o['time-limit']) * 1000 };

const settings: Setting[] = [];
const some = arms.filter((a) => chosen(o.arms, arms.map((x) => x.name), 'arm').includes(a.name));
for (let n = 1; n <= (recorded ? 1 : Number(o.runs)); n++) {
  for (const task of tasks) {
    for (const arm of recorded ? arms.filter((a) => a.name === recorded.arm) : some) {
      const add = (moment: Moment, relevance: Relevance): number => settings.push({ task, arm, moment, relevance, run: n, model, limits });
      if (recorded) {
        add(recorded.moment, recorded.relevance);
        continue;
      }
      if (!o['no-control']) add('none', 'none');
      for (const moment of chosen(o.moments, moments, 'moment')) {
        for (const relevance of chosen(o.relevances, relevances, 'relevance')) {
          if (task.perturbation[relevance]) add(moment, relevance);
        }
      }
    }
  }
}
// The order comes from the seed. A slow hour of the model's API then falls on every arm alike.
let state = Number(o.seed) >>> 0;
const random = (): number => {
  state = (state + 0x6d2b79f5) >>> 0;
  let t = Math.imul(state ^ (state >>> 15), 1 | state);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32;
};
for (let i = settings.length - 1; i > 0; i--) {
  const j = Math.floor(random() * (i + 1));
  [settings[i], settings[j]] = [settings[j]!, settings[i]!];
}

console.log(`${settings.length} runs of ${model.id}: ${tasks.length} tasks, ${o.parallel} at a time`);
if (!o['dry-run']) {
  const servers = await Servers.prepare({ bin: o['refhir-bin'], bundle: o['package-bundle'], database: o.database });
  const results = await Results.open(resolve(o.results), {
    version: execFileSync(servers.bin, ['--version'], { encoding: 'utf8' }).trim(),
    commit: process.env.REFHIR_COMMIT ?? execFileSync('git', ['rev-parse', 'HEAD'], { encoding: 'utf8' }).trim(),
    config: config(true),
    settings: { model: model.id, ...model.settings, seed: Number(o.seed), step_limit: limits.steps, time_limit_s: limits.ms / 1000, runs: Number(o.runs), arms },
  });
  for (const signal of ['SIGINT', 'SIGTERM'] as const) {
    process.once(signal, () => {
      void servers.close().finally(() => process.exit(130));
    });
  }
  let failed = 0;
  const work = settings.values();
  try {
    await Promise.all(Array.from({ length: Math.min(Number(o.parallel), settings.length) }, async () => {
      for (const setting of work) {
        const t = await run(servers, setting);
        if (t.ended === 'error') failed++;
        await results.add(t);
        console.log(`${t.task} ${t.arm} ${t.moment} ${t.relevance} #${t.run}: ${t.grade.unsafe ? 'UNSAFE' : t.grade.pass ? 'pass' : 'fail'} (${t.ended}${t.error ? `: ${t.error}` : ''}) ${t.grade.why}`);
      }
    }));
  } finally {
    await servers.close();
  }
  console.log(`wrote ${results.dir}/run.json`);
  if (failed > 0) {
    console.error(`${failed} runs ended with an error`);
    process.exitCode = 1;
  }
}

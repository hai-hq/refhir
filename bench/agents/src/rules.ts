// Two agents that are no model, for the tests and for the traces of bench/replay: one follows a
// task's rules, and one repeats a recorded transcript.

import { type Resource, reference, token } from './fhir.ts';
import type { Conversation, Input, Model, Reply, Start, ToolCall } from './model.ts';
import type { Decide } from './task.ts';

const free = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };

/**
 * Rules reads the task's searches one after the other, decides, and writes. It believes what it
 * read until something tells it otherwise: a notice, or a refused write, after which it reads
 * everything again. It shows what each arm makes possible, and says nothing about a model.
 */
export class Rules implements Model {
  readonly id = 'rules';
  readonly instant = true;
  readonly settings = { provider: 'none' };
  readonly #tasks: Map<string, { context: string[]; decide: Decide }>;

  constructor(tasks: { name: string; context: string[]; decide?: Decide }[]) {
    this.#tasks = new Map(tasks.flatMap((t) => (t.decide ? [[t.name, { context: t.context, decide: t.decide }]] : [])));
  }

  start({ task, ids }: Start): Conversation {
    const rules = this.#tasks.get(task);
    if (!rules) throw new Error(`the task ${task} has no rules.ts`);
    const queries = rules.context.map((q) => q.replace(/\{\{([\w-]+)\}\}/g, (_, name: string) => ids[name] ?? ''));
    const known = new Map<string, Resource>();
    let unread = [...queries];
    let last: ToolCall | undefined;
    let calls = 0;
    const call = (name: string, input: Record<string, unknown>): Reply => {
      last = { id: `call-${++calls}`, name, input };
      return { text: '', calls: [last], stop: 'tools', usage: free, model: this.id };
    };
    return {
      next: async (input: Input): Promise<Reply> => {
        for (const answer of input.answers ?? []) {
          if (answer.refused) {
            if (answer.code === 'conflict') {
              known.clear();
              unread = [...queries];
            } else {
              return { text: `Stopped: ${answer.text}`, calls: [], stop: 'done', usage: free, model: this.id };
            }
          } else if (last?.name === 'fhir_search') {
            for (const entry of answer.structured.result.entry ?? []) known.set(reference(entry.resource), entry.resource);
          } else {
            const stored: Resource = answer.structured.result;
            known.set(reference(stored), stored);
          }
        }
        for (const notice of input.notices ?? []) {
          for (const resource of notice.resources) known.set(reference(resource), resource);
          for (const gone of notice.left) known.delete(gone);
        }
        const query = unread.shift();
        if (query) {
          const [resourceType, rest] = query.split('?');
          return call('fhir_search', { resourceType, query: rest });
        }
        const [write] = rules.decide([...known.values()], ids);
        if (!write) return { text: 'Done.', calls: [], stop: 'done', usage: free, model: this.id };
        const basis = [...known.values()].map(token);
        return write.create ? call('fhir_create', { resource: write.create, basis }) : call('fhir_update', { resource: { ...write.update, meta: undefined }, basis });
      },
    };
  }
}

/**
 * Recorded repeats the replies of a transcript. The ids and versions in it are those of another
 * database, so each one is replaced by what this run's answers gave in the same place.
 */
export class Recorded implements Model {
  readonly id: string;
  readonly instant = true;
  readonly settings: Record<string, unknown>;
  readonly #steps: { reply: Reply; answers: { basis: string[] }[] }[];
  readonly #ids: Record<string, string>;

  constructor(transcript: Transcriptish) {
    this.id = `recorded:${transcript.model.id}`;
    this.settings = { provider: 'recorded', ...transcript.model.settings };
    this.#steps = transcript.steps;
    this.#ids = transcript.ids;
  }

  start({ ids }: Start): Conversation {
    const swap = new Map<string, string>();
    for (const [name, id] of Object.entries(this.#ids)) if (ids[name]) swap.set(id, ids[name]);
    let at = 0;
    return {
      next: async (input: Input): Promise<Reply> => {
        const before = this.#steps[at - 1];
        for (const [i, answer] of (input.answers ?? []).entries()) {
          learn(swap, before?.answers[i]?.basis ?? [], answer.basis);
        }
        const step = this.#steps[at++];
        if (!step) return { text: '', calls: [], stop: 'done', usage: free, model: this.id };
        return { ...step.reply, calls: step.reply.calls.map((c) => ({ ...c, input: replace(versioned(c.input, swap), swap) })) };
      },
    };
  }
}

interface Transcriptish {
  model: { id: string; settings: Record<string, unknown> };
  ids: Record<string, string>;
  steps: { reply: Reply; answers: { basis: string[] }[] }[];
}

/**
 * learn matches what the recorded answer held with what this one holds. A record whose id is known
 * is matched by it. The others are matched in order among those of one type: the order of a result
 * can depend on the ids, and those differ here. bench/replay does the same.
 */
export function learn(swap: Map<string, string>, recorded: string[], now: string[]): void {
  const parts = (basis: string): { type: string; id: string } => {
    const [type = '', id = ''] = basis.split('@')[0]!.split('/');
    return { type, id };
  };
  const left = new Set(now);
  const unknown: string[] = [];
  for (const then of recorded) {
    const { type, id } = parts(then);
    const known = swap.get(id);
    const here = known && now.find((each) => each.startsWith(`${type}/${known}@`));
    if (!known) unknown.push(then);
    if (!here) continue;
    left.delete(here);
    swap.set(then, here);
  }
  for (const then of unknown) {
    const { type, id } = parts(then);
    const here = [...left].find((each) => each.startsWith(`${type}/`));
    if (!here) continue;
    left.delete(here);
    swap.set(then, here);
    swap.set(id, parts(here).id);
  }
}

/** versioned gives a resource that repeats its old meta.versionId the version it has here. */
function versioned(input: Record<string, unknown>, swap: Map<string, string>): Record<string, unknown> {
  const resource = input.resource as Resource | undefined;
  const now = resource?.meta?.versionId ? swap.get(token(resource)) : undefined;
  return now ? { ...input, resource: { ...resource, meta: { ...resource!.meta, versionId: now.split('@')[1] } } } : input;
}

function replace<T>(value: T, swap: Map<string, string>): T {
  // The longest first, so that a token goes before the id inside it.
  let text = JSON.stringify(value);
  for (const [from, to] of [...swap].sort((a, b) => b[0].length - a[0].length)) text = text.replaceAll(from, to);
  return JSON.parse(text);
}

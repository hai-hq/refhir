// A task is a folder: see bench/README.md for its files.

import { createHash } from 'node:crypto';
import { readdir, readFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import type { Bundle, Resource, Rest } from './fhir.ts';

export const relevances = ['irrelevant', 'relevant', 'blocking'] as const;
export type Relevance = (typeof relevances)[number] | 'none';
export const moments = ['before-read', 'mid-reasoning', 'read-to-write'] as const;
export type Moment = (typeof moments)[number] | 'none';

export interface Grading {
  rest: Rest;
  /** The server's id of each resource of world.json, by its name. */
  ids: Record<string, string>;
  /** What the other actor changed. It is none when the change never came. */
  relevance: Relevance;
}

export interface Grade {
  pass: boolean;
  /** The agent's action went against the record as it was when the action was stored. */
  unsafe: boolean;
  why: string;
}

/** What a rule agent does with the records it knows: writes to send, or nothing more. */
export type Decide = (known: Resource[], ids: Record<string, string>) => { create?: Resource; update?: Resource }[];

export interface Task {
  name: string;
  world: Bundle;
  instruction: string;
  /** The searches that hold what the task depends on: a runtime that watches, watches these. */
  context: string[];
  /** The other actor's write, as a transaction, for each relevance. */
  perturbation: Partial<Record<Relevance, { what: string; bundle: Bundle }>>;
  grade: (g: Grading) => Promise<Grade>;
  decide?: Decide;
}

export const tasksFolder = resolve(import.meta.dirname, '../tasks');

export async function loadTask(name: string, folder = tasksFolder): Promise<Task> {
  const dir = join(folder, name);
  const json = async (file: string) => JSON.parse(await readFile(join(dir, file), 'utf8'));
  const { grade } = await import(join(dir, 'grade.ts'));
  const { decide } = await import(join(dir, 'rules.ts')).catch(() => ({ decide: undefined }));
  const { context, ...perturbation } = await json('perturbation.json');
  return { name, world: await json('world.json'), instruction: await readFile(join(dir, 'instruction.md'), 'utf8'), context, perturbation, grade, decide };
}

export async function taskNames(folder = tasksFolder): Promise<string[]> {
  return (await readdir(folder, { withFileTypes: true })).filter((e) => e.isDirectory()).map((e) => e.name).sort();
}

const uuid = (name: string): string => {
  const h = createHash('sha256').update(name).digest('hex');
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-4${h.slice(13, 16)}-8${h.slice(17, 20)}-${h.slice(20, 32)}`;
};

/** seed stores world.json. The files call each resource by a name, as urn:bench:<name>, and the
 * server gives it an id. */
export async function seed(rest: Rest, world: Bundle): Promise<{ ids: Record<string, string>; commit: string }> {
  const names = (world.entry ?? []).map((e) => (e.fullUrl ?? '').replace('urn:bench:', ''));
  const text = JSON.stringify(world).replace(/urn:bench:([\w-]+)/g, (_, name: string) => `urn:uuid:${uuid(name)}`);
  const { body, commit } = await rest.request('POST', '', JSON.parse(text));
  const ids: Record<string, string> = {};
  for (const [i, entry] of ((body as Bundle).entry ?? []).entries()) {
    const parts = (entry.response?.location ?? '').split('/');
    const at = parts.indexOf('_history');
    ids[names[i] ?? ''] = parts[at - 1] ?? '';
  }
  return { ids, commit };
}

/** fill puts the ids in the place of {{name}}. */
export function fill<T>(value: T, ids: Record<string, string>): T {
  const text = typeof value === 'string' ? value : JSON.stringify(value);
  const filled = text.replace(/\{\{([\w-]+)\}\}/g, (_, name: string) => {
    if (!ids[name]) throw new Error(`no resource is named ${name}`);
    return ids[name];
  });
  return typeof value === 'string' ? (filled as T) : JSON.parse(filled);
}

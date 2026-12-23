// What the runtime learns while the agent works: nothing, R4 Subscription notifications, or live
// queries. It becomes a notice that the model reads before its next step.

import { type Client, dial } from '@haihq/refhir';
import WebSocket from 'ws';
import { type Bundle, type Resource, reference, resources, Rest, token } from './fhir.ts';
import type { Notice } from './model.ts';

export interface Watcher {
  /** take gives the changes since the last call. */
  take(): Notice[];
  /** changed resolves at the next change, or when `ms` have passed. */
  changed(ms: number): Promise<void>;
  /** The queries it holds open, for the trace that bench/replay plays back. */
  readonly live: string[];
  close(): Promise<void>;
}

class Inbox {
  protected waiting: Notice[] = [];
  #wake: (() => void)[] = [];

  protected put(notice: Notice): void {
    this.waiting.push(notice);
    for (const wake of this.#wake.splice(0)) wake();
  }

  take(): Notice[] {
    return this.waiting.splice(0);
  }

  async changed(ms: number): Promise<void> {
    if (this.waiting.length > 0) return;
    await new Promise<void>((done) => {
      const timer = setTimeout(done, ms);
      this.#wake.push(() => {
        clearTimeout(timer);
        done();
      });
    });
  }
}

export class Nothing extends Inbox implements Watcher {
  readonly live: string[] = [];
  override async changed(): Promise<void> {}
  async close(): Promise<void> {}
}

const show = (r: Resource): string => `${token(r)}\n${JSON.stringify(r)}`;

/** Subscriptions gives the model each notified resource. A Subscription has no news of a record
 * that is deleted or that no longer matches, so neither does the model. */
export class Subscriptions extends Inbox implements Watcher {
  readonly live: string[] = [];
  #sockets: WebSocket[] = [];
  #ids: string[] = [];
  #rest: Rest;

  private constructor(rest: Rest) {
    super();
    this.#rest = rest;
  }

  static async open(base: string, queries: string[]): Promise<Subscriptions> {
    const rest = new Rest(base);
    const self = new Subscriptions(rest);
    for (const query of queries) {
      const { body } = await rest.request('POST', 'Subscription', {
        resourceType: 'Subscription', status: 'requested', reason: 'The context of a task', criteria: query, channel: { type: 'websocket' },
      });
      self.#ids.push(body.id);
      const socket = new WebSocket(`${base.replace(/^http/, 'ws')}/Subscription/${body.id}/$websocket`);
      await new Promise<void>((done, fail) => {
        socket.once('open', () => done());
        socket.once('error', fail);
      });
      socket.on('message', (data) => {
        const resource: Resource = JSON.parse(String(data));
        self.put({ text: `[Notification] A record that matches ${query} was created or updated:\n${show(resource)}`, resources: [resource], left: [] });
      });
      self.#sockets.push(socket);
    }
    return self;
  }

  async close(): Promise<void> {
    for (const socket of this.#sockets) socket.terminate();
    for (const id of this.#ids) await this.#rest.request('DELETE', `Subscription/${id}`);
  }
}

/** LiveQueries gives the model what changed in the result of each query. */
export class LiveQueries extends Inbox implements Watcher {
  readonly live: string[];
  #client: Client | undefined;
  #closed = false;

  private constructor(queries: string[]) {
    super();
    this.live = queries;
  }

  static async open(base: string, queries: string[]): Promise<LiveQueries> {
    const self = new LiveQueries(queries);
    self.#client = await dial(base);
    for (const query of queries) {
      const { type, args } = parse(query);
      const watch = await self.#client.search(type, args);
      let before = resources(watch.latest() as unknown as Bundle);
      void (async () => {
        while (!self.#closed) {
          const after = resources((await watch.next()) as unknown as Bundle);
          const notice = difference(query, before, after);
          before = after;
          if (notice) self.put(notice);
        }
      })().catch((error) => {
        if (!self.#closed) self.put({ text: `[Live query] ${query} stopped: ${error}`, resources: [], left: [] });
      });
    }
    return self;
  }

  async close(): Promise<void> {
    this.#closed = true;
    await this.#client?.close();
  }
}

export function parse(query: string): { type: string; args: Record<string, string> } {
  const [type = '', rest = ''] = query.split('?');
  return { type, args: Object.fromEntries(new URLSearchParams(rest)) };
}

/** difference is null when both results hold the same versions. */
export function difference(query: string, before: Resource[], after: Resource[]): Notice | null {
  const had = new Set(before.map(token));
  const has = new Set(after.map(reference));
  const changed = after.filter((r) => !had.has(token(r)));
  const left = before.map(reference).filter((r) => !has.has(r));
  if (changed.length === 0 && left.length === 0) return null;
  const lines = [`[Live query] The result of ${query} changed.`];
  if (left.length > 0) lines.push(`No longer in the result: ${left.join(', ')}`);
  if (changed.length > 0) lines.push('New or changed:', ...changed.map(show));
  return { text: lines.join('\n'), resources: changed, left };
}

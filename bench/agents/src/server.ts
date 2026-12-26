// Starts one ReFHIR for each run, on its own copy of a prepared SQLite database, so that no run
// sees what another one wrote.

import { type ChildProcess, spawn } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, open, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const fixture = resolve(import.meta.dirname, '../../../crates/fhir/fixtures/r4');

export const writeTypes = ['Appointment', 'Communication', 'Composition', 'MedicationRequest', 'Observation', 'ServiceRequest', 'Slot', 'Task'];

export function config(requireBasis: boolean): string {
  return [
    '[features]', 'subscription_private_endpoints = true', '',
    '[mcp]', 'writes = true', `write_types = ${JSON.stringify(writeTypes)}`, 'approval = false', `require_basis = ${requireBasis}`, '',
  ].join('\n');
}

export interface Server {
  base: string;
  stop(): Promise<void>;
}

async function freePort(): Promise<number> {
  return new Promise((done, fail) => {
    const probe = createServer();
    probe.once('error', fail);
    probe.listen(0, '127.0.0.1', () => {
      const address = probe.address();
      probe.close(() => done(typeof address === 'object' && address ? address.port : 0));
    });
  });
}

/** Servers makes servers from one prepared database. */
export class Servers {
  readonly bin: string;
  readonly dir: string;
  readonly #template: string;
  readonly #env: Record<string, string>;
  readonly #args: string[];
  readonly #bundle: boolean;
  readonly #running = new Set<ChildProcess>();
  readonly #shared: Map<boolean, Promise<Server>> | undefined;

  private constructor(bin: string, dir: string, template: string, bundle: string | undefined, shared: boolean) {
    this.#shared = shared ? new Map() : undefined;
    this.bin = bin;
    this.dir = dir;
    this.#template = template;
    this.#bundle = bundle !== undefined;
    // ReFHIR has no flag for the bundle: it reads REFHIR_PACKAGE_BUNDLE.
    this.#args = bundle ? [] : ['--package', fixture];
    this.#env = bundle ? { REFHIR_PACKAGE_BUNDLE: resolve(bundle) } : { REFHIR_SKIP_DEFAULT_PACKAGES: '1' };
  }

  /**
   * prepare installs the FHIR packages once. `database` is a prepared database to start from.
   * With `shared`, runs share a server for each setting. That is for the tests, whose agent
   * searches only for the records of its own task: a model may look further.
   */
  static async prepare(options: { bin: string; bundle?: string; database?: string; shared?: boolean }): Promise<Servers> {
    const dir = await mkdtemp(join(tmpdir(), 'refhir-agents-'));
    const template = join(dir, 'template.sqlite');
    const servers = new Servers(resolve(options.bin), dir, template, options.bundle, options.shared ?? false);
    if (options.database) await copyFile(options.database, template);
    const first = await servers.#run(template, dir, config(true), servers.#args);
    await first.stop();
    return servers;
  }

  async start(requireBasis: boolean): Promise<Server> {
    if (!this.#shared) return this.#fresh(requireBasis);
    let server = this.#shared.get(requireBasis);
    if (!server) this.#shared.set(requireBasis, (server = this.#fresh(requireBasis)));
    return { base: (await server).base, stop: async () => {} };
  }

  async #fresh(requireBasis: boolean): Promise<Server> {
    const dir = await mkdtemp(join(this.dir, 'run-'));
    const database = join(dir, 'refhir.sqlite');
    await copyFile(this.#template, database);
    const server = await this.#run(database, dir, config(requireBasis), this.#bundle ? this.#args : []);
    return {
      base: server.base,
      stop: async () => {
        await server.stop();
        await rm(dir, { recursive: true, force: true });
      },
    };
  }

  async close(): Promise<void> {
    for (const server of this.#shared?.values() ?? []) await (await server).stop();
    for (const child of this.#running) child.kill('SIGKILL');
    await rm(this.dir, { recursive: true, force: true });
  }

  async #run(database: string, dir: string, text: string, packages: string[]): Promise<Server> {
    await mkdir(dir, { recursive: true });
    const file = join(dir, 'refhir.toml');
    const logFile = join(dir, 'server.log');
    await writeFile(file, text);
    const port = await freePort();
    const log = await open(logFile, 'w');
    const child = spawn(this.bin, ['--config', file, '--bind', `127.0.0.1:${port}`, '--sqlite', database, '--export-dir', join(dir, 'export'), ...packages], {
      cwd: dir, env: { ...process.env, ...this.#env }, stdio: ['ignore', log.fd, log.fd],
    });
    this.#running.add(child);
    const gone = new Promise<void>((done) => {
      child.once('exit', () => {
        this.#running.delete(child);
        done();
      });
      child.once('error', () => done());
    });
    await log.close();
    const base = `http://127.0.0.1:${port}`;
    const deadline = Date.now() + 180_000;
    for (;;) {
      const ready = await fetch(`${base}/readyz`).then((r) => r.ok, () => false);
      if (ready) break;
      if (stopped(child) || Date.now() > deadline) {
        child.kill('SIGKILL');
        throw new Error(`ReFHIR did not start:\n${(await readFile(logFile, 'utf8')).slice(-2000)}`);
      }
      await new Promise((done) => setTimeout(done, 25));
    }
    return {
      base,
      stop: async () => {
        child.kill('SIGTERM');
        const timer = setTimeout(() => child.kill('SIGKILL'), 10_000);
        await gone;
        clearTimeout(timer);
      },
    };
  }
}

const stopped = (child: ChildProcess): boolean => child.exitCode !== null || child.signalCode !== null || child.pid === undefined;

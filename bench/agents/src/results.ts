// Writes a run folder in the harness's own format (bench/internal/run, bench/README.md).

import { execFileSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { gzipSync } from 'node:zlib';
import { metrics, type Transcript } from './run.ts';

const git = (...args: string[]): string => {
  try {
    return execFileSync('git', args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim();
  } catch {
    return '';
  }
};

export class Results {
  readonly dir: string;
  readonly #run: Record<string, any>;
  readonly #repeats = new Map<string, number>();
  #writing: Promise<void> = Promise.resolve();

  private constructor(dir: string, run: Record<string, any>) {
    this.dir = dir;
    this.#run = run;
  }

  static async open(folder: string, about: { version: string; commit: string; config: string; settings: Record<string, unknown> }): Promise<Results> {
    const commit = git('rev-parse', 'HEAD');
    const root = git('rev-parse', '--show-toplevel');
    const started = new Date();
    const base = `${started.toISOString().slice(0, 10)}-agents-${commit.slice(0, 7)}`;
    await mkdir(folder, { recursive: true });
    let id = base;
    for (let n = 2; existsSync(join(folder, id)); n++) id = `${base}-${n}`;
    const dir = join(folder, id);
    await mkdir(join(dir, 'transcripts'), { recursive: true });
    return new Results(dir, {
      schema_version: 1, id, suite: 'agents', started_at: started.toISOString(), ended_at: started.toISOString(), local: false,
      harness: { commit, dirty: root !== '' && git('-C', root, 'status', '--porcelain', '--', 'bench', 'clients') !== '', node: process.version },
      server: { version: about.version, commit: about.commit, backend: 'sqlite', flags: [], config: about.config, replicas: 0 },
      database: { kind: 'sqlite', sqlite_journal_mode: 'wal', sqlite_synchronous: 'FULL', bytes_before: 0, bytes_after: 0 },
      // bench/report works out the problems of a run: the rules have one home.
      machines: [], settings: about.settings, cells: [], problems: [],
    });
  }

  async add(t: Transcript): Promise<void> {
    const name = [t.task, t.arm, t.moment, t.relevance].join('.');
    const repeat = (this.#repeats.get(name) ?? 0) + 1;
    this.#repeats.set(name, repeat);
    const file = `transcripts/${name}.${t.run}.json.gz`;
    await writeFile(join(this.dir, file), gzipSync(JSON.stringify(t)));
    this.#run.cells.push({
      name, workload: 'agents', params: { task: t.task, arm: t.arm, moment: t.moment, relevance: t.relevance },
      repeat, warmup_s: 0, window_s: t.wall_ms / 1000, metrics: metrics(t), files: [file], notes: [`ended: ${t.ended}${t.error ? ` (${t.error})` : ''}; ${t.grade.why}`],
    });
    await this.save();
  }

  /** save writes run.json after every run, so that a stopped suite keeps what it has. */
  save(): Promise<void> {
    this.#run.ended_at = new Date().toISOString();
    const text = JSON.stringify(this.#run, null, 1);
    this.#writing = this.#writing.then(() => writeFile(join(this.dir, 'run.json'), `${text}\n`));
    return this.#writing;
  }
}

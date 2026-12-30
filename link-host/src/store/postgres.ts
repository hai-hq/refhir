import { randomBytes } from 'node:crypto';

import postgres from 'postgres';

import type { AccessEntry, ClientSettings, FileEntry, Link, LinkListed, LinkTx, Store, StoredClient } from '../types.js';
import { NameTaken, QuotaExceeded, StoreBusy } from '../types.js';
import { migrate } from './migrate.js';

export interface PostgresOptions {
  url: string;
  /** The most connections to open. Default 10. */
  max?: number;
  /** Run the migrations before anything else. Default true. */
  migrate?: boolean;
  /** For tests: a schema of its own. */
  schema?: string;
  /** Wait this long for the database to be there. Default 0: fail at once. */
  waitSeconds?: number;
  /** A change that waits this long for a link held by another gives up, and the caller is told to
   * try again. Default 10. */
  lockTimeoutSeconds?: number;
}

interface LinkRow {
  id: string;
  token_hash: string;
  active: boolean;
  created_at: string;
  created_by: string;
  expires_at: string;
  ended_at: string | null;
  attempts_left: number;
  passcode_salt: string | null;
  passcode_hash: string | null;
  max_files: number;
  max_file_bytes: number;
  client_id: string | null;
  content_types: string | null;
}
interface ListedRow {
  id: string;
  created_by: string;
  created_at: string;
  expires_at: string;
  ended_at: string | null;
  active: boolean;
  passcode: boolean;
  files: number;
}
interface ClientRow {
  id: string;
  name: string;
  token_hash: string;
  settings: ClientSettings;
  created_at: string;
  updated_at: string;
}
interface FileRow {
  name: string;
  content_type: string;
  bytes: number;
}

const toFiles = (rows: FileRow[]): FileEntry[] => rows.map((row) => ({ id: row.name, contentType: row.content_type, bytes: row.bytes }));
const toLink = (row: LinkRow, files: FileEntry[]): Link => ({
  id: row.id,
  tokenHash: row.token_hash,
  active: row.active,
  createdAt: Number(row.created_at),
  createdBy: row.created_by,
  expiresAt: Number(row.expires_at),
  endedAt: row.ended_at === null ? null : Number(row.ended_at),
  attemptsLeft: row.attempts_left,
  passcode: row.passcode_hash && row.passcode_salt ? { salt: row.passcode_salt, hash: row.passcode_hash } : null,
  maxFiles: row.max_files,
  maxFileBytes: row.max_file_bytes,
  files,
  ...(row.client_id === null ? {} : { clientId: row.client_id }),
  ...(row.content_types === null ? {} : { contentTypes: JSON.parse(row.content_types) as string[] }),
});
const toListed = (row: ListedRow): LinkListed => ({
  id: row.id,
  createdBy: row.created_by,
  createdAt: Number(row.created_at),
  expiresAt: Number(row.expires_at),
  endedAt: row.ended_at === null ? null : Number(row.ended_at),
  active: row.active,
  passcodeRequired: row.passcode,
  files: row.files,
});
const toClient = (row: ClientRow): StoredClient => ({
  id: row.id,
  name: row.name,
  tokenHash: row.token_hash,
  settings: row.settings,
  createdAt: Number(row.created_at),
  updatedAt: Number(row.updated_at),
});
// 23505: a unique value that is there already, which for a client is its name (a token is random).
const named = (error: unknown, name: string | undefined) =>
  (error as { code?: string }).code === '23505' && /name/.test((error as { constraint_name?: string }).constraint_name ?? '') ? new NameTaken(name) : error;

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** Links in Postgres. Several processes can share one database: a link is changed in a transaction
 * that holds its row, so a guess at a passcode is counted once whichever process it reaches. */
export async function postgresStore(options: PostgresOptions): Promise<Store> {
  const sql = postgres(options.url, {
    max: options.max ?? 10,
    connect_timeout: 10,
    idle_timeout: 30,
    onnotice: () => undefined,
    connection: {
      lock_timeout: (options.lockTimeoutSeconds ?? 10) * 1000,
      statement_timeout: 30_000,
      idle_in_transaction_session_timeout: 30_000,
      application_name: 'refhir-link-host',
      ...(options.schema ? { search_path: options.schema } : {}),
    },
  });
  try {
    // The database may be starting too, as it is when both come up from one compose file.
    const deadline = Date.now() + (options.waitSeconds ?? 0) * 1000;
    for (;;) {
      try {
        await sql`SELECT 1`;
        break;
      } catch (error) {
        if (Date.now() >= deadline) throw error;
        await sleep(500);
      }
    }
    if (options.migrate ?? true) await migrate(sql);
    else {
      // A database that was not migrated would fail on its first request, which is a poor time to say so.
      const [ready] = await sql<{ found: string | null }[]>`SELECT to_regclass('links')::text AS found`;
      if (!ready?.found) throw new Error('the database has no schema: run "refhir-link-host migrate", or set AUTO_MIGRATE=true');
    }
  } catch (error) {
    await sql.end({ timeout: 1 }).catch(() => undefined);
    throw error;
  }

  // An advisory lock covers the whole database, so a test's schema has a lock of its own: a sweep in
  // another test would otherwise make this one do nothing.
  const sweepLock = options.schema ? `refhir-link-host-sweep:${options.schema}` : 'refhir-link-host-sweep';

  const filesOf = async (db: postgres.Sql | postgres.TransactionSql, id: string) =>
    toFiles(await db<FileRow[]>`SELECT name, content_type, bytes FROM link_files WHERE link_id = ${id} ORDER BY seq`);

  const store: Store = {
    async create(link) {
      await sql`
        INSERT INTO links (id, token_hash, active, created_at, created_by, expires_at, ended_at, attempts_left,
                           passcode_salt, passcode_hash, max_files, max_file_bytes, client_id, content_types)
        VALUES (${link.id}, ${link.tokenHash}, ${link.active}, ${link.createdAt}, ${link.createdBy}, ${link.expiresAt},
                ${link.endedAt}, ${link.attemptsLeft}, ${link.passcode?.salt ?? null}, ${link.passcode?.hash ?? null},
                ${link.maxFiles}, ${link.maxFileBytes}, ${link.clientId ?? link.createdBy},
                ${link.contentTypes ? JSON.stringify(link.contentTypes) : null})`;
    },

    async get(id) {
      const [row] = await sql<LinkRow[]>`SELECT * FROM links WHERE id = ${id}`;
      return row ? toLink(row, await filesOf(sql, id)) : null;
    },

    async update<T>(id: string, change: (link: Link | null, tx: LinkTx) => Promise<T> | T): Promise<T> {
      const absent: LinkTx = {
        async putFile() {
          throw new Error('there is no such link');
        },
        async removeFiles() {},
        async recordAccess() {},
      };
      try {
        return (await sql.begin(async (tx) => {
          const [row] = await tx<LinkRow[]>`SELECT * FROM links WHERE id = ${id} FOR UPDATE`;
          if (!row) return change(null, absent);
          const link = toLink(row, await filesOf(tx, id));
          const held: LinkTx = {
            async putFile(file, text, most) {
              await tx`
                INSERT INTO link_files (link_id, seq, name, content_type, bytes, body)
                VALUES (${id}, ${link.files.length}, ${file.id}, ${file.contentType}, ${file.bytes}, ${text})`;
              link.files.push(file);
              if (!most) return;
              // The insert's trigger holds the client's count until commit, so uploads at once take turns here.
              const [count] = await tx<{ bytes: string }[]>`SELECT bytes FROM link_client_bytes WHERE client_id = ${row.client_id ?? row.created_by}`;
              if (Number(count?.bytes ?? 0) > most) throw new QuotaExceeded();
            },
            async removeFiles() {
              await tx`DELETE FROM link_files WHERE link_id = ${id}`;
              link.files = [];
            },
            async recordAccess(entry: AccessEntry, keep: number) {
              // One statement: the prune does not see the new entry, so it keeps `keep - 1` of the others.
              await tx`
                WITH added AS (
                  INSERT INTO link_access (link_id, at, recipient, outcome, ip, user_agent)
                  VALUES (${id}, ${entry.at}, ${entry.recipient}, ${entry.outcome}, ${entry.ip ?? null}, ${entry.userAgent ?? null})
                )
                DELETE FROM link_access
                WHERE link_id = ${id}
                  AND id <= (SELECT id FROM link_access WHERE link_id = ${id} ORDER BY id DESC OFFSET ${Math.max(keep - 1, 0)} LIMIT 1)`;
            },
          };
          const before = { active: link.active, endedAt: link.endedAt, attemptsLeft: link.attemptsLeft };
          const result = await change(link, held);
          if (link.active !== before.active || link.endedAt !== before.endedAt || link.attemptsLeft !== before.attemptsLeft) {
            await tx`UPDATE links SET active = ${link.active}, ended_at = ${link.endedAt}, attempts_left = ${link.attemptsLeft} WHERE id = ${id}`;
          }
          return result;
        })) as T;
      } catch (error) {
        // 55P03: the row was held by another change for longer than lock_timeout.
        if ((error as { code?: string }).code === '55P03') throw new StoreBusy(`link ${id.slice(0, 8)} is busy`);
        throw error;
      }
    },

    async getFile(id, name) {
      const [row] = await sql<{ body: string }[]>`SELECT body FROM link_files WHERE link_id = ${id} AND name = ${name}`;
      return row?.body ?? null;
    },

    async getLiveFile(id, name, now) {
      const [row] = await sql<{ body: string }[]>`
        SELECT f.body FROM link_files f JOIN links l ON l.id = f.link_id
        WHERE f.link_id = ${id} AND f.name = ${name} AND l.active AND l.expires_at > ${now}`;
      return row?.body ?? null;
    },

    async listAccess(id) {
      const rows = await sql<{ at: string; recipient: string; outcome: AccessEntry['outcome']; ip: string | null; user_agent: string | null }[]>`
        SELECT at, recipient, outcome, ip, user_agent FROM link_access WHERE link_id = ${id} ORDER BY id`;
      return rows.map((row) => ({
        recipient: row.recipient,
        at: Number(row.at),
        outcome: row.outcome,
        ...(row.ip === null ? {} : { ip: row.ip }),
        ...(row.user_agent === null ? {} : { userAgent: row.user_agent }),
      }));
    },

    async secret(name) {
      await sql`INSERT INTO host_secrets (name, value) VALUES (${name}, ${randomBytes(32).toString('base64url')}) ON CONFLICT (name) DO NOTHING`;
      const [row] = await sql<{ value: string }[]>`SELECT value FROM host_secrets WHERE name = ${name}`;
      if (!row) throw new Error(`the secret ${name} was not kept`);
      return row.value;
    },

    async sweep({ now, retainSeconds }) {
      return (await sql.begin(async (tx) => {
        // One process at a time: the others have nothing to do, and say so.
        const [lock] = await tx<{ ok: boolean }[]>`SELECT pg_try_advisory_xact_lock(hashtext(${sweepLock})) AS ok`;
        if (!lock?.ok) return null;
        // A link that was switched off lost its files then: only links that expired since the last sweep have any.
        const [emptied] = await tx<{ n: number }[]>`
          WITH gone AS (
            DELETE FROM link_files
            WHERE link_id IN (SELECT id FROM links WHERE active AND ended_at IS NULL AND expires_at <= ${now})
            RETURNING link_id
          ) SELECT count(DISTINCT link_id)::int AS n FROM gone`;
        await tx`UPDATE links SET ended_at = expires_at WHERE ended_at IS NULL AND active AND expires_at <= ${now}`;
        const [forgotten] = await tx<{ n: number }[]>`
          WITH gone AS (
            DELETE FROM links WHERE ended_at IS NOT NULL AND ended_at < ${now - retainSeconds} RETURNING id
          ) SELECT count(*)::int AS n FROM gone`;
        const [live] = await tx<{ links: number; bytes: string }[]>`
          SELECT (SELECT count(*)::int FROM links WHERE active AND expires_at > ${now}) AS links,
                 (SELECT COALESCE(sum(bytes), 0)::bigint FROM link_client_bytes) AS bytes`;
        return {
          links: live?.links ?? 0,
          bytes: Number(live?.bytes ?? 0),
          emptied: emptied?.n ?? 0,
          forgotten: forgotten?.n ?? 0,
        };
      })) as Awaited<ReturnType<Store['sweep']>>;
    },

    async ping() {
      const [row] = await sql<{ recovery: boolean; read_only: string }[]>`
        SELECT pg_is_in_recovery() AS recovery, current_setting('transaction_read_only') AS read_only`;
      if (row?.recovery || row?.read_only === 'on') throw new Error('the database is read-only');
    },

    async close() {
      await sql.end({ timeout: 5 });
    },

    async listLinks(clientId, { limit, before }) {
      // Ids are compared byte by byte, as every store compares them, whatever the database's collation.
      const rows = await sql<ListedRow[]>`
        SELECT id, created_by, created_at, expires_at, ended_at, active, passcode_hash IS NOT NULL AS passcode,
               (SELECT count(*)::int FROM link_files f WHERE f.link_id = links.id) AS files
        FROM links
        WHERE client_id = ${clientId}
          ${before ? sql`AND (created_at < ${before.createdAt} OR (created_at = ${before.createdAt} AND id COLLATE "C" < ${before.id}))` : sql``}
        ORDER BY created_at DESC, id COLLATE "C" DESC
        LIMIT ${limit}`;
      return rows.map(toListed);
    },

    async usage(clientId, now) {
      const [row] = await sql<{ links: number; bytes: string }[]>`
        SELECT (SELECT count(*)::int FROM links WHERE client_id = ${clientId} AND active AND expires_at > ${now}) AS links,
               (SELECT COALESCE(bytes, 0) FROM link_client_bytes WHERE client_id = ${clientId}) AS bytes`;
      return { links: row?.links ?? 0, bytes: Number(row?.bytes ?? 0) };
    },

    async createClient(client) {
      try {
        await sql`
          INSERT INTO link_clients (id, name, token_hash, settings, created_at, updated_at)
          VALUES (${client.id}, ${client.name}, ${client.tokenHash}, ${sql.json(client.settings as postgres.JSONValue)}, ${client.createdAt}, ${client.updatedAt})`;
      } catch (error) {
        throw named(error, client.name);
      }
    },

    async getClient(id) {
      const [row] = await sql<ClientRow[]>`SELECT * FROM link_clients WHERE id = ${id}`;
      return row ? toClient(row) : null;
    },

    async clientByToken(tokenHash) {
      const [row] = await sql<ClientRow[]>`SELECT * FROM link_clients WHERE token_hash = ${tokenHash}`;
      return row ? toClient(row) : null;
    },

    async listClients() {
      return (await sql<ClientRow[]>`SELECT * FROM link_clients ORDER BY created_at, id`).map(toClient);
    },

    async updateClient(id, change) {
      try {
        const [row] = await sql<ClientRow[]>`
          UPDATE link_clients SET
            name = COALESCE(${change.name ?? null}, name),
            token_hash = COALESCE(${change.tokenHash ?? null}, token_hash),
            settings = jsonb_strip_nulls(settings || ${sql.json((change.settings ?? {}) as postgres.JSONValue)}),
            updated_at = ${change.updatedAt}
          WHERE id = ${id}
          RETURNING *`;
        return row ? toClient(row) : null;
      } catch (error) {
        throw named(error, change.name);
      }
    },

    async deleteClient(id) {
      return (await sql`DELETE FROM link_clients WHERE id = ${id}`).count > 0;
    },
  };
  return store;
}

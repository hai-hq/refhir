# Operations

## Health probes

Use these for Kubernetes probes and other orchestration, not `/metadata`. That endpoint builds a
full CapabilityStatement on every call. Both probes are open under `--smart` (no token, no scopes).
Both return a small JSON body, read no resource, and are not logged.

| Endpoint | Question | Answer |
|----------|----------|--------|
| `GET /livez` | Is the process up and the HTTP server answering? | Always `200 {"status":"ok"}` |
| `GET /readyz` | Can it take traffic? | `200 {"status":"ok"}`, or `503 {"status":"starting"\|"unavailable","reason":"..."}` |

`/readyz` is `starting` while startup runs. During startup, the server opens the database, installs
packages, and backfills search indexes. A standby is `starting` until it holds the writer lease,
and a replica until the primary's catalog exists. Every role listens from the moment it starts, so
a process that is still starting answers `503` instead of refusing connections. Once serving, it is
`unavailable` when a one-row query to the database fails or takes more than two seconds. That query
reads no resource. The same applies when a replica has stopped following the primary, or when the
primary cannot record its published watermark. The `reason` is a fixed phrase. The cause is in the
debug log. The database result is reused for one second, and probes that overlap share one query.
More callers therefore cost no more queries.

```yaml
livenessProbe:  { httpGet: { path: /livez,  port: http } }
readinessProbe: { httpGet: { path: /readyz, port: http } }
```

`GET /healthz` is older and answers a load balancer's question. It returns 200 or 503, with `role`.
`?verbose=1` adds pool and commit counters, and needs a token under `--smart`. It is not a liveness
probe. A standby answers it with 503.

## Postgres and TLS

`--postgres` takes a URL (`postgresql://user:pass@host:5432/db`) or libpq `host=... user=...`
pairs. You choose TLS with libpq's parameters in that string:

```bash
refhir --postgres 'postgresql://refhir:...@db.example.com:5432/refhir?sslmode=verify-full&sslrootcert=/etc/refhir-pg-tls/ca.crt'
```

| `sslmode` | Encrypted | Server certificate |
|-----------|-----------|--------------------|
| *(absent)*, `disable` | never | n/a. **The default**: nothing changes for URLs that never set it |
| `prefer` | if the server offers TLS | not checked |
| `require` | always | not checked, unless `sslrootcert` is given. Then the chain is checked (as in libpq). |
| `verify-ca` | always | chain must lead to `sslrootcert`. The host name is not checked. |
| `verify-full` | always | chain must lead to `sslrootcert`, and the certificate must be valid for the host in the URL |

- **Use `verify-full` in production.** `prefer` and `require` without `sslrootcert` stop someone
  listening on the network, not someone answering in the server's place.
- `sslrootcert=<file>`: PEM file with the CA certificate(s) that signed the server's certificate
  (required by `verify-ca` and `verify-full`). There is no system trust store fallback.
- `sslcert=<file>` and `sslkey=<file>`: PEM client certificate and private key, for servers
  that authenticate with them (`hostssl ... cert` in `pg_hba.conf`). Give both or neither.
- The server reads the files again whenever their modification time changes. A rotated
  certificate is therefore picked up without a restart. If paths in a URL hold special characters,
  percent-encode them.
- As in libpq, TLS is not used over a Unix socket (`host=/var/run/postgresql`), whatever the
  `sslmode`. `sslnegotiation=direct` works with Postgres 17 and later.
- The certificate must carry the host name or address in `subjectAltName`. A common name alone
  is not accepted. `allow` and `PGSSL*` environment variables are not supported.
- A mistake (an unknown mode, `verify-full` with no `sslrootcert`, certificate files with
  `sslmode=disable`) fails at startup instead of connecting without the check.

## Export jobs

**Export jobs are durable.** `$export` records each job in a `jobs` table in the same database (SQLite file or Postgres). `GET /export/{job}` and `GET /export/{job}/file` therefore still answer after a restart. The NDJSON output is a file under `[export].dir`. With `--memory`, the table is in memory too, so nothing survives a restart.

**An export is its caller's.** With SMART, an export holds only the types that the token may read in full. The job remembers the client and user that started it. Anyone else who polls it or fetches its file gets a `404`. One caller may start 20 exports an hour (`429` beyond that). Finished files older than a day are removed when the next export is asked for.

**Several servers can share the job table.** One server at a time works on a job. If that server stops, another takes the job over once its 30-second lease runs out. A job that has been started three times without finishing is marked failed, rather than run forever. Exports write to the local `[export].dir`. Use a directory that every server serving `/export` can reach, or use an object store.

**Export files can live in an object store.** With [`[objects]`](configuration.md#object-storage-objects) set to an S3-compatible store, the job writes the file to `[export].dir`, sends it to the store as `{prefix}export/{job}.ndjson`, and deletes the local copy. The job is complete only after the file is in the store. The status response of a completed job then also lists the file as a signed URL, as the bulk data specification allows:

```json
{
  "id": "…",
  "status": "completed",
  "requiresAccessToken": false,
  "output": [{"type": "Patient", "url": "https://objects.example.net/refhir-prod/default/export/….ndjson?X-Amz-Signature=…"}]
}
```

The URL works for 24 hours, the time the file is kept. `type` is there only for an export of one type. `GET /export/{job}/file` is a `307` redirect to the same URL, or the bytes when the store cannot sign one. Files older than a day are removed from the store when the next export is asked for.

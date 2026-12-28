# Rate limits, quotas, metering, and audit

A server that other people's software depends on needs these five things. They share one piece of state and one idea: **work out who is asking once, at the edge, and let everything after that read it.**

| | What it does | Default |
|---|---|---|
| **Metering** | Counts requests, errors, throttled requests, bytes, and time per client, per UTC day, and per class of request. Read it at `GET /_usage`. | on |
| **Request log** | One structured log line per request. The line has a request id (`X-Request-Id`), the caller, the status, and the size. The response carries the request id back, and a caller may supply it. The server also keeps recent requests in the database for `GET /_requests`. It stores parameter *names* and never their values. | on, kept 24 h |
| **Audit trail** | Who did what to which resource, and what was refused. Read it as FHIR `AuditEvent`s at `GET /_audit`. | on, kept forever |
| **Rate limit** | A token bucket per caller, charged by what the request costs. A refusal is `429` with `Retry-After`. | **off** until configured |
| **Quota** | Daily and monthly ceilings on a client's requests, writes, and bytes. A refusal is `429` with `Retry-After` set to when the quota starts again. | **off** until configured |

Nothing is limited until you size a limit for your own traffic. A `[rate_limit]` or `[quota]` section that is present is on, unless it says `enabled = false`. Numbers without a switch therefore cannot leave you believing that you are protected. [refhir.toml.example](../refhir.toml.example) documents every setting. [deploy/production.md](../deploy/production.md#rate-limits-quotas-metering-and-audit) covers running it behind a proxy and with several servers.

```toml
[rate_limit]
requests_per_second = 50   # sustained
burst = 100                # the most a caller can spend at once

[rate_limit.cost]          # one request is not one request
read = 1
search = 2
write = 2
bundle = 5
operation = 5
export = 20

[rate_limit.clients.batch-loader]   # by the token's client_id
requests_per_second = 200

[quota]
requests_per_day = 100000
writes_per_day = 10000

[audit]
retention_days = 2190
```

**Who is asking.** With `--smart`, a caller is the token's client and user, so one noisy user does not use up their client's share. Without a token, a caller is an address. An IPv6 address counts as its /64. Behind a load balancer or ingress, every client has the proxy's address, unless `[server] trusted_proxy_hops` says how many proxies to believe. Each proxy appends the address that it saw to `X-Forwarded-For`. The client is therefore that many entries from the right. Anything left of it is whatever the client claimed. `[server] trusted_proxy_peers` lists the networks that the proxies connect from. The server then believes the header only on a connection from one of them. As a result, a client that reaches the server directly cannot choose, or frame, an address.

**What a request costs.** The server puts every request in a class. Each class has its own cost (`read`, `search`, `write`, `bundle`, `operation`, `export`, `sync`, `auth`, `discovery`, `admin`). `GET /metadata` and the OAuth endpoints are cheap but not free. A `$export` is one request that is a great deal of work. The health probes (`/healthz`, `/livez`, `/readyz`) are not callers. The server never refuses, counts, logs, or audits them. A probe that the limiter turned away would take a healthy server out of rotation. `/healthz?verbose` takes a token, and the server governs it as discovery. The response headers `RateLimit-Limit`, `RateLimit-Remaining`, and `RateLimit-Reset` let a client pace itself before the server refuses it.

**Failed sign-ins.** Some addresses keep presenting tokens that the server does not know, or wrong client secrets at `/oauth/token`. The server refuses such an address (`429`) before it looks up the credential, because a guessed token costs a database read. This rule never refuses a token that the server already knows, so one misbehaving client does not lock out the rest of its network.

**`/sync` is governed too.** The upgrade is one HTTP request, but every mutation and live query after it is a message that no HTTP layer sees. Each one is limited, metered, and audited as the request that it stands for. A caller holds at most `max_sync_connections` sockets. A connection holds at most `max_live_queries` live queries, because the server runs a live query again whenever a write overlaps it. That is a cost that goes on after the message. The re-runs themselves are metered (class `push`) and never refused.

**A write's [assumptions](fhir-api.md#writes-that-rest-on-what-a-query-returned-assumptions) are searches.** A write runs each of its queries again when it commits. The server meters each such query as a `search` by the caller, and the query counts toward a quota. The server never refuses the query once the write was let through. `[server].max_assumptions` bounds how many queries one write runs. Each query is held to 1000 matches unless it names its page. The audit trail records each query as the search (or read) that it is, in the same request as the write. The record carries the detail `assumption 1 of Patient/p1/update`. Its outcome is the outcome of the write. Like other reads, a successful one is left out under `[audit] reads = false`.

**Quotas.** Quotas are per client. For this reason, they need `--smart`, and ReFHIR refuses to start with a quota that could never apply. The server counts quotas against UTC days and months, from the same counters that the meter keeps. A server reads a client's totals from the database when it first sees them, and again every `refresh_seconds`. This is how it learns what other servers that share the database have counted. Between reads, a server enforces a quota on what it knows. With several servers, a client can therefore overshoot by about one interval's traffic. Discovery, the OAuth endpoints, and the admin endpoints use no quota.

**The audit trail** is written where the data is touched, so it covers REST, GraphQL, and `/sync`. A transaction leaves a row for **every document it wrote**. The server reads these rows from the committed result, and does not guess them from the bundle. The one exception is a write that the server makes on its own, with no request behind it. After a `rest-hook` notification fails for good, or gets through again, the server sets a Subscription's `status` and `error` ([Subscriptions](fhir-api.md#subscriptions)). Nobody can be named for that write, so it leaves no row. It is a version in the Subscription's `_history`. Each row has the caller (client, user, `fhirUser`, address), the interaction, and the resource. Where that can be told, the row also has the patient whose record it touches. The row has the outcome. A failure carries its FHIR issue code, never the error text, which can repeat what a record says. For a search, the row also has its parameters, which can name a patient by identifier. `[audit] include_query = false` leaves them out. The server never records bodies. It does not audit terminology lookups (`$expand`, `$lookup`, `$validate-code`, `$translate`, `$subsumes`) at all. They touch no one's record, and a form that calls them on every keystroke would be most of the trail. The server records token issuance, introspection, revocation, and registration at the OAuth endpoints under the client whose credential held. A public client's bare id is not a credential. Requests that the server refuses at the door, with no token or too narrow a scope, are recorded with whoever asked. A request that a limit turns away is counted but not audited, so that a flood cannot become a flood of audit rows. What a stranger puts in a request cannot make a row large either. The server records a path segment as a resource type or id only if it is one. It cuts the path, parameter names, and search text kept in a row to fixed lengths. Refusals with no caller known (no token, a bad one) are kept in full only up to `[audit] unattributed_per_second` (20 by default). Past that, the server counts them, and one `sampled` summary row per interval says how many. The gap is itself on record. What an identified caller does is never sampled. Turn the rate limit on for anything reachable from an untrusted network. A flood of requests that the server *answers* still leaves a row each. With `[rate_limit]` off, such a flood can grow these tables. `[audit] reads = false` keeps only changes, refusals, and administrative access.

```bash
# Everything that touched one patient's chart, newest first; a bundle of AuditEvent.
curl -H "Authorization: Bearer $TOKEN" 'http://127.0.0.1:8080/_audit?patient=Patient/123&_count=50'
# What one client did last week that failed.
curl -H "Authorization: Bearer $TOKEN" 'http://127.0.0.1:8080/_audit?client=acme&outcome=4&date=ge2026-10-05&date=lt2026-10-12'
curl -H "Authorization: Bearer $TOKEN" 'http://127.0.0.1:8080/_usage?client=acme&from=2026-10-01'
curl -H "Authorization: Bearer $TOKEN" 'http://127.0.0.1:8080/_requests?status=500'
```

`/_audit` accepts `patient`, `entity` (`Type` or `Type/id`), `action` (`C R U D E`), `outcome` (`0`, or `4`/`8`/`12` for a failure), `client`, `user`, `request`, `date` (with `ge` `gt` `le` `lt`), `_count`, and `before` (the cursor in the `next` link). A parameter that it does not know gets a `400`. The server does not ignore it. Dropping a parameter would hand someone who reads an audit trail a wider answer than the one they asked for. With `--smart`, these endpoints need a **`system/` scope that covers `AuditEvent`** (`system/AuditEvent.read`, or `system/*.read`). A user's `user/*.read` does not qualify, although it covers every resource type. That scope is the data that a clinician may see. The audit trail is the record of every clinician's access to that data. With SMART off, these endpoints are open, like the rest of the server.

**Several servers.** A rate limit is divided among the servers that share the database. Each server takes an equal part of the rate and the bucket. It never takes a bucket smaller than the dearest request. Servers learn how many there are from a heartbeat every ten seconds, so a limit follows a fleet as it scales. `GET /_usage` shows the number each server is dividing by (`servers`). To pin that number, set `[rate_limit] servers = N`. Where a balancer pins each caller to one server, set it to `1`. An equal share of a limit assumes that the balancer spreads a caller's requests evenly. A database that cannot be reached leaves the last count in force.

**Tamper evidence.** Each audit row is stored with `hash = HMAC-SHA256(key, previous hash || the row)`. Changing a row, removing one from the middle, or putting one in therefore shows. `GET /_audit/verify` walks the chain and lists where it breaks. Set `REFHIR_AUDIT_KEY`. Use at least 16 bytes, such as `openssl rand -hex 32`. Use the same key on every server, and keep it **outside the database**. Without a key, the chain is plain SHA-256, which anyone who can write the table can recompute. The chain then only catches mistakes, and the server says so at start-up and in the verification. A chain cannot show that its *newest* rows were deleted. It can show only that what is left is whole. For this reason, the server logs the newest row's id and hash as an `audit checkpoint` line (target `refhir_audit`). The server checks the checkpoint once a minute, and writes the line when the checkpoint has changed. Keep those lines where the database's writers cannot reach them (an append-only log store). `GET /_audit/verify?checkpoint=<id>:<hash>` says whether the trail still holds that row. The answer is `matches`, `different`, `missing`, or `truncated` when the trail ends before that row. Retention takes rows from the start of the trail only. This can keep a few rows longer than asked, and never deletes one sooner. This way, clocks that differ by a few milliseconds cannot make retention look like tampering. Rows from before the chain existed are counted as `unchained`. They are not a fault, provided the chain then starts from the beginning. The first row after them must follow from the start. A trail in which nothing could be checked (every hash stripped, or nothing but old rows) is reported as `verified: false`. Choose the key once. After a key change, older rows verify only against the old key.

**Keeping the trail out of ReFHIR's own reach (Postgres).** On Postgres, an `UPDATE` of an audit row is always refused. The server checks the chain in the background a minute after start, and then daily. It logs a break as an error. If the role that ReFHIR connects as owns the tables, that role can still delete rows or drop that protection. To stop that, let one role own the schema and another serve:

1. `refhir_owner` owns the database and runs `refhir migrate --apply` before each start (or upgrade).
2. `refhir_app` is what the servers connect as. Before the first migration, grant it access to what the owner creates:
   `ALTER DEFAULT PRIVILEGES FOR ROLE refhir_owner IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO refhir_app;` and the same with `GRANT USAGE, SELECT ON SEQUENCES`.

The migration that protects `audit_log` takes `UPDATE`, `DELETE`, and `TRUNCATE` on it back from every role except its owner. `refhir_app` may then add audit rows and read them, and nothing more. ReFHIR, or whoever takes it over, cannot rewrite the trail. Its retention then prunes the request log and leaves the audit rows. It says so in a warning. Delete the audit rows as `refhir_owner`, from the start of the trail only, so that the chain stays whole. For example, run this statement daily:
`DELETE FROM audit_log WHERE ts < $cutoff_ms AND id < COALESCE((SELECT min(id) FROM audit_log WHERE ts >= $cutoff_ms), 9223372036854775807)`
(on a database shared by tenants, add `tenant_id = …` to both conditions). [`deploy/cluster`](../deploy/cluster/docker-compose.yml) is set up this way.

**Durability.** The server writes usage, request-log, and audit rows in batches every two seconds, and when it stops (`SIGINT` or `SIGTERM`). It does not make one write per request. A crash, as opposed to a signal, can lose up to two seconds of rows. If the database stops taking writes, rows wait in memory, up to 100,000 audit rows. The server writes them when the database recovers. Past that limit, the server drops the newest rows, counts them (`dropped` in `/_usage`), and logs them as an error. Audit rows can only be appended. The one delete is the retention that you set. With `--memory`, they end with the process, and ReFHIR says so at start-up.

**Not covered.** The audit trail proves nothing against someone who has both write access to the database *and* the chain key. It also proves nothing against someone who deletes the newest rows when no checkpoint was kept. The chain narrows the places where an attacker can hide. It does not remove them. A live query is audited when it is subscribed, not each time it is re-run and pushed. A `$export` is audited as one event, when it is requested, not as the data it reads.

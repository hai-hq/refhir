# Several processes on one database

By default there is one process. To survive a crash or serve more reads, run several against one
**Postgres** database. A primary and standbys on one machine can also share a SQLite file.

| Role | What it does |
|------|--------------|
| `primary` | The one process that writes. It holds a lease on the database and refuses to start while another primary has it. |
| `standby` (`--standby`) | Waits for the lease and starts serving the moment the primary is gone. |
| `replica` | Serves reads from what the primary has published and sends everything it cannot do (writes, `$export`, `$install`) to `--primary-url`. |

```bash
refhir --postgres $URL                                                  # primary
refhir --postgres $URL --standby                                        # takes over
refhir --postgres $URL --role replica --primary-url http://primary:8080 # reads
```

- **Writer lease.** The primary holds a lease on the database (a Postgres advisory lock, or a file
  lock `<db>.lock` for SQLite). If it loses the lease, the process exits. A paused primary that
  wakes up after a standby took over is fenced off, and exits instead of writing.
  On Postgres, both ends of the lease session send TCP keepalives: after 30 seconds idle, then
  every 10 seconds, three times. A TCP user timeout of 30 seconds also applies. If a network
  failure drops the link without a reset, Postgres ends the session and frees the lock in about a
  minute. A standby can then take over.
- **Conformance changes.** Installing a package, or writing a SearchParameter, CodeSystem,
  ValueSet, or ConceptMap, changes the catalog the processes serve from. A replica notices within
  a moment and reloads it in the background. It answers from the old catalog until the new one is
  ready. A standby keeps its own copy current for when it takes over. A package or a
  SearchParameter reloads everything (a few seconds of one thread). A replica does not load a
  search parameter until its backfill has finished. A CodeSystem, ValueSet, or ConceptMap reloads
  only the terminology, which takes a fraction of that and does not wait for a backfill. Writing
  many of them one by one keeps replicas reloading. A `transaction` Bundle or a package is one
  change, and so one reload. A primary also tells them when it starts, in case the process before
  it stopped between writing and telling. So each replica and standby reloads everything once
  when a primary starts or a standby takes over.
- **Load balancers.** `GET /healthz` is 200 when a process can take traffic and 503 when it
  cannot. A standby, a process still starting, and a replica that has stopped following the
  primary cannot. `?verbose=1` adds connection pool and commit timing counters, and the state of
  the [commit stream](#the-commit-stream).
- **Reading your own writes.** Write responses carry `X-Refhir-Commit-Ts` (reads carry the
  snapshot they ran at). Send the largest value you have seen as `X-Refhir-Min-Ts`. A replica
  waits briefly for its snapshot to reach that value, and then asks the primary. A replica that
  has no `--primary-url` to ask answers `503` with `Retry-After: 1` instead of an older snapshot.
  The Go and TypeScript clients do this on their own.
- **`/sync`** works on a replica. The replica answers and invalidates queries locally. Mutations
  go to the primary, on one connection for each client socket. `$websocket` subscriptions,
  Subscription delivery, and `$export` live on the primary.
- **Subscription delivery** stores its checkpoint in the database. A standby that takes over
  continues from that checkpoint, so it sends the notifications that the old primary did not
  send. See [Subscriptions](fhir-api.md#subscriptions).
- **SMART.** Tokens, clients, and the signing key are in the database, so any process accepts a
  token another issued. Give every process the same `--smart-dcr-token` and
  `--smart-confidential-secret`. Standbys and replicas refuse to start without them.

Running it: [deploy/cluster](../deploy/cluster/README.md) (Docker Compose with HAProxy) and the Helm
chart's `cluster.enabled`.

### The commit stream

A replica must learn of each commit to update its `/sync` live queries. By default
(`commit_bus = "database"`), the primary sends a Postgres `NOTIFY`, and each replica then reads the
commit's index rows from the database. With many replicas, the database answers one read for each
replica and each commit. Each `NOTIFY` also waits for a lock that the whole Postgres cluster shares.

With `commit_bus = "primary"`, the primary sends a note for each commit to its replicas:

1. Set the same secret in `REFHIR_CLUSTER_SECRET` on every process.
2. Set `commit_bus = "primary"` under `[cluster]` on every process, or `REFHIR_COMMIT_BUS=primary`.
3. Start each replica with `--primary-url`, as before.

```toml
[cluster]
commit_bus = "primary"            # default "database"
```

Each replica opens one WebSocket to `/cluster/commits` on its `--primary-url`. A process with
`--all-tenants` gets the notes of every tenant on that one connection. The primary accepts only a
connection that sends the cluster secret, and refuses any other with `401`. If the primary also
asks for a [gateway token](configuration.md#gateway-tokens), the replica sends its own. A note holds
the commit timestamp, the timestamp of the commit before it, and the index keys that the commit
wrote. A note never holds a resource.

The stream changes how fast a replica sees a commit. It never changes what the replica shows:

- A replica uses a note only to know which live queries to run again. It reads the results from the
  database at the commit's snapshot, as before.
- A replica applies a note only if the note follows the last commit that it applied. If a note is
  missing or out of order, the replica reads the log from the database instead. If a note is for a
  commit that the replica already has, the replica ignores it.
- A replica also reads the published watermark on a timer. If a note is lost, the replica reads
  the log within two timer ticks (one second).
- The primary sends a note only after it records the published watermark that covers the commit.
  So a replica never shows a commit that is not published.

While every replica it knows of a tenant is connected, the primary sends no `NOTIFY` for that
tenant. A replica that loses the connection waits on `NOTIFY` and its timer again. It connects
again after 100 ms, then after a longer wait each time, up to 5 seconds. The primary sends `NOTIFY`
again while that replica is away. A replica that stays away for more than 5 minutes is forgotten.
The primary then stops `NOTIFY` again if its other replicas are connected.

To see the state of the stream, open `GET /healthz?verbose=1`:

| Field | Process | Meaning |
|-------|---------|---------|
| `commit_stream.followers` | Primary | Replicas that are connected now |
| `commit_stream.notes_sent` | Primary | Notes sent since start |
| `commit_stream.announcing` | Primary | Whether the primary sends `NOTIFY` now |
| `commit_stream.notes_applied` | Replica | Notes applied since start |
| `commit_stream.notes_refused` | Replica | Notes that did not follow the last commit, so the replica read the log |
| `commit_stream.notes_skipped` | Replica | Notes for commits the replica already read from the log, for example during the catch-up after it connects |
| `commit_stream.source.state` | Replica | `streaming`, or `fallback` while the replica uses `NOTIFY` and its timer |
| `commit_stream.source.lag_ms` | Replica | Time from when the primary sent the last note to when the replica got it. It includes the difference between the two clocks. |
| `log_reads` | Replica | Reads of the commit log from the database since start |

On a process with `--all-tenants`, each tenant's `/healthz?verbose=1` shows that tenant's state.
The process's `/healthz?verbose=1`, with the admin token, shows the state of the connection.

### Reads from a Postgres standby

A replica can read from a Postgres hot standby to take read load off the primary database.
It reads documents, index rows, and the published watermark from the standby.
All writes and `LISTEN` stay on `--postgres`.

```bash
refhir --postgres $PRIMARY_DB --postgres-read $STANDBY_DB --role replica --primary-url http://primary:8080
```

You can also set `postgres_read_url` in `[cluster]` or `REFHIR_POSTGRES_READ_URL`.

- Use `commit_bus = "database"`. The process refuses to start with `commit_bus = "primary"`, because a note can name rows that the standby has not replayed yet.
- Do not use `--postgres-read` with `--all-tenants`.
- A replica that reads a standby checks the watermark every 25 ms. Each check is one small query on the standby. To change the interval, set `[cluster] postgres_read_poll_ms` or `REFHIR_POSTGRES_READ_POLL_MS`. A longer interval puts less load on the standby, and a replica then serves a commit later.
- A replica serves a commit only after the standby replays it. To keep this delay short, watch the standby's replay lag.
- To stop the standby from cancelling long searches, set `hot_standby_feedback = on` on the standby.

## Tenants on one database

One Postgres database can hold many tenants. A tenant is a separate FHIR server. Its resources,
SMART clients, and audit trail are its own, and nothing one tenant does reaches another. Tenants
share the database's tables, so a new tenant is a registration and not a new database. Each
tenant has a writer of its own, so write capacity grows with the number of tenants.

```bash
refhir tenant create acme --postgres $URL                                          # once per tenant
refhir --postgres $URL --tenant acme                                               # its primary
refhir --postgres $URL --tenant acme --standby                                     # takes over
refhir --postgres $URL --tenant acme --role replica --primary-url http://acme:8080 # reads
```

- **A database keeps its layout.** The first `refhir tenant create` in an empty database makes it a
  shared one. A database that already holds a ReFHIR made without tenants cannot hold tenants. A
  shared database cannot be opened without naming a tenant. Each is refused before a row is read.
- **Roles.** A tenant has its own primary, standbys, and replicas, as above. A process never
  reads, writes, or waits for another tenant's rows, and holds its own writer lease.
  `GET /healthz` names the tenant.
- **Replica latency.** A tenant's primary tells its replicas about new commits at most every 20 ms.
  It tells them of the first commit after a quiet spell at once, and of the rest of a burst
  together. Announcing every commit would have each one take a lock that the whole Postgres server
  shares. It would also wake the listening connections of the database. So many busy tenants
  would slow each other down. Inside a burst of writes, a replica can be up to 20 ms later than it
  would have been. When writes are sparse, it is not later at all.
- **A replica writes into its own tenant only.** The primary a replica forwards to refuses the
  request (`421`) if it serves a different tenant. So a wrong `--primary-url` cannot write into a
  tenant that is not the replica's own.
- **Row-level security.** Every table that holds tenants' rows has a policy. The policy shows a
  connection only the rows of the tenant it serves, and lets it write only its own. So a process
  cannot read or change another tenant's rows, even if a statement asks for them. Policies never
  bind superusers or roles with `BYPASSRLS`. So run ReFHIR as an ordinary role that owns its
  database (`CREATE ROLE refhir LOGIN PASSWORD '…'`, then `CREATE DATABASE refhir OWNER refhir`).
  Better, run it as a role that does not own the tables at all, so that it cannot change the
  audit trail either ([governance](governance.md)).
  The policies bind the owner too. A process serving every tenant (`--all-tenants`) refuses to
  start as a role the policies do not bind, unless `[tenants] allow_row_security_bypass = true`
  (`REFHIR_ALLOW_ROW_SECURITY_BYPASS=1`). A process serving a single tenant starts, and logs a
  warning that the database is not keeping it to its tenant. Take
  backups as a superuser or a role with `BYPASSRLS`. `pg_dump` run as the ordinary role refuses,
  because it would not see every tenant's rows. `--enable-row-security` would let it run, and
  dump none of them.
- **SMART.** Each tenant has its own clients, tokens, and signing key, so give each tenant its own
  `--public-url`. The tenant's processes share `--smart-dcr-token` and
  `--smart-confidential-secret`, as above.
- **Packages.** The FHIR packages that ship with ReFHIR (the core definitions, terminology, and
  what they depend on) are stored once for all tenants. A new tenant is linked to them and reads
  them in place, their search parameters and value set expansions included. It holds rows of its own
  only for its index state and for what it changes, so an empty tenant takes about 0.1 MB. It does
  not read the prepared packages file or compile anything, so it takes seconds (see
  [How long a new tenant takes](#how-long-a-new-tenant-takes)). Its start-up does not grow with
  the number of tenants. What a tenant writes (its own definitions, code systems, and search
  parameters) and every package installed from a registry or a directory stay its own.
- **Files.** A tenant's package cache and export directory default to a folder named for it.
- **Routing.** With one process per tenant, route requests to a tenant's processes by host name or
  path. Use a load balancer or ingress in front of ReFHIR. To have no process per tenant at all,
  serve every tenant from one process: [Many tenants in one process](#many-tenants-in-one-process).
- **Managing tenants.** `refhir tenant list` shows the tenants, whether each is deleted, and whether
  a primary of each is running. `refhir tenant show NAME` shows one. `refhir tenant delete NAME
  --yes` deletes a tenant. The tenant is not served from then on, and its rows are removed after a
  grace period (7 days unless `--grace` says otherwise). Until then, `refhir tenant restore NAME`
  undoes it. `--grace none` keeps the rows until you say otherwise. `--grace 0` removes it and
  everything it holds at once, and refuses while a primary of the tenant runs. Take a backup before
  you use it, because it cannot be undone. Given for a tenant that is already deleted, `--grace`
  changes how long it is kept, from now.
  `refhir tenant purge` removes the tenants whose grace period is over, and exits with status 1 if
  one could not be removed. Before it removes a row, it checks that the database role may delete
  from each table. If the role may not delete from a table, the tenant stays whole. The one
  exception is `audit_log`. When only the table's owner may delete audit rows (see
  [Governance](governance.md)), the purge removes the tenant and leaves its audit rows. To delete
  them, connect as the owner. To manage tenants over HTTP, see
  [the admin API](#the-admin-api).
- **Connections.** Every process opens its pool. A primary also keeps a connection that holds the
  writer lease and, for a tenant, another that announces its commits. A replica keeps one that
  listens for those announcements. `max_connections` must cover all of them for the processes of
  every tenant. (A process that serves every tenant needs far fewer: see
  [Connections](#connections-and-limits-per-tenant).) A proxy that pools connections per
  transaction (PgBouncer in transaction mode) cannot sit between ReFHIR and the database. The
  lease and the announcements belong to a session.
- **Sizing.** Each tenant adds a writer, so write capacity grows with the number of tenants until
  the Postgres server is the limit. The limit is its CPU, its disk, and the one lock a cluster
  takes to announce commits to listeners. Every database in the cluster shares that lock. Size the
  server for all its tenants together. When it is full, give some tenants a cluster of their own.
- **Upgrades.** The schema is shared, so it is migrated once for every tenant. Run the same release
  in every tenant's processes (see [Schema migrations](migrations.md)).

## Many tenants in one process

`refhir --all-tenants` serves **every tenant of the database from one process** (and from each of
its replicas). So a deployment needs no process, container, or Kubernetes object per tenant, and
a tenant is created with one HTTP call. Each tenant is still a separate FHIR server. It has its
own resources, SMART clients and signing key, health card key, audit trail, `/sync` sessions,
Subscriptions, export files, and writer. Nothing one tenant does reaches another.

```bash
export REFHIR_ADMIN_TOKEN=$(openssl rand -hex 32)
export REFHIR_GATEWAY_TOKENS=$(openssl rand -hex 32)   # what the gateway in front sends
refhir --postgres $URL --all-tenants --public-url https://fhir.example.com              # primary
refhir --postgres $URL --all-tenants --standby    --public-url https://fhir.example.com # takes over
refhir --postgres $URL --all-tenants --role replica --primary-url http://primary:8080 \
       --public-url https://fhir.example.com                                           # reads
```

An empty database is given the shared layout by the first process that starts on it, so there is
nothing to create first. A database made without tenants is refused. Every process runs the same
release and the same settings.

- **Choosing the tenant.** The tenant comes from the path, the host name, or both. The path is
  `/t/{tenant}/…` (the base is `--tenant-path-prefix`, or `[tenants] path_prefix`). The host name
  is `{tenant}.{domain}` (`--tenant-domain`, or `[tenants] domain`). The tenant's server sees the
  path without the prefix. A request that names no tenant, or one the process does not serve, is a
  `404`. A request for a tenant that is still opening is a `503` with `Retry-After`. A request for
  a deleted tenant is a `410`. What a replica forwards to its primary carries the tenant it is
  for. Naming a tenant grants nothing. Each tenant checks its own SMART tokens, and a token issued
  for one tenant names that tenant as its audience.
- **A gateway in front.** A tenant without SMART answers anyone who can reach the port. So does
  every other such tenant on the same host. When a gateway decides who gets through, give the host
  a [gateway token](configuration.md#gateway-tokens) (`REFHIR_GATEWAY_TOKENS`). Have the gateway
  send it in `X-Refhir-Gateway-Token`. A request without it gets a `401`. That `401` is the same
  for a tenant that exists and one that does not, so a mistake in the network's rules opens
  nothing. Keep the host on a private network all the same. On a bind other than loopback, a host
  with no token does not start with SMART off. With SMART on, such a host neither creates nor
  serves a tenant that has SMART off. `[server] allow_unauthenticated = true`
  (`REFHIR_ALLOW_UNAUTHENTICATED=1`) lifts both rules. Leave that setting off when you have a
  token. With it on, a token that you forgot to set is only a warning in the log.
- **Subscription endpoints.** `[features] subscription_allowed_endpoints` is a setting of the
  host, so it holds for every tenant. Whoever may write a Subscription in one tenant can have
  notifications sent to a listed origin. List only the few receivers that need it. Do not turn on
  `subscription_private_endpoints` instead, because it would let each tenant reach the rest of the
  host's network. Have each receiver check a credential of the Subscription's own
  ([Subscriptions](fhir-api.md#subscriptions)).
- **Each tenant's address.** `[tenants] public_url` (or `--public-url`) is the address tenants are
  reached at from outside. It has `{tenant}` where the name goes (`https://{tenant}.fhir.example.com`,
  `https://fhir.example.com/t/{tenant}`). Or it is the base that the path prefix is added to
  (`https://fhir.example.com` gives `https://fhir.example.com/t/acme`). From it, each tenant's
  server makes its `Location` headers, Bundle links, `/export` links, SMART discovery, and token
  issuer and audience. It also makes the issuer its SMART Health Cards name
  (`…/health-cards/.well-known/jwks.json`, served per tenant). Tenants told apart by host name need
  `{tenant}` in it, since every tenant would otherwise get the same address. On a loopback bind, it
  defaults to the address requests arrive at. On any other bind, it is required. A tenant can be
  given an address of its own instead, which comes first: see
  [a tenant's own address](#a-tenants-own-address).
- **What a tenant is created with.** Packages to install, `update_as_create`, SMART on or off,
  health cards on or off, and its limits. Packages are given as `--package` takes them:
  `name@version`, a directory, or a `.tgz`. For health cards, the issuer their `iss` names can be
  given too (see [a tenant's issuer and keys](health-cards.md#a-tenants-issuer-and-keys)).
  They are kept in the registry, so every process serves the tenant the same way and a
  restart serves it as it was. A tenant's SMART registration token and `confidential` client secret
  are made from the process's `--smart-dcr-token` and `--smart-confidential-secret`, and the
  tenant's name. So every process that shares those two settings agrees on them, and the token and
  secret of one tenant do not open another. SMART needs a login configured for the process
  (`[smart.oidc]`).
- **The registry.** The tenants and their settings are a table in the database. A process reads it
  at start, and again whenever any process changes it (the change is announced to all of them). It
  also reads it every few seconds, in case an announcement was missed. A tenant created, deleted,
  or restored by any process, or by the `refhir tenant` command, is served or dropped by every
  process within moments. A tenant that cannot be opened (a package that cannot be installed, say)
  is reported by its own state in `GET /healthz` and `GET /admin/tenants`. It does not stop the
  others.
- **Probes.** `GET /livez` and `GET /readyz` are the process's. `/readyz` is 200 once the registry
  is loaded, whatever state a tenant is in. One tenant's failure must not take the others out of
  rotation. `GET /healthz` lists each tenant's state, and `/t/{tenant}/healthz` is that tenant's
  own, as a process that serves one gives. With gateway tokens set, the process's own three probes
  stay open, and a tenant's probes need the token.
- **Roles.** Each tenant has a primary, standbys, and replicas as above, and they are the processes
  of the deployment. A process that is the primary holds the writer lease of every tenant it
  opened. A standby takes the leases over as the primary's go. A tenant whose lease another process
  holds is `unavailable` here and tried again every second. A tenant whose lease is taken from a
  running process is dropped by that process alone, and opened again as a standby does.

### Connections and limits per tenant

A process that serves one tenant keeps a pool of its own and a connection that holds its writer
lease. It also keeps another that announces its commits, and (on a replica) one that listens for
them. A process that serves many does not repeat that for each tenant, because `max_connections`
would be spent long before the server's CPU was. It keeps:

| What | How many | Shared by |
|------|----------|-----------|
| The pool | `--db-pool` (default 16) | every tenant. A connection says which tenant it serves, for row-level security. It does this when it is checked out for a tenant other than the one it served last. The pool keeps one connection for commits, so reads cannot hold every connection |
| The writer leases | 1 session | every tenant the process is the primary of. An advisory lock lives as long as its session, and one session can hold any number |
| Announcements | 1 connection | every tenant's commits. `NOTIFY` names its channel and needs no tenant |
| Listening (replicas) | 1 connection | every tenant's channel |

So a process needs the pool's size plus three connections, however many tenants it serves.
`max_connections` has to cover that for each process of the deployment, and nothing more.
Row-level security binds every one of these connections to the tenant it is serving at that
moment. So a pool that is shared is not a way across tenants.

**Memory.** A tenant's catalog (the definitions, search parameters, and terminology index it
validates and searches with) is held in memory. For the R4 core packages, it is tens of megabytes.
Tenants that hold the same definitions share **one compiled copy** in a process. That is every
tenant given the release's own packages and nothing of its own. Each such tenant adds only what is
its own: a few megabytes for the connections, caches, and search parameters it keeps. Tenants given
the same packages of their own (listed when they were created, or given with `--package`) also share
one compiled copy. A tenant that wrote a SearchParameter, CodeSystem, ValueSet, or ConceptMap holds
a catalog of its own: a copy of the shared one with what it wrote added. The copy is made from the
compiled one, so such a tenant opens, and is
[loaded from an archive](tenant-archive.md#load-an-archive), without compiling the packages again.
What it wrote is never seen by another tenant. Two things make a tenant compile a whole catalog when
it opens: a package that only it holds, and terminology of its own under the canonical URL of a
package's. `refhir` then logs `compiled a catalog that is not shared`. A process opens a few tenants
at a time when it starts, so a restart does not compile every catalog at once.

### How long a new tenant takes

Making a tenant (`POST /admin/tenants`, or `refhir tenant create` with the process running)
answers once the tenant serves.

**The process gets ready for the first tenant when it starts** (a standby, when it takes a tenant's
lease and becomes the primary). The primary makes a tenant of its
own in the background, opens it as it opens any tenant, and removes it again. It is never listed or
served, and nobody can make one of the name `refhir-warm`. It has no access to any other tenant: it
is a tenant like the rest, bound to its own rows. Opening it stores the release's packages for all
tenants if the database does not have them. To do this, it reads the prepared packages file and
writes about 200 MB of definitions, terminology, and expansions, once for the database. Opening it
also compiles the catalogs that every new tenant starts from and ends with. The process then keeps
them in memory for as long as it runs. That is the memory of two more catalogs, tens of megabytes
each, next to the tenants'. The process answers requests while this goes on. It takes **tens of
seconds** the first time for a database. At each later start, it takes the time of compiling those
catalogs. On a laptop under load, that is up to a minute, in the background and using a core or
two. It
logs `ready to make tenants` when it is done. `[tenants] warm_up = false` (or `REFHIR_TENANTS_WARM_UP=0`) turns it off, and the first tenant
made then does it. A tenant made before it is done waits for what is left of it. A tenant that
cannot be warmed up (for example, the packages file is missing) is logged, and makes what it needs
itself.

What a tenant costs to make after that depends on its packages:

- **The release's packages only** (`"packages": []`), the first tenant or the thousandth. The
  tenant is linked to the stored packages, and reads their search parameters and value set
  expansions in place. This takes a few dozen small transactions and about 0.1 MB of rows. It
  holds the catalog the warm-up compiled. Making it takes **a few seconds**, most of it the
  database committing. The process uses well under a second of CPU. This time does not grow with
  the number of tenants.
- **Packages of its own** (`"packages": ["name@version", …]`, a directory, or a `.tgz`). The first
  tenant given a package stores it for the database. The first tenant in a process given a set of
  packages compiles a catalog for it: **tens of seconds** for the R4 release. A later
  tenant given the same files is linked to the stored copy and holds that catalog. It takes **a few
  seconds**, as with the release's packages only. A package with the same version and other files
  gets a shared copy of its own. The first tenant given it compiles a catalog for it. A tenant
  reads only the shared packages it has. Removing a tenant removes the shared packages that no
  other tenant has.

Setting the provisioning timeout of a caller to a minute covers every case on a busy machine. The
common case is a few seconds. `refhir` logs `compiled a catalog for tenants to share` (with the
time it took) whenever the process compiles one. It logs `installed … linked` for each package a
tenant is given from the stored copy. So what a create did is in the log.

A tenant may hold at most its **share** of the pool at once, so one busy tenant cannot keep the
others waiting for a connection. The share is `connections_per_tenant` (default half the pool, and
at most all of it), or the tenant's own `limits.connections`. A request that finds its tenant's
share in use waits for one of its own to come back, and the pool's other connections stay free.
Size the pool for the tenants that are busy at the same time, not for all of them. The shares may
add up to more than the pool, since not every tenant is busy together. `GET /healthz?verbose=1`
and `/admin/metrics` show each tenant's connections in use and how often it waited.

A tenant can also be limited in what it asks of the process. Set `[tenants.limits]` for all
tenants, and a tenant's own `limits` when it is created or [later](#a-tenants-limits):

| Limit | Effect |
|-------|--------|
| `requests_per_second`, `burst` | Past it, a request is refused with `429` and `Retry-After`. Each process counts its own, so a deployment of several allows up to that many times the rate. A tenant's own [rate limits and quotas](operations.md) (`[rate_limit]`, `[quota]`) apply as well, on top. With SMART on, a request without a credential, or with one that fails, counts against a separate bucket for each address. So such requests cannot use up the tenant's limit |
| `storage_bytes` | The rows of the tenant's document log and search index, and [the files it keeps in the object store](#files-in-the-object-store), measured when the tenant opens and every `storage_check_interval` (5 minutes). Between two measurements, the server adds the size of each request that stores more to the last measurement. Past it, requests that could store more are refused with `507` until it is under again. Reads and deletes are not refused. A `/sync` mutation that could store more is refused the same way, on a socket that is already open too, with a `too-costly` outcome. So is a create or an update by an [MCP](mcp.md#writes) tool. A GraphQL mutation other than a delete is a `507` |
| `connections` | The tenant's share of the pool, above |

Counters for each tenant are at `GET /admin/metrics` in the Prometheus text format, with a
`tenant` label. They cover responses by class, throttled and refused requests, requests in flight,
time spent, storage, [disk](#what-a-tenant-takes-on-disk), and connections.

### The admin API

The admin API is authenticated apart from FHIR, with a bearer token of its own: `REFHIR_ADMIN_TOKEN`
(or `[tenants] admin_token`). No SMART token stands in for it. When no admin token is set, the API
refuses every request (`403`). A request with a wrong or missing token gets a `401`. Treat the
token as a database password. It must have 16 characters or more (`openssl rand -hex 32` makes a
good one). After 60 wrong tokens in a minute from one address, the API answers `429` to that
address for the rest of that minute. A wrong token sent to `/healthz` counts too. The log records
the address of each wrong token. The audit trail of a tenant records its creation, deletion, and
restore, with the address that each request came from.
`--admin-bind host:port` (or `[tenants] admin_bind`) serves the admin API and the probes on a
listener of their own. Then only the network that manages tenants reaches them, and the public
listener answers `404` for `/admin`. For mutual TLS, put a proxy that requires client
certificates in front of that listener. The host's `/healthz` lists each tenant's state on the
admin listener, or to a request with the admin token. Anyone else gets only `status` and `role`.
With [gateway tokens](configuration.md#gateway-tokens) set, a request to `/admin` on the public
listener needs a gateway token as well as the admin token. A request on the admin listener does
not need one.

| Request | Does |
|---------|------|
| `POST /admin/tenants` | Creates a tenant and opens it before it answers: `201` with the tenant. Idempotent: the same body again is `200` with the tenant that is there, and a different body for an existing name is `409`. A tenant that cannot be opened is not kept (`422`), so the request can be sent again once it is fixed |
| `GET /admin/tenants` | Every tenant, with its status and how this process serves it |
| `GET /admin/tenants/{name}` | One tenant: status, settings, its public URL, the packages and versions it holds, and its size (documents and index rows, in rows and bytes). It also gives [the disk it takes](#what-a-tenant-takes-on-disk) (`served.disk_bytes`, `served.audit_bytes`) and this process's counters for it. `served.shared_catalog` says whether it holds the compiled catalog that tenants with the same definitions share |
| `PATCH /admin/tenants/{name}` | Changes what the body names of a tenant that exists, and leaves the rest. Today that is `packages`, `limits`, `health_cards`, `public_url`, `smart_trust`, and `read_only` (below). The change is kept in the registry, and every process that serves the tenant applies it within moments, with no restart. Requests that change different things at the same moment all stand. A request that is not valid is a `400` or `422` and changes nothing |
| `POST /admin/tenants/{name}/health-cards/rotate` | Makes a new Health Cards signing key for the tenant, which signs from then on. The replaced key's public half stays in the tenant's key set. `200` with `{"tenant", "kid", "replaced_kid", "keys"}`. `409` for a tenant that does not issue cards, or whose key was changed by a request at the same time (ask again). `404` for no such tenant |
| `DELETE /admin/tenants/{name}` | Soft delete: the tenant is not served from then on, and its rows are removed once the grace period is over. `?grace=24h` and `?export=false` change that. The grace takes `30s`, `15m`, `24h`, or `7d`, and defaults to `[tenants] delete_grace` (7 days). `grace=none` [keeps the rows until you say otherwise](#deleting-a-tenant), and `grace=0` removes them at once. Sent again with a `grace`, it changes how long a deleted tenant is kept |
| `POST /admin/tenants/{name}/restore` | Brings back a deleted tenant whose rows have not been removed: `200` with the tenant once it is open. A tenant that is open already is a `200` too, and stays as it is. `409` while it is being loaded or removed, and `404` for no such tenant |
| `GET /admin/tenants/{name}/archive` | Everything the tenant holds, as one file: every version of every resource, its files, and its audit trail. See [Tenant archives](tenant-archive.md) |
| `POST /admin/tenants/{name}/archive` | Creates the tenant from such a file: `201` with the tenant once it is served. `?read_only=true` opens it [read-only](#a-read-only-tenant) |
| `GET /admin/metrics` | Per-tenant counters, as above |

`POST /admin/tenants` takes a JSON object. Only `name` is required, and an unknown field is a `400`:

```json
{
  "name": "acme",
  "packages": ["hl7.fhir.uv.ips@1.1.0", "/etc/refhir/packages/acme-profiles"],
  "update_as_create": false,
  "smart": true,
  "health_cards": {"enabled": true, "issuer": "https://cards.example.com"},
  "limits": {"requests_per_second": 200, "burst": 400, "storage_bytes": 53687091200, "connections": 4},
  "public_url": "https://gw.example.com/fhir/acme",
  "smart_trust": null,
  "read_only": false
}
```

`health_cards` is `true`, `false` (the default), or an object with `enabled` and `issuer`.
`issuer` is the address the tenant's SMART Health Cards name as `iss`. Without it, the address is
the tenant's own address plus `/health-cards`. An object with an `issuer` and no `enabled` is a
tenant that issues cards. The issuer must be an `https` address (`http` on a loopback host) with no
user name, query, or fragment. Its trailing slash is dropped. An issuer that is not valid is a
`400`. `PATCH /admin/tenants/{name}` takes the same object. Leave either member out to keep it as
it is, and send `"issuer": null` to take the issuer away:

```bash
curl -X PATCH "$REFHIR/admin/tenants/acme" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' -d '{"health_cards": {"issuer": "https://cards.example.com"}}'
```

Turning cards on or off for a tenant opens it again (a moment of `starting`). `GET /admin/tenants/{name}`
reports `settings.health_cards` as `{"enabled", "issuer"}`. For a tenant that issues cards, it also
reports `health_cards` as `{"kid", "keys"}`. These are the thumbprint of the key that signs, and
of every key its key set holds. Replacing a tenant's key, keeping the cards it signed valid, and the audit trail of both
are described under [a tenant's issuer and keys](health-cards.md#a-tenants-issuer-and-keys).

#### What a tenant takes on disk

`GET /admin/tenants/{name}` answers these sizes under `served`, each a whole number of bytes:

| Field | Metric | What it is |
|-------|--------|------------|
| `storage_bytes` | `refhir_tenant_storage_bytes` | The rows of the document log and the search index, without the Postgres indexes on them, and `object_bytes`. This is what `limits.storage_bytes` is compared with |
| `object_bytes` | `refhir_tenant_object_bytes` | The part of `storage_bytes` that is in the [object store](#files-in-the-object-store). Only with `[objects] backend = "s3"` |
| `disk_bytes` | `refhir_tenant_disk_bytes` | The database disk the tenant's records take: those rows as they lie on disk, and their share of the tables' Postgres indexes. For ordinary records it is about twice `storage_bytes` |
| `audit_bytes` | `refhir_tenant_audit_bytes` | The disk the tenant's audit trail (`audit_log`) takes, with its share of that table's indexes. It is never part of `disk_bytes` |

`storage_measured_seconds_ago` is the age of the first two, and `disk_measured_seconds_ago` the age of
the other two (`refhir_tenant_disk_measured_seconds_ago` in the metrics). A field is absent until its
first measurement.

Asking for one tenant measures them all then. In between, the process measures `storage_bytes` every
`storage_check_interval`, since a limit rests on it. It measures **the disk not at all**. `GET /admin/tenants` and
`/admin/metrics` show the figures of the last time the tenant was asked for, and never measure. To have
the disk of every tenant measured in the background too, set how often:

```toml
[tenants]
disk_check_interval = "24h"
```

Each process keeps its own figures, and starts without any. A replica measures nothing in the background.

`disk_bytes` counts:

- **every version of every resource**, deleted resources included. A delete adds a version and keeps
  the ones before it, so deleting a resource does not make the figure smaller.
- **attachments**, such as the content of a `Binary`, as Postgres stores them. Content in the object
  store takes no database disk and is not counted here: `object_bytes` has it. Postgres compresses
  what it can, and `storage_bytes` counts a large value before compression. So a tenant whose
  records are mostly large values that compress well can have a `disk_bytes` below its
  `storage_bytes`.
- **search rows**, and the Postgres indexes on them and on the document log.

It does not count **installed packages** (those of the release, of `packages`, or of `$install`). It
also does not count the rows a tenant keeps where its search parameters and value set expansions
differ from theirs. So a new tenant with packages and no records reports 0. A conformance resource
written through the FHIR API is a record like any other, and is counted. The request log, usage
counters, jobs, and sign-in state are in neither figure.

**Both are estimates.** Tenants share tables, and Postgres gives the size of a table or an index, not
of one tenant's part of it. ReFHIR counts the tenant's rows, and works out from a sample of them
what they take in the table and in each index. It allows for how full the pages are. The space that
deleted rows leave (when another tenant is removed, for example) is not put on the tenants that
remain. How far off to expect it:

- For one tenant alone in a database, or tenants with records of similar size, it is within a few
  percent of what Postgres reports. The tenants' figures add up to about the tables' size.
- Beside tenants whose records are of a very different size, it was 9% low and 12% high in a test.
  In that test, one tenant's records and search keys were less than half the size of the other's.
- After a large tenant is removed, the figure of one that remains can rise by about a tenth, until
  the tables are rewritten (`VACUUM FULL`, `REINDEX`).
- A type with more than 8,000 versions is sampled. Where a few of them hold a large file and most
  do not, that part of the figure can be off by several percent more.

A measurement reads the entries of the tenant's rows in the smallest indexes, and a bounded number
of the rows themselves. So its time grows with the tenant and not with the tables. On a laptop,
measuring a tenant of 164,000 resource versions and 3.2 million search rows (1.4 GB) took about a
second. It took up to 5 seconds when the rows were not in memory. It holds one of the tenant's connections meanwhile, and
gives up after 30 seconds: the last figures then stay, with their age.

#### Files in the object store

With [`[objects]`](configuration.md#object-storage-objects) set to an S3-compatible store, large
`Binary` content is in the store and not in the database. It counts toward the tenant's
`storage_bytes`, and so toward its limit, by its size as a file. `object_bytes` is that part alone.
It is exact, and it is read from the database: a measurement does not ask the store.

- **An object counts once**, however many resources or versions refer to it. The same content in two
  tenants is an object in each, and counts in each.
- **It counts while it is in the store.** An update or a delete keeps the versions before it, so their
  files count too. An object that no version refers to, such as one whose write failed after the
  upload, counts until [the sweep](configuration.md#consistency) deletes it.
- **Content up to `binary_inline_limit`** is in the database and counts there, with the rows.
- **Content that was in the store before ReFHIR recorded sizes** is counted from the tenant's first
  start on this version. The primary lists the tenant's objects once, in the background, and records
  their sizes. If the store does not answer, it asks again every minute.
- **A deleted tenant's files** are [deleted with its rows](configuration.md#consistency).
- **`$export` files do not count.** They are copies that are [kept for a day](operations.md#export-jobs),
  and an export must not fill the tenant that asks for it.

`disk_bytes` stays the disk of the database. To know what a tenant takes in all, add `object_bytes` to
it.

#### A tenant's packages

A tenant is given its packages when it is made, and can be given more, or newer versions of the
ones it has, later. `PATCH /admin/tenants/{name}` takes `packages`, the whole list, in the form
`POST /admin/tenants` takes it:

```bash
curl -X PATCH "$REFHIR/admin/tenants/acme" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' -d '{"packages": ["/etc/refhir/packages/acme-profiles"]}'
```

What is new or newer in each is installed as a server's `--package` installs it. A newer version
of a package replaces the one the tenant has. A version it has, or one older than it has, is
skipped. The tenant goes on serving meanwhile, and from the answer on serves what was installed.
The list is kept in the tenant's settings as given, and the answer reports it as
`settings.packages`, with the versions the tenant holds as `packages`. The same request again
changes nothing, so it is safe to send at every start of whatever manages the tenants. A package
left out of the list is not taken away.

Every package of the list is read, with what it depends on, before any is installed. A package that
cannot be read (a path that is not there, a `package.json` or resource that does not parse) is a
`422` that names it. Nothing is installed or recorded. A package refused as it is stored is
undone. Any earlier in the same list stay installed, and the `422` names them. The database or the
package registry failing meanwhile is a `503`: ask again. When the
[audit trail](governance.md) is on, a change is recorded there with the subtype `packages`.

A tenant may not be open on the process that answers, for example one that fails to open for a
package that is gone. Its list is checked the same way and kept, and the tenant is opened again at
once with it. A `PATCH` is how such a tenant is put right. A process that serves the tenant
elsewhere opens it again when it hears of the change, which installs the list (a moment of
`starting`).

A directory a tenant lists is read again whenever the tenant is opened. So a newer version put in
its place reaches the tenant at the process's next start, without a request.

#### A tenant's limits

A tenant's `limits` can be changed after it is made, while it is served and with its data left as it
is:

```bash
curl -X PATCH "$REFHIR/admin/tenants/acme" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' -d '{"limits": {"storage_bytes": 200000000}}'
```

A limit left out of the object stays as it is. `null` takes the tenant's own value away, so the
host's default (`[tenants.limits]`, or `connections_per_tenant` for the connections) applies again.
`"limits": null` does that for all four. The values are checked as `POST /admin/tenants` checks
them. A rate, a `burst`, or `connections` that is not above zero is a `422`. A value of another
type, or an unknown limit, is a `400`. Either changes nothing.

The process that has the tenant open applies the change before it answers, and the others when they
hear of it, within moments. Nothing is restarted, and the tenant is not opened again:

- **`storage_bytes`** is held against what the tenant stores at that time, which is measured for it,
  not against the last figure of `storage_check_interval`. Raised, it lets a full tenant take its
  next write. Lowered under what the tenant holds, it refuses new writes with `507` as for any full
  tenant. Nothing is deleted, and reads and deletes go on.
- **`requests_per_second` and `burst`** hold from the next request.
- **`connections`** raised lets the requests that wait for a connection go on. Lowered, it interrupts
  nothing. Requests that hold a connection keep it until they are done, and new ones wait until the
  tenant is under its new share.

The answer, and `GET /admin/tenants/{name}`, report the tenant's own limits as `settings.limits` and
the ones in force, the host's defaults included, as `served.limits`. (The connections a tenant may
hold by the default share are `refhir_tenant_connections_max` in `/admin/metrics`.) When the
[audit trail](governance.md) is on, a change is recorded there with the subtype `limits`.

`{"limits": {}}` changes nothing and is a `200`. A release that cannot change limits answers it with
`400`, so a caller can use it to find out.

#### A tenant's own address

`public_url` is the address the tenant is reached at from outside, when it is not the one
`[tenants] public_url` makes. It is the address where a proxy or gateway in front of the process
serves the tenant. A gateway
that names its servers in a way a tenant name cannot hold (`https://gw.example.com/fhir/acme_1`,
with an underscore) needs one. Give it when you create the tenant, or set or change it later:

```bash
curl -X PATCH "$REFHIR/admin/tenants/acme-1" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' -d '{"public_url": "https://gw.example.com/fhir/acme_1"}'
```

It is written out in full (`{tenant}` is for the host's template only). It must be an absolute
`http` or `https` URL with a host and no user name, query, or fragment. A trailing slash is dropped,
and one that is not valid is a `400` and changes nothing. An address another tenant is reached at
(its own, or the one the template makes for it) is a `409`. `"public_url": null` takes it away, so
the template makes the address again. The tenant's server names it wherever it would name the
template's address. These places are SMART discovery, the token issuer and audience, Bundle and
`/export` links, and the `iss` of its Health Cards. A tenant that issues cards under an `http`
address is logged as a warning, since verifiers accept only `https`. Every process that serves the
tenant serves a change from the tenant's next request on, with no restart. This includes `/sync`
sockets that are already open. When the [audit trail](governance.md) is on, it is recorded there
with the subtype `public-url`. `GET /admin/tenants/{name}` reports the address in effect as
`public_url`, and the tenant's own, when it has one, as `settings.public_url`.

It changes only the address the tenant names, not how a request reaches it. The process still finds
the tenant by its path or host name. So the gateway sends `…/fhir/acme_1/Patient/1` on to
`/t/acme-1/Patient/1` (or to the host `acme-1.{domain}`).

**Moving a tenant does not move what it handed out before.** Health Cards issued before the change
still name the old address as `iss`. A verifier fetches their keys from
`[old address]/health-cards/.well-known/jwks.json`. Keep that path served from the tenant's key set
for as long as those cards are in use. As an alternative, give the tenant a
[Health Cards issuer](health-cards.md#a-tenants-issuer-and-keys) that does not move. Access tokens
already issued keep working. A SMART client should read `/.well-known/smart-configuration` again.
A new authorization's `aud` and a `private_key_jwt` assertion have to name the new address. With
`[smart.oidc]` and no `redirect_uri` of its own, the tenant's sign-in callback is
`[address]/oauth/oidc/callback`, so it moves too. Register the new one with the identity provider
before the change, or sign-ins fail.

#### A trusted authorization server

`smart_trust` names an authorization server whose access tokens the tenant accepts. The tenant
checks each such token and then enforces it as one of its own tokens. Use it when sign-in happens
on another server, for example behind a gateway. Give it when you create the tenant, or set it
later:

```bash
curl -X PATCH "$REFHIR/admin/tenants/acme" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' -d '{"smart_trust": {
    "issuer": "https://auth.example.com/api/auth",
    "jwks_uri": "https://auth.example.com/api/auth/jwks",
    "audience": "https://gw.example.com/fhir/acme",
    "authorization_endpoint": "https://auth.example.com/api/auth/oauth2/authorize",
    "token_endpoint": "https://auth.example.com/api/auth/oauth2/token",
    "revocation_endpoint": "https://auth.example.com/api/auth/oauth2/revoke",
    "scopes_supported": ["openid", "fhirUser", "launch/patient", "patient/*.rs"],
    "capabilities": ["launch-standalone", "client-public", "context-standalone-patient", "permission-v2"]
  }}'
```

| Member | Required | Meaning |
|--------|----------|---------|
| `issuer` | Yes | The `iss` of the tokens. The tenant compares it exactly. |
| `jwks_uri` | Yes | The key set that signs the tokens. It must be `https`, or `http` on a loopback host. |
| `audience` | No | The `aud` that the tokens must name. The default is the tenant's public URL. |
| `authorization_endpoint` | Yes | Named in discovery. |
| `token_endpoint` | Yes | Named in discovery. |
| `revocation_endpoint` | No | Named in discovery. |
| `scopes_supported` | No | Named in discovery. The default is an empty list. |
| `capabilities` | No | Named in discovery. The default is an empty list. |

`"smart_trust": null` removes the setting. A setting that is not valid gets a `400` and changes
nothing. The tenant applies a change from its next request, with no restart. When the
[audit trail](governance.md) is on, the trail records the change with the subtype `smart-trust`.

The tenant accepts a token when all of these are true:

- The token is a JWT signed with `RS256`, `ES256`, or `EdDSA` by a key in the key set. The tenant
  refuses `none` and `HS*`.
- `iss` is `issuer`, and `aud` (a string or a list of strings) names the audience.
- `exp` is in the future and `nbf`, if present, is in the past, with 30 seconds of clock skew.
- `sub`, `client_id`, and `scope` are strings. Each claim has its correct type.
- `scope` has no `system/` scope. A `patient/` scope comes with a `patient` claim.

The tenant then enforces `scope`, `patient`, and `fhirUser` as it enforces its own tokens. It
enforces them on each entry of a batch or transaction, GraphQL, `_include`, `_revinclude`, `_has`,
chains, and conditional writes. It also enforces them on the patient compartment (with `vread` and
history), query-limited scopes, the `deidentified` scope, each `/sync` message and live query, and
MCP. The audit trail records the token's `client_id` and `sub`.

The tenant keeps the key set for one hour. A token with an unknown `kid` makes the tenant fetch the
key set again, at most once in 10 seconds.

A tenant with `smart` off keeps its behavior for a request with no `Authorization` header and no
`access_token`: it serves the request with full access. A request with a credential is different.
If the token fails a check, the tenant answers `401` with
`WWW-Authenticate: Bearer error="invalid_token"`. The tenant never serves such a request as one with
no token. An `Authorization` header that is not a bearer token also gets `401`.

Discovery names the trusted server. `/.well-known/smart-configuration` and the CapabilityStatement's
`rest.security` (the `SMART-on-FHIR` service and the `oauth-uris` extension) give its endpoints,
scopes, and capabilities. They need no token. The tenant does not offer its own `/oauth/*`, and
`/.well-known/oauth-authorization-server` answers `404`.

#### A read-only tenant

`"read_only": true` makes a tenant answer and take no writes. Give it when you create the tenant or
[load it from an archive](tenant-archive.md#load-an-archive), or change it at any time:

```bash
curl -X PATCH "$REFHIR/admin/tenants/acme" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' -d '{"read_only": true}'
```

Reads, searches, `_history`, GraphQL queries, live queries, and operations that only read go on. Every
write is a `403` with an `OperationOutcome`, and writes nothing. That covers REST, each entry of a
`batch`, a whole `transaction`, operations that write, GraphQL mutations, `/sync`, MCP, and a
`Subscription` being created. A write that was being committed when you made the change is committed
before the `PATCH` answers.

The [audit trail](governance.md) goes on recording who reads the tenant, and who tried to write to it.
No audit row is deleted while the tenant is read-only, whatever `[audit] retention_days` says. SMART
clients can still sign in and be registered.

`GET /admin/tenants/{name}` gives the setting under `settings.read_only`. A tenant that takes writes
does not have the member. When the audit trail is on, it records the change with the subtype
`read-only`.

#### Settings and names

With `smart` on, the response also carries the tenant's `registration_token` and the
`confidential` client's secret. This is the only time the API hands them out. They can be made
again from the process's two secrets and the name. A tenant name is lowercase letters, digits, and
`-`, up to 63 characters, and starts with a letter or digit.

#### Deleting a tenant

A delete does these things in order:

1. The tenant is refused new requests (`410`).
2. What it is answering finishes.
3. Every resource it holds is written to `{export_dir}/{tenant}/deleted-{time}.ndjson`, unless
   `export=false`. If that fails, the tenant is not deleted.
4. The registry marks it deleted.
5. Its sockets, background work, and writer lease are given up.
6. The hook, if there is one, is told.

`[tenants] delete_hook` is a URL that is sent a
`POST` with `{"event": "tenant.deleted", "tenant", "deleted_at", "purge_after", "export"}`. Use it
to copy the export somewhere safe, or to tell whatever else holds data for the tenant. Its
answer is reported in the response and is never a reason to undo the deletion. Once a minute, the
primary removes the rows of every deleted tenant whose grace period is over. It removes
[its files in the object store](configuration.md#consistency) before the rows. Until then, the
name stays taken, and `restore` brings the tenant back with everything it held. Once the removal
has begun, `restore` is a `409`.

`grace` says how long a deleted tenant is kept, and you can change your mind:

| Request | What happens to the tenant |
|---------|------|
| `DELETE /admin/tenants/acme?grace=none` | It is closed, and its rows stay until you say otherwise (`"purge_after": null`) |
| `DELETE /admin/tenants/acme?grace=30d`, for a tenant that is already deleted | Its rows are removed 30 days from now, whatever was said before |
| `DELETE /admin/tenants/acme?grace=0`, for a tenant that is already deleted | Its rows are removed now. The answer is `200` with `"status": "removed"` and `removed_rows` |
| `DELETE /admin/tenants/acme`, for a tenant that is already deleted | Nothing changes |

For a tenant that is already deleted, `grace=0` is a `409` and changes nothing while an
[archive](tenant-archive.md) of it is being read. Send it again when the archive is done. A tenant that
is open is closed by `grace=0` in any case, and its rows are removed at once if they can be. If not, the
answer has `"status": "deleted"`, and the primary tries again every minute. So look at `status`, not only
at the `200`, to know that the rows are gone.

To archive a tenant and then remove it:

1. Close it with `grace=none`.
2. [Write the archive](tenant-archive.md#write-an-archive) and store it.
3. Check what you stored.
4. Remove the tenant with `grace=0`.

`status` in the registry (`GET /admin/tenants/{name}`) is `active`, `deleted`, `loading` until a tenant
loaded from an archive is open, or `removing` once its rows are being removed. After a restart a tenant
is `active` while the process is still opening it. `served.status` is `ready` when this process answers
for it.

On a replica, a request that changes tenants is sent on to the primary (`--primary-url`), as a
write is. A standby answers `503` until it has taken over.

`refhir tenant` does the same against the database, without the process. `create` takes the same
settings as flags, except a tenant's own `public_url`, `smart_trust`, and `read_only`, which only the
admin API sets. Archives are written and loaded over the admin API only. `delete` takes the grace period, an export directory, and `--yes`. The processes that serve
every tenant follow what it changes. (It does not open the tenant. So a `create` that names a
package the process cannot install shows up as the tenant being `unavailable`, instead of being
refused.)

### Upgrading

The schema is shared. The first process of the new release that starts migrates it once for every
tenant, however many tenants the database holds. The migrations that touch tenants' rows take them
in turn, each under its own row-level security setting. Start the processes of a
deployment one release at a time as for [any upgrade](migrations.md). The release that added the
registry's settings column adds it with an empty settings object to every tenant that was already
there. Each tenant is served as it was. A tenant given a `public_url` of its own is stored with it.
A process of a release before 0.0.8 cannot read that, and would serve that tenant with none of its
settings. Give tenants their own address only once every process runs 0.0.8 or later. The same holds
for `read_only`: make a tenant read-only only once every process runs a release that has the setting,
because an older one takes writes for it.

# Configuration

## Configuration file

Set `[fhir].version = "r4"` (default) to install that release’s defaults (**hl7.fhir.r4.core@4.0.1** and **hl7.fhir.uv.sdc@4.0.0**) on first startup. They come from [packages.fhir.org](https://packages.fhir.org). The server skips this when they are already in the database. Release archives and container images install them from a prepared file beside the binary, and reach no registry. A binary you built yourself has no such file. The server downloads nothing unless `[conformance].package_download = true`. `[conformance].package_bundle` names another prepared file, or `"off"` to ignore any file. A file that is there but unusable stops the start, once the server has to read a package from it. The server does not read again the packages a database already holds. Add other IGs with `[conformance].packages` (`name@version`, a `.tgz`, or a local folder). A downloaded package must have the name and version that you asked for. When the registry publishes a digest for that version, the package must also match it. See [refhir.toml.example](../refhir.toml.example).

**Production:** [deploy/refhir.production.toml](../deploy/refhir.production.toml) and [deploy/production.md](../deploy/production.md) (Postgres, SMART secrets via env, Helm, and `cargo install --git …`).

Configuration file search order: `./refhir.toml`, `/etc/refhir/refhir.toml`, or `REFHIR_CONFIG`. CLI flags override the file. In containers, set `REFHIR_CONFIG=/etc/refhir/refhir.toml` and mount the file there.

The server refuses to start when a section of the file has a key that it does not know. The error names the key. For a section that it does not know, the server only warns at start-up.

The server warns at start-up when the file holds a secret and other users can read the file. A secret here is a Postgres URL with a password, `dcr_token`, `confidential_secret`, the OIDC `client_secret`, or `admin_token`. To clear the warning, run `chmod 600` on the file, or move the secrets to environment variables.

Other users of the same machine can see command-line flags in the process list. To keep a secret out of the process list, use `--postgres-file`, `--smart-dcr-token-file`, or `--smart-confidential-secret-file`, or set the secret's environment variable. Each secret variable also has a `_FILE` form, such as `REFHIR_POSTGRES_URL_FILE`, that names a file that holds the secret. See [Environment variables](../deploy/production.md#environment-variables-secrets-and-overrides).

`[server].default_page_size` (or `REFHIR_DEFAULT_PAGE_SIZE`, and it has no CLI flag) is how many matches a search `GET` returns on a page when it names no `_count`. It is 100 by default. `0` returns every match in one response. See [FHIR API](fhir-api.md#search).

`[server].allow_unauthenticated` (or `REFHIR_ALLOW_UNAUTHENTICATED=1`, and it has no CLI flag) lets the server start without SMART on a bind other than loopback. Without SMART, every request may read, change, and delete every resource. The server therefore refuses to start that way, unless this setting says that a gateway in front decides who gets through. It then warns at start-up. Off by default. The container image listens on `0.0.0.0`, so running it without SMART needs this too. Unless something in front authenticates, publish the port on `127.0.0.1` (`-p 127.0.0.1:8080:8080`). If a gateway is what makes this safe, give the server a gateway token instead (see [Gateway tokens](#gateway-tokens)). The server then starts without this setting. A host that serves every tenant (`--all-tenants`) without `--smart` also needs one of the two, because a tenant created without `"smart"` has SMART off. A host started with `--smart` but with neither of the two refuses to create a tenant with `"smart": false`. It also does not serve an existing tenant that has SMART off. That tenant answers `503` until you set one of the two.

`[server].gateway_tokens` (or `REFHIR_GATEWAY_TOKENS`, a comma-separated list, and it has no CLI flag) are the secrets of a gateway in front of the server. When any are set, every request to the FHIR listener must carry one of them in the `X-Refhir-Gateway-Token` header. See [Gateway tokens](#gateway-tokens). With the [`X-Refhir-Access`](sync-protocol.md#held-to-what-a-gateway-says) header, the gateway can hold a caller to less than everything.

`[smart].allow_unencrypted_signing_key` (or `REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY=1`, and it has no CLI flag) lets the server store its signing keys in the database without `REFHIR_SIGNING_KEY_PASSPHRASE`. Without the passphrase, a server on a bind other than loopback refuses to start, unless this setting is on. This applies with SMART on, or on a host that serves every tenant. Off by default.

`[smart.oidc]` with SMART off stops the start, because nobody signs in and the provider protects nothing. A host that serves every tenant may set it with SMART off. It then signs in the users of its tenants that have SMART.

`[server].trusted_proxy_hops` above 0 needs `[server].trusted_proxy_peers` on a bind other than loopback. Without it, the server refuses to start. To believe `X-Forwarded-For` on every connection, list `["0.0.0.0/0", "::/0"]`. See [Tell it how many proxies are in front](../deploy/production.md#tell-it-how-many-proxies-are-in-front).

`[server].max_blocking_threads` (or `REFHIR_MAX_BLOCKING_THREADS`) is the most threads that run database and engine work at once. It is 512 by default, which is the Tokio default. `[server].blocking_keep_alive_seconds` (or `REFHIR_BLOCKING_KEEP_ALIVE_SECONDS`) is how long an idle thread of that pool waits for work before it stops. It is 60 by default. Neither has a CLI flag. Before you lower the cap, run a load test. When all the threads are busy, a request waits for a free one.

`[server].max_requests_in_flight` (or `REFHIR_MAX_REQUESTS_IN_FLIGHT`, and it has no CLI flag) is the most requests the server answers at once. By default, it is 8 for each database connection: 64 with the default pool of 8. Above the limit, the server answers `503` at once, with `Retry-After: 1` and an `OperationOutcome` (`transient`). Reads may not take the last quarter of the places, so a write finds a place when searches fill the rest. `0` turns the limit off. The probes are outside the limit. A host that serves every tenant (`--all-tenants`) has one limit for all its tenants. See [Overload](../deploy/production.md#overload).

`[server].max_commits_in_progress` (or `REFHIR_MAX_COMMITS_IN_PROGRESS`) is the most writes in progress at once. By default, it is 32 for each database connection: 256 with the default pool of 8. Above the limit, a write gets `503` at once, with `Retry-After: 1`. `0` turns the limit off. See [Overload](../deploy/production.md#overload).

`[server].max_assumptions` (or `REFHIR_MAX_ASSUMPTIONS`, and it has no CLI flag) is the most [assumptions](fhir-api.md#writes-that-rest-on-what-a-query-returned-assumptions) one write may carry, over REST or `/sync`. Each is a search the write runs when it commits. It is 16 by default. The server refuses a write that carries more with `400`, before any runs. `0` refuses every write that carries one.

`[server].max_request_bytes` (or `REFHIR_MAX_REQUEST_BYTES`, and it has no CLI flag) is the largest request the server takes, in bytes: a REST request's body, or one `/sync` message. It is 33554432 (32 MiB) by default, room for a 10 MB file sent as a `Binary` in JSON. The server refuses a larger request with `413` and an `OperationOutcome` (`too-costly`). A `/sync` message more than twice as large closes the socket (close code 1009). A replica holds a request to the same limit before it sends it to the primary. A host that serves every tenant (`--all-tenants`) applies it to each tenant. A `/sync` client must read messages as large as the limit for a reply that carries a large `Binary`.

`[cluster].commit_bus` (or `REFHIR_COMMIT_BUS`, and it has no CLI flag) sets how a replica hears of the primary's commits. Use it with Postgres only.

| Value | What a replica does |
|-------|---------------------|
| `"database"` (default) | It waits for a Postgres `NOTIFY` from the primary, then reads the commit's index rows from the database. |
| `"primary"` | It gets a note for each commit from the primary over one WebSocket on `--primary-url`, and reads nothing from the database for it. |

With `"primary"`, give every process (primary, standby, and replica) the same cluster secret in `REFHIR_CLUSTER_SECRET`. The secret has 16 characters or more. To make one, run `openssl rand -hex 32`. A process with `"primary"` and no secret does not start. Set the same value of `commit_bus` on every process. See [The commit stream](clustering.md#the-commit-stream).

`[mcp]` sets up the [MCP](mcp.md) endpoint at `/mcp`:

- `enabled` (on by default)
- `writes` (off by default) and `write_types` (the resource types MCP clients may write, needed when `writes` is on)
- `require_basis` (on: a write must say what it was decided on)
- `approval` (on: write tools say they need a person's approval)
- `max_sessions` (1000) and `max_sessions_per_caller` (16)
- `max_watches` (100, the resources one session may subscribe to)
- `session_idle_seconds` (1800)

`[deidentify]` changes what the [de-identified view](fhir-api.md#de-identified-view) hides:

- `data_types` and `types.<Type>.elements` set an action (`remove`, `mask`, `generalise`, or `keep`) for a data type or an element.
- `types.<Type>.free_text` and `types.<Type>.extensions` keep or remove a type's free text and extensions.
- `keep_types` and `keep_extensions` replace the lists of types returned as stored and extensions kept.

A host that serves every tenant applies `[deidentify]` to each tenant.

`[events]` sets up what other systems can follow:

- `feed_endpoint` serves the [change feed](fhir-api.md#change-feed) at `GET /$changes`. It is off by default.
- `view` is `"full"` (the default) or `"deidentified"`. With `"deidentified"`, the feed applies the [de-identified view](fhir-api.md#de-identified-view) to each resource for every caller.
- `sink` is `"none"`. This build has no event sinks, and it refuses any other value.

To keep the pseudonyms of the de-identified feed the same after a restart, set `REFHIR_EVENTS_PSEUDONYM_KEY`. Without it, each start makes a new key.

```toml
[events]
feed_endpoint = true
view = "full"
```

## Gateway tokens

A server without SMART trusts the gateway in front of it to decide who may do what. Without a
gateway token, the server knows that gateway only by where it is on the network. One wrong firewall
rule then opens every record. A gateway token is a secret that the gateway adds to each request, and
that nobody else has. To make a token and set it in the environment, run this command:

```bash
export REFHIR_GATEWAY_TOKENS=$(openssl rand -hex 32)
```

To set it in the file instead, use `[server] gateway_tokens = ["…"]`. The variable replaces the
file's list. `REFHIR_GATEWAY_TOKENS_FILE` names a file that holds what the variable would hold.
Treat the token as you treat a database password, and prefer one of the two variables to the file.

- **What needs it.** Everything that the listener answers needs the token: REST, `/metadata` and
  discovery, GraphQL, MCP, `/sync` and Subscription WebSocket upgrades, a replica's commit stream,
  and the admin API when it has no listener of its own. A request without a correct token gets `401`
  and an `OperationOutcome`. The answer is the same whatever the request asked for, so it does not
  say which tenants, types, or records there are.
- **What does not.** The process's own `/livez`, `/readyz`, and `/healthz` do not need the token, so
  that probes and load balancers can reach them. On a host that serves every tenant, a tenant's own
  probes (`/t/{tenant}/healthz`) need the token, because their answer says whether there is such a
  tenant. A separate admin listener (`[tenants] admin_bind`) is not the FHIR listener. It asks only
  for the admin token.
- **What it is not.** The token says that a request came through the gateway. It does not say who is
  calling. The server checks SMART, the admin token, and the cluster secret as before, and leaves a
  client's `Authorization` header alone. The gateway must remove any `X-Refhir-Gateway-Token` that
  its own callers send. Use TLS, or a network that you trust, between the gateway and the server.
  The token crosses the network with each request.
- **Its form.** A token has 16 characters or more, all ASCII, with no space or comma. The server does
  not start with a token that breaks this rule, or with a `REFHIR_GATEWAY_TOKENS` that is set and
  empty. It compares tokens in constant time, and never logs one. It logs the count of refused
  requests, at most once a minute.

**To replace a token without downtime,** let the server accept both tokens for a while:

1. Add the new token after the old one.
2. Restart each process.
3. Change the gateway to send the new token.
4. Take the old token out.

**With replicas,** give every process the tokens. A replica sends the first token of its own list
to its primary. It sends the token with the writes that it forwards, `/sync` mutations, tenant
changes, and the commit stream. For this reason, when you take the old token out, restart the
replicas before the primary.

## Subscription endpoints (`[features]`)

A Subscription's `rest-hook` sends only to public addresses. These settings say what else it may
reach. You can set them in the file only. See [Subscriptions](fhir-api.md#subscriptions).

| Key | Default | Meaning |
|---|---|---|
| `subscription_allowed_endpoints` | `[]` | Origins that the server sends to, even though they are at a private address. An origin is a scheme, host, and port, such as `"http://ops.internal:3301"`. The server compares it exactly. Use this setting for receivers on your own network. An entry that is not an origin stops the start |
| `subscription_private_endpoints` | `false` | Send to any address at all. Whoever may write a Subscription can then make the server call anything that the server can reach |

## Subscription retries (`[subscriptions]`)

These settings control how the server tries a failed `rest-hook` notification again. For the
delivery guarantees, see [Subscriptions](fhir-api.md#subscriptions).

| Setting | Default | Meaning |
|---|---|---|
| `retry_attempts` | `8` | The attempts in all before the server drops a notification and sets the Subscription's `status` to `error`. The value must be 1 or more. |
| `retry_backoff_ms` | `1500` | The wait after the first three attempts, which the server makes a moment apart. |
| `retry_max_backoff_ms` | `60000` | The longest wait. Each wait is two times longer than the one before it, up to this value. |

The notifications that come after a failed one wait for it, so a high value delays the
Subscription that fails. Other Subscriptions do not wait.

## Transaction limits (`[transaction]`)

Each FHIR request runs in one transaction. A transaction `Bundle` is one transaction, and each entry of a `batch` is one. These limits stop one request from reading or writing without end. `refhir import` has no limits: it writes in batches of its own.

| Setting | Environment variable | Default | What it limits |
| --- | --- | --- | --- |
| `max_rows_read` | `REFHIR_TRANSACTION_MAX_ROWS_READ` | `100000` | Index rows and documents read from storage. |
| `max_bytes_read` | `REFHIR_TRANSACTION_MAX_BYTES_READ` | `67108864` (64 MiB) | Bytes of resource JSON read from storage. |
| `max_read_ranges` | `REFHIR_TRANSACTION_MAX_READ_RANGES` | `16384` | Index ranges that the request read, after the server merges ranges that touch. |
| `max_writes` | `REFHIR_TRANSACTION_MAX_WRITES` | `10000` | Resources that the request creates, updates, or deletes. |

`0` turns a limit off. A request that goes over a limit stops at once and gets `422` with an `OperationOutcome`. The issue code is `too-costly`, and the diagnostics name the limit. To get a large result, page the search with `_count`, or split a large `Bundle`.

The first count of a whole resource type does not count against `max_rows_read`. The server reads it from storage once, and then keeps it in memory.

## Search (`[search]`)

| Setting | Default | Meaning |
|---------|---------|---------|
| `text_rows` | `false` | Write word and trigram rows, and read them for `_text` and `:contains` |

```toml
[search]
text_rows = true
```

With `text_rows = true`:

- Each write adds index rows for the words of the narrative and the trigrams of each string
  parameter value. They are in the same commit as the other index rows.
- `_text` and `:contains` read these rows, also in a live query. `_content` writes no rows and
  checks each resource. All three ignore case and accents. See
  [Searching text](fhir-api.md#searching-text).
- The primary builds the rows of all stored resources when it starts, before it serves requests.
  It builds them again only when the rows are not complete, or when a new release changes how
  they are made. The rows that are stored already are compared 64 MB at a time, so the memory a
  build uses does not grow with the number of resources.
- A SearchParameter that you add or change gets its trigram rows in the same backfill as its
  other rows.

With `text_rows = false`, the server writes no text rows, and these searches check each resource.
A primary that starts with `false` records that the rows are not kept. When you set `true` again,
the next start builds the rows again.

Set the same value on every process of a deployment. A replica reads the rows only if the primary
built them before the replica started.

The rows make the index log larger. Each word, trigram, or overflow row has the same cost as any
other index row. On the XS data set, the rows add 16% to the rows of the index log.

## Upgrading a package

Start the server with a newer version of a package it already holds (`--package ./ig-0.2.0`, `name@0.2.0`, or `[conformance].packages`). It then serves what that version defines. The newest version of a package is the one in force. The same `--package` can therefore stay on every start, and moving to a new release is a change to it.

A newer version replaces the older one. From the moment it is installed, the server serves only what the newer version defines. What the new version leaves out is gone. What it changes is what the server uses from then on. Resources of a type that only the older version defined stay in the database, but the server does not serve them. A version that is written differently but means the same, such as `0.10` for `0.10.0`, replaces the one installed.

The server removes the older version's rows at the next start, not at once. These rows are its profiles, value sets, code systems, search parameters, and what was indexed under a search parameter that only it defined. That is how a replica can go on reading them until it has moved to the new catalog. A server that is given packages with `$install` and is never restarted keeps the older versions stored until it is restarted. None of them is in force. On a database that several tenants share, a tenant gives up the older version the same way. A package the tenants have in common leaves the shared catalog when the last tenant that had it has given it up.

For the package's search parameters:

- One that the new version defines again takes the new definition. If its expression changed, the server indexes the resources already stored again for it before it answers requests (or, for `$install`, before it returns). Every resource written after is indexed with it. One whose type, expression, and targets did not change is not indexed again.
- One whose `code` changed is searched by the new code only. A search that names the old code is refused like any parameter the server does not have (`400`, with the default strict handling). The CapabilityStatement lists the new code.
- One that the new version leaves out is no longer accepted or listed.
- Parameters of other packages are never replaced. A parameter of the new version can have the same resource type and code as a parameter of another package, but another expression. If so, the server refuses the install, and the database stays as it was.

The same holds for a package that another package depends on. Installing one that needs a newer version of it replaces the older version.

A package that replaces an older version counts as installed when it replaces it. That matters only when two packages define the same profile. The server uses the one with more elements. If both have as many, it uses the one installed first.

A replica keeps answering from the catalog it had until the process that installed the package has finished indexing. Only then does it take up the new one. Until then, it still finds the profiles, value sets, and code systems of the replaced version, which stay stored. It also finds the index of a search parameter the new version dropped, so it lists and answers that parameter as before. It answers a parameter whose expression changed from an index that is being rebuilt. A search by it can return a mix of the old and the new until indexing is done. It does not know a parameter the new version adds until that parameter's index is complete.

Installing the same version again, or a version older than the one the server holds, changes nothing. A server that is started again on an earlier release of its package therefore keeps what it has. A new version that cannot be installed leaves the database on the version it had. You can start the server again with either.

## CLI reference

| Flag | Purpose |
|------|---------|
| `--config path` | Config file (also `REFHIR_CONFIG`) |
| `--sqlite path` | SQLite file (default `refhir.sqlite`) |
| `--memory` | SQLite in RAM, with no file (not with `--sqlite` or `--postgres`) |
| `--postgres url` | Postgres (or `REFHIR_POSTGRES_URL`). Not with `--sqlite` or `--memory`. TLS is set in the URL. See [Postgres and TLS](operations.md#postgres-and-tls) |
| `--postgres-file path` | The same, with the URL read from a file (or `REFHIR_POSTGRES_URL_FILE`) |
| `--bind host:port` | Default `127.0.0.1:8080` |
| `--package spec` | FHIR IG. Repeatable. Installed after `[fhir].version` defaults. Directory, `.tgz`, or `name@version`. |
| `--smart` | SMART App Launch 2.2 (`/.well-known/smart-configuration`, `/oauth/*`) |
| `--public-url url` | SMART `issuer` URL (required with `--smart` on non-loopback bind) |
| `--smart-patient id` | Patient for `launch/patient` when no EHR context |
| `--smart-encounter id` | Encounter for EHR launch |
| `--smart-fhir-user Resource/id` | `fhirUser` claim (demo login only) |
| `--oidc-issuer url`, `--oidc-client-id id` | Sign SMART users in through an OpenID Connect provider (secret: `REFHIR_OIDC_CLIENT_SECRET`) |
| `--smart-demo-login` | Testing only: accepts any username and verifies nothing |
| `--references strict\|fhir` | How references are checked on write (`reference_policy` under `[conformance]`). Default `strict`. See [FHIR API](fhir-api.md#reference-checking) |
| `--export-dir path` | Where `$export` writes its NDJSON files (`[export].dir`) |
| `--terminology url` | Pull terminology from this URL into the internal index (`[terminology].urls`). The server pulls after a commit, and at most once a minute. Not consulted per request |
| `--sdc-archiver` | Store completed `QuestionnaireResponse` resources unchanged instead of validating them first. This is the SDC form archiver role (`[features].sdc_archiver`) |
| `--smart-dcr-token token`, `--smart-confidential-secret secret` | Dynamic client registration token and the `confidential` client's secret. In production, prefer `REFHIR_SMART_DCR_TOKEN` and `REFHIR_SMART_CONFIDENTIAL_SECRET` |
| `--smart-dcr-token-file path`, `--smart-confidential-secret-file path` | The same two secrets, read from files, so that they are not in the process list |
| `--version`, `-V` | Print the version and exit |
| `--update-as-create` | Let `PUT [type]/[id]` create a resource under an id the client names (also `[conformance].update_as_create`). Off by default, so the server assigns ids. |
| `--role primary\|standby\|replica` | What this process does next to others on one database (or `REFHIR_ROLE`). Default `primary`. See [Several processes](clustering.md#several-processes-on-one-database) |
| `--standby` | Same as `--role standby` |
| `--primary-url url` | Where a replica sends writes (or `REFHIR_PRIMARY_URL`) |
| `--postgres-read url` | A Postgres hot standby that a replica reads from (or `REFHIR_POSTGRES_READ_URL`) |
| `--db-pool n` | Most Postgres connections (default 8). On SQLite, the read connections next to its one writer (default: the CPU count, at least 4 and at most 16). Or `REFHIR_DB_POOL` |
| `REFHIR_DB_CHECKOUT_TIMEOUT` | The most seconds a request waits for a free database connection (default 5, `0` for no limit). After that, the request gets `503` with `Retry-After: 1`. The SQLite writer always waits |
| `REFHIR_DB_STATEMENT_TIMEOUT` | The most seconds one statement runs on a Postgres pool connection (default 300, `0` for no limit). A package install and a migration have no limit |
| `--tenant name` | The tenant this process serves, in a Postgres database that many tenants share (`tenant` under `[database]`, or `REFHIR_TENANT`). See [Tenants](clustering.md#tenants-on-one-database) |
| `--all-tenants` | Serve every tenant of a shared Postgres database from this process (`serve_all` under `[tenants]`, or `REFHIR_ALL_TENANTS=1`). Not with `--tenant`. See [Many tenants in one process](clustering.md#many-tenants-in-one-process) |
| `--tenant-path-prefix path` | With `--all-tenants`, tenants are at `{path}/{tenant}/…` (`path_prefix` under `[tenants]`). Default `/t`. Empty turns path routing off |
| `--tenant-domain domain` | With `--all-tenants`, tenants are also at `{tenant}.{domain}` (`domain` under `[tenants]`) |
| `--admin-bind host:port` | With `--all-tenants`, serve the admin API and the probes on a listener of their own (`admin_bind` under `[tenants]`) |
| `refhir package-bundle [--out file]` | Prepare the release's FHIR packages ahead of time into one file that a first start installs instead of downloading them. See [Preparing the packages](../deploy/production.md#preparing-the-packages) |
| `refhir tenant create\|list\|show\|delete\|restore\|purge` | Add, list, remove, and bring back the tenants of a shared Postgres database. See [Tenants](clustering.md#tenants-on-one-database) |
| `refhir migrate --status\|--dry-run` | Report the database's schema version and what startup would do to it, without changing anything. See [Schema migrations](migrations.md) |

## Search index (`[search]`)

Tantivy support is experimental. Its settings and behavior can change in a minor release.

ReFHIR answers every search from the database by default. It can also keep a Tantivy index of each
tenant on local disk and answer plain searches from it. Tantivy is in every build and in the release
image, so it needs no build flag and no other service. These settings are in the same `[search]`
table as `text_rows` ([Search](#search-search)).

To turn on the index, set `backend = "tantivy"`:

```toml
[search]
backend = "tantivy"
route = ["token", "string", "reference", "uri", "sort", "total"]
max_lag = "2s"

[search.tantivy]
dir = "/var/lib/refhir/search"
serve = "each"
```

| Setting | Default | Meaning |
|---------|---------|---------|
| `backend` | `"database"` | `"database"` answers every search from the database. `"tantivy"` answers plain searches from the index. |
| `route` | every kind | The kinds of search that can use the index: `token`, `string`, `reference`, `uri`, `date`, `number`, `quantity`, `sort`, and `total`. A search uses the index only when the list has every kind that the search uses. |
| `max_lag` | `"2s"` | How far behind the database the index can be. Past it, searches use the database. Use `500ms` or `2s`. |
| `tantivy.dir` | `"search"` | The directory that holds one directory for each tenant: `default` for a server with one tenant, and `tenant-{name}` for each tenant of an all-tenants host. |
| `tantivy.serve` | `"each"` | Each ReFHIR process holds its own copy, and follows the commits that it applies. This is the only mode now. |

### Which searches use the index

A plain search `GET` uses the index, for example `GET /Observation?code=...` and
`GET /Patient/123/Condition`. These always use the database:

- Live queries on `/sync`, because they need the read set that only the database path records.
- Searches inside a write: conditional create, update, and delete, assumptions, and the entries of
  a transaction or a batch.
- The searches that `_include`, `_revinclude`, a chain, and `_has` run.
- A search that the index cannot answer exactly. The index answers token, string, reference, and
  uri parameters with no modifier, `_id`, `_sort` by the parameters that sort as text, `_total`,
  paging, and the compartment of the request. A date, number, quantity, composite, `near`, `_text`,
  `_content`, `_filter`, a chain, `_has`, and every modifier use the database for now.
- A parameter that reads the referenced resource, such as `patient` on `Observation`
  (`subject.where(resolve() is Patient)`). Search by `subject=Patient/123` to use the index.
- A compartment that a parameter of this kind decides, such as `GET /Patient/123/Encounter`. A
  compartment that also lists the plain parameter, such as `subject` for `Observation` and
  `Condition`, uses the index. This includes the compartment of a patient-scoped token.
- A search when the index is behind by more than `max_lag`, has not caught up after a start, or
  failed five times in a row. After five failures, searches use the database for 30 seconds.
- A request with `X-Refhir-Min-Ts` above the index watermark, after a short wait.

### How the index stays correct

- The index follows the document log and the index log in commit order. It stores its watermark in
  each Tantivy commit, and moves it only after a reader can see that commit. After a restart, it
  continues from the stored watermark.
- The index holds the database's own index keys for each resource, so a key range of the database
  index is a term range of the Tantivy index. The two paths find the same resources in the same
  order.
- ReFHIR builds the query from the parsed search only. The tenant and the compartment of a
  patient-scoped token come from the server, never from the query.
- ReFHIR reads each resource of the page from the database at the index watermark. It checks the
  resource again with the same checks as the database path, and it checks that the version is the
  one the index matched. A failed check sends the request to the database path.
- On the first start, and after a package changes the search parameters or the compartments,
  ReFHIR builds a new copy from the start of the log. The database answers every search until the
  copy has caught up.
- When an all-tenants host purges a deleted tenant, it also deletes the tenant's index directory.
- The audit event of a search records the path as `search path: index` or `search path: database`
  in its outcome description. The request log line has a `search_path` field. Both are present
  only when `backend = "tantivy"`.

### The state of the index

With `backend = "tantivy"`, `GET /healthz?verbose=1` has a `search` part:

| Field | What it is |
| --- | --- |
| `backend` | `tantivy`. |
| `ready` | Whether the index has caught up since the process started. |
| `lag_ms` | How far the index is behind the latest commit: 0 when it holds it. `null` before it is ready. |
| `index_searches` | The plain searches that the index answered since the process started. |
| `fallbacks` | The plain searches that the database answered since the process started. |
| `build_seconds` | The time from the start of the process until the index first caught up. `null` before it is ready. |

The index holds identified data. Protect `tantivy.dir` as you protect the database. Encrypt the
disk, and keep the same retention and backups policy.

## Serving many tenants (`[tenants]`)

Read when the process is started with `--all-tenants`. See
[Many tenants in one process](clustering.md#many-tenants-in-one-process) for what each does.

| Setting | Default | Meaning |
|---------|---------|---------|
| `serve_all` | `false` | Same as `--all-tenants`, or `REFHIR_ALL_TENANTS=1` |
| `path_prefix` | `"/t"` | Tenants are at `{path_prefix}/{tenant}/…`. `""` turns it off |
| `domain` | none | Tenants are at `{tenant}.{domain}` |
| `public_url` | `--public-url` | Each tenant's address: `https://{tenant}.fhir.example.com`, or `https://fhir.example.com/t/{tenant}`, or a base the path prefix is added to. Required unless the bind is loopback. A tenant given an address of its own over the admin API is reached at that instead ([a tenant's own address](clustering.md#a-tenants-own-address)). Health Cards that a tenant issued before its address changed still name the old one as `iss` |
| `admin_token` | none | Bearer token of the admin API, 16 characters or more. Prefer `REFHIR_ADMIN_TOKEN`. Without one, the admin API refuses everything. If a [gateway token](#gateway-tokens) is set, the admin API on the public listener also needs it |
| `admin_bind` | none | A listener of its own for `/admin` and the probes. The public listener then does not serve `/admin` |
| `allow_row_security_bypass` | `false` | Let an all-tenants host run as a superuser or `BYPASSRLS` role, which row-level security does not bind (`REFHIR_ALLOW_ROW_SECURITY_BYPASS`) |
| `connections_per_tenant` | half of `--db-pool` | Pool connections one tenant may hold at once |
| `warm_up` | `true` | A primary makes what a new tenant starts from when it starts (see [How long a new tenant takes](clustering.md#how-long-a-new-tenant-takes)). `REFHIR_TENANTS_WARM_UP=0` turns it off |
| `delete_grace` | `"7d"` | How long a deleted tenant's rows are kept (`30s`, `15m`, `24h`, or `7d`), when the request to delete it does not say. To keep the rows of one until you say otherwise, [send `grace=none`](clustering.md#deleting-a-tenant) |
| `export_on_delete` | `true` | Write a tenant's resources out before it is deleted |
| `delete_hook` | none | A URL sent a `POST` when a tenant is deleted |
| `storage_check_interval` | `"5m"` | How often each tenant's storage (`storage_bytes`) is measured |
| `disk_check_interval` | none | How often [each tenant's disk](clustering.md#what-a-tenant-takes-on-disk) (`disk_bytes` and `audit_bytes`) is measured in the background. When it is not set, the disk is measured only when a tenant is asked for (`GET /admin/tenants/{name}`) |
| `limits.requests_per_second`, `limits.burst`, `limits.storage_bytes`, `limits.connections` | none | The limits of a tenant that sets none of its own |

With `--all-tenants`:

- `--db-pool` defaults to 16.
- `[health_cards] key_file` is refused. Each tenant signs with a key of its own, from `health_cards`
  at creation. Its issuer and its replaced keys are set per tenant
  [over the admin API](health-cards.md#a-tenants-issuer-and-keys). `[health_cards]` `issuer` and
  `extra_keys_file` are not read.
- What `--smart`, `--update-as-create`, and `--package` say are the defaults and the packages for
  every tenant. A tenant's own settings add to them.

## Object storage (`[objects]`)

By default, `$export` writes its files to `[export].dir` and a `Binary` keeps its content in the
database. To keep export files and large `Binary` content in an object store instead, set
`backend = "s3"`.

ReFHIR does not depend on AWS. It speaks the S3 API, signed with AWS Signature V4, through its own
signer. Any store that accepts that API works. Examples are AWS S3, Cloudflare R2, Backblaze B2,
Wasabi, Garage, SeaweedFS, MinIO, and Ceph.

```toml
[objects]
backend = "s3"                            # default "local"
endpoint = "https://objects.example.net"  # unset means AWS S3
region = "auto"                           # part of the signature
bucket = "refhir-prod"
prefix = "{tenant}/"
binary_inline_limit = "256KiB"
```

| Setting | Default | Meaning |
|---------|---------|---------|
| `backend` | `"local"` | `"local"` keeps export files in `[export].dir` and `Binary` content in the database. `"s3"` uses an S3-compatible store |
| `endpoint` | none | The URL of the store, with `http://` or `https://`. Requests then use path-style addresses (`https://host/bucket/key`). Without an endpoint, ReFHIR uses AWS S3 with virtual-hosted addresses |
| `region` | `"us-east-1"` | The region in the signature. Some stores need a set value, such as `"auto"` for R2 |
| `bucket` | none | The bucket. Required with `backend = "s3"` |
| `prefix` | `"{tenant}/"` | Put before every key. `{tenant}` becomes the tenant's name, or `default` for a server with no tenants. With `--all-tenants`, the prefix must hold `{tenant}` |
| `binary_inline_limit` | `"256KiB"` | `Binary` content larger than this goes to the store. Use a number of bytes, or `KiB`, `MiB`, or `GiB` |
| `redirect` | `true` | A read of a `Binary` file is a `307` redirect to a signed URL. With `false`, ReFHIR sends the bytes itself |
| `sweep_interval` | `"24h"` | How often the primary deletes orphaned `Binary` objects. `"0s"` turns the sweep off |
| `sweep_grace` | `"1h"` | How old an orphaned object must be before the sweep deletes it |

The other `[objects]` settings are refused with `backend = "local"`, so that a missing `backend`
line does not go unseen.

**Keys come only from the environment.** Set `REFHIR_S3_ACCESS_KEY_ID` and
`REFHIR_S3_SECRET_ACCESS_KEY`, and `REFHIR_S3_SESSION_TOKEN` for temporary keys. The `AWS_*` names
also work. Do not put keys in the configuration file.

**A page reads at most about 32 MiB of `Binary` content from the store.** This applies to a
search, a history, and any other answer with more than one resource. After that limit, each `Binary`
on the page comes back without `data`, with the `SUBSETTED` tag in `meta.tag`. To get the content
of such a `Binary`, read it by its id. A read of one `Binary` always includes its content.

`REFHIR_S3_ENDPOINT` and `REFHIR_S3_REGION` override `endpoint` and `region`. The file overrides
`AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL`, `AWS_REGION`, and `AWS_DEFAULT_REGION`. The same
variables set the store for an `s3://` package registry.

### What a store must support

A store works with ReFHIR if it accepts these S3 operations with AWS Signature V4:

- `PutObject` and multipart upload (`CreateMultipartUpload`, `UploadPart`,
  `CompleteMultipartUpload`, and `AbortMultipartUpload`), for large export files. Parts are 8 MiB.
- `GetObject` and `DeleteObject`.
- `ListObjectsV2`, for the sweep and for the removal of old export files.
- Presigned `GET` URLs (Signature V4 in the query string). This one is optional. Without it, set
  `redirect = false`. ReFHIR then sends the bytes itself, and the export status lists no URLs.

The key needs these permissions on the bucket: `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`,
`s3:ListBucket`, and `s3:AbortMultipartUpload`. Use a bucket policy and server-side encryption for
each deployment.

### Object keys

| Object | Key |
|--------|-----|
| `Binary` content | `{prefix}binary/{SHA-256 of the content}` |
| Export file | `{prefix}export/{job}.ndjson` |

`Binary` content is stored under its SHA-256, so the same content is stored once. A stored `Binary`
holds the hash in an extension on `data`
(`https://refhir.dev/StructureDefinition/object-sha256`) instead of the content. Clients never see
this extension. Every read puts the content back. To change `prefix`, move the objects to the new
keys first.

### Consistency

- **Export.** The job writes the file to the local `[export].dir` first, sends it to the store, and
  then marks the job complete. If the store does not answer, the job sends the file again, up to
  five attempts over about 15 seconds. Then the job fails.
- **`Binary`.** ReFHIR stores the content first, and then commits the `Binary`. If the store does
  not answer, the write fails with `503`, and nothing is committed. A reader never sees a reference
  to an object that does not exist.
- **Sweep.** An object that no version of any `Binary` refers to is an orphan, for example after a
  commit that failed. The primary deletes orphans older than `sweep_grace`. It reads every `Binary`
  version in the database to find the references. On a large database, keep `sweep_interval`
  long.
- **Sizes.** The database records the size of each `Binary` object after its upload and before the
  commit. It removes the record when the sweep deletes the object. Each sweep also compares the
  records with the store, so an object that you add or remove yourself is counted right after the next
  one. With the sweep off, an object that you delete yourself goes on counting. These sizes are
  part of [what a tenant stores](clustering.md#files-in-the-object-store).
- **A deleted tenant.** Its objects (`Binary` content and export files) are deleted when its rows are
  removed. That is at the end of the grace period, or at once with `grace=0`. They go first. If the
  store does not answer, the rows stay too, and the primary tries again a minute later.
  `refhir tenant purge` and `refhir tenant delete --grace 0` do the same. Give them the server's
  configuration file and the keys of the store. The objects stay in the bucket if `prefix` has no
  `{tenant}`, because other tenants may use them. They also stay if the command has no `[objects]`
  settings. Both cases are reported.
- **Import.** `refhir import` uses the same `[objects]` settings. It stores large `Binary` content
  before each commit, as the server does.

### Replicas

A replica reads `Binary` content from the store too, so give it the same `[objects]` settings and
keys as the primary.

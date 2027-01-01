---
title: Environment variables
description: Every REFHIR_ environment variable the server reads, what it does, and when to use it.
---

The server reads these variables at startup. Where a setting also exists in the configuration file or
as a flag, the order is: the file, then the environment, then the command line, with each later
source overriding the one before. Use the environment for secrets and for values that change
between deployments, so they stay out of the config file.

To keep a secret out of the environment too, add `_FILE` to its name and set that variable to the
path of a file that holds the secret. The server reads the file and drops the line ending after the
value. Set one of the two variables, not both. These variables have a `_FILE` form:
`REFHIR_POSTGRES_URL_FILE`, `REFHIR_SMART_DCR_TOKEN_FILE`, `REFHIR_SMART_CONFIDENTIAL_SECRET_FILE`,
`REFHIR_OIDC_CLIENT_SECRET_FILE`, `REFHIR_SIGNING_KEY_PASSPHRASE_FILE`, `REFHIR_ADMIN_TOKEN_FILE`,
`REFHIR_AUDIT_KEY_FILE`, `REFHIR_CLUSTER_SECRET_FILE`, `REFHIR_GATEWAY_TOKENS_FILE`, and
`REFHIR_EVENTS_PSEUDONYM_KEY_FILE`.

## Server and database

| Variable | What it does |
|---|---|
| `REFHIR_CONFIG` | Path to the configuration file. Without it the server looks for `./refhir.toml`, then `/etc/refhir/refhir.toml`. |
| `REFHIR_POSTGRES_URL` | The Postgres connection URL. Overrides `[database].postgres_url`. TLS is chosen in the URL: with no `sslmode` there is no TLS. |
| `REFHIR_POSTGRES_URL_FILE` | The path of a file that holds the Postgres connection URL, in place of `REFHIR_POSTGRES_URL`. |
| `REFHIR_PUBLIC_URL` | The server's public URL, used as the SMART issuer. Overrides `[server].public_url`. Required for SMART on a non-loopback bind. |
| `REFHIR_ROLE` | `primary`, `standby` or `replica`. The same as `--role`. See [Several processes](/docs/operate/clustering/). |
| `REFHIR_PRIMARY_URL` | Where a replica sends writes. The same as `--primary-url`. |
| `REFHIR_POSTGRES_READ_URL` | A Postgres hot standby that a replica reads from. The same as `--postgres-read`. It also has a `_FILE` form. |
| `REFHIR_POSTGRES_READ_POLL_MS` | How often, in milliseconds, a replica with `--postgres-read` checks the standby's watermark. The default is 25. Overrides `[cluster].postgres_read_poll_ms`. |
| `REFHIR_COMMIT_BUS` | How a replica hears of the primary's commits: `database` (the default) or `primary`, a stream from the primary. Postgres only. Set the same value on every process. Overrides `[cluster].commit_bus`. There is no flag. See [The commit stream](/docs/operate/clustering/#the-commit-stream). |
| `REFHIR_CLUSTER_SECRET` | The secret that the processes use on the commit stream: 16 characters or more, the same on every process. Make one with `openssl rand -hex 32`. Required with `REFHIR_COMMIT_BUS=primary`. Treat it as a database password, and keep it out of the config file. |
| `REFHIR_DB_POOL` | A positive number: the most Postgres connections (default 8), or on SQLite the read connections next to the one writer (default: the CPU count, from 4 to 16). The same as `--db-pool`. |
| `REFHIR_DB_CHECKOUT_TIMEOUT` | The most seconds a request waits for a free database connection. The default is 5, and `0` means no limit. After that, the request gets `503` with `Retry-After: 1`. The SQLite writer always waits. There is no flag. |
| `REFHIR_DB_STATEMENT_TIMEOUT` | The most seconds one statement runs on a Postgres pool connection. The default is 300, and `0` means no limit. A package install and a migration have no limit. There is no flag. |
| `REFHIR_TENANT` | The tenant this process serves, in a Postgres database that many tenants share. The same as `--tenant`, and `[database].tenant`. Create tenants with `refhir tenant create`. See [Tenants](/docs/operate/clustering/#tenants-on-one-database). |
| `REFHIR_ALL_TENANTS` | `1` serves every tenant of a shared Postgres database from this process. The same as `--all-tenants`, and `[tenants].serve_all`. Not with `REFHIR_TENANT`. See [Many tenants in one process](/docs/operate/clustering/#many-tenants-in-one-process). |
| `REFHIR_TENANTS_WARM_UP` | `0`, `false`, `no` or `off` stops a primary that serves every tenant from making the packages and catalogs a new tenant starts from when it starts. On by default. The same as `[tenants].warm_up`. See [How long a new tenant takes](/docs/operate/clustering/#how-long-a-new-tenant-takes). |
| `REFHIR_ADMIN_TOKEN` | The bearer token of the tenant admin API (`/admin/tenants`). Without one the admin API refuses everything, and the server will not start with one shorter than 16 characters. The same as `[tenants].admin_token`; prefer the variable, and treat the token as a database password. |
| `REFHIR_ALLOW_ROW_SECURITY_BYPASS` | `1` lets a process that serves every tenant run as a superuser or a role with `BYPASSRLS`, which row-level security does not keep to one tenant. Without it such a process refuses to start. The same as `[tenants].allow_row_security_bypass`. |
| `REFHIR_DEFAULT_PAGE_SIZE` | How many matches a search `GET` returns on a page when it names no `_count`, with a `next` link for the rest. The default is 100, and `0` returns every match in one response. Overrides `[server].default_page_size`. There is no flag. |
| `REFHIR_MAX_ASSUMPTIONS` | The most assumptions one write may carry: queries the server runs again when the write commits, refusing it if a result changed. The default is 16; a write with more is refused with `400`, and `0` refuses every write that carries one. Overrides `[server].max_assumptions`. There is no flag. |
| `REFHIR_MAX_REQUEST_BYTES` | The largest request the server takes, in bytes: a REST request's body or one `/sync` message. The default is 33554432 (32 MiB), room for a 10 MB file as a `Binary` in JSON; a larger request is refused with `413` (`too-costly`). Overrides `[server].max_request_bytes`. There is no flag. |
| `REFHIR_ALLOW_UNAUTHENTICATED` | `1` lets the server start without SMART on a bind other than loopback, where anyone who reaches it may read, change and delete every resource. Set it only when a gateway in front decides who gets through, or when the port is published on this machine only (`docker run -p 127.0.0.1:8080:8080`). Without it, or `REFHIR_GATEWAY_TOKENS`, such a server refuses to start, and a server of every tenant (`REFHIR_ALL_TENANTS`) that has SMART on does not serve a tenant that has it off. The same as `[server].allow_unauthenticated`. There is no flag. |
| `REFHIR_GATEWAY_TOKENS` | The secrets of a gateway in front of the server, separated by commas: 16 characters or more each. Every request must then carry one in the `X-Refhir-Gateway-Token` header, except to `/livez`, `/readyz` and `/healthz`, and a server without SMART may listen beyond loopback without `REFHIR_ALLOW_UNAUTHENTICATED`. Give two while you replace one. Overrides `[server].gateway_tokens`. There is no flag. Treat them as database passwords. See [Gateway tokens](/docs/reference/configuration/#gateway-tokens). |
| `REFHIR_MAX_BLOCKING_THREADS` | The most threads that run database and engine work at once. The default is 512. Overrides `[server].max_blocking_threads`. There is no flag. |
| `REFHIR_BLOCKING_KEEP_ALIVE_SECONDS` | How long an idle thread of that pool waits for work before it stops. The default is 60. Overrides `[server].blocking_keep_alive_seconds`. There is no flag. |
| `REFHIR_MAX_REQUESTS_IN_FLIGHT` | The most requests the server answers at once. The default is 8 for each database connection, so 64 with the default pool. Above it, a request gets `503` at once, with `Retry-After: 1` and an `OperationOutcome` (`transient`). Reads may not take the last quarter of the places. `0` turns the limit off. `/livez`, `/readyz` and `/healthz` are outside it. Overrides `[server].max_requests_in_flight`. There is no flag. |
| `REFHIR_MAX_COMMITS_IN_PROGRESS` | The most writes in progress at once. The default is 32 for each database connection, so 256 with the default pool. Above it, a write gets `503` at once, with `Retry-After: 1` and an `OperationOutcome` (`transient`). `0` turns the limit off. Overrides `[server].max_commits_in_progress`. There is no flag. |
| `REFHIR_TRANSACTION_MAX_ROWS_READ` | The most index rows and documents one request reads from storage. The default is 100000. Past it, the request gets `422` with an `OperationOutcome` (`too-costly`). `0` turns the limit off. Overrides `[transaction].max_rows_read`. There is no flag. |
| `REFHIR_TRANSACTION_MAX_BYTES_READ` | The most bytes of resource JSON one request reads from storage. The default is 67108864 (64 MiB). `0` turns the limit off. Overrides `[transaction].max_bytes_read`. There is no flag. |
| `REFHIR_TRANSACTION_MAX_READ_RANGES` | The most index ranges one request reads, after ranges that touch are merged. The default is 16384. `0` turns the limit off. Overrides `[transaction].max_read_ranges`. There is no flag. |
| `REFHIR_TRANSACTION_MAX_WRITES` | The most resources one request creates, updates, or deletes. The default is 10000. `0` turns the limit off. Overrides `[transaction].max_writes`. There is no flag. |
| `REFHIR_UPDATE_AS_CREATE` | Set to `true` to let `PUT [type]/[id]` create a resource under the id the client names. The same as `--update-as-create`. |
| `REFHIR_SEARCH_WORK_HEADER` | `1` adds the `x-refhir-search-work` header to each search response, with the index rows and documents the search read. For profiling only: the counts include rows outside the caller's access. |

## Packages

| Variable | What it does |
|---|---|
| `REFHIR_PACKAGE_DOWNLOAD` | `true` lets the server download FHIR packages: the release defaults when there is no prepared file, `name@version` entries of `[conformance].packages`, and `$install`. Off by default, so nothing is downloaded unless it is set. |
| `REFHIR_PACKAGE_REGISTRY` | Where FHIR packages are downloaded from once downloading is on: a registry or mirror URL, or `s3://bucket/prefix`. The default is `https://packages.fhir.org`. |
| `REFHIR_PACKAGE_BUNDLE` | The file of prepared packages (made by `refhir package-bundle`) that a first start installs. Found beside the binary when unset; `off` says not to look. A file that is named and is not there, or that is there and unusable, stops the start. |
| `REFHIR_PACKAGE_CACHE` | The on-disk cache for downloaded packages. Without it the cache is `package-cache` next to the SQLite file, or `.refhir/packages` for an in-memory or Postgres database (`.refhir/packages/<tenant>` for a tenant). |
| `REFHIR_SKIP_DEFAULT_PACKAGES` | Skips installing the release's default packages, so the server knows no resource types until you add a package with `--package`. Not for production. |
| `REFHIR_S3_ACCESS_KEY_ID` | The access key for an `s3://` package source and for `[objects] backend = "s3"`. |
| `REFHIR_S3_SECRET_ACCESS_KEY` | The secret key for an `s3://` package source and for `[objects] backend = "s3"`. |
| `REFHIR_S3_SESSION_TOKEN` | The session token, for temporary keys. `AWS_SESSION_TOKEN` is read too. |
| `REFHIR_S3_ENDPOINT` | The store's URL, for S3-compatible stores. `AWS_ENDPOINT_URL_S3` and `AWS_ENDPOINT_URL` are read too. It overrides `endpoint` in `[objects]`. |
| `REFHIR_S3_REGION` | Part of the request signature. The default is `us-east-1`; some stores want another value, for example `auto` for R2. `AWS_REGION` and `AWS_DEFAULT_REGION` are read too. It overrides `region` in `[objects]`. |

See [Production deployment](/docs/operate/production/#package-source) for building your own package
bundle.

## SMART and sign-in

| Variable | What it does |
|---|---|
| `REFHIR_SMART_DCR_TOKEN` | The initial access token for `POST /oauth/register`. If it is not set the server generates one and prints it once, only when standard error is a terminal. |
| `REFHIR_SMART_CONFIDENTIAL_SECRET` | The secret for the built-in `confidential` client. |
| `REFHIR_OIDC_ISSUER` | The OpenID Connect issuer. Overrides `[smart.oidc].issuer`. |
| `REFHIR_OIDC_CLIENT_ID` | The OpenID Connect client id. Overrides `[smart.oidc].client_id`. |
| `REFHIR_OIDC_CLIENT_SECRET` | The OpenID Connect client secret. Keep it out of the config file. |
| `REFHIR_SIGNING_KEY_PASSPHRASE` | Encrypts the SMART signing key, and a tenant's Health Cards keys, stored in the database. With SMART on, or on a tenant host, a server on a non-loopback bind refuses to start without it. Losing or changing it makes the stored keys unreadable. |
| `REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY` | `1` lets a server on a non-loopback bind store its signing keys without `REFHIR_SIGNING_KEY_PASSPHRASE`. The same as `[smart].allow_unencrypted_signing_key`. There is no flag. |
| `REFHIR_ALLOW_REMOTE_DEMO_LOGIN` | Lets `demo_login` run on a non-loopback bind. For throwaway test servers only. |

Set the DCR token and the confidential secret explicitly whenever you run a standby or a replica: a
generated value changes on every restart, and those roles refuse to start without both pinned. See
[Register a SMART app](/docs/guides/register-smart-app/).

## Health cards

| Variable | What it does |
|---|---|
| `REFHIR_HEALTH_CARDS_KEY_FILE` | The PEM file with the key that signs SMART Health Cards: an unencrypted PKCS#8 private key on P-256. Overrides `[health_cards].key_file`. Without a key the server issues no cards. See [Health cards](/docs/guides/health-cards/). |
| `REFHIR_HEALTH_CARDS_ISSUER` | The address cards name as their issuer (`iss`), in place of `[public_url]/health-cards`: `https` (or loopback `http`), no query or fragment, a trailing slash dropped. Set but empty is refused, and so is a value with no key file. Overrides `[health_cards].issuer`. See [An issuer of your own](/docs/guides/health-cards/#an-issuer-of-your-own). |
| `REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE` | A JWKS file of public keys that the card key set publishes beside the signing key, so cards a replaced key signed still verify. A file with a private member is refused. Overrides `[health_cards].extra_keys_file`. See [Keep a replaced key public](/docs/guides/health-cards/#keep-a-replaced-key-public). |

## Audit

| Variable | What it does |
|---|---|
| `REFHIR_AUDIT_KEY` | The key for the audit trail's hash chain: at least 16 bytes, for example `openssl rand -hex 32`, the same on every server and kept outside the database. Without it the chain catches mistakes but proves nothing against someone who can write the database. `GET /_audit/verify` checks it. |

## Events

| Variable | What it does |
|---|---|
| `REFHIR_EVENTS_PSEUDONYM_KEY` | The key for the pseudonyms of the de-identified change feed. With it, a pseudonym stays the same after a restart. Without it, each start makes a new key. See [Change feed](/docs/guides/fhir-api/#change-feed). |

# SMART Health Links host

A host for [SMART Health Links](https://hl7.org/fhir/uv/smart-health-cards-and-links/links-specification.html).
It stores encrypted files and answers whoever opens a link. It does not belong to ReFHIR and does
not talk to it. A sender app fetches a patient's summary from ReFHIR, encrypts it, and puts the
encrypted file here. For how the pieces fit, see [SMART Health Links](../docs/health-links.md).

The host never has a key. A file arrives encrypted, and the host keeps it and hands it out as it
came. So a host that is broken into holds nothing that can be read.

It is a [Hono](https://hono.dev) server written in TypeScript. It keeps its links in Postgres, or in a
SQLite file for one machine with no database server. It is meant to be left running. It limits how
often it may be asked, and it clears away what has ended. It logs what happened without logging
anything that opens a link. It says whether it is ready, and it stops without dropping what it is
answering. Several copies can run against one database.

## Start it

### With Docker Compose, and HTTPS that looks after itself

This starts the host with [Postgres](https://www.postgresql.org) behind it and
[Caddy](https://caddyserver.com) in front. Caddy gets and renews a certificate for your domain.

1. Point a DNS name at the machine.
2. Open ports 80 and 443.
3. In the `deploy` directory, make a `.env` file:

   ```bash
   DOMAIN=links.example.org
   ADMIN_TOKEN=<a secret: openssl rand -base64 32>
   POSTGRES_PASSWORD=<another: openssl rand -hex 32>
   ```

4. Start it:

   ```bash
   docker compose up -d
   ```

The links and their files are in the `pg-data` volume. Back up the database.

Caddy answers `404` for `/admin/*`, `/metrics`, `/healthz`, and `/readyz`, which only the operator
calls. So the admin API and the probes are not open to the internet. The container health check
calls the host directly, and not through Caddy. Call the admin API from the machine itself, through
the compose network:

```bash
docker compose exec caddy wget -qO- --header "Authorization: Bearer $ADMIN_TOKEN" \
  http://link-host:8090/admin/clients
```

To open it to the addresses that you manage the host from, edit `deploy/Caddyfile`. The file says
how. Then set `MANAGEMENT_ALLOW` to the same addresses.

### With Docker Compose, on one machine, with no database server

`deploy/compose.sqlite.yaml` is the same, but the host keeps its links in a SQLite file in a
volume, and there is no Postgres. It needs `DOMAIN` and `ADMIN_TOKEN` in the `.env` file, and no
password:

```bash
docker compose -f compose.sqlite.yaml up -d
```

For what that is and is not good for, see [Choosing a database](#choosing-a-database).

### As a container

```bash
docker build -t refhir-link-host .
docker run -d -p 127.0.0.1:8090:8090 \
  -e DATABASE_URL=postgres://user:password@db.example:5432/links \
  -e ADMIN_TOKEN=<a secret of 16 characters or more> \
  -e PUBLIC_URL=https://links.example.org \
  -e TRUST_PROXY=1 \
  refhir-link-host
```

The container keeps nothing on its own disk, so you can replace, scale, and restart it freely. The
host makes the schema on first start. With SQLite it is the same, but use `-v links:/data` and
`-e DATABASE_URL=sqlite:///data/links.db` in place of the Postgres address.

The host does not serve HTTPS, so it has to sit behind a proxy that does (Caddy, nginx, or a load
balancer). `PUBLIC_URL` is the address that the proxy is reached at. The port is published on
`127.0.0.1` only, so the proxy on the same machine reaches it and the internet does not. A caller
that could reach the host around the proxy would skip the proxy's HTTPS and limits. `TRUST_PROXY=1`
says that there is one proxy in front. So the host counts callers by the address that the proxy saw,
and not by the proxy's own address. The host believes that from a proxy on a loopback or private
address, or from the proxies named in `TRUSTED_PROXIES`.

### From a checkout

To try it on your own machine:

```bash
npm ci && npm run build
ADMIN_TOKEN=<a secret of 16 characters or more> HOST=127.0.0.1 DATABASE_URL=sqlite:links.db node dist/server.js
```

It listens on `http://localhost:8090` and makes links for that address. It keeps them in `links.db`.
With `STORE=memory` in place of `DATABASE_URL`, it keeps them in memory, and they are lost when it
stops. `node dist/server.js --check` reads the settings, makes sure that the database can be
written, and stops. It is a good last step of a deploy.

## Make a link

The sender holds an `ADMIN_TOKEN`, or the token of one of the [clients](#who-may-make-links). It
makes a link and puts the encrypted file on it. Then it builds the `shlink:/` address from the
manifest URL and its own key. `docs/examples/share-summary.mjs` in the ReFHIR repository does all of
it.

| Request | What it does |
|---|---|
| `POST /shl` | Makes a link. Needs `Authorization: Bearer <token>`. The optional JSON body has `passcode` (up to 64 characters), `attempts` (how many wrong passcodes, 1 to 20, default 5), and `expiresAt` (seconds since 1970). Answers `{id, manifestUrl, manageToken, expiresAt, passcodeRequired}`. Without `expiresAt`, a link lasts 30 days. Put `expiresAt` in the link's own `exp`. |
| `POST /shl/{id}/file?contentType=...` | Puts the encrypted file on the link. Needs the link's `manageToken`. The body is the file, a compact JWE. The manifest gives the file this `contentType`. It is `application/fhir+json` unless you name another. |
| `GET /shl` | The links that the calling client made, newest first. Needs the client's token. Takes `limit` (1 to 1000, default 100) and `before`. Answers `{links, next}`, with each link's `id`, `manifestUrl`, `createdAt`, `expiresAt`, `endedAt`, `active`, `passcodeRequired`, and `files`. `manifestUrl` is the link's address, so keep the answer out of logs as you would the address itself. The answer holds no `manageToken` and no key. `next` is the `before` of the next page. It is left out on the last page. |
| `GET /shl/{id}/access` | Who has asked, and when. Needs the link's `manageToken`, or the token of the client that made the link, and no one else's. Answers `{access, expiresAt, active}`. Kept for 30 days after the link ends. |
| `DELETE /shl/{id}` | Switches the link off, and deletes its files at once. Needs the `manageToken`, or the token of the client that made the link. |

The request a receiver makes needs nothing but the link:

| Request | What it does |
|---|---|
| `POST /shl/{id}` | The manifest. A JSON body of `recipient`, and `passcode` and `embeddedLengthMax` when they apply. Answers `{files: [...]}`. Each file has its `contentType` and a `location` to fetch it from. Or it has the file itself in `embedded`, when it fits in the receiver's `embeddedLengthMax` and in the host's own caps (`MAX_EMBEDDED_BYTES`, `MAX_EMBEDDED_TOTAL_BYTES`). |
| `GET /shl/{id}/file/{file}?ticket=...` | One file, to whoever holds the ticket the manifest gave. A ticket lasts a minute. |
| `GET /shl/{id}?recipient=...` | The file itself, for a link with the `U` flag: no passcode, and one file. |

And the ones for whoever runs the host:

| Request | What it does |
|---|---|
| `GET /healthz` | `200` when it is up. |
| `GET /readyz` | `200` when it can take work: it can write to its database and is not stopping. `503` otherwise. The host checks the database at most once a second. Probes in that second get the same answer. Point a balancer at this one. |
| `GET /metrics` | Counts, in the Prometheus text format. Needs `Authorization: Bearer <METRICS_TOKEN>`. It is `404` when there is no `METRICS_TOKEN`. |

Each entry of an access list gives `recipient` (who asked, as the caller wrote it), `at`, and the
`outcome` (`opened` or `wrong-passcode`). Unless `RECORD_CLIENT_INFO` is `false`, it also gives the
`ip` and `userAgent` that the request came from.

The answers that an operator meets:

- `400`: a request that cannot be read.
- `401`: a token or a passcode that is wrong. A passcode refusal says `remainingAttempts`.
- `403`: an address or a hook that refuses.
- `404`: a link that has expired, been switched off, or never existed. The three look alike.
- `409`: a link that is full.
- `413`: a body that is too large, or a file that would take a client over `MAX_STORED_BYTES`.
- `429`: too many requests, or a client that has `MAX_LIVE_LINKS` live links already.
- `503`: a host that is busy or stopping.

A `429` for too many requests and a `503` say in `Retry-After` how long to wait.

## Settings

You set the command with environment variables. The host reports every mistake at once, and it does
not start.

### What it needs

| Setting | |
|---|---|
| `DATABASE_URL` | Where links are kept. A Postgres address is `postgres://user:password@host:5432/database`. For a Postgres that insists on TLS, add `?sslmode=require`. A SQLite file is `sqlite:///data/links.db` for an absolute path, and `sqlite:links.db` for a path from where the host is run. The kind of address says which database it is. Required, unless `STORE=memory`. |
| `ADMIN_TOKEN` | A secret of 16 characters or more. It lets a caller make links, as the client named `admin`. It also manages the [clients](#who-may-make-links) kept in the database, at `/admin/clients`. Either this or `CLIENTS_FILE` is required. Without this, there is no `/admin/clients`. |
| `CLIENTS_FILE` | A JSON file of [clients](#who-may-make-links), for a small host that does not manage its clients over the API. Read when the host starts. |
| `PUBLIC_URL` | The address that the host is reached at. The links that it makes point to this address. It has to be `https`, except for `localhost`. Required, unless `HOST` is `127.0.0.1`, `::1`, or `localhost`. Then it is that address. |

### Network

| Setting | |
|---|---|
| `HOST` | The address to listen on. Default `0.0.0.0`. |
| `PORT` | The port to listen on. Default `8090`. |
| `TRUST_PROXY` | How many proxies are in front, so that the host counts callers by their address and not the proxy's. Default `0`. The host takes the address that many places from the right of `X-Forwarded-For`, which is the part that each proxy writes. It does this only for a request whose direct peer is in `TRUSTED_PROXIES`. When `PUBLIC_URL` is `https` and this is `0`, the host logs a warning when it starts. It also logs a warning once when a request comes with `X-Forwarded-For` and this is `0`. Behind a proxy with `TRUST_PROXY=0`, every caller counts as the proxy. So all callers share one rate limit and one shut-out. |
| `TRUSTED_PROXIES` | The addresses and ranges of the proxy that connects to the host, comma-separated (`10.0.0.5`, `172.16.0.0/12`, `fd00::/8`). The host believes `X-Forwarded-For` only from them. A caller that reaches the host some other way is counted by its own address, whatever it writes. Default, when `TRUST_PROXY` is set: loopback and the private ranges (`127.0.0.0/8`, `::1`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`). The host says this default when it starts. When the host shares a private network with anything else, name the proxy. |
| `CORS_ORIGINS` | The pages that may call what a receiver calls, comma-separated. Default `*`, so a viewer in a browser works anywhere. |
| `MANAGEMENT_CORS_ORIGINS` | The pages that may call what the owner of a link calls. Default none: a browser on another site cannot make a link. |
| `MANAGEMENT_ALLOW` | Addresses and ranges, comma-separated (`203.0.113.10, 10.0.0.0/8`). Links may be made, filled, read about, or switched off only from them. Default any. |
| `HEADERS_TIMEOUT_SECONDS`, `REQUEST_TIMEOUT_SECONDS` | How long a connection may take to send its headers, and the whole request. Default 10 and 120. |

The host does not serve HTTPS itself. Something in front of it does. In the compose file, that is
Caddy. Elsewhere, it is a load balancer, an ingress, or the platform's own router.

### The database

| Setting | |
|---|---|
| `AUTO_MIGRATE` | Make and update the schema when the host starts. Default `true`. Processes that start together take turns, so it is run once. With `false`, the host does not start on a database that has no schema. `refhir-link-host migrate` makes the schema. |
| `DATABASE_POOL_MAX` | Postgres: the most connections to open. Default 10. |
| `DATABASE_WAIT_SECONDS` | Postgres: how long to wait for the database to be there when the host starts, as it is when both come up together. Default 30. |
| `STORE` | `memory` keeps links in memory, which a restart loses. It is for trying the host out. You need not give the other two, `postgres` and `sqlite`. Each is an error if it is not the kind of `DATABASE_URL`. |
| `TICKET_SECRET` | Signs the one-minute tickets that give out files. Default: made once and kept in the database, so that every copy of the host agrees on it. |

### Links and files

| Setting | |
|---|---|
| `DEFAULT_LIFETIME_DAYS`, `MAX_LIFETIME_DAYS` | How long a link lasts when it is not told, and the longest it may be asked to. Default 30 and 365. |
| `DEFAULT_ATTEMPTS`, `MAX_ATTEMPTS` | Wrong passcodes a link allows, and the most a sender may ask for. Default 5 and 20. |
| `MAX_FILE_BYTES`, `MAX_FILES_PER_LINK` | The largest file, and the most files on a link. Default 10 MB and 10. |
| `MAX_LIVE_LINKS`, `MAX_STORED_BYTES` | The most live links one client may have, and the most bytes of files its links may hold together. Default 1000 and 1 GiB (1073741824). A link that has expired or been switched off does not count as a live link. Its files count toward the bytes until the host deletes them. The host deletes them at once when the link is switched off, and at the next sweep when it expires. The host refuses more, with a `429` for a link and a `413` for a file. `0` is no limit. Links made at the same moment may go a few over `MAX_LIVE_LINKS`. Files put at the same moment do not go over `MAX_STORED_BYTES`. |
| `MAX_EMBEDDED_BYTES`, `MAX_EMBEDDED_TOTAL_BYTES` | The largest file that a manifest embeds, and the most bytes of files that one manifest embeds together. These apply whatever `embeddedLengthMax` the receiver asks for. The manifest gives each other file as a `location`. Default 512 KiB (524288) and 1 MiB (1048576). `0` embeds nothing. These caps bound the memory that one manifest request uses. |
| `REQUIRE_PASSCODE` | `true` makes every link need a passcode. |
| `ALLOWED_CONTENT_TYPES` | The media types of file the host keeps, comma-separated, such as `application/fhir+json,application/smart-health-card`. Default any. |
| `RETENTION_DAYS` | How long a record is kept after its link ends, so that its owner can still read who asked. Default 30. The encrypted files go when the link ends. |
| `SWEEP_INTERVAL_MINUTES` | How often it clears away what has ended. Default 10. `0` turns it off. Only one copy of the host on a database schema does it at a time. |

### Limits

Each is a number of requests, and `0` allows any number. Each copy of the host counts all of them on
its own. A caller is counted by its address, or for IPv6 by the `/64` that it is in. So the many
addresses of one network are one caller.

| Setting | |
|---|---|
| `RATE_LIMIT_PUBLIC` | What a receiver may ask in a minute, from one address. Default 120. |
| `RATE_LIMIT_PER_LINK` | What anyone may ask of one link in a minute. Default 60. This bounds the work of checking passcodes. |
| `RATE_LIMIT_MANAGEMENT` | What an owner may ask in a minute, from one address. Default 300. |
| `RATE_LIMIT_CREATE` | The links one client may make in a minute. Default 60. |
| `RATE_LIMIT_AUTH_FAILURES` | Wrong tokens from one address in five minutes before the address is shut out of what needs a token. The shut-out lasts for the rest of the five minutes, even with the right token. Default 10. A shut-out is never forgotten early. When the host already counts 10,000 addresses, it counts each new address together with the others of its network. That network is the `/24` of an IPv4 address, or the `/48` of an IPv6 address. So a flood of new addresses shuts out only its own networks. Callers from other networks keep their access. `shl_rate_limit_overflow_total` counts the requests that the host counts this way. |
| `MAX_CONCURRENT` | Requests at once. More are told to come back. Default 200. |
| `MAX_CONCURRENT_UPLOADS` | File uploads at once. More are told to come back. Default 8. |

### Logging, counts and stopping

| Setting | |
|---|---|
| `LOG_REQUESTS` | `false` stops the line for each request. Events (a link made, ended, or refused) are always logged. |
| `RECORD_CLIENT_INFO` | `false` keeps the address and the browser of whoever asks out of the access list. It also keeps the address and the `recipient` out of the log lines and the events (`onEvent`). So no caller's address and no recipient's name is written anywhere but the access list's `recipient`. Default `true`. |
| `METRICS_TOKEN` | Turns on `/metrics`. |
| `SHUTDOWN_DELAY_SECONDS` | After `SIGTERM`, how long to go on answering before the host stops listening. During this time, it says that it is not ready, so that a balancer has seen it. Default 0. |
| `SHUTDOWN_GRACE_SECONDS` | Then how long to wait for what is being answered. Default 10. |

`refhir-link-host --help` lists the commands. `refhir-link-host new-token` makes a token and its
hash for a clients file. `migrate` brings the schema up to date. `backup <file>` copies a SQLite
database (see below).

## Choosing a database

| | Postgres | SQLite |
|---|---|---|
| Good for | A host you run for others, on more than one machine, or one that may grow | One machine, no database server, the least to run |
| Copies of the host | Any number, on any machines | Several on one machine, such as the new one and the old during a deploy |
| A guess at a passcode | Counted in a transaction that holds the link's row | Counted once between copies. A change that finds the link changed under it is run again |
| Where it lives | The database server | A file, and the `-wal` and `-shm` files beside it, on a disk of the machine |
| Back it up with | `pg_dump`, or whatever backs up your other databases | `refhir-link-host backup <file>` |

A few things to know before choosing SQLite:

- **One machine, a disk of its own.** SQLite cannot lock a file on a network disk (NFS, SMB) safely.
  So the file has to be on the machine's own disk, or on a volume attached to it.
- **It is Node's own SQLite**, the built-in `node:sqlite`. It needs Node 22.13 or later, and Node
  still calls it experimental. Nothing is installed with it. The host's output is JSON, so the host
  leaves out Node's warning about this. This note takes its place.
- **A write holds up the whole process while it is made**, which is short. It also holds up the
  process while it waits for a write that another copy is making. It waits for at most five seconds,
  and then the caller is told to try again. It is one writer at a time, so it is not for a great many
  writes at once. A link host does not make that many writes. A link is written when it is made,
  filled, opened, and ended.
- **Do not copy the database file to back it up** while the host is running. Some of what it holds
  is in the `-wal` file beside it. `refhir-link-host backup /data/backup.db` writes a copy of the
  whole database at one moment, while the host goes on writing. A host can start on that copy. Under
  Compose, run
  `docker compose -f compose.sqlite.yaml exec link-host node dist/server.js backup /data/backup.db`,
  then `docker compose cp link-host:/data/backup.db .`.

The host does not move links from one database to the other for you. Links are short-lived, so the
usual way is to start the new host beside the old one. Make new links there, and switch the old host
off when its links have ended.

## Who may make links

A host that several apps or projects share gives each its own **client**. A client has a name, a
token, the limits that its links keep to, and the addresses that it calls from. A client's links are
its own. It lists them, reads their access lists, and switches them off. It can do none of that to
another client's links. Clients come from two places, and the host uses both.

### Over the API

The admin token (`ADMIN_TOKEN`) manages the clients kept in the database. A change is in force
at once, in every copy of the host, and needs no restart. This is because the host looks up a token
in the database each time it is presented.

| Request | What it does |
|---|---|
| `POST /admin/clients` | Makes a client. The JSON body has `name`, and optionally the [settings](#what-a-client-may-be-given) below. `name` is required. It has letters, digits, and `. _ : @ -`, up to 100, and the first is a letter or digit. The logs and each link use it to name the client that made them. Answers `201` with the client and its `token`, **which is shown this once**. The host keeps only a hash of it. |
| `GET /admin/clients` | Every client, oldest first, with the clients from the host's settings first. A client has a `source`, `api` or `config`. A token, or the hash of one, is never in the answer. |
| `GET /admin/clients/{id}` | One client. |
| `PATCH /admin/clients/{id}` | Changes what the body names. A setting set to `null` is taken away, so the client has the host's own again. The name can be changed. Answers the client. |
| `POST /admin/clients/{id}/rotate` | Gives the client a new `token`, shown once. The host refuses the old token from that moment. The client keeps its links. |
| `DELETE /admin/clients/{id}` | Revokes the client. The host refuses its token from that moment. `204`. Its links keep working until they end, and their owners keep their own tokens. With `?endLinks=true`, the client's live links are switched off too, up to 500 a call. The answer is then `200` with `{endedLinks, more}`. While `more` is `true`, make the same request again. You can make it again after the client is gone. It is `404` only when there is nothing left of the client. |

A name belongs to one client, so a second client with it is a `409`. The name is free again once its
client is revoked. The id of a client is `cl_` and 22 characters. The host keeps the client's links
under this id, and the other requests name the client by it.

```bash
curl -s -X POST https://links.example.org/admin/clients \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -d '{"name": "clinic-app", "allow": ["203.0.113.0/24"], "maxLifetimeDays": 30,
       "maxFilesPerLink": 2, "allowedContentTypes": ["application/fhir+json"]}'
```

The admin API is for whoever runs the host. So `MANAGEMENT_ALLOW` limits where it may be called
from, and `MANAGEMENT_CORS_ORIGINS` limits which pages may call it. Under the compose files, Caddy
does not pass `/admin/*` on from the internet at all. So make the request above from the machine, as
[above](#with-docker-compose-and-https-that-looks-after-itself), until you open it to your address.
A client's token does not open the admin API. The admin token does not open a client's links,
because it is for managing clients.

### What a client may be given

The same settings go in the body of `POST` and `PATCH`, and in the clients file. A misspelled
setting is an error, and the host does not ignore it.

- `allow`: a list of addresses and ranges. The client's token is accepted only from them. A right
  token from anywhere else is a `403`.
- `defaultLifetimeDays`, `maxLifetimeDays`, `defaultAttempts`, `maxAttempts`, `maxFileBytes`,
  `maxFilesPerLink`, `maxLiveLinks`, `maxStoredBytes`, `requirePasscode`: the limits of
  `DEFAULT_LIFETIME_DAYS`, `MAX_LIFETIME_DAYS`, `DEFAULT_ATTEMPTS`, `MAX_ATTEMPTS`, `MAX_FILE_BYTES`,
  `MAX_FILES_PER_LINK`, `MAX_LIVE_LINKS`, `MAX_STORED_BYTES`, and `REQUIRE_PASSCODE`, for this
  client alone.
- `allowedContentTypes`: the media types of file its links may hold. A file of another type is a
  `400`. This is in addition to `ALLOWED_CONTENT_TYPES`, which limits every client. So a file has to
  pass both. A link keeps the list that it was made with.

Rate limits are the host's: `RATE_LIMIT_CREATE` counts the links each client makes in a minute.

### In a file

For one machine with a few senders that do not change, use a clients file. It is a JSON file named
by `CLIENTS_FILE`, and it needs no admin API:

```json
{
  "clients": [
    {
      "name": "ehr",
      "tokenHash": "sha256:5d41402abc4b2a76b9719d911017c592...",
      "allow": ["203.0.113.10"],
      "maxLifetimeDays": 90,
      "defaultLifetimeDays": 30,
      "requirePasscode": true,
      "maxFilesPerLink": 2
    },
    { "name": "patient-portal", "token": "a secret of 16 characters or more" }
  ]
}
```

- The logs and each link use `name` to name the client that made them.
- Give `token`, or `tokenHash`, which is `sha256:` and the SHA-256 of the token in hex.
  `refhir-link-host new-token` prints a token and its hash. Give the client the token, and keep the
  hash. The host checks a token against its hash and does not keep it.
- The rest are the settings above.

The file is read when the host starts, so a change to it needs a restart. To revoke a client, take
it out of the file and restart the host.

### How the two combine

- **Both are in force together.** The host first compares a token with `ADMIN_TOKEN` and the clients
  of the file, which are in memory. Then it asks the database. A client is one or the other, and
  `GET /admin/clients` says which.
- **The file's win.** A name that is in the file, or is `admin`, cannot be made over the API (a
  `409`). So a name never belongs to two clients, and a link never says that two clients made it.
- **The file is not changed over the API.** A client of the file can be listed and read. A request
  to change, rotate, or revoke it is a `409` that says to change it where it was set.
- **Links belong to a client by its id**, or by its name for a client of the file. So an API client
  and a file client cannot see each other's links. Neither can see the links of the admin token.
- **Clients of the database are shared by every copy of the host** on that database. A host that is
  started with no clients in the database has only the file's clients.
- **A database from before clients were kept** is brought up to date when the host starts. Each
  link already there is given to the client named by who made it (`created_by`). So a client of the
  file keeps its links.

The links that a client made stay when it is revoked. So a link that a recipient was given keeps
working until it ends. To end the links with the client, revoke it with `?endLinks=true`.

## What it protects, and what it does not

- **The data.** A host holds ciphertext and never the key, which is only in the link. A host that is
  taken over can delete links or hand out garbage, which a receiver's decryption rejects. It cannot
  read anything.
- **The link.** Its address is 256 random bits. A passcode is stored hashed, and its attempts are
  counted. A link that has expired, been switched off, or never existed answers alike. The files go
  as soon as it ends. A guess at a passcode is counted in a transaction that holds the link's row. So
  it is counted once, however many copies of the host receive guesses together.
- **The tokens.** They are compared in constant time and tried against every client alike. A caller
  who keeps getting one wrong is shut out. Nothing that opens a link is ever logged. A log names a
  link by its first eight characters.
- **The host.** Requests, headers, bodies, time, and concurrency are all limited. Every answer says
  not to be cached. The host refuses a file that is not shaped as the specification asks. That shape
  is a compact JWE whose protected header says `alg` `dir` and `enc` `A256GCM`, with a 96-bit IV and
  a 128-bit tag. The host has no key, so it cannot tell ciphertext from other data of that shape.

Things it cannot do, which are for the sender and the deployment:

- **Who is asking.** A recipient is whatever the caller wrote, and the specification does not let a
  host check it. The access list adds the address and the browser. A passcode sent another way is
  what keeps the wrong person out. A deployment that does know its recipients can check them
  ([hooks](#change-what-it-does)).
- **Whoever has the link.** A link is a key. Give it a short life. When it passes through places that
  you do not control, give it a passcode. Switch it off when it is done.
- **What the host can see.** It learns that a link was opened, when, how large the file is, and the
  address that asked. It does not learn what was in the file.

## Run it for real

- **Serve it over HTTPS**, from Caddy as above or any proxy. A receiver does not open a link to an
  address that is not `https`.
- **Say how many proxies there are** with `TRUST_PROXY`, and which they are with `TRUSTED_PROXIES`.
  Without the first, every caller looks like the proxy, and one noisy caller uses up the limit of
  all callers. Without the second, any loopback or private address is taken for a proxy.
- **Let only the proxy reach the host.** Publish its port on `127.0.0.1`, or keep it on a private
  network as the compose files do. A caller that reaches it directly skips the proxy's HTTPS.
- **Keep the admin API, `/metrics`, and the probes off the internet.** The compose files' Caddy
  answers `404` for them. Elsewhere, block them at the proxy. `MANAGEMENT_ALLOW` can also limit the
  admin API, but it does not cover `/metrics` or the probes.
- **Back up the database**, with `pg_dump` or `refhir-link-host backup`. It holds each link's settings
  and its encrypted files. It holds no key and nothing readable.
- **Limit its memory.** The compose files set `mem_limit: 1g` and `NODE_OPTIONS=--max-old-space-size=768`.
  The host holds each file in memory while it receives or sends it. For uploads, allow about
  `MAX_CONCURRENT_UPLOADS` × `MAX_FILE_BYTES` × 3 of memory, or lower `MAX_CONCURRENT_UPLOADS`.
- **Run several copies**, and replace them whenever you like. A new copy may start before the old one
  stops, and they share the one database. With Postgres, they can be on any machines. With SQLite,
  they must be on the one machine. Each copy counts limits on its own, so a caller may ask each copy
  its share.
- **Keep the database apart from the FHIR server's.** Give it a database, a user, and a password of
  its own, or a SQLite file that the FHIR server cannot reach. A host that holds only ciphertext is a
  much smaller thing to lose.
- **Watch it.** Point the balancer at `/readyz`. Read the log, which is a JSON line for each thing
  that happened. Scrape `/metrics`:

  | Series | |
  |---|---|
  | `shl_requests_total{route,status}` | Requests, by what they asked for. |
  | `shl_links_created_total`, `shl_files_stored_total`, `shl_files_served_total` | Work done. |
  | `shl_manifest_total{outcome}` | `opened`, `wrong_passcode`, `passcode_required`, `denied`, `not_found`. A rise in `wrong_passcode` is someone guessing. |
  | `shl_links_ended_total{reason}` | Links that ended by `attempts` or `revoked`. |
  | `shl_rate_limited_total{bucket}`, `shl_refused_total{reason}` | Requests that were turned away, and why: `address`, `live-links`, `stored-bytes`. |
  | `shl_rate_limit_overflow_total{bucket}` | Requests counted by their network because the limiter was full. A rise means a flood of new addresses. |
  | `shl_links_live`, `shl_stored_bytes` | Live links, and the bytes of all stored files, as of the last sweep. |
  | `shl_in_flight` | Requests being answered. |

- **Plan the database.** A client keeps at most `MAX_STORED_BYTES` of files on at most
  `MAX_LIVE_LINKS` live links. These are 1 GiB and 1000 unless you say otherwise. So a token that
  leaks fills that much and no more. Plan for that many bytes for each client. Keep `RETENTION_DAYS`
  and the lifetimes short enough that ended links clear. Watch `shl_stored_bytes`.

## Change what it does

The command is a thin shell around a library. When a deployment needs more than settings, use the
library:

```ts
import { createHost, listen, postgresStore, sqliteStore } from '@haihq/refhir-link-host';

const store = process.env.DATABASE_URL
  ? await postgresStore({ url: process.env.DATABASE_URL })
  : await sqliteStore({ path: './links.db' });
const host = await createHost({
  store,
  adminToken,
  publicUrl: 'https://links.example.org',
  trustProxy: 1,
  // Only people the directory knows may open a link.
  authorizeManifest: async ({ recipient, request }) => directory.knows(request.headers.get('x-viewer-token')),
  onEvent: (event) => audit.write(event),
});
await listen(host, { port: 8090, hostname: '0.0.0.0' });
```

`createHost` returns a `Host`. Its `app` is a [Hono](https://hono.dev) app, so `host.app.fetch` is a
function from a web `Request` to a `Response`. It is tested on Node, and `listen` uses Node. It needs
Node's `crypto` and `net` modules. Where there is no Node socket to read the caller's address from,
it needs a `remoteAddress` option. A `Host` also has `sweep()`, `drain()`, and `store`. You can mount
the whole app inside a larger Hono app with `parent.route('/', host.app)`.

Most settings above are an option of the same name in camel case (`maxFileBytes`, `trustProxy`,
`corsOrigins`, `requirePasscode`). These are the exceptions:

- Lifetimes and times are in seconds (`defaultLifetimeSeconds`, `maxLifetimeSeconds`,
  `retainSeconds`, `sweepIntervalSeconds`).
- `clients` is the list itself, and not a file.
- `adminToken` is `ADMIN_TOKEN`, and turns on `/admin/clients`.
- `rateLimits` is an object of `public`, `perLink`, `management`, `create`, and `authFailures`.
- The database, logging, and stopping belong to the command.

Besides those, there are these options:

| Option | |
|---|---|
| `authenticate(request, { ip })` | Says who is making a link, by returning a client (`{ name, ...limits }`) or `null`. It takes the place of `adminToken` and `clients`. A token that it does not know is still looked up among the clients made over the admin API. It is asked again for requests that list, read about, or switch off a client's links. So it has to answer `null` for a token that it does not know, and not throw. Use it to take a token from your own identity provider. |
| `authorizeCreate({ client, options, ip, request })` | Returns `false`, or `{ allow: false, status, error }`, to refuse a link before it is made. |
| `authorizeManifest({ link, recipient, ip, request })` | The same, for a receiver. It runs before a passcode is looked at, so it does not use up an attempt. `link` says who made it and when it ends, and nothing that opens it. A hook that throws refuses. This is the place to require that a recipient is who the directory says. |
| `onEvent(event)` | Told of `link.created`, `file.stored`, `manifest.opened`, `manifest.denied`, `file.served`, `link.ended`, and `client.refused`. For the admin API, it is also told of `client.created`, `client.changed`, `client.rotated`, and `client.revoked`. These say the client's `clientId` and `client` name, and never a token. Each event has `type`, `at`, and the whole link `id`, which a log never has. With `recordClientInfo: false`, an event has no `ip` and no `recipient`. Use it for an audit trail, or to tell the owner that their link was opened. A failure here does not fail the request. |
| `logger(entry)` | Gets each log line as an object. Without one the library logs only errors. |
| `store` | Where links are kept: `postgresStore({ url })`, `sqliteStore({ path })`, or `memoryStore()` for trying out. Required. |
| `remoteAddress(c)` | The address a request came from, where it is not a Node request. |
| `now()` | The time in milliseconds, for tests. |

A store is an object of a few methods. [`src/types.ts`](src/types.ts) lists them with what each
promises. A store keeps a link, reads it, changes it in a transaction on that link, keeps a file, and
clears away what has ended. The Postgres store is [`src/store/postgres.ts`](src/store/postgres.ts),
and the SQLite store is [`src/store/sqlite.ts`](src/store/sqlite.ts). The schemas are in
[`migrations`](migrations). Any database that can do an update in a transaction can be a store. Some
databases cannot hold a link while a change runs, as SQLite cannot. Such a store can check at the end
that the link is as the change saw it. If it is not, the store runs the change again.

## License

Apache-2.0, like the rest of ReFHIR.

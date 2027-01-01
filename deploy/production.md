# Production deployment

## Golden config

Start from [refhir.production.toml](refhir.production.toml). It covers Postgres, the public SMART URL, R4 defaults through `[fhir].version`, and optional IGs in `packages`.

Mount it as `/etc/refhir/refhir.toml` or set `REFHIR_CONFIG`.

### Environment variables (secrets and overrides)

| Variable | Purpose |
|----------|---------|
| `REFHIR_CONFIG` | Path to `refhir.toml` |
| `REFHIR_POSTGRES_URL` | Overrides `[database].postgres_url` when set |
| `REFHIR_PUBLIC_URL` | Overrides `[server].public_url` when set |
| `REFHIR_SMART_DCR_TOKEN` | Bearer token for `POST /oauth/register` |
| `REFHIR_SMART_CONFIDENTIAL_SECRET` | Secret for built-in `confidential` SMART client |
| `REFHIR_OIDC_ISSUER` | Overrides `[smart.oidc].issuer` |
| `REFHIR_OIDC_CLIENT_ID` | Overrides `[smart.oidc].client_id` |
| `REFHIR_OIDC_CLIENT_SECRET` | OpenID Connect client secret (keep out of the config file) |
| `REFHIR_PACKAGE_REGISTRY` | Package source: a registry or mirror URL, or `s3://bucket/prefix` (default `https://packages.fhir.org`). See Package source |
| `REFHIR_PACKAGE_CACHE` | On-disk cache for downloaded `.tgz` packages |
| `REFHIR_SIGNING_KEY_PASSPHRASE` | Encrypts the SMART signing key, and a tenant's Health Cards keys, stored in the database. With SMART on, or on a tenant host, a server on a non-loopback bind refuses to start without it. Losing or changing it makes the stored keys unreadable. The server then refuses to start rather than replace them |
| `REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY` | `1` stores the signing keys unencrypted on a non-loopback bind (`[smart] allow_unencrypted_signing_key`). Use it only when the database is protected in another way |
| `REFHIR_ALLOW_REMOTE_DEMO_LOGIN` | Lets `demo_login` run on a non-loopback bind. Without it, the server refuses this. Use it only on throwaway test servers |

When you pass a CLI flag explicitly, it still overrides the file.

Pass secrets in environment variables or in files, not in command-line flags. Other users of the
same machine can see flags such as `--postgres` and `--smart-confidential-secret` in the process
list. To read a secret from a file, add `_FILE` to its variable name, and set that variable to the
file's path. For example, set `REFHIR_POSTGRES_URL_FILE=/run/secrets/postgres-url`. The flags
`--postgres-file`, `--smart-dcr-token-file`, and `--smart-confidential-secret-file` do the same. Set
the variable or its `_FILE` form, not both.

To make a passphrase, run `openssl rand -hex 32`. Keep the passphrase in your secret store. Run
`chmod 600` on a config file that holds a secret, so that only the server's user can read it. The
server warns at start-up when other users can read such a file or the Health Cards key file.

### Kubernetes example

ConfigMap: non-secret `refhir.toml` (bind, `fhir.version`, `packages`, and `public_url`).

Secret:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: refhir-secrets
stringData:
  REFHIR_POSTGRES_URL: postgresql://refhir:...@postgres:5432/refhir?sslmode=verify-full&sslrootcert=/etc/refhir-pg-tls/ca.crt
  REFHIR_SMART_DCR_TOKEN: "..."
  REFHIR_SMART_CONFIDENTIAL_SECRET: "..."
  REFHIR_OIDC_CLIENT_SECRET: "..."
  REFHIR_SIGNING_KEY_PASSPHRASE: "..."
```

Deployment `envFrom`:

```yaml
envFrom:
  - secretRef:
      name: refhir-secrets
env:
  - name: REFHIR_CONFIG
    value: /etc/refhir/refhir.toml
```

Mount the CA that signed the Postgres certificate (a ConfigMap or Secret) at the `sslrootcert` path.
Do not mount it under `/etc/refhir`, because the config ConfigMap occupies that path. The Helm chart
does this for you. `--set database.tlsSecret=<secret with ca.crt>` mounts that Secret at
`/etc/refhir-pg-tls`. With `verify-full`, the certificate must be valid for the host name in the
URL. For CloudNativePG, its server certificate holds the `-rw` Service name and its namespaced
forms. Use the one you connect with. `sslmode=require` encrypts but does not verify the server. A
URL with no `sslmode` does not use TLS at all. For production, use `verify-full`. ReFHIR supports
client certificates (`sslcert` and `sslkey`) for servers that require them. Details:
[Postgres and TLS](../docs/operations.md#postgres-and-tls).

Helm chart: [helm/refhir](helm/refhir/README.md) (`values.yaml` and an optional `secretEnv`).

## Rate limits, quotas, metering, and audit

The [governance guide](../docs/governance.md#rate-limits-quotas-metering-and-audit) says what each setting does. This section says what to decide when you run it. [refhir.production.toml](refhir.production.toml) turns the rate limit on and leaves quotas for you to size.

### Tell it how many proxies are in front

Per-address limits, the failed-sign-in limit, and the audit trail all need the client's address. Behind a load balancer or ingress, the connection's address is the proxy's. As a result, **every client shares one bucket** until `[server] trusted_proxy_hops` says how many proxies to believe. Count the hops that append to `X-Forwarded-For`. A Kubernetes ingress is 1. A cloud load balancer in front of an ingress is 2.

Also say where the proxies connect from, with `[server] trusted_proxy_peers = ["10.0.0.0/8"]` (the Helm value is `server.trustedProxyPeers`). ReFHIR then believes `X-Forwarded-For` only on a connection from one of those networks. Without it, a client that reaches the server directly (for example, through a node port or a pod address) can write the header itself. That client gets a fresh bucket for every address it invents. It can also burn another address's failed-sign-in allowance by naming it. On a non-loopback bind, ReFHIR refuses to start when hops are set and peers are not. On a loopback bind, it warns. If only your proxies can reach the server and you want to believe every connection, list `["0.0.0.0/0", "::/0"]`.

Check it rather than trusting your count. Call the server from an address you know. Then read back what it recorded:

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" 'https://refhir.example.com/_requests?_count=1'   # "remoteIp"
```

If `remoteIp` is a proxy's address, the number is too low. If it is whatever you put in a forged `X-Forwarded-For`, the number is too high. A client can then choose its own address.

### Sizing a limit

Start by observing. Leave `[rate_limit]` and `[quota]` off for a week. Then read `GET /_usage?client=...` for what each client actually uses (`requests`, `bytesOut`, and by class). Set a client's rate at a few times its busiest period. Set the burst for the largest batch it sends at once. A cost is in the same units as the rate. With `requests_per_second = 50` and `export = 20`, a caller can start two exports a second at most. One export in a burst of 100 leaves room for 80 reads.

ReFHIR charges a transaction or batch for each of its entries, at the cost of each entry's class. A large Bundle can take a caller's bucket below zero. The caller then waits until the bucket refills. To limit this, lower `[server] max_bundle_entries` (10,000 by default) to the largest Bundle that you accept. `max_sync_connections` and `max_live_queries` apply even when `[rate_limit]` is off.

`burst` must be at least the cost of the dearest request a caller can make. Otherwise, that request could never be served, so ReFHIR refuses to start. It also refuses a `[quota]` without `--smart`, because a quota is per client, and without SMART there is no client. It refuses a `[rate_limit.clients.*]` without `--smart` for the same reason.

### Several servers

- **Rate limits are divided automatically.** Servers sharing a database count one another with a heartbeat every ten seconds. Each takes an equal part of every rate limit, bucket, and connection cap, but never a bucket smaller than the dearest request. This means you configure the limit you want for the *fleet*. `GET /_usage` shows the number a server is dividing by (`servers`). Scaling up or down adjusts within about ten seconds. A server that stops removes itself at once. This assumes the balancer spreads a caller's requests about evenly. If it pins each caller to one server (sticky sessions), set `[rate_limit] servers = 1`. Otherwise, each caller gets one Nth of what you meant. If you would rather not have the count measured, set `servers = N` to pin it.
- **Quotas are shared** through the database, so all servers must use the same one. Each server rereads a client's totals every `refresh_seconds` (default 30). A client can therefore overshoot by about one interval of what the *other* servers serve. For a hard cap, set the quota a little under the real one.
- **Audit and usage rows** from all servers land in the same tables. Each server adds its own counters.
- **With replicas** (see "Availability and read scaling"), a replica sends each write it receives on to the primary. The primary limits, meters, and audits it as its own request, under the caller's token and the same request id. The replica logs it but does not also count or audit it. A forwarded write is therefore not charged twice against a quota or written twice to the audit trail. The write is also limited on the way in, first by the replica's share of the caller's rate and then by the primary's. A caller who writes through several replicas is therefore limited by the primary's share of the rate for those writes. If that is too little, set `[rate_limit] servers = 1`. The primary sees a forwarded request come from the replica. List the pod or node network among `[server] trusted_proxy_peers`. Otherwise, the audit trail records the replica's address instead of the caller's.

### The database

Usage, the request log, and the audit trail are three tables (`usage_daily`, `request_log`, and `audit_log`) in the same database as the clinical data. The table the servers count one another in (`governance_members`) is there too. Schema migration 2 creates them the first time a version of ReFHIR that has them starts on a database (see [docs/migrations.md](../docs/migrations.md)). Back the database up before that upgrade, as for any other. The server batches writes every two seconds. They cost one transaction every two seconds, not one per request.

- `audit_log` grows by about one row per resource touched (a few hundred bytes). The server keeps it forever unless you set `[audit] retention_days`. Set it to what your regulations require (6 years is 2190). **Back it up with the rest of the database.** Do not truncate it.
- The server prunes `request_log` to `[request_log] retention_hours` every minute. At a sustained 50 requests a second, 72 hours is about 13 million rows. If you ship logs elsewhere, shorten it, or set `store = false` and keep only the structured log lines.
- Nothing updates or deletes an audit row except the retention you set.
- Rows are bounded in size, however a caller phrased the request. But a flood of requests the server answers still leaves a row each. If the server is reachable from an untrusted network, switch the rate limit on.

### Keep the audit trail honest

The audit trail is hash-chained so that an edit, a deletion from the middle, or a forged row shows. Make that mean something:

1. **Set `REFHIR_AUDIT_KEY`** (`openssl rand -hex 32`) in your secret store, with the same value on every server. Do **not** put it in the database or the config file. Without it, anyone who can write the table can recompute the chain. ReFHIR warns at start-up. Choose it once. After a change, older rows verify only against the old key.
2. **Keep the checkpoints.** A chain cannot show that its newest rows were deleted. The server logs `audit checkpoint` lines (target `refhir_audit`, with `id` and `hash`) whenever the newest row changes. Ship them to somewhere append-only, such as your log platform with a retention lock.
3. **Verify on a schedule.** `GET /_audit/verify?checkpoint=<id>:<hash>` with a recent checkpoint reports `verified: true` only if every link holds and the trail still contains that row. It reads the whole trail, so run it nightly and not on a dashboard. Only one runs at a time.

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
  "https://refhir.example.com/_audit/verify?checkpoint=18342:9f2c...(64 hex characters)"
```

An alert on `"verified": false` is worth paging for. `breaks` names the rows (`edited`, `detached`, or `unhashed`). `checkpoint` says `different`, `missing`, or `truncated`.

### Watch for lost rows

If the database stops taking writes, rows wait in memory (up to 100,000 audit rows). The server writes them when the database recovers. Past that limit, the server drops the newest rows. Alert on these:

- The log lines `could not write the audit trail`, `could not write usage`, and `could not write the request log`. The database is refusing writes, and the server is retrying.
- The error `buffer is full because the database is not taking writes`. Rows are now being lost.
- `dropped` in `GET /_usage`, which counts rows lost since the server started.
- `sampled` in the same response, and `sampled` rows in `/_audit`. The `sampled` count is the refusals that were counted and not stored one by one. A steady stream means that someone is probing or flooding the server.

Also alert on throttled requests (`throttled` in `/_usage`, or the `429` rate at the proxy). A client that is refused often either needs a bigger limit or is misbehaving.

### Reading it

`/_audit`, `/_usage`, and `/_requests` need a token with a **`system/` scope that covers `AuditEvent`**. Register a backend client for whoever reads them (`private_key_jwt`, scope `system/AuditEvent.read`). Keep it apart from your application clients. A `user/*.read` token does not qualify.

To feed a SIEM, poll `/_audit?date=ge<last>` and follow the `next` link. Alternatively, ship the structured log lines. Every line has `request_id`, which is the `request` filter on `/_audit` and `/_requests`.

### Stopping

`SIGTERM` and `SIGINT` write what is still buffered before the process exits. A rolling deploy therefore loses nothing. If the database does not take the rows within eight seconds, or the process gets a second signal, it exits with the rows unwritten. It says so in the log. A hard kill (`SIGKILL`, an out-of-memory kill, or a node failure) can lose up to two seconds of rows. Give the pod a termination grace period of at least ten seconds.

## SMART sign-in (OpenID Connect)

With `[smart].enabled`, the server needs a way to sign users in. ReFHIR does not store passwords. It delegates login to your OpenID Connect provider (for example, Keycloak, Okta, Entra ID, or Auth0). It refuses to start with SMART enabled and no login configured.

1. Register ReFHIR as a confidential client at the provider with redirect URI `<public_url>/oauth/oidc/callback` (or set `[smart.oidc].redirect_uri`).
2. Set `[smart.oidc]` (`issuer`, `client_id`, and optional `scopes`) and `REFHIR_OIDC_CLIENT_SECRET`.
3. Make the provider put the user's FHIR identity in an ID token claim. The claim is `fhirUser` by default (`fhir_user_claim`), with a value such as `Practitioner/123`, `Patient/456`, or an absolute URL. When the claim is missing, ReFHIR refuses a client that asks for the `fhirUser` scope.

How it works: `/oauth/authorize` sends the browser to the provider (authorization code with PKCE, `state`, `nonce`, and a cookie tying the login to that browser). The callback redeems the code server-side. It checks the ID token's signature against the provider's published keys, and also the issuer, audience, expiry, and nonce. The verified `sub` and `fhirUser` go into the SMART tokens. ReFHIR trusts nothing the user types. The user then sees the consent page (patient picker, approve or deny).

The issuer must be `https` (plain `http` only on a loopback host). ReFHIR fetches provider metadata and keys at login time and caches them for an hour.

### Restrict who can sign in

By default, ReFHIR accepts anyone the provider authenticates. If the provider cannot be limited to your people, say so here. Both settings are off until set. When both are set, a user must pass both.

```toml
[smart.oidc]
# Every named claim must carry at least one of its listed values. A claim holding an array
# matches if any element is listed. A missing claim does not match.
allowed_claims = { organization_id = ["org_abc123"] }
# Or by the domain of a verified `email` claim (exact domain, not subdomains; case-insensitive).
allowed_email_domains = ["example.com"]
```

The check runs on the verified ID token straight after the code exchange, before the consent page. A refused user never sees a consent page, and no code is issued. ReFHIR sends the client application back with `error=access_denied` and `error_description=this account is not permitted to sign in to this server`. ReFHIR writes which claim failed, and what values are allowed, to the server log (at `warn`), not to the user. Notes:

- ReFHIR checks only ID token claims. If the provider puts `organization_id` in its userinfo response but not the ID token, ask it to add the claim to the ID token. Alternatively, request the scope that does.
- `allowed_email_domains` needs `email` and `email_verified: true` in the ID token (add `email` to `[smart.oidc].scopes`). ReFHIR refuses an address with no `email_verified` claim, or with one that is not `true`.
- An entry with no values, or an empty domain, is a startup error rather than a lock-out.

### Bind people to FHIR resources

A client that asks for the `fhirUser` scope needs to know which `Practitioner`, `Patient`, `RelatedPerson`, or `Person` the signed-in person is. In order:

1. The ID token claim named by `fhir_user_claim` (default `fhirUser`), when it holds a relative `Type/id` or an absolute URL.
2. The `fhirUser` of an EHR launch, when there is one.
3. A lookup, when configured. ReFHIR searches its own data for the person.

```toml
[smart.oidc.fhir_user_lookup]
resource_type = "Practitioner"   # Practitioner (default), Patient, RelatedPerson or Person
claim = "sub"                    # ID token claim to search for: sub (default), email, or any other claim
search_param = "identifier"      # default
system = "https://idp.example.com/sub"   # sent as system|value (identifier only); leave out to send the value alone
```

With these settings, a login by `sub` `u-123` runs `Practitioner?identifier=https://idp.example.com/sub|u-123`. The person is bound only if **exactly one** resource comes back. No match, more than one match, a failed search, or a value that cannot be searched safely binds nobody. A value cannot be searched safely if it contains `,`, `$`, or `\`, or `|` when no `system` is set. A `fhirUser` request then fails as it does without a lookup (`the identity provider did not supply a valid fhirUser claim, and no FHIR resource is bound to this user`). The reason is in the log. Whatever manages your practitioners must put the identifier on the resource. ReFHIR uses a lookup on `email` only when the ID token has `email_verified: true`.

**Write access to this resource type is the trust boundary.** A lookup binds a person to whichever single resource carries the identifier. An identifier is ordinary data. Anyone who can create or edit that type can plant a resource with someone else's identifier. For a Practitioner lookup, an app with `user/Practitioner.write` can do this. This binds that person to the planted resource. If their own resource already exists, it makes two matches instead and locks them out. Keep write access to the looked-up type with the system that manages your people. The search runs on the process that handles the sign-in. On a replica, a resource created in the last moments may not be visible yet. The login then fails until the replica catches up (see [Several processes](../docs/clustering.md#several-processes-on-one-database)). The lookup runs only when the app asked for `fhirUser`, or when `patient_from_fhir_user` is on and the app needs a patient.

```toml
[smart.oidc]
# When the person is bound to a Patient on this server, that patient is the launch patient:
# the consent page does not offer a patient picker, and a patient_id in the form is ignored.
patient_from_fhir_user = true
```

`patient_from_fhir_user` is off by default, so existing deployments keep the picker. If patients sign in as themselves, turn it on. It applies to a Patient binding from the claim as well as from the lookup. It applies to apps that ask for `patient/` or `launch` scopes. It does not apply to a practitioner (the picker stays). An EHR launch for a different patient than the one who signed in ends the login with `access_denied`.

With `patient_from_fhir_user` on, ReFHIR does not treat a person as staff when no resource binds that person. That person cannot get `user/` scopes, and an app that needs a patient gets no patient picker. A person whose `fhirUser` is a `Patient` cannot get `user/` scopes, whatever the setting.

To limit the built-in `public` client, set `public_client_scopes` under `[smart]`. To turn it off, set `public_client_scopes = []`. Register your own clients for production.

```toml
[smart]
public_client_scopes = []
```

### Token introspection for a resource gateway

`POST /oauth/introspect` (RFC 7662) tells a gateway who a SMART access token was issued to, without giving it the token's internals. For an unexpired `tok-` access token, it returns:

```json
{"active": true, "client_id": "my-app", "sub": "<OIDC subject>", "scope": "openid fhirUser patient/Patient.rs",
 "exp": 1760000000, "token_type": "Bearer", "iss": "https://fhir.example.com",
 "fhirUser": "https://fhir.example.com/Practitioner/dr-1", "patient": "p1"}
```

`sub` is the `sub` of the ID token the user signed in with. `client_id` is the application. `fhirUser`, `patient`, and `encounter` appear when the token has them. A token that is unknown, expired, or revoked gets `{"active": false}` and nothing else. (A token from the `client_credentials` grant has `sub` `backend`.)

The caller must authenticate with one of:

- A confidential client's credentials. This is the built-in `confidential` client (`--smart-confidential-secret` / `REFHIR_SMART_CONFIDENTIAL_SECRET`), with HTTP Basic or with `client_id` and `client_secret` in the form.
- A backend client registered at `POST /oauth/register` (`private_key_jwt`). It sends `client_assertion_type=urn:ietf:params:oauth:client-assertion-type:jwt-bearer` and a `client_assertion` RS256 JWT. The JWT's `aud` is `<public_url>/oauth/introspect` (or `<public_url>/oauth/token`). ReFHIR accepts an assertion addressed to introspection only here, never at `/oauth/token`.
- A valid SMART access token as a `Bearer` header.

Anything else, and every public client, gets `401 invalid_client`. Give the gateway its own registered backend client rather than the built-in secret. Then you can rotate or revoke its access alone. Keep it off the network paths that apps use.

```bash
curl -s https://fhir.example.com/oauth/introspect \
  -u confidential:$REFHIR_SMART_CONFIDENTIAL_SECRET \
  -d token=tok-...
```

**Use `demo_login = true` (or `--smart-demo-login`) for testing only.** It accepts any username and verifies nothing. Anyone who can reach the server can then sign in as anyone and read patient data. You cannot combine it with `[smart.oidc]`. The server refuses to start with it on a non-loopback bind unless `REFHIR_ALLOW_REMOTE_DEMO_LOGIN=1` is set.

## SMART Health Cards signing key

A server issues [SMART Health Cards](../docs/health-cards.md) once it has a key to sign them with.
The key is the one secret that makes a card yours. Treat it like the database password:

```bash
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out health-cards.pem
chmod 600 health-cards.pem
```

- **Keep it out of the image and out of `refhir.toml`.** Mount the file as a secret. In
  Kubernetes, create it with `kubectl create secret generic refhir-health-cards --from-file=key.pem=health-cards.pem`
  and mount it into the pod. Point `REFHIR_HEALTH_CARDS_KEY_FILE` at the mounted path.
- **Set `public_url` to the `https` address clients reach the server at.** A card names where its
  public key is published: `[public_url]/health-cards/.well-known/jwks.json`. Verifiers fetch
  it from there. A server on a bind that is not loopback does not start with a key and no
  `public_url`.
- **Let `/health-cards/.well-known/jwks.json` through the reverse proxy** without authentication.
  It holds the public key only. The server answers it for any origin.
- **Back the key up, and do not replace it casually.** The server publishes the key it signs with.
  Cards signed with a key you have replaced stop verifying. To keep them verifying, list the old
  public key in a JWKS file and set `REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE` to it. The file may hold
  public keys only. The server refuses a private member.
- **To name an issuer other than `[public_url]/health-cards`**, set `REFHIR_HEALTH_CARDS_ISSUER` to
  an `https` address. Then make `[issuer]/.well-known/jwks.json` reach the server's
  `/health-cards/.well-known/jwks.json`. See
  [An issuer of your own](../docs/health-cards.md#an-issuer-of-your-own).
- **Every process serving one deployment needs the same key.** Otherwise, a card made by one fails
  to verify against the key set another publishes. The same goes for `REFHIR_HEALTH_CARDS_ISSUER`
  and `REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE`. A process without the retired keys does not publish them.

## FHIR version and Implementation Guides

On first startup, `[fhir].version = "r4"` (default) installs **`hl7.fhir.r4.core@4.0.1`** and **`hl7.fhir.uv.sdc@4.0.0`**. It also installs the packages they depend on: `hl7.terminology.r4`, `hl7.fhir.uv.extensions.r4`, `hl7.fhir.uv.tools.r4`, and `hl7.fhir.uv.xver-r5.r4`. SDC also lists `hl7.fhir.r4.examples`, which holds example resources and a second copy of the core definitions. The server leaves out a package that is only a dependency and holds examples, and writes a line in the log. A database that already has it keeps it. To install it, name it in `[conformance].packages` or send it to `$install`. The server does not reinstall packages already in the conformance database.

**Release archives and container images carry these packages already**, prepared when they were built. They are in a file called `refhir-packages.bundle` beside the `refhir` binary (in the image, in `/usr/local/share/refhir/`). A first start stores what is in the file. It reaches no registry and needs no network and no package cache. **The server does not download packages unless you set `[conformance].package_download = true`.** Without that setting, a first start stops with an error if it has no prepared file, or has one it cannot use. A file is unusable if it is damaged or was made for another release. The error says which, and nothing is fetched from anywhere. A binary you built yourself has no such file. Make one with `refhir package-bundle` (see [Preparing the packages](#preparing-the-packages)), or turn downloading on (see [Package source](#package-source)).

Add other implementation guides with `[conformance].packages` (`name@version`, `.tgz`, or directory), or repeat `--package` on the CLI.

**Memory.** A running server holds what every request needs: the base types, the value sets their bindings check a code against, and the code systems behind those. It also holds an index of the rest of the packages' definitions and terminology. It costs no CPU when idle. The server reads a profile, an extension, or a table nothing binds from the database the first time a request uses it. It keeps it while it is among the most recently used, within a fixed limit for each kind. A request of a common kind never waits for a read. The first request that names a profile waits a few milliseconds, and the next does not. Storing the default packages on a first start is the most memory the server ever asks for. That is what sets the limit for a container. A restart on a database that already has its packages needs less. Start from 512 MiB. Watch your own first start before you tighten it. If you add large implementation guides with `[conformance].packages`, give it more. A container with less memory than a start needs is killed (exit status 137) before the server is ready. It then starts again with the same result.

### Preparing the packages

`refhir package-bundle` downloads the release defaults and everything they depend on. It reads and expands them the way a first start would, and writes the result to one file:

```bash
refhir package-bundle --out refhir-packages.bundle
```

`--spec name@version` (a `.tgz` or a directory also works) prepares other packages. You can repeat it. Naming any replaces the defaults. `--registry` and `--cache` say where to download from and where to keep the downloads, like `REFHIR_PACKAGE_REGISTRY` and `REFHIR_PACKAGE_CACHE`. The file does not depend on the machine it was made on.

A server uses the file when it holds the packages the release asks for. It installs from the file what its database does not have. It looks beside the `refhir` binary, then in `../share/refhir/` from it. Or it looks where `[conformance].package_bundle` (or `REFHIR_PACKAGE_BUNDLE`) says. A path named there that is not a file is an error, and `off` there says not to look. A file that is there but does not hold the release's packages, or is damaged, stops the start with an error. The server does not go to a registry instead. A server that quietly fetched its packages from somewhere else would not be the one that was deployed. To put one in your own image:

```dockerfile
RUN refhir package-bundle --out /usr/local/share/refhir/refhir-packages.bundle
```

### Package source

A server downloads packages only if `[conformance].package_download = true` (or `REFHIR_PACKAGE_DOWNLOAD=true`) says it may. It is off by default. With it off, the server reaches none of the sources in this section. It refuses a package that is not installed and not in the package cache. This applies to a release default with no prepared file, an entry of `[conformance].packages`, and the package a `$install` asks for (that `$install` answers `403`). Packages that come from a directory or a `.tgz` need no download.

Once downloading is on, `[conformance].package_registry` (or `REFHIR_PACKAGE_REGISTRY`) says where packages are downloaded from. It is used for the release defaults when there is no prepared file, their dependencies, `[conformance].packages`, and `$install`:

| Value | Meaning |
|-------|---------|
| *(unset)* | `https://packages.fhir.org` |
| `https://mirror.example.com/fhir` | Any static host that serves `<base>/<name>/<version>` (CloudFront, GCS, or an internal mirror) |
| `s3://bucket/prefix` | An S3 bucket (or S3-compatible store) holding the same layout, read with signed requests |

To control exactly which package versions you run, build a bundle once and host it yourself:

```bash
scripts/package-bundle.py --s3 s3://my-bucket/fhir-packages
```

The script downloads the release defaults plus everything they depend on, and checks each tarball. It writes `<name>/<version>` and a `manifest.json` (sizes and sha256), and uploads with the `aws` CLI. `--spec name@version` adds implementation guides. `--out dir` keeps a local copy only. `--endpoint-url` targets MinIO or R2. Then:

```toml
[conformance]
package_registry = "s3://my-bucket/fhir-packages"
```

`s3://` works with AWS S3 and with any S3-compatible store (MinIO, Cloudflare R2, Ceph, Backblaze B2, or Wasabi). ReFHIR signs a plain `GET` with AWS Signature V4, so there is no SDK and no extra dependency. Settings are environment variables, so credentials stay out of the config file:

| Variable | Meaning |
|----------|---------|
| `REFHIR_S3_ACCESS_KEY_ID`, `REFHIR_S3_SECRET_ACCESS_KEY` | Access keys (`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` also work). Set both. With neither, requests are unsigned, for a public bucket. Grant read-only access to the bundle prefix |
| `REFHIR_S3_SESSION_TOKEN` | For temporary keys |
| `REFHIR_S3_ENDPOINT` (or `AWS_ENDPOINT_URL_S3`) | `https://host[:port]` of the store. Switches to path-style addressing, which MinIO and most others need. Unset means AWS S3 |
| `REFHIR_S3_REGION` (or `AWS_REGION`) | Part of the signature. Default `us-east-1`. Some stores want a specific value, for example `auto` for R2 |

Only static keys are supported. There is no IAM-role, IRSA, SSO, or profile lookup. On Kubernetes, put the keys in the chart's `secretEnv`. When the keys have no list permission, S3 answers 403, not 404, for a missing object. A wrong prefix can then look like an access problem.

**Release is pinned per database:** `[fhir].version` is fixed when the database is first populated (for example, `r4` → FHIR `4.0.1`). Changing `version` to another release (for example, `r5`) on an existing SQLite/Postgres data directory **fails at startup**. Provision a new database instead. Individual packages also cannot mix `fhirVersion` values.

## Bulk export

`$export` runs asynchronously and writes **NDJSON to `[export].dir`** on the server filesystem (`{job-id}.ndjson`). Clients poll `GET /export/{job}` and download `GET /export/{job}/file`.

To keep the files in object storage, mount a persistent volume at `/data/export`. Then copy completed files out with a job of your own.

## Overload

A server that gets more requests than it can answer refuses the extra ones at once, so it does not
run out of memory. Each request that waits holds its memory, so a queue without a limit grows until
the kernel stops the process.

- **Requests in flight.** The server answers at most `max_requests_in_flight` requests at once
  (`[server]`, or `REFHIR_MAX_REQUESTS_IN_FLIGHT`). The default is 8 for each database connection:
  64 with the default `db_pool` of 8, and 128 on a tenant host with its default pool of 16. Above the
  limit, a request gets `503`, `Retry-After: 1`, and an `OperationOutcome` (`transient`). The
  server does not read its body or wait for a connection. `0` turns the limit off.
- **Places for writes.** Reads may not take the last quarter of the places: 16 of 64 by default.
  A read is a `GET`, `HEAD`, or `OPTIONS` request, or a `POST` to `_search`. When slow searches
  fill every place that reads may take, a write still gets a place. A limit below 4 keeps no place
  for writes.
- **Writes in progress.** The server runs at most `max_commits_in_progress` writes at once
  (`[server]`, or `REFHIR_MAX_COMMITS_IN_PROGRESS`). The default is 32 for each database
  connection: 256 with the default `db_pool` of 8. The limit is a backstop: with the default
  `max_requests_in_flight`, the request limit is reached first. Above the limit, a write gets `503`,
  `Retry-After: 1`, and an `OperationOutcome` (`transient`) before it waits for the committer.
  Reads are not limited by it. `0` turns the limit off. `/healthz?verbose=1` shows the limit,
  the writes in progress, and the writes refused, under `commit_limit`.
- **Monitoring is outside the limit.** `/livez`, `/readyz`, and `/healthz` always answer, so a
  balancer does not take a busy server out of service. The tenant host's admin API is outside it too.
- **Sockets.** A `/sync` or `$websocket` connection counts only until its upgrade is answered. An
  open socket does not hold a place. A `$changes` long poll gives back its place while it waits
  for a commit.
- **Database connections.** A request waits at most 5 seconds for a free connection
  (`REFHIR_DB_CHECKOUT_TIMEOUT`), and then gets `503` with `Retry-After: 1`.
- **Clients that go away.** When a client closes its connection, the server stops the request's
  work at its next wait for a connection or its next retry of a conflicting write.

To size the limit, start from the default. If clients get `503` while the database has spare
capacity, raise `db_pool` and the limit together. If p99 latency is high before any `503`, lower the
limit. Each place can hold a request body of up to `max_request_bytes`, so the limit times that size
is the most memory that request bodies can take. A client that gets `503` waits for `Retry-After`
and then sends the request again.

## Availability and read scaling

One process is a single point of failure. On Postgres, you can run a **standby** that takes over
within a few seconds when the primary is gone. You can also run **replicas** that serve reads:

- `refhir --postgres $URL` is the primary. It holds a lease on the database and refuses to start
  while another primary has it.
- `refhir --postgres $URL --standby` waits for the lease and then starts serving.
- `refhir --postgres $URL --role replica --primary-url http://<primary-or-balancer>` serves reads
  and sends writes to the primary.

Put a load balancer in front that checks `GET /healthz` and sends nothing to a process that
answers 503. A 200 means the process can take traffic, and a 503 means it cannot. Give replicas a
`--primary-url` that always reaches the current primary. For example, use a second balancer port
that routes only to the process whose `/healthz` says `"role":"primary"`. A ready-made Compose file
and HAProxy configuration are in [cluster/](cluster/README.md). The Helm chart has `cluster.enabled`.

Things to know before relying on it:

- **Same secrets everywhere.** With SMART on, every process needs the same
  `REFHIR_SMART_DCR_TOKEN` and `REFHIR_SMART_CONFIDENTIAL_SECRET`. Standbys and replicas refuse to
  start without them. Set `REFHIR_SIGNING_KEY_PASSPHRASE` the same on every process too. On a
  non-loopback bind, each process refuses to start without it.
- **A sign-in can be lost to a crash.** While a user is at the identity provider, the process that
  started the login holds the pending login. The callback takes it, asks the provider, and puts it
  back. If that process dies in those moments, the user signs in again. Nothing is issued twice,
  and no token is lost.
- **Revocation is not instant on other processes.** Each process caches token lookups for two
  seconds. A revoked token may still work on another process for up to that long.
- **Replicas are slightly behind.** They follow the primary within tens of milliseconds. Clients
  that must read their own writes send `X-Refhir-Min-Ts` (the Go and TypeScript clients do).
  The SMART patient picker reads the replica's own snapshot. A patient created a moment ago can
  be missing from it until the replica refreshes. A request that must see it sends
  `X-Refhir-Min-Ts` like any other. `/oauth/*` goes through the same gate, so a replica that is
  behind hands the request to the primary. A replica with no `--primary-url` cannot hand it over.
  It answers `503` with `Retry-After: 1` instead of an older snapshot.
- **Database connections.** Each process opens up to `REFHIR_DB_POOL` (default 8) Postgres
  connections. A writer keeps one more for its lease. Size Postgres `max_connections` for all of them.
- **Failure behavior.** A writer that loses its lease, or finds a newer writer in the database,
  exits (codes 70 and 71) rather than risk a second writer. Run it under a supervisor that
  restarts it. If started with `--standby`, it comes back as a standby.
- **Backfills resume.** A new search parameter's index is built in the background. The
  parameter is searchable only when the build finishes. If the primary dies part way, the standby that
  takes over claims the job and continues from where it stopped. Replicas do not see the
  parameter until the job is complete.
- **Export jobs and Subscription delivery** belong to the primary.

## Upgrading

The database schema is versioned, and the server migrates it when it starts. **Back up the
database first. Migrations are not reversible.** Use one ReFHIR version for every process that
shares a database. A database from a newer version makes an older server refuse to start. Before
you upgrade, restore the backup into a scratch database. Then run `refhir migrate --dry-run`
against it with the new binary. Details: [docs/migrations.md](../docs/migrations.md).

# The /sync protocol

`/sync` is a WebSocket on which a client subscribes to the result of a FHIR query. When a committed write changes that result, the server re-runs the query and sends the new result. The unit of subscription is a query (an operation name plus arguments), not an event: the client never receives "Patient p1 changed", it receives the current answer to the question it asked. The same socket also carries writes.

This page is for someone writing a client in a language other than Go or TypeScript. The shipped clients are [Go](../clients/go/README.md) and [TypeScript](../clients/ts/README.md). Where the server does not specify something, this page says so.

`/sync` is not `/{type}/{id}/$websocket`, which is a different endpoint that delivers FHIR Subscription notifications.

## Messages at a glance

All frames are WebSocket text frames holding one JSON object with a `type` field.

| Direction | `type` | Purpose |
|-----------|--------|---------|
| client to server | `ModifyQuerySet` | Add or remove live queries |
| client to server | `Mutation` | Run one operation, normally a write |
| client to server | `Resume` | Continue an earlier connection from the last version the client saw |
| server to client | `Transition` | Carries `QueryUpdated`, `QueryFailed` and `QueryRemoved` items |
| server to client | `MutationResponse` | The answer to one `Mutation` |
| server to client | `ResumeFailed` | The server cannot resume the connection |
| server to client | `FatalError` | The server is about to drop the connection |

These are all the message types. There is no hello or connect message, no authenticate message (authentication happens on the HTTP upgrade, and a token is renewed by dialling again: see [Renewing a token](#renewing-a-token)), no application-level ping, and no acknowledgement other than the `Transition` that answers a `ModifyQuerySet` or a `Resume`. A client that does not send `Resume` gets the same protocol as before `Resume` existed. The server ignores binary frames, answers a Ping with a Pong, and treats a Close frame as the end of the session. It never sends pings of its own.

The server reads fields with default JSON rules: unknown extra fields are ignored, and every field listed below as required must be present.

## Connecting

The URL is the server origin with the path `/sync`: `ws://host:port/sync`, or `wss://` when the server is behind TLS. The shipped clients accept an `http`, `https`, `ws` or `wss` base URL and add `/sync` themselves.

### Authentication

The server reads a bearer token from the HTTP upgrade request, in this order:

1. The header `Authorization: Bearer <token>`. The prefix is case-sensitive.
2. The header `Sec-WebSocket-Protocol`, as an entry `refhir.bearer.<token>`.
3. The query parameter `access_token=<token>`, percent-decoded.

The Go client and the TypeScript client on Node send the header. A browser WebSocket cannot set headers. In a browser, send the subprotocols `refhir.sync` and `refhir.bearer.<token>`, and the server selects `refhir.sync`. A token in a URL can end up in proxy logs, so use the query parameter only when you cannot send a subprotocol. The server redacts `access_token` in its own request logs, and it never logs `Sec-WebSocket-Protocol`.

The token is checked when the socket opens, and only when the server runs with `--smart`. It is checked again while the socket is open (see [Token lifetime](#token-lifetime)).

| Server mode | What happens |
|-------------|--------------|
| SMART off | No token is needed, and any token sent is ignored, not validated. The connection has no scopes and every operation is allowed, except `ImplementationGuide/$install`, which `/sync` refuses unless the connection is SMART-authenticated (so always, with SMART off). A client's `_readScopes`, `_sdcArchiver`, `_patientCompartment`, `_handling`, `_defaultCount`, `_pseudonymKey` and `_provenance` arguments are stripped. |
| SMART off, with `X-Refhir-Access` | No token is needed. The connection has the scopes the header names, for as long as it is open, and every message is checked against them. See [Held to what a gateway says](#held-to-what-a-gateway-says). |
| SMART on, no token | The upgrade is refused with HTTP 401 (`a bearer token is required`). |
| SMART on, unknown, expired, or scopeless token | HTTP 401 (`unknown token`, `token expired`, `token has no scopes`). |
| SMART on, valid token | The upgrade succeeds. The token's scopes are copied into the connection. |
| SMART on, valid token, with `X-Refhir-Access` | The upgrade succeeds. The connection has the part of the token's scopes that the header allows too. |
| `X-Refhir-Access` that is not understood | HTTP 400, with SMART on or off. |

A 401 carries a `WWW-Authenticate` header and an `OperationOutcome` body, and a 400 an `OperationOutcome` body. No WebSocket exists after a refused upgrade, so none of the messages below apply. Rate limits can refuse an upgrade with HTTP 429; see [Limits](#limits-and-rate-limiting). The server refuses an upgrade with HTTP 403 when the `Origin` header is from a site that is not this server or a registered client. A loopback origin and the origin of `public_url` are this server. An origin equal to the `Host` header is this server only when that host is the host of `public_url`, a loopback name, or an IP address. This stops DNS rebinding. A request with no `Origin`, such as one from a native client, is accepted. The same check applies to `Subscription/[id]/$websocket` and to `/mcp`.

With SMART on, or with `X-Refhir-Access`, scopes are checked per message, not at the upgrade. A token that may open the socket can still be refused every operation.

- Each `udfPath` is mapped to an interaction (`search`, `read`, `create`, `update`, `delete`, `install`) and checked against the token's scopes. `search` needs `search`. The read-type operations (`read`, `vread`, `history` and the `$` operations such as `$everything`) need `read`. `create` and `conditional-create` need `create`. `update`, `patch`, `conditional-update`, `$meta-add` and `$meta-delete` need `update`.
- `Bundle/transaction` and `Bundle/batch` are checked entry by entry, from each entry's resource type and `request.method`.
- A patient-scoped token is limited to its patient's compartment: operations on another patient's data are refused, and a pushed result that falls outside the compartment removes the query (see [Errors](#errors)).
- The server never trusts the arguments it sets itself from a client: `_readScopes`, `_sdcArchiver`, `_patientCompartment` (the compartment of a patient-scoped token), `_handling` (the `Prefer: handling=lenient` of a REST search), `_defaultCount` (the page size of a REST search), `_pseudonymKey` (the key de-identified answers make pseudonyms with) and `_provenance` (the Provenance an MCP write records). It removes them from every message and, with SMART on, sets `_readScopes` (and `_patientCompartment`, for a patient-scoped token) itself. A live query is not paged unless its own arguments say `_count`.

### Held to what a gateway says

A gateway that knows its own callers often runs ReFHIR with SMART off behind it. It then has no token to pass on, and a `/sync` connection may do everything. To let a caller only read, the gateway would have to read every message and decide, exactly as ReFHIR does, whether it writes. Where the two differ, a caller that may only read can write.

`X-Refhir-Access` on the upgrade request ends that. The gateway says what the caller may do when it opens the connection, and ReFHIR holds the connection to it until it closes:

```http
GET /sync HTTP/1.1
Upgrade: websocket
X-Refhir-Access: system/*.rs
```

The value is a list of SMART scopes with spaces between them, each `system/` or `user/`, then a resource type or `*`, then a permission: v2 letters (`rs`, `cruds`) or v1's `read`, `write` or `*`.

| Value | The connection may |
|-------|--------------------|
| `system/*.rs` | Read and search everything, and write nothing |
| `system/*.cruds` | Do everything a token with every scope may |
| `system/Patient.rs system/Observation.cruds` | Read Patients, read and write Observations, and reach no other type |

- **It is a scope check like a token's.** Everything on this page that is said of a token's scopes is true of these: a refused `Mutation` is a `MutationResponse` with the code `forbidden`, and a refused `Add` a `QueryFailed` with the same code. Every entry of a `Bundle/batch` or `Bundle/transaction` must be allowed, or none of it runs. The scopes also hold for what a search reaches: `_has` or a chain through another type is refused, and what `_include` or `_revinclude` would add of one is left out.
- **An operation the scope table does not know is refused**, whatever the scopes, `system/*.cruds` included. `$match`, `$apply` and `$submit` are such operations: send them over REST, or leave the header out for a caller that may do everything.
- **It only takes away.** With SMART on, the connection has what both the token and the header allow. The header is not a token: it opens nothing where one is needed, and a token bound to one patient stays bound. With SMART off, `ImplementationGuide/$install` stays refused.
- **What is not understood is refused.** An empty value, a word that is not such a scope, a scope with a query (`?category=…`), a `patient/` scope (the header names no patient), and a header sent twice each refuse the upgrade with HTTP 400. ReFHIR never opens the connection as if the header were not there.
- **`user/` is a little less than `system/`.** As in a token, the audit trail (`/_audit`, `/_usage`, `/_requests`) and the change feed need `system/`.
- A replica holds the connection to the header, and sends the same header when it connects to the primary, so the primary holds its mutations to it too.

**Who may be trusted to send it.** The header takes access away, so a caller gains nothing by sending one. What a caller could do is leave it out, or send a wider one. So it holds only where nothing gets through but the gateway: give the server a [gateway token](configuration.md#gateway-tokens), or a network that only the gateway can reach. The gateway must set it on every connection it opens for a caller it limits, in place of any the caller sent. A gateway that adds its own beside the caller's is refused (400), not trusted. A browser cannot set headers on a WebSocket. Without the header, nothing changes.

**The same header on other requests.** REST, `POST /graphql`, [MCP](mcp.md) and `/{type}/{id}/$websocket` are held to it in the same way, as if the request came with a token of those scopes: a refusal is HTTP 403 with the code `forbidden`, and a value that is not understood HTTP 400. As with a token, `POST /graphql` and a Bundle sent to `POST /` need the scope to create every type, even when all they hold is reads. With SMART off, an export started without the header, or with a scope the request does not have, is not found by a request that has it. The header does not apply to `/healthz`, `/metadata`, `/.well-known/…`, `/oauth/…` or the admin API of a host with [many tenants](clustering.md), which has its own token.

### Token lifetime

A token is looked at again while its socket is open: before the server acts on each message, when the token reaches its expiry time, and every 30 seconds in between. A socket whose token has expired or been revoked is sent `{"type": "FatalError", "message": "the token expired or was revoked"}` and dropped. A client that only listens is cut off too, and a revoked token cannot go on writing over a socket it opened earlier. A revocation is noticed within the 30 seconds by a socket that is neither sending nor receiving, and at once by the next message it sends.

Opening a new socket with the same token is refused with HTTP 401. A token cannot be replaced on an open socket, so a client that outlives its token has to dial again with a new one.

#### Renewing a token

There is no message that replaces the token of an open socket. Renewal is by redial, and it is cheap, because a result is never a diff: the client dials with the new token and sends one `ModifyQuerySet` that adds every live query again under the same ids, and the first `QueryUpdated` of each is its current result (see [Reconnect and recovery](#reconnect-and-recovery)). A client that resumes sends `Resume` instead. A new token with the same scopes and the same patient resumes the connection. A token with other scopes gets `ResumeFailed`, and the client then does the full start.

Both shipped clients do this when they are given a token source, a function that is asked for a token each time one is needed (`WithTokenSource` in Go, a function as the `token` option in TypeScript; a plain token is a source that always gives the same one). The source is asked for the first upgrade and for every redial, and the client's session outlives any one token:

- A refused upgrade with **401** is not final yet. The client asks the source once more, since it may hold a token it has renewed in the meantime, and dials again. A second 401 ends the session, as does a source that gives back the very token that was just refused. **403** is final at once.
- An **error from the source** is not final: the client waits as it does for any failed dial and asks again.
- A mutation that was in flight when the token ran out fails as one does for any dropped socket, and may have been applied (see [Reconnect and recovery](#reconnect-and-recovery)).

A client that wants no gap at all can open a second socket with the new token before the old one's token expires, add its queries there, and then close the old one. That is an option for a custom client; the shipped ones redial after the drop. A caller holds at most `max_sync_connections` sockets when that [limit](#limits-and-rate-limiting) is on.

## Client-to-server messages

### ModifyQuerySet

Adds and removes live queries in one batch.

| Field | Type | Meaning |
|-------|------|---------|
| `type` | string | `"ModifyQuerySet"` |
| `baseVersion` | unsigned integer | Must equal the connection's current version (see [Versions](#versions-timestamps-and-ordering)). |
| `newVersion` | unsigned integer | The version the connection moves to. The shipped clients always send `baseVersion + 1`. |
| `modifications` | array | Zero or more `Add` or `Remove` items, all fields required. |
| `resumable` | boolean | Optional, `false` by default. When `true`, the answer carries a `session` id that a later connection can resume. See [Resume](#resume). |

An `Add` item has `type: "Add"`, `queryId` (unsigned integer chosen by the client), `udfPath` (string) and `args` (any JSON value, or an object where a token or `X-Refhir-Access` limits the connection; the field is required, and the shipped clients send `{}` when there are no arguments). A `Remove` item has `type: "Remove"` and `queryId`.

```json
{
  "type": "ModifyQuerySet",
  "baseVersion": 0,
  "newVersion": 1,
  "modifications": [
    {"type": "Add", "queryId": 1, "udfPath": "Patient/search", "args": {"active": "true"}},
    {"type": "Add", "queryId": 2, "udfPath": "Patient/read", "args": {"id": "p1"}}
  ]
}
```

```json
{"type": "ModifyQuerySet", "baseVersion": 1, "newVersion": 2, "modifications": [{"type": "Remove", "queryId": 1}]}
```

Rules:

- The server processes the items in order and answers with one `Transition` that holds exactly one item per modification, in the same order. An `Add` yields `QueryUpdated` or `QueryFailed`. A `Remove` yields `QueryRemoved`, even for a `queryId` the server does not hold.
- `queryId` is scoped to the connection and has no meaning to the server beyond matching. Two `Add` items with the same `udfPath` and `args` and different ids are two live queries: each gets its own items. The server runs the search once for both (see [Shared runs](#shared-runs)).
- An `Add` with a `queryId` that is already live replaces it. The old query is dropped only once the new one has been accepted by the limits, so a refused replacement leaves the old query running. If the replacement is accepted but then fails scope checks or execution, the old query is already gone.
- A failed `Add` registers nothing.
- The server runs the `Add` operation once, immediately, and its result is the first `QueryUpdated`. The result is the state after some commit, no older than the last one when the server took the `Add`. If a write lands while the query runs, the result does not hold it, and a pushed `QueryUpdated` follows (see [Bursts of writes](#bursts-of-writes)).

### Mutation

Runs one operation and returns one `MutationResponse`.

| Field | Type | Meaning |
|-------|------|---------|
| `type` | string | `"Mutation"` |
| `requestId` | unsigned integer | Chosen by the client. Echoed in the response. The server does not require it to be unique. |
| `udfPath` | string | An operation name, for example `Patient/update`. |
| `args` | any JSON value | Required. The operation's arguments. Where a token or [`X-Refhir-Access`](#held-to-what-a-gateway-says) limits the connection, they must be an object, and anything else is refused with `forbidden`. |
| `assumptions` | array | Optional. The queries the mutation rests on, each with the fingerprint of the result the client relied on. |

```json
{"type": "Mutation", "requestId": 4, "udfPath": "Patient/update", "args": {"id": "p1", "resource": {"resourceType": "Patient", "id": "p1", "active": true, "name": [{"family": "Bee"}]}}}
```

With `assumptions`, the server runs each query again in the mutation's own transaction and refuses
the mutation if a result has changed. Each item is `{"udfPath", "args", "fingerprint"}`, where
`udfPath` and `args` name the query as an `Add` does (`{type}/search` or `{type}/read`), and
`fingerprint` is the SHA-256 of the result's `{resourceType}/{id}@{meta.versionId}` lines, sorted
and joined with `\n`. A client takes it from the `value` of the `QueryUpdated` it decided on:

```json
{"type": "Mutation", "requestId": 5, "udfPath": "MedicationRequest/create",
 "args": {"resource": {"resourceType": "MedicationRequest", "status": "active", "intent": "order", "medicationCodeableConcept": {"text": "amoxicillin"}, "subject": {"reference": "Patient/123"}}},
 "assumptions": [{"udfPath": "AllergyIntolerance/search", "args": {"patient": "Patient/123"}, "fingerprint": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}]}
```

A refused mutation is a `MutationResponse` with `success: false` and an `OperationOutcome` whose
code is `conflict`, naming the query whose result changed. A write that lands in what the queries
read between the check and the commit makes the server run the mutation again, checks included, so
nothing slips between them. The queries run with the connection's scopes and patient compartment,
and a mutation may carry at most `[server].max_assumptions` of them (16 unless set). A `Bundle/batch`
with assumptions is refused (`invalid`). [Writes that rest on what a query returned](fhir-api.md#writes-that-rest-on-what-a-query-returned-assumptions)
has the full rules, which are the same over REST. A replica that hands a mutation to the primary
hands its assumptions on too, and the primary checks them.

The server handles one incoming message at a time per connection and finishes it, including the commit, before it reads the next. Answers therefore come back in the order the requests were sent, with pushes possibly between them, and a slow mutation delays later messages and pushes on the same socket.

### Operation names

`udfPath` is `{ResourceType}/{operation}`. Arguments are read from the JSON object `args`.

Names you may subscribe to (read-only):

| Operation | Arguments |
|-----------|-----------|
| `{Type}/read` | `id`. The value is the resource. |
| `{Type}/search` | A flat object whose values are strings, such as `{"active": "true"}` or `{"_id": "o1", "_include": "Observation:subject"}`. A parameter that a URL would give more than once, which FHIR reads as AND, is an array of strings: `{"schedule.actor": ["HealthcareService/h1", "Location/l1"]}`. A comma inside one string is OR. The array must not be empty. The value is a `searchset` Bundle, and it is not paged unless the arguments say `_count`. |
| `{Type}/vread` | `id`, `versionId` |
| `{Type}/history`, `system/history` | `id` (optional), `_since`, `_count`, `_offset` as strings. `_since` is a version id (all digits) or a date and time, as on [REST](fhir-api.md#when-a-resource-was-written) |
| `{Type}/$validate`, `$meta`, `$everything`, `$document` | `id`, or `resource` for `$validate` |
| `{Type}/$expand`, `$expandability`, `$validate-code`, `$lookup`, `$translate`, `$subsumes` | Terminology operations. They read no documents, so their read set is empty and no write invalidates them. |
| `{Type}/$populate`, `$assemble`, `$next-question`, `$behavior`, `$extract` | SDC operations. SMART treats them as reads. |

The terminology operations take **flat names** as `args`, where REST takes a `Parameters` resource (or the same names in a query string).

| Operation | `args` |
|-----------|--------|
| `ValueSet/$expand` | `url` (required), and optionally `filter`, `count`, `offset` and `activeOnly` |
| `ValueSet/$validate-code` | `url` (required), `system`, `code`, `display`, `systemVersion` and `abstract` |

```json
{"type": "ModifyQuerySet", "baseVersion": 0, "newVersion": 1, "modifications": [
  {"type": "Add", "queryId": 1, "udfPath": "ValueSet/$expand", "args": {"url": "http://hl7.org/fhir/ValueSet/organization-type", "filter": "hospital", "count": 10}}
]}
```

Names you may send as a `Mutation`:

| Operation | Arguments |
|-----------|-----------|
| `{Type}/create` | `resource`. The server assigns the id and ignores one in the body. |
| `{Type}/update` | `id`, `resource`, optional `ifMatch` or `ifNoneMatch` (`"*"` to [create only where nothing is](fhir-api.md#create-only-where-nothing-is-if-none-match)) |
| `{Type}/delete` | `id`, optional `ifMatch` or `ifNoneMatch` |
| `{Type}/patch` | `id`, `patch`, optional `ifMatch` or `ifNoneMatch` |
| `{Type}/conditional-create`, `conditional-update`, `conditional-delete` | Respectively: `resource` with `ifNoneExist`; `resource` with `query`; `query`. The last two take an optional `ifMatch`, for the [one resource the search finds](fhir-api.md#interactions) |
| `{Type}/$meta-add`, `$meta-delete` | `id`, `resource` |
| `Bundle/transaction`, `Bundle/batch` | `resource` (the Bundle), or the Bundle itself as `args` |
| `ImplementationGuide/$install` | Needs authentication, and runs on the primary. |
| `Patient/$match` | The `Parameters` resource of the [REST operation](fhir-api.md#finding-a-patient-patientmatch) as `args`. The answer is the `searchset` Bundle of matches, as `result`. |
| `RelatedPerson/$match` | The same, for [RelatedPersons](fhir-api.md#finding-a-carer-or-parent-relatedpersonmatch). |
| `ChargeItemDefinition/$apply` | `{"id": "...", "resource": <Parameters>}`: the definition's id, and the `Parameters` the [REST operation](fhir-api.md#pricing-a-charge-item-chargeitemdefinitionapply) takes. The answer is the draft `Invoice`. |
| `Patient/$health-cards-issue` | `{"id": "...", "resource": <Parameters>}`: the patient's id, and the `Parameters` the [REST operation](health-cards.md#ask-for-a-card) takes (`credentialType`, and optionally `credentialValueSet`, `includeIdentityClaim` and `_since`). The answer is the `Parameters` REST answers: a signed `verifiableCredential` for each card and a `resourceLink` for each resource in it. See [Health Cards over /sync](#health-cards-over-sync). |

An operation that REST sends to one instance (`POST ChargeItemDefinition/[id]/$apply`) takes the id as `id` and the body as `resource`, as `update` does. One that REST sends to a type (`POST Patient/$match`) takes the body as `args`.

```json
{"type": "Mutation", "requestId": 7, "udfPath": "Patient/$match", "args": {"resourceType": "Parameters", "parameter": [
  {"name": "resource", "resource": {"resourceType": "Patient", "name": [{"family": "Bee"}], "birthDate": "1990-01-01"}},
  {"name": "count", "valueInteger": 5}
]}}
```

**With SMART on, or with `X-Refhir-Access`**, `$match` and `$apply` are not available here. The scope table that `/sync` checks every operation against has no entry for them, so a `Mutation` answers `forbidden` with the text `unsupported operation $match` (or `$apply`), whatever the token's scopes. Use REST for them. They need on REST what the pages above say: a scope that may search Patients for `$match`, and a scope that may read the definition, the ChargeItem and any Account for `$apply`. With SMART off and no `X-Refhir-Access` they run as they do on REST, with no scopes to check.

#### Health Cards over /sync

`Patient/$health-cards-issue` answers over `/sync` exactly what it answers over REST, because both run the same code: the same signed cards, the same `iss`, signed with the same key under the same `kid`, and `resourceLink`s at the same addresses. On a tenant of `refhir --all-tenants` that is the tenant's own key and issuer, as its REST answers: an issuer set with `PATCH /admin/tenants/{name}` or a key replaced with `.../health-cards/rotate` applies to the next card a socket asks for, even one opened before the change. Only `nbf`, the time the card was signed, differs between two cards of the same record.

```json
{"type": "Mutation", "requestId": 9, "udfPath": "Patient/$health-cards-issue", "args": {"id": "p1", "resource": {"resourceType": "Parameters", "parameter": [
  {"name": "credentialType", "valueUri": "Immunization"}
]}}}
```

A refusal is the `OperationOutcome` REST answers, as the `result` of a `MutationResponse` with `success: false`: `not-supported` when the server or tenant has no Health Cards key (REST's `501`) or the type is not `Patient` (REST's `400`), and the engine's own outcome for a request it cannot meet, such as no `credentialType` or a patient that does not exist. With SMART on, it needs what REST needs, a scope that may read the patient, and a patient-scoped token is issued only its own patient's cards; otherwise `forbidden`.

It cannot be subscribed. Each run signs a new card, so a live query would issue one on every write the patient's record sees, each pushed to the client unasked. A card is issued when it is asked for, so an `Add` of it is answered `QueryFailed` with `code` `not-supported` before anything runs (`Patient/$health-cards-issue signs a new card each time it runs and cannot be subscribed: send it as a Mutation`). Send it as a `Mutation`, and subscribe to the records it reads if the client needs to know when to ask again.

A `Mutation` is not limited to writes: any name above is accepted and returns its result with a `ts`. An unknown operation fails with a message such as `unsupported operation Patient/frobnicate`. With SMART on, or with `X-Refhir-Access`, a name the scope table does not know is refused as `unsupported operation {op}`, and a name with no `/` as `bad operation {path}`.

Only read-only names can be subscribed. A write name, or a Bundle, is refused before it runs, with SMART on or off (`{op} writes and cannot be subscribed`, `bundle cannot be subscribed`), and nothing is written. An operation that is read-only by name but writes anyway is answered `QueryFailed` (`{path} writes and cannot be subscribed`) after it ran, and its write is not undone. One read-only name is never subscribed: `Patient/$health-cards-issue`, which signs a new card each time it runs, is refused before it runs with `code` `not-supported` (see [Health Cards over /sync](#health-cards-over-sync)), and a query the client held under the same `queryId` is kept.

### De-identified queries and stale-safe mutations

A query or a mutation with `"_deidentify": "true"` in its `args` is answered in the
[de-identified view](fhir-api.md#de-identified-view), as the REST parameter is. A connection whose
token has the `deidentified` scope gets the view on every message, whether its arguments say so or
not. A live query keeps one pseudonym key for as long as it is subscribed, so a value has the same
pseudonym in every `QueryUpdated` of that query; another query, or the same query added again,
gets another key.

```json
{"type": "Add", "queryId": 3, "udfPath": "Observation/search",
 "args": {"code": "http://loinc.org|8480-6", "_deidentify": "true"}}
```

A mutation can carry `_basis`: the `Type/id@versionId` of each resource it was decided on. The
write is refused if any of them has changed since, with the `conflict` code and a message that
names what changed; see [Stale-safe writes](fhir-api.md#stale-safe-writes).

### Resume

Continues an earlier connection. The server sends only the results that changed since the version the client last saw.

| Field | Type | Meaning |
|-------|------|---------|
| `type` | string | `"Resume"` |
| `session` | string | The last `session` id the server sent on the earlier connection. |
| `version` | unsigned integer | The `endVersion` of the last `Transition` the client applied. |
| `queries` | array | Every live query the client watches now. Each item has `queryId`, `udfPath`, and `args`, as in an `Add`. |

```json
{
  "type": "Resume",
  "session": "7e1e01882…",
  "version": 4,
  "queries": [{"queryId": 1, "udfPath": "Patient/search", "args": {"active": "true"}}]
}
```

Rules:

- To get a `session` id, send `"resumable": true` on a `ModifyQuerySet`. The answer carries the id. Each `Resume` answer carries a new id, and the old id stops working.
- `Resume` must be the first message on the connection. Otherwise the server sends a `FatalError` and closes the connection.
- The server keeps the state of a closed resumable connection for 120 seconds. It keeps at most 10,000 such states, and drops the oldest first. A state can be resumed once.
- The caller must be the same. Without SMART, every caller with the same `X-Refhir-Access`, or none, is the same. With SMART, the connection must have the same scopes and the same patient.
- The server remembers the last 32 results of each query. A `version` older than that gets `ResumeFailed` with `too-old`.
- The state is in the memory of one server process. A client that dials another process, or a server that restarted, gets `ResumeFailed` with `unknown`.

The answer is a `Transition` with `startVersion` equal to `version`, `endVersion` equal to `version + 1`, `"resumed": true`, and a new `session`. It holds a `QueryUpdated` or `QueryFailed` item for each query whose result is not the one the client has at `version`. A query whose result is the same gets no item. A query that the earlier connection did not have gets its full result. The server drops the queries of the earlier connection that `queries` does not name.

```json
{
  "type": "Transition",
  "startVersion": 4,
  "endVersion": 5,
  "resumed": true,
  "session": "1b9c2f6d0…",
  "modifications": []
}
```

After the answer, the connection works as usual. Pushes and `ModifyQuerySet` continue from `endVersion`.

## Server-to-client messages

### Transition

```json
{
  "type": "Transition",
  "startVersion": 0,
  "endVersion": 1,
  "modifications": [
    {"type": "QueryUpdated", "queryId": 2, "value": {"resourceType": "Patient", "id": "p1", "active": true, "meta": {"versionId": "7"}}, "logLines": []}
  ]
}
```

That is the answer to a `ModifyQuerySet` that added one `Patient/read` query as query 2. `startVersion`, `endVersion` and `modifications` are always present. A `Transition` answers a `ModifyQuerySet` or a `Resume`, or is pushed because a write changed a live query. The answer to a `ModifyQuerySet` with `"resumable": true` also has a `session` id. The answer to a `Resume` also has `session` and `"resumed": true`. Each item in `modifications` is one of:

| `type` | Fields | Meaning |
|--------|--------|---------|
| `QueryUpdated` | `queryId`, `value`, `logLines` | The query's current result. `value` is whatever the operation returned: a Bundle for a search, the resource for a read. It is always the full result, never a diff. `logLines` is always `[]`. |
| `QueryFailed` | `queryId`, `error`, `code`, `logLines` | The query failed. `error` is plain text, not an `OperationOutcome`, and its wording is not a contract. `code` is the one to switch on: see [Query failure codes](#query-failure-codes). `logLines` is always `[]`. |
| `QueryRemoved` | `queryId` | Acknowledges a `Remove`. |

A pushed `Transition` can hold several items: every query invalidated since the last push is re-run and reported together, and several commits can be folded into one push. Do not assume one `Transition` per commit.

### MutationResponse

| Field | Type | Meaning |
|-------|------|---------|
| `type` | string | `"MutationResponse"` |
| `requestId` | unsigned integer | From the `Mutation` |
| `success` | boolean | |
| `result` | JSON | On success, the operation's result: the stored resource for create and update, the response Bundle for a transaction, `null` for delete. On failure, an `OperationOutcome`. |
| `ts` | string or null | On success, the commit timestamp as a decimal string. `null` on failure. |
| `retryAfterSeconds` | integer | Only present when the mutation was refused by a rate limit or quota. |

```json
{"type": "MutationResponse", "requestId": 4, "success": true, "result": {"resourceType": "Patient", "id": "p1", "active": true, "name": [{"family": "Bee"}], "meta": {"versionId": "12"}}, "ts": "12"}
```

`ts` is a string because it is a 64-bit integer, which a JavaScript number cannot hold exactly. The shipped clients also tolerate a bare number.

### ResumeFailed

The answer to a `Resume` that the server cannot do. `reason` is `unknown` (no state for that session, for that caller, or at that version) or `too-old` (the server no longer remembers the results at that version). The connection stays open at version 0 with no queries. Send a `ModifyQuerySet` that adds every live query, as after a new dial.

```json
{"type": "ResumeFailed", "reason": "too-old"}
```

### FatalError

```json
{"type": "FatalError", "message": "baseVersion 0 does not match 1"}
```

Sent when the server cannot continue: a frame it cannot parse, or a `baseVersion` mismatch. The server drops the connection right after sending it.

## Versions, timestamps and ordering

### Query-set version

Each connection has one counter on the server, starting at 0. It is the only sequencing the protocol has.

- A `ModifyQuerySet` is accepted when `baseVersion` equals the counter. The server then sets the counter to `newVersion` and answers with a `Transition` from the old value to `newVersion`. The server does not check that `newVersion` is larger.
- A `baseVersion` below the counter is also accepted, provided it is not below the version the previous `ModifyQuerySet` left the counter at. That can only be a client that sent its change before it had read a push that moved the counter on. The server then ignores `newVersion` and answers with a `Transition` from the counter to the counter plus one, which carries on from the push the client is about to read.
- Any other `baseVersion` (ahead of the counter, or behind the version the previous change left it at) gets a `FatalError`, the connection is dropped, and none of the modifications run.
- A push adds 1 to the counter and sends a `Transition` from the old value to the new one. A push with nothing to report sends nothing and leaves the counter alone.

A client keeps the `endVersion` of the last `Transition` it applied. Each new `Transition` must have `startVersion` equal to that value and `endVersion` greater than `startVersion`. Both shipped clients treat anything else as a broken stream: they drop the socket and reconnect. They keep one `ModifyQuerySet` in flight at a time, waiting for its answer before sending the next batch, and send `newVersion = baseVersion + 1`.

Because a push can land between a change being sent and its answer, the answer is recognised by what it holds, one item for each modification in the change, and not by its `startVersion`. The server answers a change before it pushes anything for the queries that change added, so the first `Transition` that holds the items a client is waiting for is the answer.

### Commit timestamps

A commit timestamp is a logical counter that rises with each commit, starting at 1. It is not a wall-clock time. Compare timestamps numerically.

- `MutationResponse.ts` is the commit timestamp of a successful mutation. For an operation that wrote nothing it is the timestamp of the snapshot the operation read.
- Every resource the commit wrote carries the same value as `meta.versionId`, a decimal string, in the response and in later reads.
- `Transition` and `QueryUpdated` carry no timestamp. A client cannot tell from the message at which snapshot a result was computed.
- `queryId` and `requestId` are only labels chosen by the client. Keep them small enough for your language's JSON numbers.

### Ordering

- Apply `Transition` messages in the order received, and the items inside one in array order. For one query the latest `QueryUpdated` wins. There is no per-query sequence number.
- Match a `MutationResponse` to its request by `requestId`.
- On one socket, the server writes the `MutationResponse` for a write before it writes the `Transition` that the write caused, because it finishes one incoming message before it looks at invalidations. Across two sockets nothing orders the two messages.
- The server re-runs each query in a push separately, so it does not promise that all items in one `Transition` were computed at the same snapshot. If a commit lands in between, it triggers another push.

### Bursts of writes

A commit can land on what a live query reads while the server is running that query. The run is then the true result after an earlier commit, but no longer the newest one. The server runs the query again after a short wait, and waits longer each time this happens again: 5 ms at first, and 100 ms at most. The writes do not wait for it.

- **The client always gets the result after the last commit,** normally within about 100 ms of it plus the time the query takes. A burst of writes does not end a live query.
- **A burst is folded into few results.** While commits keep overtaking the query, the server holds a result back for up to 250 ms to send a newer one in its place. After that it sends the result it has, so a query on data that never stops changing gets a new result a few times each second.
- **Every result is the state after one commit,** and never older than the result before it. A result that is held back is skipped, so a client does not see the result after each commit.
- The connection answers other messages, and other live queries are run, in the meantime.

A server up to version 0.1.2 gave up after 8 runs instead, and ended the query with `QueryFailed`, code `transient` and the text `query stayed stale`.

### Updates without a full run

For some searches, the server keeps the last result and changes only the entries that a commit wrote. The client gets the same `Transition` that a full run gives: the same `value`, at the same moments. The protocol does not change.

The server keeps the result of a search when all of these are true:

- The operation is `{type}/search`, with `_sort`.
- The other arguments are search parameters of that type, `_count`, or `_id`, `_lastUpdated`, `_tag`, `_profile`, `_security`, and `_source`. A modifier is `:exact`, `:contains`, `:missing`, `:not`, or none.
- The page holds every match: it has fewer entries than `_count`, or there is no `_count`.
- The search reads only the indexes of its own type, and the search parameter definitions do not change.

The server runs the search in full in every other case. Examples are `_include`, `_revinclude`, a chain, `_has`, `_compartment`, a patient-scoped token, `_total`, `_elements`, `_summary`, a page past the first, a full page, a de-identified view, and a scope that a search limits. The server also runs it in full when more than 64 resources of the type changed since the last result, on a replica, and after a commit that wrote index rows alone.

### Shared runs

When several connections watch the same query, the server runs it once and sends the result to each of them. Each connection still gets its own `Transition`, with its own versions. A query is the same when all of these are equal:

- The server, or the tenant.
- `udfPath`, and `args` as the server reads them after it checks the token. These include the token's scopes in the order that the token lists them, and the patient that a patient-scoped token is limited to.
- The token's scopes and patient.

So two callers with different access never share a result. A query with a de-identified view is never shared, because each watch has its own pseudonyms.

The first `QueryUpdated` of an `Add` that joins a running query is the result that the query has, when no commit since then changes it. Otherwise the server runs the query for that `Add`. The rule in [ModifyQuerySet](#modifyqueryset) does not change: the answer is no older than the last commit when the server took the `Add`.

### Transactions

`Bundle/transaction` runs as one database transaction. It commits at one timestamp or, if any entry fails, not at all, and the error comes back as a failed `MutationResponse`. Live queries are told about the commit once, with all the keys it wrote, and each affected query is re-run once afterwards. A subscriber therefore sees all of a transaction's effects on a query result, or none of them. The transaction shows up as one `QueryUpdated` per affected query, normally in one `Transition`. The resources it wrote all carry the same `meta.versionId`, equal to the response's `ts`.

`Bundle/batch` is different: each entry is its own commit, so a subscriber can see a batch half applied, and `ts` is that of the last entry that ran without error. On a replica, see [Replicas](#replicas-and-read-your-writes).

## Errors

| Situation | Reported as | Connection |
|-----------|-------------|------------|
| Not JSON, unknown `type`, unknown modification `type`, or a missing or mistyped field | `FatalError`, with the parser's message | Dropped |
| `baseVersion` does not match | `FatalError` | Dropped |
| An `Add` fails: unknown or write operation, scope, bad arguments, not found, rate limit, query cap | `QueryFailed`, with a `code`, in the `Transition` that answers the `ModifyQuerySet` | Stays open. The query is not registered. |
| A re-run fails after the query was registered | `QueryFailed`, with a `code`, in a pushed `Transition` | Stays open. See below. |
| A mutation fails: scope, validation, conflict, rate limit, a full tenant, no primary | `MutationResponse` with `success: false` and an `OperationOutcome` in `result` | Stays open |
| The upgrade is refused | HTTP 401 or 429 before any WebSocket exists | None |

When the server ends a connection itself, as after a `FatalError`, it does not send a Close frame. It drops the socket, so a client usually sees an abnormal closure with no close code.

`OperationOutcome` issue codes the server produces for mutations: `forbidden` (scope), `throttled`, `too-costly` (the tenant stores more than its [`storage_bytes` limit](clustering.md#connections-and-limits-per-tenant) and the operation could store more, where REST answers `507`; reads and deletes go on), `transient` (a replica that cannot reach the primary, or a write shed for write contention, which you can send again), `not-found`, `deleted`, `conflict`, `invalid`, `not-supported`, `exception`, or the issues of a validation outcome. Scope refusals are plain text in `diagnostics`, such as `scope does not allow Patient/create`.

`QueryFailed.error` strings written by the server itself include `{path} writes and cannot be subscribed`, `{path} signs a new card each time it runs and cannot be subscribed: send it as a Mutation`, `scope does not allow {path}`, `invalid value "{value}" for search parameter {name} on {type}: {what was expected}` (a search value that cannot be read as its type, such as a date that is not one: a live query is never lenient, so it fails now rather than staying empty, and `Prefer: handling=lenient` has no say in it), `token is limited to a different patient`, `too many live queries: a connection may hold {cap}`, and the rate and quota messages in the next section.

### Query failure codes

`error` is for a person: its wording can change between releases. A program switches on `code`, the FHIR [IssueType](https://hl7.org/fhir/R4/valueset-issue-type.html) that applies, and the same one on every `QueryFailed` whether the query failed when it was added or when a write made the server run it again. It is the code a mutation that failed the same way carries in its `OperationOutcome`.

| `code` | When |
|--------|------|
| `deleted` | The resource a live `read` watches was deleted. The usual cause of a pushed `QueryFailed`. The text still says "not found", as a REST `read` of a deleted resource does; the code is the difference |
| `not-found` | The resource a query names, or its type, does not exist when the query is added |
| `forbidden` | The token's scopes, or its patient compartment, do not allow the query |
| `throttled` | A rate limit or quota refused the `Add`. Trying again later can work |
| `too-costly` | A cap refused it: `max_live_queries`, or an operation the server will not run because the answer would be too large to be complete (`Patient/$match` over more candidates than it compares) |
| `invalid` | The operation or its arguments cannot be run as a live query: a write name or a Bundle, a search value that cannot be read, a missing argument |
| `not-supported` | The operation is read-only but is never run as a live query: `Patient/$health-cards-issue`, which signs a new card each time it runs. Send it as a `Mutation` |
| `transient` | The server could not answer now and may later: add the query again. A burst of writes is no longer a cause (see [Bursts of writes](#bursts-of-writes)) |
| `exception` | The server failed |

A server may send a code not in this table, and an older server sends none; a client treats a code it does not know, or none, as a failure it can only report. The shipped clients give it as the `Code` of a `*QueryError` (Go, from `Watch.Next`) and the `code` of a `QueryError` (TypeScript, from `watch.next()`).

After a pushed `QueryFailed` the server drops the query, as it does when the result left a patient-scoped token's compartment. A failed re-run is typically a watched resource that was deleted, which is `code` `deleted`. A `QueryFailed` is final for that `queryId`: nothing revives it if a later write would make the query succeed again, and it no longer counts under `max_live_queries`. Both shipped clients forget the query too. To watch again, send an `Add`.

## Limits and rate limiting

The limits in this section apply only when the operator has turned on `[rate_limit]`, and quotas only with `[quota]`. Without them nothing on `/sync` is limited, though metering and audit, which `refhir.toml.example` enables, still record `/sync` messages. [Rate limits, quotas, metering and audit](governance.md) covers configuration. The defaults quoted below are those of an enabled `[rate_limit]`.

- **The upgrade** is a request of class `sync`, charged against the caller's bucket. A refused upgrade is HTTP 429 with a `Retry-After` header, an `OperationOutcome` with code `throttled`, and `RateLimit-*` headers where a bucket decided it.
- **`max_sync_connections`** (default 10, `0` for no limit) is the number of sockets one caller may hold. The caller is the token's client and user, or the address when there is no token. When a caller is at the limit the upgrade is refused with 429 and `Retry-After: 5`. Servers sharing a database divide the limit between them.
- **`max_live_queries`** (default 100, `0` for no limit) is the number of live queries one connection may hold. An `Add` over the limit fails with `QueryFailed` (`too many live queries: a connection may hold 100`). Replacing a `queryId` does not count as another query.
- **Each `Add`** is charged as class `sync`, whatever its operation, so `Add` items in one frame are charged one by one. A refused `Add` becomes a `QueryFailed` with text such as `rate limit exceeded: try again in 3 seconds`, or for a quota `{what} used up ({used} of {limit}); it starts again at {time}`. It carries no `retryAfterSeconds`.
- **Each `Mutation`** is charged by the class of its operation: `write`, `bundle`, `read`, `search` or `operation`. A refused one gets a `MutationResponse` with `success: false`, an `OperationOutcome` with code `throttled`, and `retryAfterSeconds`.
- **Not charged:** `Remove`, pings, and the pushes themselves. Pushes are metered under class `push` and are never refused, which is why `max_live_queries` exists: each live query costs a re-run whenever a write overlaps it.
- **Audit,** when on: a mutation and the first answer of an `Add` are audited, and a refused scope check is recorded as a 403. Re-runs are not audited one by one.
- **Message size:** the server sets no limit of its own, so the WebSocket library's defaults apply. The Go client sets a 16 MiB read limit, so a larger single message closes its connection.

```json
{"type": "MutationResponse", "requestId": 3, "success": false, "result": {"resourceType": "OperationOutcome", "issue": [{"severity": "error", "code": "throttled", "diagnostics": "rate limit exceeded: try again in 3 seconds"}]}, "retryAfterSeconds": 3, "ts": null}
```

The shipped clients do not retry a refused mutation, so `retryAfterSeconds` is for the caller to use. They do honor a `Retry-After` on a refused upgrade when they dial again (for at most a minute). A custom client should honor both.

## Reconnect and recovery

When the socket ends for any reason, the server drops every query that connection held. A new connection starts at version 0 with no queries, and writes committed while the client was away are not replayed.

This works without replay because results are never diffs. After resubscribing, the first `QueryUpdated` for each query is the current full result.

A connection that sent `"resumable": true` can be resumed. The server keeps its version and a fingerprint of each result it sent. A new connection sends `Resume`, and the server sends only the results that changed. See [Resume](#resume).

Both shipped clients do the following, and a custom client has to do the same:

1. Treat a socket close, an unparseable frame, an unknown message `type`, a `FatalError` or an out-of-sequence `Transition` as a dropped connection.
2. Fail every mutation in flight. Neither client retries them. The outcome of such a mutation is unknown: it may have committed before the drop. `create` assigns a new id each time, so retrying one blindly can create a duplicate. The clients fail these with a disconnected error (`ErrDisconnected` in Go, `DisconnectedError` in TypeScript), which means "in doubt".
3. Throw away any unsent or in-flight `ModifyQuerySet`.
4. Dial again with backoff until it works or the client is closed. TypeScript starts at 50 ms, doubles to 1 s, and adds jitter. Go waits 50, 100, 200, 400, 800, then 1600 ms between attempts and repeats the last, with no jitter, and each dial attempt times out after 10 s. A network error is retried for as long as it lasts. Each dial asks for the bearer token first: a client given a [token source](#renewing-a-token) calls it every time, and one given a plain token sends the same one. A refused upgrade is read by its status. HTTP 401 with a token source is asked once more: the client calls the source again and dials with what it returns, unless that is the very token just refused. HTTP 401 that stands after that, or with a plain token, and HTTP 403, are final, because the token will not work if asked again: the session ends and every watch and mutation fails with the refusal (`UpgradeError` in TypeScript, `*UpgradeError` in Go). An error from the source itself is retried with the backoff. Any other refusal is retried after the longer of the backoff and its `Retry-After` header, at most a minute. A browser cannot see why a handshake failed, so the TypeScript client there retries every failure.
5. If the client has a `session` id and a version above 0, send `Resume` with that id, that version, and every live query in ascending `queryId`. Send no `ModifyQuerySet` until the answer. When the answer is a `Transition` with `"resumed": true`, apply it and continue. When the answer is `ResumeFailed`, or the socket drops before the answer, forget the `session` id and do step 6.
6. Reset the version to 0, then send one `ModifyQuerySet` with `baseVersion: 0`, `newVersion: 1` and an `Add` for every live query, in ascending `queryId`, reusing the same ids, paths and arguments. The shipped clients set `"resumable": true` on every `ModifyQuerySet`.
7. Keep each query's last value until the new `QueryUpdated` arrives. After a resume, a query that did not change gets no new value. The shipped clients do not tell a watcher that a gap happened.

**Calls made while the client dials again.** A mutation is never held until the socket is back and sent then: it was not written, and the caller has to be able to tell that from a write that may have been applied.

- A mutation made while the client has no socket fails at once with a not-sent error (`ErrNotSent` in Go, `NotSentError` in TypeScript). Nothing was written, so it can be tried again once the client reports it is connected (`Connected()` in Go, `connected` in TypeScript). Only a mutation that was sent and lost its answer fails with the in-doubt error above.
- A call whose context has ended (Go) or whose `signal` has aborted (TypeScript) is not sent when the connection comes back, whether a mutation or a new live query: its caller gave up, and could not know it was run afterwards.
- A new live query made while the client dials again waits, and is added after the redial with the others.

The server sends no pings and sets no idle timeout, and neither shipped client sends pings, so a half-open connection is only noticed when TCP notices. A client that needs faster detection can send WebSocket pings, which the server answers.

## Replicas and read-your-writes

A replica serves `/sync` like a primary, using the process roles described in [Several processes on one database](clustering.md).

- **Queries** run against the replica's own snapshot. They are invalidated when the replica applies a commit that the primary made, so a live query on a replica trails the primary by the replica's refresh lag.
- **Mutations** are tried locally. When the commit fails because the process is read-only and `--primary-url` is set, the replica sends the mutation to the primary's `/sync` and relays the primary's `MutationResponse` unchanged. Each client socket has one WebSocket to the primary. The replica opens it for the first mutation that goes there, uses it for the mutations after that, and closes it after 30 s with no mutation or when the client socket ends. The replica sends the caller's bearer token as an `Authorization` header (taken from the header or the query parameter). The primary applies the same scopes and limits and audits each message as its own. The replica connects with a 10 s timeout and waits up to 120 s for each answer.
- **Before it relays the answer,** the replica waits up to 500 ms for its own snapshot to reach the commit's `ts`. A live query on the replica then reflects the write by the time the caller hears of it. If the wait times out the response is sent anyway.
- **Failures:** with no `--primary-url`, the mutation fails with code `transient` and `this server is a read-only replica; send writes to the primary`. If the primary cannot be reached, it fails with code `transient` and `could not reach the primary: ...`. Both have `ts: null`.
- **`Bundle/batch`** is sent to the primary when it has an entry that is not a read, like any other write. A batch of reads is answered by the replica. (Each entry of a batch commits on its own, so a replica that ran one itself would refuse its writes entry by entry inside a successful response.)

The read-your-writes headers `X-Refhir-Commit-Ts` and `X-Refhir-Min-Ts` belong to REST. The server skips them for `/sync`: the upgrade response carries no `X-Refhir-Commit-Ts`, and a `X-Refhir-Min-Ts` sent on the upgrade is ignored. On `/sync` the commit timestamp is `MutationResponse.ts`.

The shipped clients use it like this: they remember the highest `ts` from successful mutations, and from `X-Refhir-Commit-Ts` on REST responses, and send it as `X-Refhir-Min-Ts` on later REST calls so a replica waits or forwards instead of answering from an older snapshot. They do not use it for subscriptions. The first result of an `Add` on a replica reflects the replica's snapshot at that moment, which may predate a write the same client made over REST. A later `Transition` follows once the replica applies the commit. The protocol has no way to ask an `Add` to wait for a timestamp, and `QueryUpdated` has no timestamp to check afterwards.

## Worked exchanges

Messages go one per line. `...` marks a part left out. Versions continue across exchanges 1 to 3 on the subscriber's socket.

### 1. Subscribe to a search

The server holds one patient, `p1`, which is active.

```text
client -> server
{"type":"ModifyQuerySet","baseVersion":0,"newVersion":1,"modifications":[{"type":"Add","queryId":1,"udfPath":"Patient/search","args":{"active":"true"}}]}

server -> client
{"type":"Transition","startVersion":0,"endVersion":1,"modifications":[{"type":"QueryUpdated","queryId":1,"value":{"resourceType":"Bundle","type":"searchset","total":1,"entry":[...]},"logLines":[]}]}
```

### 2. A write on another connection, and the push

A second connection updates `p1`. The writer gets its answer, and the subscriber's query is re-run and pushed.

```text
writer -> server
{"type":"Mutation","requestId":4,"udfPath":"Patient/update","args":{"id":"p1","resource":{"resourceType":"Patient","id":"p1","active":true,"name":[{"family":"Bee"}]}}}

server -> writer
{"type":"MutationResponse","requestId":4,"success":true,"result":{...},"ts":"<commit timestamp>"}

server -> subscriber
{"type":"Transition","startVersion":1,"endVersion":2,"modifications":[{"type":"QueryUpdated","queryId":1,"value":{"resourceType":"Bundle","type":"searchset","total":1,"entry":[{"resource":{"resourceType":"Patient","id":"p1","name":[{"family":"Bee"}],...}}]},"logLines":[]}]}
```

The push is a version step of one (1 to 2), as the client expects. A `Patient/create` mutation has the same shape, with `args` of `{"resource": {...}}`. The server assigns the new resource's `id`, which is in `result`. A `Bundle/transaction` with `args` of `{"resource": <Bundle>}` is the same, and its `result` is a `transaction-response` Bundle.

### 3. Remove a query

The subscriber stops caring about query 1. Its `baseVersion` is the `endVersion` of the last `Transition` it applied.

```text
client -> server
{"type":"ModifyQuerySet","baseVersion":2,"newVersion":3,"modifications":[{"type":"Remove","queryId":1}]}

server -> client
{"type":"Transition","startVersion":2,"endVersion":3,"modifications":[{"type":"QueryRemoved","queryId":1}]}
```

Later writes no longer produce pushes for query 1.

### 4. A write the token may not make

With SMART on and a token that holds only `user/Patient.read`. The socket stays open.

```text
client -> server
{"type":"Mutation","requestId":1,"udfPath":"Patient/create","args":{"resource":{"resourceType":"Patient",...}}}

server -> client
{"type":"MutationResponse","requestId":1,"success":false,"result":{"resourceType":"OperationOutcome","issue":[{"severity":"error","code":"forbidden","diagnostics":"scope does not allow Patient/create"}]},"ts":null}
```

For a live query refused by the connection's query cap, the first `Add` (query 1) was accepted at version 1. A second `Add` (query 2, `baseVersion` 1) on a connection limited to one query returns:

```text
server -> client
{"type":"Transition","startVersion":1,"endVersion":2,"modifications":[{"type":"QueryFailed","queryId":2,"error":"too many live queries: a connection may hold 1","code":"too-costly","logLines":[]}]}
```

## Related

- [SMART on FHIR](smart.md) for tokens and scopes.
- [Rate limits, quotas, metering and audit](governance.md) for the limits that apply to `/sync`.

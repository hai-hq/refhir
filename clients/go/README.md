# ReFHIR Go client

Go client for [ReFHIR](https://github.com/hai-hq/refhir): reactive FHIR over the `/sync` WebSocket, with optional HTTP for metadata and one-off REST calls.

Module: `github.com/hai-hq/refhir/clients/go`  
Package name: `refhir`  
TypeScript sibling: [`clients/ts`](../ts) (`@haihq/refhir`)

## Requirements

- Go 1.27+
- A running `refhir` server (see [Getting started](../../docs/getting-started.md))

## Install

From another module:

```bash
go get github.com/hai-hq/refhir/clients/go
```

`go get` fetches the latest tagged version. To use a clone of this repository instead, add a `replace` directive to your `go.mod`.

## Demo data (seed script)

Loads `.json` files from a directory (single resources or Synthea-style Bundles) and commits them in transaction batches over `/sync`.

```bash
REFHIR_PACKAGE_DOWNLOAD=true cargo run -p refhir -- --memory --update-as-create
cd clients/go
go run ./cmd/seed -url http://127.0.0.1:8080
```

The data names its own ids, so the script sends each resource as `PUT [type]/[id]`. The server must be started with `--update-as-create`.

Default `-dir` resolves `fixtures/mock-fhir/library` from the repo root, or `../../fixtures/mock-fhir/library` when run from `clients/go`.

| Flag | Meaning |
|------|---------|
| `-dir` | Folder of `.json` files (recursive) |
| `-url` | Server origin |
| `-batch` | Resources per transaction (default 40) |
| `-token` | SMART bearer |
| `-insecure` | Allow `http://` to a host that is not loopback |
| `-timeout` | Overall deadline |

Generating ~100 patients with [Synthea](https://github.com/synthetichealth/synthea), custom org names, and folder layout: [fixtures/mock-fhir/README.md](../../fixtures/mock-fhir/README.md).

## Quick start

```go
package main

import (
	"context"
	"encoding/json"
	"log"

	"github.com/hai-hq/refhir/clients/go"
)

func main() {
	ctx := context.Background()
	client, err := refhir.Dial(ctx, "http://127.0.0.1:8080")
	if err != nil {
		log.Fatal(err)
	}
	defer client.Close()

	patient := json.RawMessage(`{
		"resourceType": "Patient",
		"active": true,
		"name": [{"family": "Ann"}]
	}`)
	_, err = client.Create(ctx, "Patient", patient)
	if err != nil {
		log.Fatal(err)
	}

	watch, err := client.Search(ctx, "Patient", map[string]string{"active": "true"})
	if err != nil {
		log.Fatal(err)
	}
	defer watch.Close()

	log.Printf("current: %s", watch.Latest())

	// Blocks until another client (or this one) commits a change that affects the search.
	updated, err := watch.Next(ctx)
	if err != nil {
		log.Fatal(err)
	}
	log.Printf("updated: %s", updated)
}
```

Run the server without a database file:

```bash
REFHIR_PACKAGE_DOWNLOAD=true cargo run -p refhir -- --memory
```

The server assigns the id of every resource it creates and ignores one in the body (see [Resource ids](../../docs/fhir-api.md#resource-ids)). Later examples use `p1` as a stand-in for an id you already have.

## Model

| Piece | Role |
|--------|------|
| `Client` | One WebSocket session to `/sync` |
| `Watch` | Subscription to a read-only operation, with `Latest` and `Next` |
| `Mutate` | One write operation. It waits for `MutationResponse` |

Reads and searches go through **watch**. Creates, updates, deletes, and transaction bundles go through **mutate**. Both use the same socket, so a watch on `Patient/search` updates when a `Patient/update` on that session (or another connection) commits.

FHIR REST CRUD is not duplicated on HTTP in this client. Use `Metadata` and `Do` when you need a single HTTP round trip without a subscription.

Resources are **JSON** (`json.RawMessage`). There are no generated R4 structs. Types match whatever packages the server installed.

The client sends and gives the bytes of a resource as they are, so a decimal keeps its digits: `38.60` is another value than `38.6` in FHIR. If you decode a resource, decode a decimal into `json.Number`. A `float64` drops the zero, and sending the resource back would change it.

## Connecting

```go
client, err := refhir.Dial(ctx, "http://127.0.0.1:8080")
```

`baseURL` is the HTTP origin. The client dials `ws://host/sync` (or `wss://` for `https`).

`Dial` accepts `http://` and `ws://` only for a loopback host: `localhost`, `*.localhost`, `127.0.0.0/8`, or `::1`. For any other host, it returns `refhir.ErrInsecureTransport`. The client also refuses to follow a redirect to such a URL.

Options:

```go
refhir.Dial(ctx, baseURL, refhir.Bearer(accessToken))
```

`Bearer` sets `Authorization` on the WebSocket upgrade and on `Metadata` / `Do`, always to the same token.

Give a token that expires as a source instead (for example, a gateway's five-minute OAuth tokens):

```go
refhir.Dial(ctx, baseURL, refhir.WithTokenSource(func(ctx context.Context) (string, error) {
	return gateway.Token(ctx) // your client-credentials call, cached as you like
}))
```

The client calls the `WithTokenSource` function for the first upgrade, for every redial, and for every `Do` / `Metadata` call. A session can therefore outlive any one token. It runs on the session's goroutine and on callers of `Do`, so it must be safe for that. See [Reconnect](#reconnect) for what the client does when the server refuses a token.

```go
refhir.Dial(ctx, baseURL, refhir.WithReadYourWrites(false)) // default: on
```

`WithReadYourWrites` controls [read-your-writes](#read-your-writes) for REST calls.

```go
refhir.Dial(ctx, baseURL, refhir.WithHTTPClient(httpClient))
```

`WithHTTPClient` sets the HTTP client for the WebSocket upgrade and for REST calls, for a proxy, your own TLS settings, or connections that you count.

```go
refhir.Dial(ctx, "http://refhir:8080", refhir.WithInsecureTransport())
```

`WithInsecureTransport` allows `http://` and `ws://` to a host that is not loopback. Use it only on a network that you trust. The token and the data cross the network unencrypted.

Always call `Close` when finished. It tears down watches and the background session loop.

## Watches

### Helpers

```go
watch, err := client.Search(ctx, "Observation", map[string]string{
	"patient": "Patient/p1",
	"status":  "final",
})
watch, err := client.Read(ctx, "Patient", "p1")
```

Search parameter values must be **strings**, matching the server. A comma inside a value is OR
(`"status": "free,busy"`).

### Low-level

```go
watch, err := client.Watch(ctx, "Observation/search", map[string]any{
	"patient": "Patient/p1",
	"status":  "final",
})
```

`Watch` blocks until the first committed result arrives, then returns the `Watch`.

A parameter that a URL would give more than once, which FHIR reads as AND, is a `[]string` in
`Watch` and `Query` arguments:

```go
watch, err := client.Watch(ctx, "Slot/search", map[string]any{
	"status":         "free",
	"schedule.actor": []string{"HealthcareService/h1", "Location/l1"},
})
```

```go
value := watch.Latest()           // last committed JSON (search Bundle or single resource)
next, err := watch.Next(ctx)      // wait for a newer committed result
err := watch.Close()              // send Remove on the socket
n := watch.Updates()              // how many results the server has sent
```

`Next` only returns values you have not already consumed via a prior `Watch` / `Next`. After `Close`, `Next` returns an error.

Two `Search` calls with the same parameters are two subscriptions (two query IDs). The client does not dedupe them.

## Writes

```go
created, err := client.Create(ctx, "Patient", resourceJSON)
updated, err := client.Update(ctx, "Patient", "p1", resourceJSON, ifMatch)
deleted, err := client.Delete(ctx, "Patient", "p1")
bundle, err := client.Transaction(ctx, transactionBundleJSON)
```

`Update` passes `ifMatch` only when non-empty (maps to `meta.versionId` / OCC on the server).

### Writes that rest on a live query

Every write takes `WriteOption`s last. `Assume` makes the write rest on what live queries returned.
The server refuses the write if any of their results has changed by the time it commits. This
holds even when the change is a resource that newly matches, which `ifMatch` cannot catch. Take
the assumption with `Watch.Assumption` when the decision is made, from the result it is made on:

```go
allergies, err := client.Search(ctx, "AllergyIntolerance", map[string]string{"patient": "Patient/123"})
basis, err := allergies.Assumption() // what the decision rests on, captured now

// ... decide ...

_, err = client.Create(ctx, "MedicationRequest", prescription, refhir.Assume(basis))
var refused *refhir.OutcomeError
if errors.As(err, &refused) {
	// issue code "conflict": the allergies changed after the decision was made. Decide again.
}
```

Taking the assumption at the write instead, from whatever the watch holds then, would rest the
write on a change the decision never saw. `Fingerprint` computes one for a result read some other
way, for an `Assumption` you build yourself. The
[FHIR API](../../docs/fhir-api.md#writes-that-rest-on-what-a-query-returned-assumptions) has the rules.

One-shot read without staying subscribed:

```go
body, err := client.Query(ctx, "Patient/read", map[string]any{"id": "p1"})
```

### Arbitrary operations

```go
result, err := client.Mutate(ctx, "Patient/update", map[string]any{
	"id":       "p1",
	"resource": resourceJSON,
})
```

Paths are `{ResourceType}/{operation}` for any type the server catalog includes, for example `Patient/create`, `Observation/search`, and `Bundle/transaction`.

### Operation arguments

The server expects these JSON `args`:

| Path | `args` |
|------|--------|
| `{Type}/create` | `{"resource": <json>}` |
| `{Type}/read` | `{"id": "..."}` |
| `{Type}/update` | `{"id", "resource", "ifMatch"?}` |
| `{Type}/delete` | `{"id": "..."}` |
| `{Type}/search` | flat object, **string values only** |
| `Bundle/transaction` | `{"resource": <bundle>}` or the bundle object |

Subscribed paths must be read-only. Subscribing to a write operation yields `QueryFailed` on the socket.

### Errors

A live query the server stopped answering fails `Watch.Next` (or the `Watch` call, if its first run failed) with a `*refhir.QueryError`. `Message` is plain text whose wording is not a contract. Switch on `Code`, the FHIR IssueType the server gave:

```go
var failed *refhir.QueryError
if errors.As(err, &failed) && failed.Code == refhir.CodeDeleted {
	// the resource being watched was deleted
}
```

The codes are `CodeDeleted` (a watched resource was deleted, the usual cause), `CodeNotFound`, `CodeForbidden` (scopes), `CodeThrottled` (a rate limit), `CodeTooCostly` (a cap, such as the number of live queries), `CodeInvalid`, `CodeTransient`, and `CodeException`. `Code` is empty for a server that sends none. The query is over once it has failed. To watch again, call `Watch` again. The codes are listed in [the protocol](../../docs/sync-protocol.md#query-failure-codes).

Failed mutations return `*refhir.OutcomeError`. `Outcome` is the full `OperationOutcome` JSON from the server. The error message holds only its first 256 bytes.

```go
var outcome *refhir.OutcomeError
if errors.As(err, &outcome) {
	// handle outcome.Outcome
}
```

Successful mutations return the operation result JSON (often the saved resource).

## HTTP

```go
meta, err := client.Metadata(ctx) // GET /metadata

body, err := client.Do(ctx, http.MethodGet, "/Patient/p1", nil)
```

Non-2xx responses return `*refhir.HTTPError` with `Status` and `Body`. `Body` is the full response. The error message holds only its first 256 bytes.

### Read-your-writes

Against a replica, a read right after a write could be served before the replica has applied that write. To avoid that, the client tracks the highest commit timestamp it has seen:

- `X-Refhir-Commit-Ts` on every REST response (`Do`, `Metadata`)
- `ts` on every successful `/sync` `MutationResponse` (`Create`, `Update`, `Delete`, `Transaction`, `Mutate`)

The client sends it as `X-Refhir-Min-Ts` on every later REST request. The server holds the read until it has caught up to that timestamp, or forwards it to the primary. The timestamp only moves up. A stale response never lowers it.

```go
ts := client.LastCommitTs() // 0 until the server has reported one
```

This is on by default. `WithReadYourWrites(false)` stops the header from being sent. `LastCommitTs` still tracks. Watches are not affected. They follow committed state over `/sync`.

## Reconnect

If the WebSocket drops or the server sends `FatalError`, the client dials again and resumes the connection. It sends `Resume` with the last version it saw and every live `Watch`. The server sends only the results that changed while the client was away. When the server cannot resume, the client resets its query-set version to `0` and sends **Add** for every live `Watch`.

- A `Watch` whose result changed gets the new result through `Next` (or `Latest` after that). A `Watch` whose result did not change gets nothing new.
- **In-flight mutations are not retried.** They fail with `refhir.ErrDisconnected`, which means "in doubt". The write may have been applied. Check before you send a create again.
- **A mutation is never held until the redial and sent then.** While the client has no socket, `Mutate` fails at once with `refhir.ErrNotSent`. Nothing was written, so it is safe to try again once `client.Connected()` is true. A `Mutate` or a `Watch` whose `ctx` ends while the client dials again is not sent when the connection returns. A `Watch` made during the redial waits and is added after it.

The client sends a ping every 25 seconds. If the pong does not come in 10 seconds, the client closes the socket and dials again. Each dial has a 10-second timeout. After a failed dial, the client waits a random time before it dials again. The longest possible wait doubles after each failure, up to 30 seconds.

After a reconnect, `Latest` of every `Watch` is the current committed state, or a newer result follows. The protocol side is in [Reconnect and recovery](../../docs/sync-protocol.md#reconnect-and-recovery).

**A refused upgrade, and renewing the token.** The server ends a socket whose token expired or was revoked. A long-lived session therefore needs a new token at the redial. With `WithTokenSource`, the client asks the source for each dial. If the server answers HTTP 401, the client asks the source once more and dials again before it gives up. The source may have renewed the token in the meantime. The watches stay open and see the new result, as after any drop. A second 401, or a source that returns the same token that the server refused, ends the session. HTTP 403 ends it at once, because asking again does not make the token work. Every `Watch` and `Mutate` then returns a `*refhir.UpgradeError` (`Status`, `RetryAfter`). `Dial` returns one too if the first upgrade is refused. With `Bearer`, the client has only the one token, so a 401 at a redial ends the session. An error from the source is not final. The redial tries again after the backoff, and `Dial` returns it. Any other refusal is retried after the longer of the backoff and the server's `Retry-After` (at most a minute). The protocol side is in [Renewing a token](../../docs/sync-protocol.md#renewing-a-token).

## Auth (SMART)

When the server runs with `--smart`, complete the SMART App Launch code+PKCE flow. Alternatively, use `POST /oauth/register` with `--smart-dcr-token`, then `client_credentials`. Then dial with the token:

```go
client, err := refhir.Dial(ctx, baseURL, refhir.Bearer(token))
```

The server rejects a dial without a token on protected routes.

## Protocol (summary)

Client → server: `ModifyQuerySet` (add/remove queries) and `Mutation` (writes).  
Server → client: `Transition` (query results), `MutationResponse`, and `FatalError`.

Operation names use the `udfPath` field, for example `Patient/search`, not REST URLs.

Authentication is the HTTP `Authorization` header on the WebSocket upgrade.

## REST vs sync

| Use | API |
|-----|-----|
| Live search or read | `Search`, `Read`, `Watch` |
| Write | `Create`, `Update`, `Delete`, `Transaction`, `Mutate` |
| CapabilityStatement | `Metadata` |
| Ad hoc REST | `Do` |

Standard FHIR clients can still use HTTP against the same server. This library is for staying aligned with **committed** query results over `/sync`.

# ReFHIR TypeScript client

Node client for [ReFHIR](https://github.com/hai-hq/refhir): reactive FHIR over `/sync`, plus HTTP for metadata.

Package: `@haihq/refhir`  
**Node 20+** uses `ws` and sends the token in the `Authorization` header of the `/sync` upgrade. **Browsers** use the native `WebSocket` and send the token in a subprotocol. See [Browser tokens](#browser-tokens).

## Install

```bash
npm install @haihq/refhir
```

## Quick start

```ts
import { dial } from "@haihq/refhir";

const client = await dial("http://127.0.0.1:8080");
await client.create("Patient", {
  resourceType: "Patient",
  active: true,
  name: [{ family: "Ann" }],
});

const watch = await client.search("Patient", { active: "true" });
console.log(watch.latest());
// A parameter a URL would give twice (AND) is an array; a comma inside one string is OR.
await client.search("Slot", {
  status: "free",
  "schedule.actor": ["HealthcareService/h1", "Location/l1"],
});

const updated = await watch.next();
console.log(updated);

await client.close();
```

The server assigns the id of every resource it creates and ignores one in the body; see [Resource ids](../../docs/fhir-api.md#resource-ids).

SMART (Node):

```ts
const client = await dial("http://127.0.0.1:8080", { token: accessToken });
```

A token that expires (a gateway's five-minute OAuth tokens, say) is given as a function. The client calls it for the first upgrade, for every redial and for every REST call, so a session can outlive any one token:

```ts
const client = await dial("http://127.0.0.1:8080", {
  token: async () => (await fetchAccessToken()).accessToken, // your gateway's client-credentials call, cached as you like
});
```

Browser (or explicit runtime):

```ts
import { dial, dialBrowser } from "@haihq/refhir";

const client = await dialBrowser("https://refhir.example.com", { token: accessToken });
// equivalent: dial(url, { token, runtime: "browser" })
```

### Browser tokens

A browser `WebSocket` cannot set the `Authorization` header. Thus the browser client offers two subprotocols on `/sync`: `refhir.sync` and `refhir.bearer.<token>`. The server selects `refhir.sync`. A subprotocol can hold only the characters of an HTTP token (RFC 7230 `tchar`). A JWT fits. For a token with other characters, `dial` throws.

To send the token as `?access_token=` on `/sync` instead, set `tokenInQuery: true`. Use it only for a server that does not accept the subprotocol. Proxy logs and browser history can keep the URL, and the token with it.

### Cleartext connections

`dial` throws for an `http:` or `ws:` URL whose host is not loopback. Loopback is `localhost`, `*.localhost`, `127.0.0.0/8`, and `[::1]`. To connect to another host without TLS, set `allowInsecure: true`. The token and the data then cross the network as clear text.

### Redirects

The client does not send the token to another origin on a redirect. In Node, a REST call with a token follows redirects in the client and removes `Authorization` when the origin changes. Browsers remove it themselves. The `/sync` upgrade does not follow redirects.

React live search:

```tsx
import { useFHIRQuery } from "@haihq/refhir/react";

function PatientList() {
  const { data, loading, error } = useFHIRQuery({
    baseURL: "http://127.0.0.1:8080",
    resourceType: "Patient",
    params: { active: "true" },
    runtime: "browser",
  });
  if (loading) return null;
  if (error) return <pre>{error.message}</pre>;
  return <pre>{JSON.stringify(data, null, 2)}</pre>;
}
```

## API

| Method | Purpose |
|--------|---------|
| `dial(baseURL, options?)` | Open `/sync` session |
| `client.watch(path, args?)` | Subscribe; blocks until first result |
| `watch.latest()` / `watch.next()` | Read committed JSON |
| `watch.close()` | Remove subscription |
| `client.mutate(path, args, { signal, assume }?)` | Write operation |
| `client.connected` | `false` while the client dials again; `mutate` rejects with `NotSentError` until it is `true` |
| `client.search` / `read` / `query` | Helpers |
| `client.create` / `update` / `delete` / `transaction` | Mutations; each takes `{ signal, assume }` last |
| `watch.assumption()` | What the watch holds now, as an assumption a write can rest on |
| `fingerprint(result)` | The fingerprint of a result read some other way |
| `client.metadata()` | `GET /metadata` |
| `client.doRequest(method, path, body?)` | One HTTP call |
| `client.requestWithHeaders(method, path, body?)` | Same, returning `{ status, headers, body }` |
| `client.lastCommitTs` | Highest commit timestamp seen (`bigint`, `0n` until known) |

### Read-your-writes

Against a replica, a read right after a write could be served before the replica has applied that write. The client tracks the highest commit timestamp it has seen, from `X-Refhir-Commit-Ts` on REST responses and `ts` on successful `/sync` mutations, and sends it as `X-Refhir-Min-Ts` on every later REST request (`doRequest`, `metadata`, SDC calls). The server holds the read until it has caught up, or forwards it to the primary. The value only moves up and is a `bigint` because timestamps are u64.

```ts
const client = await dial(url);                          // read-your-writes on
const created = await client.create("Patient", patient);  // the server assigns the id
client.lastCommitTs;                                     // e.g. 4172n
await client.doRequest("GET", `/Patient/${created.id}`);  // sends X-Refhir-Min-Ts: 4172

await dial(url, { readYourWrites: false });              // never send the header
```

With `readYourWrites: false`, `lastCommitTs` still tracks. In browsers, `fetch` can only read `X-Refhir-Commit-Ts` if the server lists it in `Access-Control-Expose-Headers`; timestamps from `/sync` mutations always count. Watches are not affected: they follow committed state over `/sync`.

Failed mutations throw `OutcomeError` with `.outcome`. The error message holds only the start of the outcome, and `.outcome` holds all of it. HTTP errors throw `HttpError` with `.status` and `.body`.

### Writes that rest on a live query

A write can rest on what live queries returned: the server refuses it if any of their results has
changed by the time it commits, even when the change is a resource that newly matches, which
`ifMatch` cannot catch. Take the assumption when the decision is made, from the result it is made
on, and pass it to the write:

```ts
const allergies = await client.search("AllergyIntolerance", { patient: "Patient/123" });
const basis = await allergies.assumption(); // what the decision rests on, captured now

// ... decide ...

try {
  await client.create("MedicationRequest", prescription, { assume: [basis] });
} catch (error) {
  if (error instanceof OutcomeError) {
    // issue code "conflict": the allergies changed after the decision was made. Decide again.
  }
}
```

Taking the assumption at the write instead, from whatever the watch holds then, would rest the
write on a change the decision never saw. The fingerprint uses Web Crypto, which a browser has only
on `https:` or `localhost`. The [FHIR API](../../docs/fhir-api.md#writes-that-rest-on-what-a-query-returned-assumptions)
has the rules.

### Failed live queries

When the server stops answering a live query, `watch.next()` (and `client.watch`, if the first run failed) rejects with a `QueryError`. Its `message` is plain text whose wording is not a contract; switch on `code`, the FHIR IssueType the server gave:

```ts
try {
  await watch.next();
} catch (err) {
  if (err instanceof QueryError && err.code === "deleted") {
    // the resource being watched was deleted
  }
}
```

The codes are `deleted` (a watched resource was deleted, the usual cause), `not-found`, `forbidden` (scopes), `throttled` (a rate limit), `too-costly` (a cap, such as the number of live queries), `invalid`, `transient` and `exception`. `code` is `""` for a server that sends none. `err.path` is the watched operation and `err.detail` the server's text. The query is over once it has failed: call `client.watch` again to watch again. The codes are listed in [the protocol](../../docs/sync-protocol.md#query-failure-codes).

### Reconnecting

After a dropped socket the client redials with backoff until it is back or `close()` is called. Each wait is random, up to a limit that starts at 50 ms and doubles to 30 s. A socket that drops less than 10 s after it opened waits before the first redial. Then it resumes the connection: it sends `Resume` with the last version it saw, and the server sends only the results that changed. When the server cannot resume, the client adds every live query again under the same ids. Watches stay open and see the current result.

**Tokens.** The server ends a socket whose token expired or was revoked, so a session that outlives its token needs a new one at the redial. With `token` as a function, the client calls it for each dial. If the server answers with HTTP 401, it calls the function once more and dials again before giving up, since the function may have renewed the token in the meantime; a second 401, or a function that returns the very token just refused, ends the session. HTTP 403 ends it at once. An error thrown by the function is not final: the redial tries again after the backoff, and `dial` rejects with it. With a plain string token the client has nothing to ask, so a 401 at a redial ends the session. When the session ends, every watch and `mutate` rejects with an `UpgradeError` (a subclass of `HttpError`, with `.status` and `.retryAfterMs`), as does `dial` if the first upgrade is refused. Any other refusal is retried after the longer of the backoff and the server's `Retry-After`, up to a minute. Only Node can see why an upgrade failed. In a browser, the client retries every failure and asks the function each time. When the socket closes before it opens ten times in a row, the session ends with `SocketOpenError`.

**Dead connections.** In Node, the client pings the server every 25 s. If no pong comes within 10 s, the client ends the socket and redials. The opening handshake times out after 10 s. A browser cannot send pings, so a browser client notices a dead connection only when the browser closes the socket.

**Mutations.** They are not retried. Two errors say how far one got:

- `NotSentError`: nothing was written, because the client had no socket (it is dialling again) or the call's `signal` had aborted. Safe to try again once `client.connected` is `true`. A mutation is never held until the redial and sent then.
- `DisconnectedError`: it was sent and the socket dropped before the answer, so it may have been applied. Check before sending a `create` again.

A `signal` passed to `mutate` or `watch` gives up the call: one that has not been sent is not sent, and one waiting for its answer rejects with the signal's reason (a mutation already sent may still be applied). A `watch` made while the client dials again is added after the redial, unless its signal aborts first.

Batching and protocol details match the Go client (see [clients/go/README.md](../go/README.md)); the reconnect backoff differs. The protocol side of reconnecting is in [Reconnect and recovery](../../docs/sync-protocol.md#reconnect-and-recovery), and of tokens in [Renewing a token](../../docs/sync-protocol.md#renewing-a-token).

## SDC Task response endpoints

`fulfillTask(client, task, response, options?)` completes an SDC Task and posts the response to the Task's `sdc-task-responseEndpoint`. The Task supplies that endpoint, so the client limits where the response can go:

- A relative endpoint must be `Type` or `Type/id`. `Type` must be in `options.resourceTypes`, which is `["QuestionnaireResponse"]` by default. The request goes to the configured server and carries the token.
- An absolute URL on the configured server follows the same rule.
- Any other absolute URL must have an origin in `options.allowedOrigins`, or `options.approveEndpoint(url)` must return `true`. The request carries no token unless you set `options.sendToken: true`.
- An `http:` endpoint must be on a loopback host, unless you set `options.allowInsecure: true`.

`fulfillTask` throws for any other endpoint, before it writes the Task.

```ts
await fulfillTask(client, task, response, {
  allowedOrigins: ["https://forms.example.org"],
});
```

## Mock data

Seed JSON from `fixtures/mock-fhir/library` while the server is running. The data names its own ids, so each resource is sent as `PUT [type]/[id]`, which needs a server started with `--update-as-create`:

```bash
cd clients/ts && npm run seed -- -url http://127.0.0.1:8080
```

To seed a server on another host over `http:`, add `-insecure`.

Or the Go command (`clients/go/cmd/seed`) — same batches and ordering.

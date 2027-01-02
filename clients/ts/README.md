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

The server assigns the id of every resource that it creates, and ignores an id in the body. See [Resource ids](../../docs/fhir-api.md#resource-ids).

SMART (Node):

```ts
const client = await dial("http://127.0.0.1:8080", { token: accessToken });
```

Give a token that expires (for example, a gateway's five-minute OAuth tokens) as a function. The client calls it for the first upgrade, for every redial, and for every REST call. A session can then outlive any one token:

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

A browser `WebSocket` cannot set the `Authorization` header, so the browser client offers two subprotocols on `/sync`: `refhir.sync` and `refhir.bearer.<token>`. The server selects `refhir.sync`. A subprotocol can hold only the characters of an HTTP token (RFC 7230 `tchar`). A JWT fits. For a token with other characters, `dial` throws.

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
| `client.watch(path, args?)` | Subscribe. Blocks until the first result. |
| `watch.latest()` / `watch.next()` | Read committed JSON |
| `watch.close()` | Remove subscription |
| `client.mutate(path, args, { signal, assume }?)` | Write operation |
| `client.connected` | `false` while the client dials again. `mutate` rejects with `NotSentError` until it is `true`. |
| `client.search` / `read` / `query` | Helpers |
| `client.create` / `update` / `delete` / `transaction` | Mutations. Each takes `{ signal, assume }` last. |
| `watch.assumption()` | What the watch holds now, as an assumption a write can rest on |
| `fingerprint(result)` | The fingerprint of a result read some other way |
| `client.metadata()` | `GET /metadata` |
| `client.doRequest(method, path, body?)` | One HTTP call |
| `client.requestWithHeaders(method, path, body?)` | Same, returning `{ status, headers, body }` |
| `client.lastCommitTs` | Highest commit timestamp seen (`bigint`, `0n` until known) |

### Read-your-writes

Against a replica, a read right after a write could be served before the replica has applied that write. The client tracks the highest commit timestamp that it has seen. It reads it from `X-Refhir-Commit-Ts` on REST responses, and from `ts` on successful `/sync` mutations. It sends the timestamp as `X-Refhir-Min-Ts` on every later REST request (`doRequest`, `metadata`, SDC calls). The server holds the read until it has caught up, or forwards it to the primary. The value only moves up. It is a `bigint` because timestamps are u64.

```ts
const client = await dial(url);                          // read-your-writes on
const created = await client.create("Patient", patient);  // the server assigns the id
client.lastCommitTs;                                     // e.g. 4172n
await client.doRequest("GET", `/Patient/${created.id}`);  // sends X-Refhir-Min-Ts: 4172

await dial(url, { readYourWrites: false });              // never send the header
```

With `readYourWrites: false`, `lastCommitTs` still tracks. In browsers, `fetch` can only read `X-Refhir-Commit-Ts` if the server lists it in `Access-Control-Expose-Headers`. Timestamps from `/sync` mutations always count. Watches are not affected. They follow committed state over `/sync`.

Failed mutations throw `OutcomeError` with `.outcome`. The error message holds only the start of the outcome, and `.outcome` holds all of it. HTTP errors throw `HttpError` with `.status` and `.body`.

### Decimals

A FHIR decimal keeps its digits: `38.60` is another value than `38.6`, because the digits say how precise a measurement is. A JavaScript number holds only the value. The client therefore keeps the digits beside the number, and writes them back. A resource that you read and write again has the digits that it had:

```ts
const watch = await client.read("Observation", id);        // the server has 38.60
const observation = watch.latest() as Observation;         // your own type
observation.valueQuantity.value;                           // 38.6, a number: calculate with it, render it
decimalText(observation.valueQuantity, "value");           // "38.60", to show it
await client.update("Observation", id, { ...observation, status: "amended" });  // sends 38.60
```

This needs no option. It works for watches, mutations, and the SDC functions, in the `useFHIRQuery` hook too.

| Function | Purpose |
|--------|---------|
| `decimalText(object, key)` | The number at `key` with its digits, as a string. `undefined` when there is no number. |
| `withDecimal(object, key, text)` | A copy of `object` with the decimal `text` at `key`. Throws when `text` is not a decimal. |
| `parseJSON(text)` | `JSON.parse` that keeps the digits. Takes the bytes from `doRequest` too. |
| `stringifyJSON(value, space?)` | `JSON.stringify` that writes the digits |

**To set a value that a person typed**, use `withDecimal`. It sends the digits as they were typed:

```ts
const valueQuantity = withDecimal({ unit: "Cel" }, "value", "38.60");
```

Use it also to change only the digits. When you put the number `38.6` where `38.60` was, the client sees the same number and sends `38.60`. When you put another number there, the client sends that number.

**For REST and for a cache of your own**, use `parseJSON` and `stringifyJSON` in place of `JSON.parse` and `JSON.stringify`:

```ts
const observation = parseJSON(await client.doRequest("GET", `/Observation/${id}`));
await client.doRequest("PUT", `/Observation/${id}`, new TextEncoder().encode(stringifyJSON(observation)));
localStorage.setItem(id, stringifyJSON(observation));
```

**What a copy keeps.** The digits are under a symbol key of the object that holds the number.

- `{ ...quantity }`, `Object.assign`, and libraries that copy symbol keys keep them.
- `structuredClone`, `postMessage`, IndexedDB, `JSON.stringify`, and code that copies an object key by key do not. The copy has the plain number, and the client sends that. To keep the digits in IndexedDB, store the text from `stringifyJSON`.
- A deep comparison that looks at symbol keys, such as `toEqual` in Vitest and `isEqual` in lodash, finds `38.60` and `38.6` different.
- In development, React logs an error when a Server Component passes an object with a symbol key to a Client Component. The object arrives without the digits. To pass them, pass the text from `stringifyJSON`.

**Runtimes.** The digits need `JSON.rawJSON`, which Node 21 and later and current browsers have. In an older runtime, such as Node 20, everything works and the numbers have no digits beside them: a resource that is read and written back loses the zeros at the end.

### Writes that rest on a live query

A write can rest on what live queries returned. The server refuses the write if any of their
results has changed by the time it commits. This is true even when the change is a resource that
newly matches, which `ifMatch` cannot catch. Take the assumption when the decision is made, from
the result that it is made on. Pass the assumption to the write:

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

When the server stops answering a live query, `watch.next()` (and `client.watch`, if the first run failed) rejects with a `QueryError`. Its `message` is plain text whose wording is not a contract. Switch on `code`, the FHIR IssueType that the server gave:

```ts
try {
  await watch.next();
} catch (err) {
  if (err instanceof QueryError && err.code === "deleted") {
    // the resource being watched was deleted
  }
}
```

The codes are `deleted` (a watched resource was deleted, the usual cause), `not-found`, `forbidden` (scopes), `throttled` (a rate limit), `too-costly` (a cap, such as the number of live queries), `invalid`, `transient`, and `exception`. `code` is `""` for a server that sends none. `err.path` is the watched operation, and `err.detail` is the server's text. The query is over once it has failed. To watch again, call `client.watch` again. The codes are listed in [the protocol](../../docs/sync-protocol.md#query-failure-codes).

### Reconnecting

After a dropped socket, the client redials with backoff until it is back or `close()` is called. Each wait is random, up to a limit that starts at 50 ms and doubles to 30 s. When a socket drops less than 10 s after it opened, the client waits before the first redial. When the socket is back, the client resumes the connection. It sends `Resume` with the last version that it saw, and the server sends only the results that changed. When the server cannot resume, the client adds every live query again under the same ids. Watches stay open and see the current result.

**Tokens.** The server ends a socket whose token expired or was revoked. A session that outlives its token therefore needs a new one at the redial. With `token` as a function, the client calls it for each dial. If the server answers with HTTP 401, the client calls the function once more and dials again before it gives up. The function may have renewed the token in the meantime. A second 401 ends the session. So does a function that returns the same token that the 401 refused. HTTP 403 ends it at once. An error thrown by the function is not final. The redial tries again after the backoff, and `dial` rejects with the error. With a plain string token, the client has nothing to ask, so a 401 at a redial ends the session. When the session ends, every watch and `mutate` rejects with an `UpgradeError`. It is a subclass of `HttpError`, with `.status` and `.retryAfterMs`. If the first upgrade is refused, `dial` also rejects with it. Any other refusal is retried after the longer of the backoff and the server's `Retry-After`, up to a minute. Only Node can see why an upgrade failed. In a browser, the client retries every failure, and asks the function each time. If ten dials in a row end with a socket that closes before it opens, the session ends with `SocketOpenError`.

**Dead connections.** In Node, the client pings the server every 25 s. If no pong comes within 10 s, the client ends the socket and redials. The opening handshake times out after 10 s. A browser cannot send pings, so a browser client notices a dead connection only when the browser closes the socket.

**Mutations.** They are not retried. Two errors say how far one got:

- `NotSentError`: nothing was written. The client had no socket (it is dialing again), or the call's `signal` had aborted. It is safe to try again once `client.connected` is `true`. The client never holds a mutation to send it after the redial.
- `DisconnectedError`: the mutation was sent, and the socket dropped before the answer. It may have been applied. Check before you send a `create` again.

A `signal` passed to `mutate` or `watch` gives up the call. A call that has not been sent is not sent. A call that waits for its answer rejects with the signal's reason. A mutation already sent may still be applied. A `watch` made while the client dials again is added after the redial, unless its signal aborts first.

Batching and protocol details match the Go client (see [clients/go/README.md](../go/README.md)). The reconnect backoff differs. The protocol side of reconnecting is in [Reconnect and recovery](../../docs/sync-protocol.md#reconnect-and-recovery). The protocol side of tokens is in [Renewing a token](../../docs/sync-protocol.md#renewing-a-token).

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

## Forms (SDC)

Structured Data Capture helpers are exported from the package root. The designer helpers save the resources a form is built from; the filler helpers run a form for a subject and store its response.

| Function | Purpose |
|----------|---------|
| `saveQuestionnaire(client, questionnaire)` | Create or update a `Questionnaire` (`POST`, or `PUT` when it has an `id`) |
| `saveValueSet(client, valueSet)` | Create or update a `ValueSet` the same way |
| `saveCodeSystem(client, codeSystem)` | Create or update a `CodeSystem` the same way |
| `saveLibrary(client, library)` | Create or update a `Library` the same way |
| `saveStructureMap(client, map)` | Create or update a `StructureMap` the same way |
| `publishForm(client, questionnaire)` | Assemble a modular questionnaire into the form a filler can render (`$assemble`) |
| `assemble(client, questionnaire)` | Run `$assemble` on a `Questionnaire` |
| `populate(client, questionnaire, subject?)` | Pre-fill a response from the subject's data (`$populate`); `subject` is a reference such as "Patient/ada" |
| `extract(client, response)` | Turn a completed response into the resources its templates name (`$extract`) |
| `nextQuestion(client, response)` | Ask for the next question in an adaptive form (`$next-question`) |
| `behavior(client, questionnaire, response)` | Work out which items are enabled (`$behavior`, or the installed wasm engine) |
| `useBehaviorEngine(engine)` | Install the wasm `behavior_json` export for `behavior`; pass `null` to go back to the server |
| `renderItems(view)` | The enabled, visible items of a questionnaire (or a `{ questionnaire, enabled, candidates }` view), as `RenderedItem[]` |
| `saveResponse(client, response)` | Create or update a `QuestionnaireResponse` (`POST`, or `PUT` when it has an `id`) |
| `submitResponse(client, response)` | Save the response with `status: "completed"` |
| `fulfillTask(client, task, response)` | Complete an SDC `Task` with the response and post it to the task's `responseEndpoint`, when it has one |
| `taskOutput(response)` | The `Task` output entry that carries a response |
| `responseEndpoint(task)` | The `responseEndpoint` a `Task` names, or "" when it has none |
| `responseTarget(endpoint)` | A task `responseEndpoint` as a path or absolute URL |

`BehaviorEngine` is the type of the engine `useBehaviorEngine` takes, and `RenderedItem` is what `renderItems` returns.

Populate a questionnaire for a patient, render its items, and submit the answers:

```ts
import { dial, populate, renderItems, submitResponse } from "@haihq/refhir";

const client = await dial("http://127.0.0.1:8080");
const questionnaire = await client.query("Questionnaire/read", { id: "intake" });

const response = await populate(client, questionnaire, "Patient/ada");
const items = renderItems(questionnaire);
console.log(items.map((item) => item.linkId));

// ... add the answers to response.item ...
await submitResponse(client, response);
```

## Mock data

Seed JSON from `fixtures/mock-fhir/library` while the server is running. The data names its own ids, so the seed script sends each resource as `PUT [type]/[id]`. This needs a server started with `--update-as-create`:

```bash
cd clients/ts && npm run seed -- -url http://127.0.0.1:8080
```

To seed a server on another host over `http:`, add `-insecure`.

You can also use the Go command (`clients/go/cmd/seed`). It uses the same batches and ordering.

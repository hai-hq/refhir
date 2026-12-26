# ReFHIR TypeScript client

Node client for [ReFHIR](https://github.com/hai-hq/refhir): reactive FHIR over `/sync`, plus HTTP for metadata.

Package: `@haihq/refhir`  
**Node 20+** uses `ws` with `Authorization` on upgrade. **Browsers** use native `WebSocket` and pass SMART tokens as `?access_token=` on `/sync` (server accepts header or query).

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

Failed mutations throw `OutcomeError` with `.outcome`. HTTP errors throw `HttpError` with `.status` and `.body`.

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

After a dropped socket the client redials with backoff (50 ms doubling to 1 s, with jitter) until it is back or `close()` is called. Then it resumes the connection: it sends `Resume` with the last version it saw, and the server sends only the results that changed. When the server cannot resume, the client adds every live query again under the same ids. Watches stay open and see the current result.

**Tokens.** The server ends a socket whose token expired or was revoked, so a session that outlives its token needs a new one at the redial. With `token` as a function, the client calls it for each dial. If the server answers with HTTP 401, it calls the function once more and dials again before giving up, since the function may have renewed the token in the meantime; a second 401, or a function that returns the very token just refused, ends the session. HTTP 403 ends it at once. An error thrown by the function is not final: the redial tries again after the backoff, and `dial` rejects with it. With a plain string token the client has nothing to ask, so a 401 at a redial ends the session. When the session ends, every watch and `mutate` rejects with an `UpgradeError` (a subclass of `HttpError`, with `.status` and `.retryAfterMs`), as does `dial` if the first upgrade is refused. Any other refusal is retried after the longer of the backoff and the server's `Retry-After`, up to a minute. Only Node can see why an upgrade failed; in a browser every failure is retried, asking the function each time.

**Mutations.** They are not retried. Two errors say how far one got:

- `NotSentError`: nothing was written, because the client had no socket (it is dialling again) or the call's `signal` had aborted. Safe to try again once `client.connected` is `true`. A mutation is never held until the redial and sent then.
- `DisconnectedError`: it was sent and the socket dropped before the answer, so it may have been applied. Check before sending a `create` again.

A `signal` passed to `mutate` or `watch` gives up the call: one that has not been sent is not sent, and one waiting for its answer rejects with the signal's reason (a mutation already sent may still be applied). A `watch` made while the client dials again is added after the redial, unless its signal aborts first.

Batching and protocol details match the Go client (see [clients/go/README.md](../go/README.md)); the reconnect backoff differs. The protocol side of reconnecting is in [Reconnect and recovery](../../docs/sync-protocol.md#reconnect-and-recovery), and of tokens in [Renewing a token](../../docs/sync-protocol.md#renewing-a-token).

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

Seed JSON from `fixtures/mock-fhir/library` while the server is running. The data names its own ids, so each resource is sent as `PUT [type]/[id]`, which needs a server started with `--update-as-create`:

```bash
cd clients/ts && npm run seed -- -url http://127.0.0.1:8080
```

Or the Go command (`clients/go/cmd/seed`) — same batches and ordering.

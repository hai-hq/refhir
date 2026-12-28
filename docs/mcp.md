# MCP

ReFHIR serves the [Model Context Protocol](https://modelcontextprotocol.io) at `/mcp`. An AI client
(Claude, an agent framework, or an IDE assistant) can read and search the record there. It uses the
same tokens, scopes, and limits as any other client. Writes are off until you turn them on. When
they are on, the server validates every write and labels it as written by an AI client. It records
each write with a Provenance. It refuses a write if what the write was decided on has changed since.

To try it in a few minutes, see [First query from an AI client](mcp-first-query.md).

## Connect your AI client

These forms connect to a server on your machine at `http://localhost:8080/mcp`, with SMART off.
For a server with SMART on, use the form with a token. Replace the URL with your server's address.

### Claude Code

```bash
claude mcp add --transport http refhir http://localhost:8080/mcp
```

With a token, set `REFHIR_TOKEN` first. The command writes the token into the Claude Code
configuration.

```bash
claude mcp add --transport http refhir https://fhir.example.org/mcp \
  --header "Authorization: Bearer $REFHIR_TOKEN"
```

### Cursor

Add the server to `.cursor/mcp.json` in your project, or to `~/.cursor/mcp.json` for all projects:

```json
{
  "mcpServers": {
    "refhir": {"url": "http://localhost:8080/mcp"}
  }
}
```

With a token, Cursor reads `REFHIR_TOKEN` from the environment:

```json
{
  "mcpServers": {
    "refhir": {
      "url": "https://fhir.example.org/mcp",
      "headers": {"Authorization": "Bearer ${env:REFHIR_TOKEN}"}
    }
  }
}
```

### Claude Desktop

Claude Desktop starts local servers as commands. Use [`mcp-remote`](https://www.npmjs.com/package/mcp-remote)
to connect it to the HTTP endpoint. You need Node.js. Add this to `claude_desktop_config.json`, and
then restart Claude Desktop:

```json
{
  "mcpServers": {
    "refhir": {
      "command": "npx",
      "args": ["mcp-remote", "http://localhost:8080/mcp"]
    }
  }
}
```

The file is in `~/Library/Application Support/Claude/` on macOS, in `%APPDATA%\Claude\` on
Windows, and in `~/.config/Claude/` on Linux.

With a token, put the whole header value in `env`. Do not put a space after `Authorization:` in
`args`, because some clients split arguments at spaces.

```json
{
  "mcpServers": {
    "refhir": {
      "command": "npx",
      "args": ["mcp-remote", "https://fhir.example.org/mcp", "--header", "Authorization:${AUTH_HEADER}"],
      "env": {"AUTH_HEADER": "Bearer <token>"}
    }
  }
}
```

A custom connector in Claude Desktop connects from Anthropic's cloud, so it cannot reach a server
on `localhost`.

### Codex

```bash
codex mcp add refhir --url http://localhost:8080/mcp
```

The command adds this to `~/.codex/config.toml`:

```toml
[mcp_servers.refhir]
url = "http://localhost:8080/mcp"
```

With a token, Codex reads `REFHIR_TOKEN` from the environment:

```toml
[mcp_servers.refhir]
url = "https://fhir.example.org/mcp"
bearer_token_env_var = "REFHIR_TOKEN"
```

### VS Code

Add the server to `.vscode/mcp.json` in your workspace:

```json
{
  "servers": {
    "refhir": {"type": "http", "url": "http://localhost:8080/mcp"}
  }
}
```

With a token, VS Code asks for it the first time that it starts the server:

```json
{
  "inputs": [
    {"type": "promptString", "id": "refhir-token", "description": "ReFHIR token", "password": true}
  ],
  "servers": {
    "refhir": {
      "type": "http",
      "url": "https://fhir.example.org/mcp",
      "headers": {"Authorization": "Bearer ${input:refhir-token}"}
    }
  }
}
```

### Without a token

A client that supports MCP authorization can sign in without a token in its configuration. It
finds the SMART endpoints from the server's metadata (see [Authorization](#authorization)).

## Why the event stream matters

An agent reads data, reasons about it, and acts later. Reasoning can take seconds or minutes. In
that time, a person or another system can change the record.

Many MCP servers answer each request once and open no event stream. An agent that uses such a
server reads the data once. It acts on that copy, and it does not know when the copy stops being
true.

ReFHIR gives the agent three protections:

- **It tells the client what changed.** A client watches a resource URI. When the result of that
  URI changes, the server sends `notifications/resources/updated`, and the client reads the URI
  again. In protocol `2026-07-28`, the client lists the URI in `subscriptions/listen`. In the 2025
  versions, it calls `resources/subscribe`, and the notification arrives on the `GET /mcp` stream.
  See [Resources](#resources).
- **It wakes the agent.** A client that supports the MCP events extension subscribes to the
  `fhir.resource.changed` event for a URI. The client gives each event to the agent, which can act
  on it without a prompt from you. See [Events](#events).
- **It refuses a stale write.** Each write gives the basis that the agent decided on. If a resource
  in the basis changed after the agent read it, the server refuses the write and names what
  changed. See [Writes](#writes).

The last protection does not need the others. The server checks the basis of each write, also
when the client does not subscribe.

Many AI clients do not give these notifications to the model yet. Claude Code connects in
protocol `2026-07-28`, and its support for the events extension is in beta. To turn it on, set
`CLAUDE_CODE_EXPERIMENTAL_MCP_EVENTS=1` before you start Claude Code. To see the notifications
from any machine with Node.js, run [`mcp-watch.mjs`](examples/mcp-watch.mjs).

## Transport and sessions

The endpoint uses the Streamable HTTP transport. It speaks protocol version `2026-07-28`, and the
earlier versions `2025-11-25`, `2025-06-18`, and `2025-03-26`. The first request of a client
selects the version. `initialize` selects a 2025 version. A request that names `2026-07-28` in its
`MCP-Protocol-Version` header selects `2026-07-28`.

### Protocol 2026-07-28

A request in protocol `2026-07-28` needs no session. The server answers each request with the
token of that request only. Each `POST /mcp` has these headers:

- `MCP-Protocol-Version: 2026-07-28`, the same as
  `_meta["io.modelcontextprotocol/protocolVersion"]` in the body.
- `Mcp-Method`, the same as the JSON-RPC `method`.
- `Mcp-Name` for `tools/call`, `resources/read`, `events/poll`, and `events/stream`: the tool name,
  the URI, or the event name.

The body also has the client capabilities in
`_meta["io.modelcontextprotocol/clientCapabilities"]`. Each result has `resultType: "complete"` and
the server name in `_meta["io.modelcontextprotocol/serverInfo"]`.

| Method | What it does |
|--------|--------------|
| `server/discover` | Gives the supported versions, the capabilities, and the instructions for the model. |
| `tools/list`, `tools/call` | Lists and calls the [tools](#tools). |
| `resources/list`, `resources/templates/list`, `resources/read` | Lists and reads the [resources](#resources). |
| `subscriptions/listen` | Opens a stream that tells of changes to the resources it names. See [Resources](#resources). |
| `events/list`, `events/stream`, `events/poll` | The events extension. See [Events](#events). |

The server refuses a request that it cannot accept:

| Problem | Status | JSON-RPC error |
|---------|--------|----------------|
| The server does not speak the version. | `400` | `-32022`, with the supported versions in `data.supported` |
| A header is missing, or does not match the body. | `400` | `-32020` |
| The `_meta` has no protocol version or no client capabilities. | `400` | `-32602` |
| The method is not in `2026-07-28`, for example `ping` or `resources/subscribe`. | `404` | `-32601` |

A write in protocol `2026-07-28` names the request in its Provenance, because there is no
connection: `MCP request {id} of client {client}`.

### Protocols 2025-11-25, 2025-06-18, and 2025-03-26

A client of these versions opens a session:

| Request | What it does |
|---------|--------------|
| `POST /mcp` | One JSON-RPC message. `initialize` opens a session and answers with its id in the `Mcp-Session-Id` header. Every later message sends that header back, with `MCP-Protocol-Version`. |
| `GET /mcp` | A Server-Sent Events stream on which the session's notifications arrive (see [Resources](#resources)). |
| `DELETE /mcp` | Ends the session. |

Point a client that speaks Streamable HTTP at `https://your-server/mcp`. With SMART off, on a
server you run on your own machine, no token is needed:

```json
{
  "mcpServers": {
    "refhir": {"type": "http", "url": "http://localhost:8080/mcp"}
  }
}
```

A session belongs to the client and user whose token opened it. Another token that sends its id is
told that the session is unknown (`404`). So is a client whose session was ended, or left idle for
longer than `session_idle_seconds`. The client then sends `initialize` again. Sessions live in the
server that opened them. Behind a load balancer, keep a client on one server, or it starts a new
session when it is moved.

The server refuses a request from a browser page (`403`) unless its `Origin` is the server's own
address. So a web page cannot reach a server on your machine through your browser.

The server also refuses a request without a token (`403`) when its `Host` is not one of the
server's own. The server's own hosts are loopback names, IP addresses, and the host of `public_url`.
This stops a page that points its own domain name at your server. To serve `/mcp` without SMART on
a domain name, set `public_url` to the address that clients use.

## Authorization

With SMART on, every request to `/mcp` needs a bearer token, as REST does. The server answers a
request without one with `401` and this header:

```
WWW-Authenticate: Bearer resource_metadata="https://your-server/.well-known/oauth-protected-resource"
```

That document ([RFC 9728](https://www.rfc-editor.org/rfc/rfc9728)) names this server as the
authorization server. A client that supports MCP authorization finds the SMART endpoints from
there. `/.well-known/oauth-authorization-server` answers the same as
`/.well-known/smart-configuration`. The client registers if the server allows it, and signs the user
in. See [SMART on FHIR](smart.md).

With SMART off, the server names no authorization server. `/.well-known/oauth-protected-resource`,
`/.well-known/oauth-authorization-server`, and `/.well-known/smart-configuration` answer `404`. A
client then connects without sign-in. A tenant that
[trusts another authorization server](clustering.md#a-trusted-authorization-server) names that
server, also with SMART off.

A token's scopes hold for every tool and resource exactly as they do over REST. A `patient/*.rs`
token reads only its patient's compartment. A token without `Observation.s` cannot search
observations. When a token is revoked or expires, its session's watches and stream end, and the
server refuses its next message.

The [audit trail](governance.md) records each tool call and resource read as the operation that it
ran, with the client and user. Examples are a read of `Patient/123`, a search of `Observation` with
its parameters, and a write. A call that the token does not allow, or a write of a type outside the
list, is recorded as a refusal with its reason.

## Tools

| Tool | Arguments | Returns |
|------|-----------|---------|
| `fhir_read` | `resourceType`, `id` | The resource. |
| `fhir_search` | `resourceType`, `query`: FHIR search parameters as a query string (`patient=123&code=http://loinc.org\|8867-4&_sort=-date`) | A `searchset` Bundle of at most 100 matches. It holds 20 unless `_count` says otherwise. |
| `fhir_everything` | `resourceType` (`Patient` or `Encounter`), `id` | The `$everything` Bundle. |

Every result holds the resource or Bundle as text and as `structuredContent.result`. It also holds
its **basis**: the `Type/id@versionId` of each resource that it returned. The basis is in
`structuredContent.basis`, and in a last line of text (`basis: Patient/123@4 Observation/9@1`). A
write is decided on what was read, and the basis is how it says so (see [Writes](#writes)).

A refusal or a failure is a result with `isError: true` and the `OperationOutcome` that says why.
So the model can read it and try something else. A tool or argument that does not exist is a
JSON-RPC error.

## Resources

Resources are named by URI:

| URI | What it is |
|-----|------------|
| `fhir://Patient/123` | A resource. |
| `fhir://Observation?patient=123&code=http://loinc.org\|8867-4` | A search. |
| `fhir://Patient/123/$everything` | Everything in a patient's record (`Encounter/{id}/$everything` too). |

`resources/templates/list` gives these as templates. `resources/read` returns the resource or
Bundle as `application/fhir+json` text, with its basis in `_meta.basis`.

To watch URIs in protocol `2026-07-28`, send `subscriptions/listen` with the URIs in
`notifications.resourceSubscriptions`. The response is a Server-Sent Events stream that stays open.
The first message is `notifications/subscriptions/acknowledged`. When the result of a URI changes,
the server sends `notifications/resources/updated` with that URI on the stream. Each message has
the request id in `_meta["io.modelcontextprotocol/subscriptionId"]`. The watches stop when the
client closes the stream.

- A URI that the token may not read refuses the whole request with `-32024`. A URI with no
  resource refuses it with `-32602`.
- A stream may watch `max_watches` URIs. Past it, the request is refused with `-32025`.
- Each open stream counts as a session in `max_sessions` and `max_sessions_per_caller`. When a
  caller is at the limit, the server refuses a new stream with `-32025`. It does not close an open
  stream to make room.
- The acknowledgment names only `resourceSubscriptions`. The tool and resource lists do not change
  while the server runs, so the server does not send list notifications.

In the 2025 versions, `resources/subscribe` watches a URI. What the URI returns can change: a
resource that it holds is updated or deleted, or a search finds something new. Then the server sends
`notifications/resources/updated` with that URI on the session's `GET /mcp` stream, and the client
reads it again. Watches use the same machinery as [`/sync` live queries](sync-protocol.md), so a
notification follows the commit that caused it. `resources/unsubscribe` stops one watch, and they
all stop when the session ends.

- A session has one stream. Opening another stream closes the first.
- A URI that changes several times before the client takes its notification is announced once.
- A burst of writes does not end a watch. It is folded into few notifications, and the client is
  always told after the last write. See [Bursts of writes](sync-protocol.md#bursts-of-writes).
- While no stream is open, the server runs nothing for a watch. It only notes a write. When a stream
  opens, the server runs each noted watch again, and announces it if its answer changed.
- A notification that a stream did not send before it closed is sent on the session's next stream.
  One that was already on its way when the connection broke can be lost. After a broken connection,
  read the watched resources again.
- A session may watch `max_watches` resources (100), or fewer where the server holds `/sync`
  connections to `max_live_queries`. Past it, `resources/subscribe` is refused until the client
  unsubscribes from one.

## Events

In protocol `2026-07-28`, the server offers the MCP events extension
(`io.modelcontextprotocol/events`). A client that supports it can give each event to the agent, so
that the agent acts when the record changes. `events/list` gives one event type:

| Event | Arguments | Data |
|-------|-----------|------|
| `fhir.resource.changed` | `uri`: a resource URI, as in [Resources](#resources) | `uri`, and `basis`: the `Type/id@versionId` of each resource that the URI gives now |

The event does not hold the resources. To see what changed, the agent reads the URI again.

The client can receive the event in two ways:

- **Push.** `events/stream` opens a Server-Sent Events stream for one URI. The first message is
  `notifications/events/active`, with the cursor. The server sends
  `notifications/events/event` when the result of the URI changes. When nothing changes, it sends
  `notifications/events/heartbeat` every `heartbeatMs` (30 seconds, from 5 to 60 seconds if the
  client asks).
- **Poll.** `events/poll` reads the URI now. With `cursor: null`, it gives no event and the
  current cursor. With an earlier cursor, it gives one event if the result changed since then. Poll
  every `nextPollMs` (10 seconds).

The cursor is a digest of the basis. The same result always has the same cursor, so the server
keeps nothing for a poll. A client that opens `events/stream` again with its last cursor gets an
event at once if the result changed while it was away. The `eventId` of an event is its cursor, so
the client can drop a duplicate.

The scopes, audit, and limits of [Resources](#resources) apply to events:

- The token must be one that may watch the URI. If not, the request is refused with `-32024`.
- Each `events/stream` counts as a session in `max_sessions_per_caller`.
- If the token stops being valid, the stream sends `notifications/events/terminated` with `-32024`
  and closes.
- If the URI can no longer be read, the stream sends a last event with an empty basis. Then it
  sends `notifications/events/terminated` with `-32023`. An example is a resource that was deleted.

## The de-identified view

A connection opened as `POST /mcp?_deidentify=true` sees only the
[de-identified view](fhir-api.md#de-identified-view). So does every connection of a token with the
`deidentified` scope. In this view, names, contact details, addresses, and identifiers are removed,
generalized, or replaced by pseudonyms. Free text is left out. Every tool result, resource read, and
watched resource is de-identified. The server refuses searches by what the view hides. The
`initialize` answer's `instructions` and each tool's description say so, so the model knows what it
is looking at.

A pseudonym is the same for the same value within one tool call or one watched resource, and
differs between them.

## Writes

Writes are off. To let MCP clients write, list the resource types they may write:

```toml
[mcp]
writes = true
write_types = ["Observation", "Task", "Communication"]
```

A connection is then offered `fhir_create`, `fhir_update`, and `fhir_delete`. It gets them for the
types on the list that its token may create, update, or delete. A token that may only read is
offered no write tool, and a replica offers none.

Each write tool:

- **says it needs a person's approval.** Its annotations say that it is not read-only, and for
  update and delete, that it is destructive. Its `_meta` has `"io.refhir/requiresApproval": true`. A
  client that asks before it runs such a tool shows the person what is about to be written.
- **refuses a type outside the list**, with a result that names the types it may write.
- **can be tried first.** `"dryRun": true` on a create or an update validates the resource and
  stores nothing. The result is the validation `OperationOutcome` and `stored: false`.
- **labels what it writes.** The resource gets `AIAST` (AI asserted, from
  `http://terminology.hl7.org/CodeSystem/v3-ObservationValue`) in `meta.security`. The server also
  stores a `Provenance` that targets it, with activity `CREATE`, `UPDATE`, or `DELETE`. Its author
  names the MCP connection and the client that opened it. To find them, use
  `GET /Provenance?target=Observation/123`.
- **checks its basis.** A write gives `basis`: the tokens of what it was decided on, as the read
  and search tools returned them. The server checks each one inside the write's own transaction. If
  any has changed or been deleted since, the server refuses the write and names what changed (see
  [Stale-safe writes](fhir-api.md#stale-safe-writes)). The model reads again and decides on what is
  there now.

The basis is required on every write unless `require_basis = false`. The tools' input schemas and
descriptions say so. Where it is required, an update or a delete must include the version of the
resource that it changes. So it cannot overwrite a version that it never read.

Where the server holds many tenants, it refuses a create or an update for a tenant over its
[`storage_bytes` limit](clustering.md#connections-and-limits-per-tenant). The outcome is
`too-costly`. Reads, dry runs, and deletes go on.

A write runs as the token that made the connection. Its scopes, its patient compartment, and the
server's validation apply as they do over REST. A connection held to the de-identified view cannot
update a resource whose stored form has elements that the view hides.

## Configuration

| Setting under `[mcp]` | Default | Meaning |
|------------------------|---------|---------|
| `enabled` | `true` | Serve `/mcp`. When off, it answers `404`. |
| `writes` | `false` | Offer write tools. Needs `write_types`. |
| `write_types` | `[]` | The resource types MCP clients may write. |
| `require_basis` | `true` | Refuse a write that gives no basis. |
| `approval` | `true` | Mark write tools as needing a person's approval. |
| `max_sessions` | `1000` | Open sessions. The one idle longest is ended to make room. |
| `max_sessions_per_caller` | `16` | Sessions that one client and user may hold. Past it, their own session idle longest is ended. Not applied with SMART off. |
| `max_watches` | `100` | Resources one session may watch. |
| `session_idle_seconds` | `1800` | A session unused this long is ended. |

Requests to `/mcp` are metered, logged, and rate limited as operations (see
[Governance](governance.md)).

## Example

[`mcp-client.mjs`](examples/mcp-client.mjs) opens a session, lists the tools, searches a
patient's observations, and, where writes are on, records a new one on the basis it read:

```sh
REFHIR_URL=http://localhost:8080 PATIENT_ID=p1 node docs/examples/mcp-client.mjs
```

[`mcp-watch.mjs`](examples/mcp-watch.mjs) reads a resource URI, subscribes to it, and prints the
new result each time the server sends `notifications/resources/updated`:

```sh
REFHIR_URL=http://localhost:8080 node docs/examples/mcp-watch.mjs 'fhir://Observation?patient=Patient/sam'
```

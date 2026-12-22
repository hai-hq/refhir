# MCP

ReFHIR serves the [Model Context Protocol](https://modelcontextprotocol.io) at `/mcp`, so an AI
client (Claude, an agent framework, an IDE assistant) can read and search the record with the same
tokens, scopes and limits as any other client. Writes are off until you turn them on, and when they
are on every write is validated, labelled as written by an AI client, recorded with a Provenance
and refused if what it was decided on has changed since.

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

ReFHIR gives the agent two protections:

- **It tells the client what changed.** A client subscribes to a resource URI with
  `resources/subscribe`. When the result of that URI changes, the server sends
  `notifications/resources/updated` on the session's `GET /mcp` stream. The client then reads the
  URI again. See [Resources](#resources).
- **It refuses a stale write.** Each write gives the basis that the agent decided on. If a resource
  in the basis changed after the agent read it, the server refuses the write and names what
  changed. See [Writes](#writes).

The second protection does not need the first. The server checks the basis of each write, also
when the client does not subscribe.

Not all AI clients call `resources/subscribe`. To see the notifications from any machine with
Node.js, run [`mcp-watch.mjs`](examples/mcp-watch.mjs).

## Transport and sessions

The endpoint uses the Streamable HTTP transport, protocol versions `2025-11-25`, `2025-06-18` and
`2025-03-26`.

| Request | What it does |
|---------|--------------|
| `POST /mcp` | One JSON-RPC message. `initialize` opens a session and answers with its id in the `Mcp-Session-Id` header; every later message sends that header back, with `MCP-Protocol-Version`. |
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

A session belongs to the client and user whose token opened it: another token that sends its id
is told the session is unknown (`404`), and so is a client whose session was ended or left idle
for longer than `session_idle_seconds`. The client then sends `initialize` again. Sessions live in
the server that opened them; behind a load balancer, keep a client on one server, or it starts a
new session when it is moved.

A request from a browser page is refused (`403`) unless its `Origin` is the server's own address,
so a web page cannot reach a server on your machine through your browser.

## Authorization

With SMART on, every request to `/mcp` needs a bearer token, as REST does. A request without one
is answered `401` with

```
WWW-Authenticate: Bearer resource_metadata="https://your-server/.well-known/oauth-protected-resource"
```

and that document ([RFC 9728](https://www.rfc-editor.org/rfc/rfc9728)) names this server as the
authorization server. A client that supports MCP authorization finds the SMART endpoints from
there (`/.well-known/oauth-authorization-server` answers the same as
`/.well-known/smart-configuration`), registers if the server allows it, and signs the user in. See
[SMART on FHIR](smart.md).

With SMART off, the server names no authorization server. `/.well-known/oauth-protected-resource`,
`/.well-known/oauth-authorization-server`, and `/.well-known/smart-configuration` answer `404`. A
client then connects without sign-in. A tenant that
[trusts another authorization server](clustering.md#a-trusted-authorization-server) names that
server, also with SMART off.

A token's scopes hold for every tool and resource exactly as they do over REST: a
`patient/*.rs` token reads only its patient's compartment, and a token without `Observation.s`
cannot search observations. A token that is revoked or expires ends its session's watches and
stream, and its next message is refused.

Each tool call and resource read is recorded in the [audit trail](governance.md) as the operation
it ran: a read of `Patient/123`, a search of `Observation` with its parameters, a write, each with
the client and user. A call the token does not allow, or a write of a type outside the list, is
recorded as a refusal with its reason.

## Tools

| Tool | Arguments | Returns |
|------|-----------|---------|
| `fhir_read` | `resourceType`, `id` | The resource. |
| `fhir_search` | `resourceType`, `query`: FHIR search parameters as a query string (`patient=123&code=http://loinc.org\|8867-4&_sort=-date`) | A `searchset` Bundle of at most 100 matches; 20 unless `_count` says otherwise. |
| `fhir_everything` | `resourceType` (`Patient` or `Encounter`), `id` | The `$everything` Bundle. |

Every result holds the resource or Bundle as text and as `structuredContent.result`, and its
**basis**: the `Type/id@versionId` of each resource it returned, in `structuredContent.basis` and
as a last line of text (`basis: Patient/123@4 Observation/9@1`). A write is decided on what was
read, and the basis is how it says so (see [Writes](#writes)).

A refusal or a failure is a result with `isError: true` and the `OperationOutcome` that says why,
so the model can read it and try something else. A tool or argument that does not exist is a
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

`resources/subscribe` watches a URI. When what it would return changes (a resource it holds is
updated or deleted, or a search finds something new), the server sends
`notifications/resources/updated` with that URI on the session's `GET /mcp` stream, and the client
reads it again. Watches use the same machinery as [`/sync` live queries](sync-protocol.md), so a
notification follows the commit that caused it. `resources/unsubscribe` stops one, and they all
stop when the session ends.

- A session has one stream; opening another closes the first.
- A URI that changes several times before the client takes its notification is announced once.
- While no stream is open, nothing is run for a watch: a write is only noted. When a stream opens,
  each noted watch is run again and announced if its answer changed.
- A session may watch `max_watches` resources (100), or fewer where the server holds `/sync`
  connections to `max_live_queries`. Past it, `resources/subscribe` is refused until the client
  unsubscribes from one.

## The de-identified view

A connection opened as `POST /mcp?_deidentify=true`, and every connection of a token with the
`deidentified` scope, sees only the [de-identified view](fhir-api.md#de-identified-view): names,
contact details, addresses and identifiers are removed, generalised or replaced by pseudonyms, and
free text is left out. Every tool result, resource read and watched resource is de-identified, and
searches by what the view hides are refused. The `initialize` answer's `instructions` and each
tool's description say so, so the model knows what it is looking at.

A pseudonym is the same for the same value within one tool call or one watched resource, and
differs between them.

## Writes

Writes are off. To let MCP clients write, list the resource types they may write:

```toml
[mcp]
writes = true
write_types = ["Observation", "Task", "Communication"]
```

A connection is then offered `fhir_create`, `fhir_update` and `fhir_delete` for the types on the
list that its token may create, update or delete. A token that may only read is offered no write
tool, and a replica offers none.

Each write tool:

- **says it needs a person's approval.** Its annotations say it is not read-only (and, for update
  and delete, that it is destructive), and its `_meta` has `"io.refhir/requiresApproval": true`. A
  client that asks before running such a tool shows the person what is about to be written.
- **refuses a type outside the list**, with a result that names the types it may write.
- **can be tried first.** `"dryRun": true` on a create or an update validates the resource and
  stores nothing; the result is the validation `OperationOutcome` and `stored: false`.
- **labels what it writes.** The resource gets `AIAST` (AI asserted, from
  `http://terminology.hl7.org/CodeSystem/v3-ObservationValue`) in `meta.security`, and the server
  stores a `Provenance` that targets it, with activity `CREATE`, `UPDATE` or `DELETE` and an
  author naming the MCP connection and the client that opened it. Find them with
  `GET /Provenance?target=Observation/123`.
- **checks its basis.** A write gives `basis`: the tokens of what it was decided on, as the read
  and search tools returned them. The server checks each one inside the write's own transaction
  and refuses the write if any has changed or been deleted since, naming what changed (see
  [Stale-safe writes](fhir-api.md#stale-safe-writes)). The model reads again and decides on what is
  there now.

The basis is required on every write unless `require_basis = false`, and the tools' input schemas
and descriptions say so. Where it is required, an update or a delete must include the version of
the resource it changes, so it cannot overwrite a version it never read.

A write runs as the token that made the connection: its scopes, its patient compartment and the
server's validation apply as they do over REST. A connection held to the de-identified view
cannot update a resource whose stored form has elements the view hides.

## Configuration

| Setting under `[mcp]` | Default | Meaning |
|------------------------|---------|---------|
| `enabled` | `true` | Serve `/mcp`. Off, it answers `404`. |
| `writes` | `false` | Offer write tools. Needs `write_types`. |
| `write_types` | `[]` | The resource types MCP clients may write. |
| `require_basis` | `true` | Refuse a write that gives no basis. |
| `approval` | `true` | Mark write tools as needing a person's approval. |
| `max_sessions` | `1000` | Open sessions; the one idle longest is ended to make room. |
| `max_sessions_per_caller` | `16` | Sessions one client and user may hold; past it, their own idle longest is ended. Not applied with SMART off. |
| `max_watches` | `100` | Resources one session may watch. |
| `session_idle_seconds` | `1800` | A session unused this long is ended. |

Requests to `/mcp` are metered, logged and rate limited as operations (see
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

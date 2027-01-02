# FHIR API

ReFHIR serves FHIR R4 (4.0.1). Request and response bodies are `application/fhir+json`. A request
body can also be [XML](#xml), and so can the answer to a read, a search, a history, or a write. Errors
are `OperationOutcome` resources with a 4xx or 5xx status.
`GET /metadata` returns the CapabilityStatement. The server builds it from what is installed, so it
is the authority on what this server supports.

Resource types, search parameters, and profiles come from the FHIR packages the server has
installed (see [Configuration](configuration.md#configuration-file)), not from a fixed list. With
`hl7.fhir.r4.core` that is every R4 resource type (146 of them).

## Interactions

Every resource type gets the same set:

| Level | Interactions |
|-------|--------------|
| Instance | `read`, `vread`, `update`, `patch` (JSON Patch or FHIRPath Patch), `delete`, `history` |
| Type | `create`, `search`, `history`. Conditional create, update, and delete (single match) |
| System | `transaction` and `batch` (`POST /`), `history`, `search` |

Every resource is versioned. The server sets `meta.versionId` to the commit timestamp of the
write. It sets `meta.lastUpdated` to the time it received the write (see [When a resource was
written](#when-a-resource-was-written)). An `If-Match` that no longer matches is a `412`. This
applies on a `PUT`, `PATCH`, or `DELETE`, and to a Bundle entry's `request.ifMatch`. An `If-Match`
that the server cannot read is a `400`, and nothing is written. The server cannot read a value
that is not ASCII, not the ETag of a version, or not a string in a Bundle. A stale
`meta.versionId` in the body is a `409`. A `transaction` Bundle is one atomic commit. This lets
[live queries](sync-protocol.md) move from one consistent snapshot to the next.

A `GET` entry of a `batch` or a `transaction` is a read (`Patient/123`), a read of one version
(`Patient/123/_history/7`), or a search (`Patient?name=Ann`). The entry of a read has the resource
and its `etag`. A read of a version needs what the same request needs by itself: the scope, and
the patient that a token is limited to. It answers the version as it was stored, also when the
same transaction writes the resource. A version that does not exist is a `404` for that entry of a
batch, and it fails a transaction. A Bundle does not take a history (`Patient/123/_history`), and
a write to a `_history` URL is a `400`. A `HEAD` entry answers what the `GET` does without the
`resource`.

A `PATCH` entry of a `batch` or a `transaction` has the patch as its `resource`: a `Parameters` of
[FHIRPath Patch](https://hl7.org/fhir/R4/fhirpatch.html) operations, as FHIR R4 says, or a JSON
Patch array. It names its resource by id. A conditional `PATCH` (`Patient?name=Ann`) is a `400`. An
entry needs the scope to update the type, takes `ifMatch`, and is checked as an update that sends the
patched resource. A token limited to one patient cannot send one, as it cannot send a `PATCH` over
HTTP.

The order of the entries of a `transaction` does not change what it does. The server processes them
in the order that [R4 gives](https://hl7.org/fhir/R4/http.html#trules), and answers them in the order
of the request:

1. `DELETE`.
2. `POST`.
3. `PUT` and `PATCH`.
4. `GET` and `HEAD`.

- **A read sees every write of the transaction**, wherever it is listed. A search finds what a later
  entry creates. A read of a resource that the transaction deletes is a `404`, which fails the
  transaction.
- **A write sees the writes before it.** A transaction can delete a resource and create its
  replacement with `ifNoneExist`. For `POST` and `PUT`, the entries that name their resource come
  before the entries that find it by a search.
- **A resource is written before the entries that refer to it**, also when that changes the order
  above. A deleted resource is already gone. So with the `strict` [policy](#reference-checking), an
  entry that refers to a resource that the transaction deletes is a `400`.
- **Entries can refer to each other**, or to themselves. Two Observations can each name the other in
  `hasMember` by its `fullUrl`. The server stores all of them, and then checks and indexes each one
  as if the others had been there first.
- **A transaction writes a resource once.** Two entries that write or delete the same resource are a
  `400`, and nothing is written. This includes the resource that a conditional update or delete finds.
  A conditional create that finds a resource does not write it.
- **Conditional references are resolved last.** See [Resource ids](#resource-ids).

On a conditional update or delete (`PUT [type]?...`, `DELETE [type]?...`), `If-Match` applies to
the one resource that the search finds. The server checks it when the write commits, and answers
`412` when that resource is at another version. When the search finds no resource, a write with
`If-Match` is a `412` too, so an update creates nothing. Without the header, such an update
creates the resource, and such a delete is a `404`. A search that finds more than one resource is
a `412`, with or without the header.

A conditional create (`POST [type]` with `If-None-Exist`, or a Bundle entry with
`request.ifNoneExist`), update, or delete needs a search that the server can read. A search that
has no parameter, or that is not UTF-8, is a `400`, and nothing is written. In a Bundle, a search
that is not a string is a `400` too. Send `If-None-Exist` once. Percent-encode the characters that
are not ASCII as UTF-8: `name=Zo%C3%AB`.

A write that conflicts with writes from other clients runs again, up to 4 times. When it loses
each time, the server sheds it with `503 Service Unavailable`, `Retry-After: 1`, and an
`OperationOutcome` whose code is `transient`. The server wrote nothing, so you can send the same
request again after the wait. In a `batch` Bundle, only that entry gets `503 Service Unavailable`,
and the other entries commit. A `transaction` Bundle fails as a whole with `503`, and no entry is
written. A `409` or `412` is always about the versions that the client sent.

The server also answers `503` with `Retry-After: 1` when it has too many requests in flight, or
when no database connection is free in time. Nothing is written. Send the request again after the
wait. See [Overload](../deploy/production.md#overload).

`PUT` does not create a resource under an id the client chooses unless you opt in. See
[Resource ids](#resource-ids).

### Create only where nothing is: `If-None-Match`

With update-as-create, a `PUT` to an id that is in use replaces the resource that is there. To
create a resource under an id and never write over one, send `If-None-Match: *`:

```bash
curl -X PUT http://127.0.0.1:8080/Patient/p1 \
  -H 'Content-Type: application/fhir+json' \
  -H 'If-None-Match: *' \
  -d @patient.json
```

In a Bundle, the entry's `request.ifNoneMatch` is the same header:
`{"method": "PUT", "url": "Patient/p1", "ifNoneMatch": "*"}`. Over [`/sync`](sync-protocol.md), it
is the argument `ifNoneMatch`.

| What is at the id | Answer |
|-------------------|--------|
| A resource | `412` with an `OperationOutcome` whose code is `conflict`, as for a stale `If-Match`. Nothing is written |
| Nothing | `201`, and the server creates the resource. Without update-as-create, `405`, as for any `PUT` to a new id |
| A resource that was deleted | `201`. A deleted resource has no current version, so there is nothing to write over. Its history continues |

- In a `transaction`, one such entry fails the whole Bundle with `412`, and no entry is written. In a
  `batch`, only that entry fails, with `response.status` `412 Precondition Failed`.
- The check and the write are one step. When two requests for one new id come at the same moment,
  one creates the resource and the other gets `412`.
- With an ETag instead of `*`, the server refuses the write with `412` when the resource is at that
  version. At any other version, the write goes ahead. The header can list more than one ETag:
  `W/"3", W/"5"`. A value that is not `*` or the ETags of versions is a `400`.
- `PATCH` and `DELETE` take it as `PUT` does.
- `If-Match` and `If-None-Match` on one write are a `400`.
- On a conditional update or delete (`PUT [type]?...`, `DELETE [type]?...`), which names no id,
  `If-None-Match` is a `400`. To create a resource only when a search finds none, send a create
  with `If-None-Exist`. On a create, `If-None-Match` changes nothing, because a create takes a new
  id.
- A replica sends a write that carries `If-Match` or `If-None-Match` to the primary. The primary
  judges the write on what is there when it commits.

This follows HTTP (RFC 9110, section 13.1.2), which FHIR is built on. FHIR R4 itself describes
`If-None-Match`, and a Bundle's `ifNoneMatch`, only for the conditional read below.

**Conditional read.** A `GET [type]/[id]` or `GET [type]/[id]/_history/[vid]` can carry an
`If-None-Match` that names the version found, or `*`. The server then answers `304 Not Modified`
with the `ETag` and no body. It authorizes and audits the read as any other. It does not read
`If-Modified-Since`, and it answers a `GET` entry of a Bundle in full. `/metadata` says so
(`conditionalRead: not-match`).

### Writes that rest on what a query returned: assumptions

`If-Match` protects the one resource a write changes. A decision usually rests on more than that.
A prescription written because `AllergyIntolerance?patient=Patient/123` found nothing has no
version to match. An allergy recorded while the decision was being made would not stop it. A
write can say what it rests on, as **assumptions**. The server refuses the write if any of them no
longer holds when it commits.

An assumption is a query and the fingerprint of the result the client relied on:

| Field | Meaning |
|-------|---------|
| `udfPath` | `{type}/search` or `{type}/read`, as a [live query](sync-protocol.md) names it |
| `args` | The query's arguments as a JSON object, as a live query takes them: `{"patient": "Patient/123"}`, or `{"id": "123"}` for a read. A parameter given more than once is an array |
| `fingerprint` | The SHA-256, as 64 hex digits, of the result's resources (below) |

The **fingerprint** comes from one line for each resource in the result,
`{resourceType}/{id}@{meta.versionId}`. Sort the lines, join them with a newline (`\n`, none after
the last), and take the SHA-256. The resources of a search Bundle are those of its entries,
`_include`d ones too, but not an `OperationOutcome` entry (`search.mode` `outcome`). A read's
result is the one resource. A read of a resource that is not there, and a search that found
nothing, have no lines. Their fingerprint is the SHA-256 of nothing,
`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`. The
[TypeScript](../clients/ts/README.md) and [Go](../clients/go/README.md) clients compute it for you
from a live query.

Over REST, a write carries its assumptions in the `X-Refhir-Assumptions` header, as a JSON array:

```bash
curl -X POST http://127.0.0.1:8080/MedicationRequest \
  -H 'Content-Type: application/fhir+json' \
  -H 'X-Refhir-Assumptions: [{"udfPath": "AllergyIntolerance/search", "args": {"patient": "Patient/123"}, "fingerprint": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}]' \
  -d @prescription.json
```

The header works on a create (with or without `If-None-Exist`), an update, a conditional update, a
`PATCH`, a delete, and a conditional delete. It also works on a `transaction` Bundle, `$submit`,
and `$meta` with `POST` (`$meta-add` and `$meta-delete`). The server refuses any other request
that carries it with `400`, rather than run it unchecked. This includes a `batch` Bundle, because
each of its entries commits on its own. Send the header once, in ASCII. Write other characters as
JSON escapes (`\u00e9`). The server refuses a header that is not ASCII with `400`, and so does a
replica.

When the write commits:

- The server runs each query again inside the write's own transaction, before the write. It
  compares the fingerprint of what it finds with the one sent. If any differs, the server refuses
  the write with `412` and an `OperationOutcome` whose code is `conflict`. Its diagnostics name
  the query: `assumption 1 no longer holds: the result of AllergyIntolerance?patient=Patient/123 has
  changed since it was read`. Nothing is written, and in a transaction no entry is written.
- If every fingerprint matches, the write goes ahead. There is no gap between the check and the
  commit. If another client commits into what the queries read in between, the server runs the
  whole write again, checks included. The server then refuses the write if a result changed, and
  commits it if none did. A write that keeps losing this way ends as a `503` with `Retry-After`,
  like any write that keeps conflicting.
- Each query runs as the caller, with the token's scopes. For a patient token, it runs only inside
  its patient's compartment. A query the token may not run is refused with `403`, whatever the
  fingerprint. So an assumption cannot tell a caller anything its own search could not.
- A search that names no `_count` runs as a live query does, without the REST default page. So
  the fingerprint is of every match, up to 1000. A search that matches more than 1000 is refused
  with `400` (narrow it, or name the page). A search that names `_count` rests on that page. A
  `GET` with no `_count` is paged at `[server].default_page_size`. If you read a page of a REST
  search, put that page's `_count` in `args`.
- A write may carry at most 16 assumptions. `[server].max_assumptions` changes the limit, and `0`
  refuses every write that carries one. A write with more is refused with `400` before any query
  runs. Where [metering](governance.md) is on, each query counts as a search by the caller. The
  [audit trail](governance.md) records each query as a search by the caller beside the write.

Why a header: FHIR has no standard way to say this. A header fits every kind of write and leaves
the resource as it is. An extension in the body would be stored with the resource. A Bundle
extension would cover transactions only. The header carries the same JSON as the `assumptions` of
a `/sync` [`Mutation`](sync-protocol.md#mutation).

Assumptions refuse a write after a change. They do not stop the data from changing. The client
decides what to do after a refusal: read again and decide again, or ask a person.

A request body (or a `/sync` message) may be up to 32 MiB. That holds a 10 MB file sent as a
`Binary` in JSON. `[server].max_request_bytes` changes the limit. A larger body is refused with
`413` and an `OperationOutcome` whose code is `too-costly`, and nothing is written.

### Files: `Binary`

You can send and fetch a `Binary` as a resource or as the file itself:

- **Create or update with the file as the body**: `POST /Binary`, `PUT /Binary/[id]`, or a
  conditional `PUT /Binary?...` with the
  file's own `Content-Type` (`application/pdf`, `image/png`, ...). The server stores a `Binary`
  whose `contentType` is that type and whose `data` is the body, byte for byte. An
  `X-Security-Context: Patient/123` header becomes its `securityContext`. The server takes a file
  up to what fits in the request limit as base64 JSON (about 24 MiB of the default 32 MiB). This
  lets the server send the `Binary` back as JSON too. A larger file is a `413`. A body sent as
  `application/fhir+json` (or XML) is the `Binary` resource, as for any other type.
- **Read the file**: `GET /Binary/[id]` with an `Accept` that names a type other than a FHIR one
  (`Accept: application/pdf`) returns the content itself. The response has the `Binary`'s
  `contentType` as its `Content-Type`, and its `securityContext` in `X-Security-Context`.
  `Accept: application/fhir+json`, no `Accept` at all, or `_format=json` (which wins over the
  `Accept`) returns the resource. A `vread` of a version is the same. The server sends the content
  with `X-Content-Type-Options: nosniff` and `Content-Security-Policy: sandbox`. It sends HTML, XML,
  SVG, script, or PDF as an attachment. So a file someone stored cannot run in a reader's browser
  as a page of this server.

Over [`/sync`](sync-protocol.md) a `Binary` is a resource like any other, with its content in `data`
as base64.

**Large content can live in an object store.** With
[`[objects]`](configuration.md#object-storage-objects) set to an S3-compatible store, content larger
than `binary_inline_limit` (256 KiB by default) goes to the store. The database keeps a
reference. Clients see no change:

- A read of the resource (JSON, XML, a search, history, `/sync`, or `$export`) has the content in
  `data`. ReFHIR may write the base64 in its standard form, with padding and no line breaks.
- A read of the file (`Accept: application/pdf`) is a `307 Temporary Redirect` to a signed URL of
  the store. The URL works for 5 minutes. ReFHIR checks the scopes and the `securityContext` first,
  as for any read. The signed URL makes the store send the file as a download
  (`Content-Disposition: attachment`) with the `contentType` of the `Binary`. With
  `redirect = false`, or a store that cannot sign URLs, ReFHIR sends the bytes itself.
- If the store does not answer, a write of large content fails with `503` (`transient`), and
  nothing is written. A read of such content also fails with `503`. A scan of the log, such as
  Subscription delivery or the change feed, carries such a `Binary` without `data`. The server
  then logs a warning.
- The object store reference is the server's own. ReFHIR removes it from any `Binary` that a client
  sends.

**`securityContext` decides who reaches a `Binary`** (R4 binary.html#security). With SMART, the
`securityContext` of a `Binary` can name a resource here. Then only a token that may read that
resource can read the `Binary` (`read`, `vread`, history). Only a token that may update that
resource can create, change, or delete the `Binary`, in a transaction too. A search, a type's
`_history`, a `$document`, a `$summary`, and an `$export` leave out the ones the token could not
read one by one. A conditional create, update, or delete is judged on the `Binary` it matches. A
patch is judged on what it would store. `$meta` is judged as a read, or as a change when it adds
or removes tags. A token
limited to one patient reaches a `Binary` whose context is in that patient's compartment. A
context that no longer exists admits only a token that may read every resource of its type. A
`Binary` with no `securityContext` is reached by the token's scopes for `Binary` alone.

### When a resource was written

The server sets `meta.lastUpdated` on every version it writes, to the time it received the write.
The value is a FHIR instant in UTC, to the millisecond (`2026-10-18T04:45:36.123Z`). A value in the body of a
create or an update is replaced, never kept. A patch, a change of tags with `$meta-add`, and each
entry of a transaction are writes like any other. Each version keeps its own time, so a `vread` or
an entry of a history shows when that version was written.

- **Search by it** with `_lastUpdated` and the usual prefixes:
  `GET [type]?_lastUpdated=ge2026-10-18T04:45:36Z`. Give it twice for a window:
  `_lastUpdated=ge2026-10-01&_lastUpdated=lt2026-11-01`.
- **List by it** with `_since` on a history. `GET [type]/_history?_since=2026-10-18T04:45:36Z`, or
  `GET /_history?_since=...` for the whole server, lists the versions written at or after that time.
  A value that is all digits is read as it always was, as a version of the server's log. So write
  a date with its month and day (`2026-01-01`), never as a year alone. A deletion
  has no time of its own. So the list starts at the last change before the time, and holds any
  deletion since then. A deletion from shortly before the time may be listed, and one after it is
  never missed.
- **Cards** for what is new: `_since` on [`$health-cards-issue`](health-cards.md).

[Searching by a date or a time](#searching-by-a-date-or-a-time) describes how this search, and any
other search by a date, compares a date and a time.

Versions written before the server kept times have none. A search by time does not find them. A
history by time lists them only when the time is earlier than the first version that has one. A
resource gets its time the next time it is written.

### Decimals

R4 says that `0.010` is another value than `0.01`, because the digits say how precise a measurement
is. The server stores a decimal with the digits it is sent with, and answers those digits
everywhere: reads, versions and history, search, Bundles, patches, GraphQL, `/sync`,
notifications, and exports.

- **Digits of any number are kept.** `3.14159265358979323846` comes back whole. An exponent comes back
  as an exponent, with its sign: `1e2` is answered as `1e+2`. A number that is too large for a double,
  such as `1e999`, is refused.
- **A change of the digits is a change.** An update from `38.6` to `38.60` is a new version, as every
  update is, and a live query on `/sync` that holds the resource is sent it again.
- **To compare is to compare values.** `38.6` and `38.60` are equal in FHIRPath, in a `fixed[x]` or a
  `pattern[x]` of a profile, in the `test` of a JSON Patch, and in the answers of a Questionnaire. In
  a search, the digits that count are those of the search, not those that are stored. See
  [Searching by a quantity](#searching-by-a-quantity).
- **FHIRPath keeps the digits it reads.** `'38.60'.toDecimal()` is `38.60`, and so is what `$extract`
  and `$populate` write from it. A sum has the digits of the more precise of its two numbers, and a
  product has the digits of both.
- **JavaScript drops trailing zeros.** `JSON.parse` reads `38.60` as `38.6`, so an app that reads a
  resource with it and writes it back changes the value. The TypeScript client keeps the digits. See
  [Decimals](../clients/ts/README.md#decimals).

Release 0.3.0 and earlier stored `38.60` as `38.6`. A resource that such a release stored stays as it
is until it is written again, because the digits are gone.

### XML

A request can send its resource as FHIR XML, with `Content-Type: application/fhir+xml`: a create, an
update, a Bundle, a FHIRPath Patch, or the `Parameters` of an operation. The server reads it as the
same resource in JSON, and checks and stores that.

Ask for an answer in XML with `Accept: application/fhir+xml` or with `_format=xml`. If a request has
both, `_format` decides.

- These answer in XML: a read, a read of a version, a search, a history, a create, an update, a patch,
  a `batch` or `transaction` Bundle, `Claim/$submit`, and `GET /metadata`.
- **An error is in XML too**, for every request, also when it is refused before it is read, for
  example without a token.
- Every other operation, such as `$everything` or `$validate`, answers in JSON.
- A browser asks for XML in its `Accept`. To see JSON in one, add `_format=json`.

```bash
curl -X PUT http://localhost:8080/Observation/temp \
  -H 'Content-Type: application/fhir+xml' \
  -d '<Observation xmlns="http://hl7.org/fhir">
        <id value="temp"/>
        <status value="final"/>
        <code><text value="Body temperature"/></code>
        <valueQuantity><value value="38.60"/><unit value="Cel"/></valueQuantity>
      </Observation>'
```

- **The installed definitions say what an element is.** XML does not say whether an element repeats, or
  whether `12` is a number or a text. The server reads that from the StructureDefinition of the type.
  A type that is not installed is a `400` that names it, also inside a Bundle or a `contained`. With
  `hl7.fhir.r4.core`, every type of R4 is installed.
- **It takes what JSON takes.** This includes extensions and ids on primitive values, contained
  resources, and the resources of Bundle entries and `Parameters`. A [decimal](#decimals) keeps its
  digits. A narrative is stored as it is written.
- **What is not the XML of the resource is a `400`**, and nothing is written. The error gives the line
  and the column. Examples are an element that the type does not have, a second `birthDate`, an empty
  element, or an element in another namespace. A document with a DTD is refused, and so is one that
  nests deeper than JSON may. `$validate` answers this `400` too, because there is no resource to
  validate. The server does not check the order of the elements.
- **Write a character as XML has it.** XML has no `&nbsp;`: write `&#160;`. A line break inside a
  `value` is read as a space: write `&#10;`.
- **An answer can be sent back.** It has the elements in the order of the StructureDefinition, and a
  request that sends it stores the same resource. To change a resource, read it as XML, change that,
  and send it. The next three points have the exceptions.
- **A narrative is markup when it is one that FHIR allows.** Any other narrative, such as one with a
  script or with `&nbsp;`, is written as text inside its `div`. An XML answer also tells a browser to
  run and load nothing in it (`Content-Security-Policy: sandbox; default-src 'none'`).
- **A type that is not installed does not stop an answer.** Its elements are written in the order that
  JSON has them, because their right order is not known, and the server refuses it when it is sent
  back as XML. With `hl7.fhir.r4.core` this does not happen. An `OperationOutcome` is always in the
  right order.
- **A character that XML does not have is written as U+FFFD**, the replacement character. These are
  the control characters other than a tab and a line break.
- **Some requests take JSON only**: `/sync`, GraphQL, and JSON Patch.

### Pages of a history

A history of a resource, of a type, or of the server comes in pages, newest first.

- A page holds `_count` versions, at most 1000. A request with no `_count` gets 1000.
- `_offset` skips that many versions.
- While more versions remain, the bundle has a `next` link. To get the next page, follow it.
- `total` is in the bundle only when the page reaches the end of the history. To count every
  version, the server must read every version. FHIR does not require a total for a history.

## Search

- The full R4 `SearchParameter` set is compiled into indexes. Parameters from other installed
  packages, and `SearchParameter` resources you write, are added and backfilled in the
  background. The components of a composite can be parameters of another package. It can be searched
  once both packages are installed, whichever came first. A package's parameter on `Resource` or
  `DomainResource` is searched on every such type that is installed, except a type that already has a
  parameter by that code, which keeps its own.
- Chaining (`Observation?subject:Patient.name=ann`), reverse chaining (`_has`), `_include` and
  `_revinclude`, and compartment search (`GET /Patient/123/Observation`) all work.
- **A chain that names no type searches each type that its reference parameter can refer to.**
  `Patient?general-practitioner.identifier=urn:x|abc` searches Practitioner, Organization and
  PractitionerRole. A type that does not have the parameter after the point is left out:
  `Observation?subject.name=ann` searches Patient and Location, because a Group and a Device have no
  `name`. The search is a `400` when no type has it, and the message names the types. With SMART, the
  token needs the scope to search each type that the chain searches. A type in the chain
  (`subject:Patient.name`) makes the search smaller.
- **One search has limits.** A search past a limit is a `400` that names the limit:
  - A chain or `_has` has at most 4 links. `Observation?subject:Patient.organization.name=x` has
    2. A `_has` can lead to a chain or to another `_has`, and each counts.
  - A chain leads to at most 2,000 types, counted once for each way there. Several links that can
    each refer to any type need a type in the chain (`Task?focus.focus.focus.focus.status=…`).
  - A chain or `_has` cannot end at a control such as `_count`, `_sort`, or `_include`.
  - The search behind a chain or `_has` finds at most 10,000 resources. To stay below the limit,
    narrow that search with another parameter.
  - A `_filter` is at most 4,096 bytes, and it nests parentheses at most 32 deep.
  - A page cannot start past match 100,000. This applies to `_offset` and to a `next` link. To
    read further, narrow the search.
  - `_include` and `_revinclude` add at most 5,000 resources to one page.
- **`_has` is answered for the resources the rest of the search leaves**, not for the whole type.
  `Location?near=6.6|3.35|5|km&_has:OrganizationAffiliation:location:network=Organization/n1`
  looks up what refers to each place `near` finds, in the index of `OrganizationAffiliation.location`.
  It then checks `network` on those. So it costs what the places near cost, not what every
  affiliation in the database costs, however many there are. `_include` and `_revinclude` read what
  the rules lead to for every place of the page in one request to the database for each rule. They
  do not send one request for each place. A search that
  leaves a great many resources (a few thousand or more) asks the type once for everything that
  matches instead. So does a server that takes references as URLs (`--references fhir`). The
  answer is the same either way.
- **`_has` searches the other type first when that type holds fewer index rows than the search
  would read.** `Patient?_has:Condition:patient:code=http://hl7.org/fhir/sid/icd-10|C00.0` finds
  the Conditions with that code, and then reads only the Patients they refer to.
- **A compartment search and a chain read the resources that refer to what they name.**
  `GET /Patient/123/Condition` reads the Conditions whose compartment parameters refer to
  `Patient/123`, not every Condition. A token that is limited to one patient narrows each search in
  the same way. `Observation?subject:Patient.family=Abbott&code=…` reads the Observations of the
  patients that the chain finds. When another parameter of the search holds few rows, the search
  reads only the rows that are in both. A server that takes references as URLs
  (`--references fhir`) reads these searches as before, and the answer is the same either way.
- **Only a relative reference puts a resource in a compartment.** `Patient/123` does.
  `https://example.org/fhir/Patient/123` does not, even when the URL is this server's own. This
  applies to a compartment search and to a token limited to one patient.
- A reference parameter takes `Type/id` or the id alone: `Observation?patient=Patient/123` and
  `Observation?patient=123` return the same resources. A bare id is looked up as a reference to
  each type the parameter can point at in that resource. These are the types its `SearchParameter`
  lists as `target`, limited to those that the element it reads allows. So `patient=123` finds
  `Patient/123`. `subject=123` can point at a Patient, a Group, a Device, or a Location, so it finds
  a reference to any of them with that id. Write `Type/id` to name the type. An absolute URL is
  compared as written, so a bare id never matches a reference that is stored as a URL. Some
  parameters cannot place a bare id: one that can point at more than 16 types in the resource
  (`Task?subject` points at any resource), or one that lists no `target`. For such a parameter, the
  search, and a `_filter` comparison, is a `400` that asks for `Type/id`. In a comma list, each id
  is read this way. An id counts once for every type it stands for toward the 1000 index ranges a
  search may read. A [live query](sync-protocol.md) re-runs the same search, so it reads ids the
  same way.
- A comma between the values of one parameter is OR, for every kind of parameter:
  `Slot?status=free,busy`, `HealthcareService?_id=a,b`. Write `\,` for a comma that is part of a
  value. A value lists at most 1000 alternatives. With `:not` and `:not-in`, a list leaves out
  every value in it, and `:missing` takes one value.
- **A token that names a system and no code finds every element of that system.**
  `Practitioner?identifier=http://example.org/licence|` finds each Practitioner with an identifier in
  that system, whatever its value. It works for an `Identifier`, a `Coding`, a `CodeableConcept`
  (any of its codings) and a `ContactPoint` (`Patient?telecom=phone|`). An element that has the
  system and no code matches too. `:identifier` on a reference parameter takes the same form:
  `Task?owner:identifier=http://example.org/staff|` finds the Tasks whose owner has an identifier in
  that system. It mixes with other values in a comma list (`identifier=a|1,b|`), and
  `identifier:not=b|` leaves out every resource that has an element of that system. The search reads
  the index rows of the system, not every resource of the type, and so does any `:identifier` search.
  Only the first part of a composite (`code-value-quantity=http://loinc.org|$gt5`) is checked against
  each resource that the other parameters leave.
- **A token that names a code and no system finds the elements with that code that have no system.**
  `Practitioner?identifier=|abc` finds a Practitioner whose identifier is `abc` with no `system`. It
  does not find one whose only `abc` is in a system, and `identifier=abc` finds both. It works for the
  same elements as `[system]|`, with `:not`, in a comma list, and in the first part of a composite.
  R4 requires the system of a `ContactPoint` that has a value (`cpt-2`), so `telecom=|[value]` finds
  only one whose `_system` holds an extension in place of the system, such as a `data-absent-reason`.
  `Task?owner:identifier=|u1` finds the Tasks whose owner has the identifier `u1` with no system, and
  `owner:identifier=u1` finds it in any. A plain `code` element (`Patient.gender`) has the system of
  its value set, though the resource does not write it, so `gender=|female` finds nothing: write
  `gender=female`. The search reads the index rows of the code in any system and checks each resource.
- An element that is there with an extension and no value, such as a `_birthDate` that holds only a
  `data-absent-reason`, has no value to search. `birthdate:missing=true` finds it, as R4 says, and
  no date does. In FHIRPath the element exists: `birthDate.exists()` is true, `birthDate.hasValue()`
  is false, and a comparison with it is empty.
- **A phone number is found however it is written.** `Patient?phone=08031234567` finds
  `0803 123 4567` and `(0803) 123-4567`: a token search on a `ContactPoint` whose system is `phone`,
  `fax`, `pager` or `sms` ignores spaces and punctuation, the `+` too, in the query and in what is
  stored. `telecom=phone|08031234567` keeps to one system. What a number dials is not worked out, so
  `0803 123 4567` is not `+234 803 123 4567` here; [`$match`](#finding-a-patient-patientmatch) compares that. A value
  with letters in it, an email address and a URL are compared as written.
- Giving a parameter twice is AND (`date=ge2026-01-01&date=lt2026-02-01`) in a query string, in the
  URL of a Bundle entry, and in Subscription criteria. Each occurrence is judged against the
  resource on its own. So a resource that repeats an element can satisfy both with different
  elements. `Schedule?actor=HealthcareService/h1&actor=Location/l1` finds a Schedule whose `actor`
  list holds both. The same applies through a chain
  (`Slot?schedule.actor=HealthcareService/h1&schedule.actor=Location/l1`) or on a nested list
  (`Appointment?actor=Patient/p1&actor=Location/l1`). The same value twice is the same as once.
  AND and OR combine: `actor=Location/l1,Location/l2&actor=HealthcareService/h1`. A live query's
  arguments are a JSON object, so it gives the occurrences as an array:
  `{"schedule.actor": ["HealthcareService/h1", "Location/l1"]}`. A GraphQL argument has one value
  per name and cannot say it.
- **A search that names no `_count` returns one page of 100 matches** with a `next` link, instead
  of every match in one response. The `self` link shows the `_count` that applied, and `total`
  still counts every match. The server uses a `_count` in the request up to 1,000. A larger one gets
  1,000 and a `next` link. `_count=0` returns the total alone. To read the rest, follow `next`, or
  ask for a larger `_count`. To change the page, set `[server].default_page_size` or
  `REFHIR_DEFAULT_PAGE_SIZE`. Set it to `0` to leave a search that names no `_count` unpaged. The
  server's page also applies to a GraphQL list (ask for more with `_count` and `_offset`). It
  applies to `$everything` too, which comes a page at a time, the patient first, with a `next`
  link. These read every match: a conditional update or delete, a live query, `$export`, and the
  entries of a Bundle. The searches behind a chain, `_has`, or `_include` read every match up to
  their limits. Without `_sort`, a page is in index order, and a client cannot rely on that order.
  For a stable order, send `_sort`.
- **All the pages of a search read the same snapshot.** The `next` link holds the time of the
  first page. Each later page reads the resources as they were at that time. A write between two
  pages does not move a resource to another page, so no resource is on two pages and none is
  skipped. A resource that changes after the first page shows its version from the first page. To
  see the changes, start the search again. A `next` link stays valid while the server keeps the
  versions it reads.
- `_sort` with a small `_count` costs about what the same search costs unsorted. It reads each
  match once and keeps only the first page. The time follows the number of matches that the
  filters leave to be read. A parameter whose index decides the match (`status`, `schedule`) keeps
  a search small. A parameter that has to be checked against each document (a date range) costs a
  little for every Slot it is checked against.
- **A composite search of a code and a value reads the values that can match.**
  `Observation?code-value-quantity=http://loinc.org|72514-3$gt5` reads the index rows of that code
  whose value is above 5. It does not read every Observation with the code. This applies when the
  first component is a token and the second is a number, a quantity, or a date. The index holds a
  quantity by its value, and by its system and code when it has both. A quantity search with the
  prefix `gt`, `ge`, `lt`, `le`, `sa`, or `eb` counts its matches from the index and reads only the
  documents of the page. The search must give no unit, or a system and a code for the unit and a
  system for the first code (`http://loinc.org|72514-3$gt5|http://unitsofmeasure.org|{score}`).
  Other quantity searches check each value they read. Without `_sort`, the matches come in the order
  of the value. A composite of your own whose first component is a number or a quantity has no
  index: a search by it alone reads every resource of the type. Put the token first.
- **`near` finds places by distance** (`Location?near=6.45|3.40|10|km`: latitude, longitude, then
  the distance and its units). The units are kilometers when they are left out (`mi` is miles). A
  search that names no distance reaches 10. A place is found when it is no farther from the
  point than the distance, a place exactly that far included. `near` is indexed, so a search reads the
  places around the point and not every place, however many a directory holds. It combines with any
  other parameter, and with a chain (`HealthcareService?location.near=…`).
- **`_sort=near` orders the places by distance, nearest first** (`_sort=-near`: farthest first).
  Places the same distance away go by id. It needs one `near` in the search to measure from, so
  it is an error with none, with two, or with a comma's alternatives. Paging keeps the order:
  `_count` and the `next` link continue where the page ended. Every place a `near` search finds
  carries its distance in the entry's `search.extension`, sorted or not. The distance is in the
  units the search used (kilometers, or miles for `mi`):

  ```json
  "search": {"mode": "match", "extension": [{
    "url": "http://hl7.org/fhir/StructureDefinition/location-distance",
    "valueDistance": {"value": 4.98, "unit": "km",
                      "system": "http://unitsofmeasure.org", "code": "km"}}]}
  ```
- `_include` and `_revinclude` take `Type:param` or `Type:param:TargetType`. The `:iterate` forms
  (`_include=Slot:schedule&_include:iterate=Schedule:actor`) apply a rule to the matches and to
  every resource the rules have added, until none is added. A search that would add more than
  1000 resources that way is a `400`. Name the parameters to follow instead of `*`, or search for
  fewer resources.
- Under a patient-scoped token, `_include` and `_revinclude` leave out the resources of other
  patients, as a search does. Resource types that are in no patient's compartment (a Practitioner,
  an Organization) are still included.
- Under a patient-scoped token, the search behind a chain or `_has` finds only the resources in
  that patient's compartment. Types that are in no patient's compartment are searched in full, and
  what they lead to in turn is again held to the patient.
- A chain or `_has` that reaches a type the token may read only through a search
  (`patient/Patient.rs?active=true`) is a `403`. The search behind a chain cannot apply that scope.
  The same holds for the search of a conditional create, update or delete, of a conditional
  reference, and of a transaction entry. A query in a Questionnaire finds nothing there instead.
- `_revinclude=*` is a `400`: name the parameter that points at the match. The escapes `\$` and
  `\|` in a search value are not interpreted.
- An unknown search parameter is a `400`, not silently ignored.
- `and` and `or` in a `_filter` are read left to right, with no precedence between them, as R4 says:
  `a or b and c` is `(a or b) and c`. Use parentheses to group another way.
- **A control the server cannot apply is refused too, and never shown as if it had been.** The
  `self` link of a search holds what the server used. So `_sort=bogus` (no such parameter) is a
  `400` that names the term. So is `_sort` by a number, quantity, or age parameter (the server
  orders by text, and by distance for `near`). So is `_summary` or `_total` with a value they do
  not take. So is an `_include` or `_revinclude` that names a resource type or a parameter that
  does not exist, or one that is not a reference. With `Prefer: handling=lenient`, the search runs
  without that term. The term is not in the `self` or `next` links, and the Bundle's
  `OperationOutcome` entry says what was left out. `_sort=_id` sorts by the resource id.
- **A value that cannot be read as its parameter's type is a `400`, not an empty result.**
  `GET /Patient?birthdate=notadate` answers `invalid value "notadate" for search parameter
  birthdate on Patient: expected a date such as 2020, 2020-01, 2020-01-31 or
  2020-01-31T10:30:00Z`, with the prefixes it takes (`eq`, `ne`, `gt`, `lt`, `ge`, `le`, `sa`,
  `eb`, `ap`), in an `OperationOutcome`. This applies to a date, number, or quantity that does not
  parse (a day that does not exist, such as `1990-02-30`, included). It applies to a composite with
  the wrong number of `$` parts, and to a `near` that is not `latitude|longitude`. It applies to
  `:missing` with anything but `true` or `false`, and to `:of-type` without exactly
  `system|code|value`. It also applies to the same parameters behind a chain or `_has`, and in the
  comparisons of a `_filter`. A `_filter` also refuses a parameter that does not exist. A string,
  token, uri, or reference is free text, so any value reads for it. The check looks at the value
  alone, so it gives the same answer on an empty database. A [live query](sync-protocol.md) with
  such a value fails with `QueryFailed` at once instead of staying empty. Conditional create,
  update, and delete search the same way, so they refuse it too. So does a query in a
  Questionnaire that `$populate` runs. It fails with this message instead of populating from
  nothing.
  Each alternative of a comma list is read on its own (`birthdate=1990,notadate` names
  `notadate`). So is each occurrence of a parameter given twice. Write a `+` in a time zone as
  `%2B` in a URL, or it reads as a space.
- **A search with `:in` or `:not-in` by a value set that cannot answer is a `400`.** That is a value
  set that is not loaded, one that is loaded but not at the version named (`url|version`), and one
  that cannot be expanded. The `OperationOutcome` says which, and why. R4 has a search for an unknown
  code find nothing, but there the question has an answer. Here it has none: `:in` would find
  nothing, and `:not-in` would find every resource. Name the value set by its `url`. A reference to
  where it is stored (`ValueSet/123`) and an implicit value set (`http://snomed.info/sct?fhir_vs=`)
  are not read, so they are refused as not loaded. This too holds in a comma list, behind a chain or
  `_has`, in a live query, in a conditional request and in Subscription criteria.
- **`:in` and `:not-in` find what the server can tell.** Some value sets list only a sample of a
  code system (HL7's `service-type` and `service-category` are two; see [Terminology](#terminology)).
  A code of that system that is not in the sample may be in the value set or not. `:in` does not
  find a resource by such a code, and `:not-in` does not find a resource that has one. The Bundle
  then holds an `OperationOutcome` entry (`search.mode` `outcome`) with a warning that names the
  value set and the code system. `total` does not count it. It is there for every search by such a
  value set, whatever is stored. A search with `_summary=count` has no entries, so it has no
  warning. Nor has a conditional request, Subscription criteria or a scope limited by a search:
  there, such a resource is not matched. So a conditional delete by `:not-in` leaves it in place.
- **`:in`, `:not-in`, `:above` and `:below` read a code in its own system.** A coding of your own
  system is not in a value set because HL7 has the same code. A coding with no `system` is read as
  one of any system.
- **`:in` and `:not-in` judge a code at the version it comes with**, the `version` of its `Coding`,
  as `ValueSet/$validate-code` does. A code that a newer version dropped is still found by a value
  set that names no version, when the record says the older one and it is installed. A value set that
  includes one version does not have the codes of another that is installed. When the version of a
  code is not installed, the search judges it as a code that comes with none, so the record is in one
  of the two answers. `$validate-code` answers `not-found` there, because it can say so of a code.
- **`Prefer: handling=lenient`** on a search `GET` asks the server to leave such a parameter out
  and run the search on the rest, as FHIR allows. The Bundle then holds an `OperationOutcome` entry
  with a warning for each parameter set aside. Its `search.mode` is `outcome`, and `total` does not
  count it. The Bundle's `self` link no longer has those parameters. A value with an alternative it
  cannot read is set aside whole. Of a parameter given twice, only the occurrence that cannot be
  read goes.
  With `_summary=count`, which has no entries, the `self` link is the only sign. A `_filter` with
  a value it cannot read is set aside whole. The
  response carries `Preference-Applied: handling=lenient`. Every search response has `Vary:
  Prefer`, since the answer depends on it. `handling=strict` is the default, and any other value of
  `handling` is read as that. Lenient applies only to the value of a search parameter and to the
  controls above. These are a `400` either way: an unknown parameter name, a bare id that a
  reference parameter cannot place, a `_filter` that does not parse, `_count`, `_offset`, and
  `_cursor`.
  Lenient is not available to a conditional create, update, or delete. A clause set aside widens
  what they match, and a conditional delete must not delete a different resource than the one the
  client described. Lenient is also not available to a `batch` or `transaction` entry, GraphQL, or
  a live query. A `_handling` in the query string does nothing.

### Searches from the search index

With `[search] backend = "tantivy"`, a plain search `GET` can come from a Tantivy index that each
ReFHIR process keeps. The index returns the same resources, in the same order, with the same
`total` as the database path. It can be up to `[search] max_lag` behind the database (2 seconds by
default).

- To read your own write, send `X-Refhir-Min-Ts` with the `X-Refhir-Commit-Ts` of the write. The
  search then uses the index only when the index holds that commit.
- `X-Refhir-Commit-Ts` on a search from the index is the index watermark, which is the snapshot of
  the page.
- Live queries, conditional writes, and the entries of a Bundle always search the database.

See [Search index](configuration.md#search-index-search) for what the index answers.

### Searching by a date or a time

A `date` parameter finds a resource by the moment it names, not by the text it was written as. That
is every parameter of the type. It includes `date` on an `Encounter` or an `Observation`,
`birthdate` on a `Patient`, and `_lastUpdated`. It also includes `created` on a `Claim`, a
`ClaimResponse`, and a `PaymentReconciliation`.

- **A time with a zone is a moment, whatever zone it is written in.** `2026-10-31T23:30:00+01:00`
  and `2026-10-31T22:30:00Z` are the same moment. So these two searches find the same resources, and
  both find an Encounter stored with either:

  ```
  GET /Encounter?date=ge2026-09-30T23:00:00Z&date=lt2026-10-31T23:00:00Z
  GET /Encounter?date=ge2026-10-01T00:00:00%2B01:00&date=lt2026-11-01T00:00:00%2B01:00
  ```

  Give `date` twice for a window (a parameter given twice is AND). Write the `+` of a zone as `%2B`
  in a URL. An unencoded `+` reads as a space, and the server refuses the search with a message that
  says so.
- **A value says how much it names.** `2026` is the year, `2026-10` the month, `2026-10-31` the
  day, `2026-10-31T22:30` the minute, `2026-10-31T22:30:00` the second, and `2026-10-31T22:30:00.5`
  the tenth of a second. A stored value says the same of itself, so a stored `2026-10-31` is the
  whole of that day. Times are compared to the millisecond.
- **A date has no zone, and is read as UTC.** `2026-10-31` is the day that starts at
  `2026-10-31T00:00:00Z`. Ask for a day in another zone with its two times:
  `date=ge2026-11-01T00:00:00%2B01:00&date=lt2026-11-02T00:00:00%2B01:00`.
- **The prefixes compare ranges.** A value stands for a range of time (a year, a month, a day, a
  minute, a second). So does each stored date, and a `Period` stands for the range between its ends.
  `eq`, the default, finds what lies wholly inside the value, and `ne` finds what does not.
  `eq2026-10` finds an Observation of `2026-10-31`, and not one of `2026`, which reaches beyond the
  month. `gt` and `lt` find what reaches above or below the value. So a year, which holds days
  after a day, is above that day. `sa` and `eb` find only what lies wholly after or before the
  value. `ge` and
  `le` find what `gt` and `lt` find, and what lies wholly inside the value. `ap` finds what
  overlaps the value. A value to the second is a range of one second. So `gt2026-10-31T22:30:00Z`
  does not find a time stored as `2026-10-31T23:30:00+01:00`, which is the same second.
- **A time with no zone** is read as UTC when it is a search value. A stored one is refused. FHIR
  asks for a zone with every time in a `dateTime`. A time with no zone names no moment, and a
  search by a moment could only guess. Writing `"effectiveDateTime": "2026-10-31T22:30:00"` is a
  `400` that names the element. A date with no time (`2026-10-31`) needs no zone.
- **A date has to exist.** A `date`, a `dateTime`, or an `instant` is refused on write unless it
  is a date of the calendar. That is a year from `0001` to `9999` with no sign, and a day that is
  one of its month in that year. `2026-02-30`, `2023-02-29`, `2026-10-00`, and `0000-01-01` are each
  a `400` that names the element. A search value is held to the same rule, so `date=0000` is a
  `400` and not an empty result.
- **A period is the range between its ends**, each read in the zone it was written in. One with no
  `end` has not ended, and one with no `start` has no beginning. So each runs without limit that
  way. `gt2030-01-01` finds an Encounter that started in 2026 and has no `period.end`, as it finds
  a period that is still going. An Encounter that has finished should say so with `period.end`.
  Without it, every window after its start finds the Encounter. A window of two values finds every
  period that is going on at some moment in it:
  `date=ge2026-10-30T00:00:00Z&date=lt2026-10-31T00:00:00Z`. Write a window as two times, not as
  one day. `date=2026-10-31` finds only the periods wholly inside that day, and `ge2026-10-31`
  leaves out one that ends on it, since neither reaches above the day.
- **A window reads only its own days.** A search with a lower bound (`gt`, `ge`, or `sa`) and an
  upper bound (`lt`, `le`, or `eb`) on one parameter reads the dates between the two bounds. It
  also reads the resources whose dates start before the window and end after it. It does not read
  every date on one side of a bound. The index widens each bound by one day, to hold every zone.
- **`_sort`** on a date, `_sort=date` or `_sort=-date`, orders by the moment each one starts. So the
  order is the same whatever zones were written. Dates that start at the same moment are in the
  order of their ids.

### Searching by a quantity

A `quantity` parameter, such as `value-quantity` on an `Observation`, takes a number, an optional
prefix, and an optional unit: `[prefix]number|system|code`.

- **The digits of the search say how near a value has to be.** `38.6` finds the values from 38.55
  up to 38.65, and `38.60` the values from 38.595 up to 38.605. The digits of the stored value do
  not matter: both searches find a stored `38.6` and a stored `38.60`, and only the first finds
  `38.64`.
- **A search with no unit compares the numbers only.** `value-quantity=gt80` finds 81 kg, 85000 g,
  and 190 [lb_av].
- **A search in a UCUM unit converts the UCUM values of the same dimension.**
  `value-quantity=gt80|http://unitsofmeasure.org|kg` finds 81 kg, 85000 g, and 190 [lb_av],
  because each is more than 80 kg. It does not find 180 cm, which is a length. A value converts
  only when its system is `http://unitsofmeasure.org`.
- **Some UCUM units do not convert.** A unit with an offset, such as `Cel`, does not convert, and
  neither does a unit whose size varies, such as `mo` or `a`. A unit that the server does not know,
  such as `mm[Hg]` or `mmol/L`, does not convert either. A search in one of these units finds only
  the values stored in that unit.
- **A code with no system, `gt80||kg`, matches the code or the unit text of the value.** It finds
  a value of `{"value": 85, "unit": "kg"}` that has no system and no code. It does not convert.
- **`ap` finds the values within 10% of the number.** `ap80|http://unitsofmeasure.org|kg` finds
  the values from 72 kg to 88 kg, both included, in any unit of mass. When the number has few
  decimals, the range is at least the precision of the number.
- **A composite parameter compares the parts of one item.**
  `code-value-quantity=http://loinc.org|29463-7$gt80|http://unitsofmeasure.org|kg` finds the body
  weights above 80 kg. A composite parameter does not convert: this search does not find
  85000 g. `component-code-value-quantity=http://loinc.org|8480-6$gt140` finds a
  systolic pressure above 140. It does not find a blood pressure whose diastolic is above 140 and
  whose systolic is not. Two separate parameters, `component-code` and
  `component-value-quantity`, find that blood pressure too, because each can match a different
  component.

### Searching text

`_text` searches the narrative of a resource (`text.div`, without the markup). `_content` searches
every string in the resource. The `:contains` modifier searches the values of a string parameter,
such as `name:contains=ller`.

How these searches match depends on `[search] text_rows` (see
[Configuration](configuration.md#search-search)).

With `text_rows = false` (the default):

- `_text` and `_content` find a resource whose text holds the value, case-insensitive.
- `:contains` finds a resource with a value that holds the search value, case-insensitive.
- The server checks each resource that the other parameters leave. With no other parameter, it
  checks every resource of the type.

With `text_rows = true`:

- Text is folded before it is compared: lowercase, without accents, and in Unicode compatibility
  form (NFKD). `José` and `JOSE` match the same searches. The ligature `ﬁ` matches `fi`.
- A word is a run of letters and digits. Other characters separate words.
- `_text` and `_content` find a resource when each word of the value starts a word of its text.
  `_text=chest pain` finds "Pain in the chest". `_text=diabet` finds "diabetes" and "diabetic".
  A value with no word (`_text=!!`) finds nothing.
- `:contains` finds a resource with a folded value that holds the folded search value.
- `_text:not` finds the resources that `_text` does not find. The same is true for `_content:not`.
- A comma between values is OR, and a parameter given twice is AND, as for every parameter.
- For `_text` and `:contains`, the server reads the index rows of the words and trigrams, so it
  reads only the resources that can match. It then checks each of them, so the answer is exact.
- `_content` has no index rows. The server checks each resource that the other parameters leave.
- A `:contains` value with fewer than three characters after folding reads no trigram rows. The
  server checks each resource that the other parameters leave, as with `text_rows = false`.
- Without `_sort`, the matches come in id order, so a page does not repeat or skip a match.
- A [live query](sync-protocol.md) on `_text` or `:contains` stays live. A write that makes a
  resource match, or stop matching, runs the query again. A write to a resource that cannot match
  does not.

Index rows:

- `_text` writes one row for each word of the narrative. A word is indexed by its first 40
  characters. `_content` writes no rows, because a row for each word of the whole resource makes
  the index log more than three times as large.
- `:contains` uses one row for each trigram (three-character sequence) of each value of a string
  parameter. Each string parameter has an index of its own.
- A resource with more than 1,000 distinct words or trigrams for one parameter writes one overflow
  row for that parameter, and no word or trigram rows. Each search of that parameter reads and
  checks the resources with an overflow row.
- Writes, updates, and deletes change the rows in the same commit as the resource.

## Operations

| Operation | Where | Notes |
|-----------|-------|-------|
| `$everything` | `Patient/[id]` | Holds only the kinds of resource the caller's scopes let them read |
| `$changes` | system | `GET`. Every committed change after a checkpoint, as NDJSON. Off by default. See [Change feed](#change-feed) |
| `$export` | system, type, instance | Asynchronous (`202`, then `GET /export/{job}` and `GET /export/{job}/file`). Jobs are durable. With an object store, the status lists the file as a signed URL. See [Operations](operations.md#export-jobs) |
| `$validate` | type, instance | Validates against the installed StructureDefinitions |
| `$match` | `Patient`, `RelatedPerson` | Finds the Patients that may be the person a Patient resource describes, or the RelatedPersons that may be the person a RelatedPerson resource describes. See [Finding a patient](#finding-a-patient-patientmatch) and [Finding a carer or parent](#finding-a-carer-or-parent-relatedpersonmatch) |
| `$meta`, `$meta-add`, `$meta-delete` | instance | |
| `$document` | `Composition/[id]` | A document Bundle of the Composition and what it references. See [Documents](#documents) |
| `$summary` | `Patient`, `Patient/[id]` | An International Patient Summary. See [Patient summary](patient-summary.md) |
| `$health-cards-issue` | `Patient/[id]` | A SMART Health Card, where the server has a signing key. See [SMART Health Cards](health-cards.md) |
| `$expand`, `$lookup`, `$validate-code`, `$subsumes`, `$translate` | `ValueSet`, `CodeSystem`, `ConceptMap` | See [Terminology](#terminology). Each also answers a `GET`, and with SMART needs only `read` |
| `$expandability` | `ValueSet` | Which value sets cannot be expanded, and why |
| `$install` | `ImplementationGuide` | Install a package at runtime. With SMART it needs `system/*.write` |
| `$populate`, `$extract`, `$assemble`, `$next-question`, `$behavior` | `Questionnaire`, `QuestionnaireResponse` | Structured Data Capture 4.0.0 |
| `$apply` | `ChargeItemDefinition/[id]` | Prices a ChargeItem under a definition. See [Pricing a charge item](#pricing-a-charge-item-chargeitemdefinitionapply) |
| `$submit` | `Claim`, `CoverageEligibilityRequest` | Stores a claim, preauthorization, or eligibility request. Answers with a response that says it is queued. See [Submitting a claim](#submitting-a-claim-or-an-eligibility-request) |

### Limits on expressions

The server runs FHIRPath, CQL, and the FHIR mapping language from profiles, search parameters,
Questionnaires, Libraries, and StructureMaps. Each has limits. An expression past a limit is an
error, and the request that runs it fails:

- An expression is at most 64 KB.
- A FHIRPath expression chains at most 128 operators and steps, and nests at most 64 deep. A CQL
  expression chains at most 256.
- One FHIRPath evaluation does at most 5,000,000 units of work. Each step counts as work. So does
  each item that the evaluation makes, and each pair that a set operation such as `union` or
  `distinct` compares.
- Arithmetic that does not fit in a decimal gives an empty result. A decimal here has at most 28
  digits.
- A UCUM unit with an exponent above 12 does not convert.
- A CQL statement cannot refer to itself, directly or through other statements. A CQL query makes
  at most 100,000 rows.
- An inline CQL expression in a Questionnaire is CQL text. ELM comes only from a Library.
- One StructureMap transform makes at most 100,000 rows.
- `htmlChecks()` decodes character references and drops white space before it checks a link. So it
  refuses `&#106;avascript:` as it refuses `javascript:`.

### Checking a completed QuestionnaireResponse

When you write a `QuestionnaireResponse` with `status` `completed`, ReFHIR checks its answers against the
Questionnaire that `questionnaire` names. `$validate` on a `QuestionnaireResponse` runs the same check.

ReFHIR finds the Questionnaire by its canonical. `url|version` names one version, and a `url` alone names
the latest version. ReFHIR looks in two places:

- The Questionnaires that you wrote through the API.
- The Questionnaires in the installed packages. A newer version of a package replaces the Questionnaires of
  the older version.

When a stored Questionnaire and a package Questionnaire have the same `url` and `version`, ReFHIR uses the
stored one. A Questionnaire from a package is used only for this check and for the SDC operations. It
has no id, and `GET /Questionnaire` does not return it.

### Pricing a charge item: `ChargeItemDefinition/$apply`

`POST [base]/ChargeItemDefinition/[id]/$apply` takes the FHIR R4 `Parameters` `chargeItem`: a
`valueReference` to a `ChargeItem` in this store, as `ChargeItem/[id]`. It optionally takes `account`, a
`valueReference` to an `Account`. It works out what the ChargeItem costs under the definition and
answers with a draft `Invoice` that is not stored. R4 says only that the answer is "Any" resource, so
ReFHIR chooses an Invoice. The resource page says that these prices are for an Invoice. The Invoice
line has price components of the same shape as those of the definition, and the `account` is the
Invoice's.

```bash
curl -s -X POST http://localhost:8080/ChargeItemDefinition/consultation/\$apply -H 'content-type: application/fhir+json' -d '{
  "resourceType": "Parameters",
  "parameter": [{"name": "chargeItem", "valueReference": {"reference": "ChargeItem/visit-1"}}]
}'
```

```json
{
  "resourceType": "Invoice", "status": "draft",
  "subject": {"reference": "Patient/ada"},
  "lineItem": [{"sequence": 1, "chargeItemReference": {"reference": "ChargeItem/visit-1"},
    "priceComponent": [
      {"type": "base", "amount": {"value": 15000, "currency": "NGN"}},
      {"type": "surcharge", "code": {"text": "after hours"}, "factor": 0.25, "amount": {"value": 3750, "currency": "NGN"}}]}],
  "totalNet": {"value": 18750, "currency": "NGN"},
  "totalGross": {"value": 18750, "currency": "NGN"}
}
```

- **Conditions.** `applicability` of the definition and of a `propertyGroup` is FHIRPath (`text/fhirpath`,
  which is what a condition with no `language` is). The ChargeItem is `%context`, and `resolve()`
  follows its references: `%context.subject.resolve().birthDate > today() - 14 years`. A reference is
  followed only to a type the token may read. A reference to any other type leads nowhere, as if the
  resource were not there. So a price never tells what is in a record the caller may not see. Every
  condition of the definition must be true. If one is not, the definition does not apply to this
  ChargeItem, and the answer is a `422` `OperationOutcome` (`business-rule`) that names the condition.
  A group is used when every condition of its own is true, and a group with none always is. Some
  conditions the server cannot decide: another language such as `text/cql`, no `expression`, one
  that does not parse or run, or one that is not true or false. Such a condition is a `422` that
  says which, and is never taken as true. A price for a condition nobody checked would be a wrong
  price.
- **Amounts.** The Invoice line has the price components of the groups that apply, as the definition gives
  them. A component with a `factor` and no `amount` is that fraction of the base price. The Invoice
  has the amount worked out beside the `factor`. `totalNet` is the base price plus surcharges, less
  deductions and discounts. Deductions and discounts can be written positive or negative, and both
  are taken off. `totalGross` adds tax. `informational` components are shown and never added. One
  that is a `factor` and has no base price to take it of is shown without an amount. There is one
  base price. Two `base` components that apply, in one group or two, are a `422` that names both.
  Nothing says which is the price, and adding them would charge for both. Amounts are added as
  decimals of up to 28 digits, not rounded, and keep the currency of the definition. They have the
  digits of their parts: `38.60` and `1.40` come to `40.00`, and a quarter of `38.60` is `9.65`.
  Amounts in two currencies are a `422`, because the server does not guess a rate. A sum too large to hold
  is a `422` too. The ChargeItem's `quantity` is not applied, since the definition does not say
  what its prices are for. With no base price (no group applies), there is a line and no totals:
  no price.
- **Not found.** An `[id]` that is not a definition is a `404`. A `chargeItem` or `account` that does not
  exist is a `422`: the request is well formed, and what it names is not there. A parameter that is
  missing, is not a reference, or refers to a resource of another type is a `400`.
- **Access.** With SMART, the token needs to be able to read the definition, the ChargeItem, and, if
  one is named, the Account. The operation writes nothing, so reading is enough. A token that is limited to one
  patient cannot use it, since it prices a ChargeItem the path does not name.
- **Over `/sync`.** A server without SMART runs it as a `Mutation` named `ChargeItemDefinition/$apply`,
  with `{"id": "[id]", "resource": <the Parameters>}` as its `args`. It answers the Invoice as
  `result`. With SMART, the scope table that `/sync` checks has no entry for it. So it is refused
  whatever the token holds. Use REST. See [the protocol](sync-protocol.md#mutation).

### Submitting a claim or an eligibility request

`POST [base]/Claim/$submit` takes FHIR R4's `Parameters` with one `resource`: a `Claim`, or a `Bundle` of
them. (A Claim, or a Bundle, as the body itself is accepted too, as R4 allows when the resource is the
only input.) A Claim says in `use` whether it is a claim, a preauthorization (`preauthorization`), or a
predetermination (`predetermination`). `POST [base]/CoverageEligibilityRequest/$submit` is the same for
eligibility requests.

A server that stores records is not the payer that decides them. So the operation does what a server
can. It checks and stores what was submitted, as a transaction would. It answers with a response that
says the request was received and is waiting. The response is a `ClaimResponse` (or a
`CoverageEligibilityResponse`) with:

- `outcome` `queued`, and `status` `active`.
- `request`, a reference to the stored Claim (`Claim/[id]`).
- `patient`, `insurer`, and, as R4 gives them, `use`, `type`, and `subType` of a Claim, or `purpose` and
  `servicedDate` or `servicedPeriod` of an eligibility request. All are copied from the request.
  `requestor` comes from the request's `provider`.
- `created`, the time of the request, and a `disposition` that says it is waiting.

The response is stored like any other resource, and its create is announced like any other create. A
[Subscription](#subscriptions) on `ClaimResponse?outcome=queued` tells whoever adjudicates that a claim
has come. `GET [base]/ClaimResponse?request=Claim/[id]` finds the response to a claim. The
adjudicator decides by updating the response (`outcome` `complete`, the `item`s and their `adjudication`,
and `preAuthRef` for an approval).

A `Bundle` may hold Claims, Bundles that each hold a Claim, and the resources they refer to (a
`Patient`, a `Coverage`). Each is stored as a new resource. An entry refers to another by its
`fullUrl` (`urn:uuid:...`), as in a transaction. A `fullUrl` names an entry only inside its own
Bundle. So Bundles inside the Bundle may each use the same one for their own Patient, and the server
gives them separate ones. The same `fullUrl` on two entries of one Bundle is a `400`. An entry with its own
`request` (`POST` with `ifNoneExist`, or `PUT`) is stored as it says. This keeps a `Patient` from being
made again each time. A request that `ifNoneExist` finds already stored is not a new one. The answer is
the response it already has, and no second response is made for the adjudicator to decide. Bundles inside
the Bundle may each `PUT` the same resource, which a transaction may not, and the last one is stored. A
submission holds at most 500 resources, and Bundles may be nested three deep.
What comes back follows what went in. A Claim gets its `ClaimResponse`. A Bundle gets a `collection`
Bundle with one response for each Claim, in the order they were submitted. A submission is one
transaction. If anything in it is invalid, a reference names something that does not exist, or the
token may not write it, nothing is stored. The answer then says why: `400` with the validator's
`OperationOutcome` and, in a Bundle, the position of the entry.

With SMART, the token needs to be able to create everything the submission writes: the Claim, the response
type, and every other type in the Bundle. For a `PUT` entry, it needs to be able to update the type. A
`PUT` with a query creates when nothing matches, so it needs to create as well. A token that is limited to
one patient cannot submit.

Over `/sync`, a server without SMART runs it as a `Mutation` named `Claim/$submit` (or
`CoverageEligibilityRequest/$submit`), with `{"resource": <the Claim, or the Bundle, or the Parameters>}`
as its `args`. With SMART, it is refused, as `$apply` is. Use REST.

### Documents

`Composition/[id]/$document` returns a Bundle of type `document`. The Composition is its first entry,
followed by every resource it references, and every resource those reference in turn, each once.
The Bundle has an `identifier` and a `timestamp`. Every entry has a `urn:uuid` `fullUrl`. Each
reference to a resource in the document points at that `fullUrl`, so the document stands on its own.
A resource the caller's scopes do not let them read is left out. A document of more than 1000
resources is refused with a `422`.

Resources are validated entry by entry. A Bundle's `entry.resource`, and any other element that
holds a whole resource, is checked as the resource it holds. The check uses the profiles the
element names and the ones the resource states in `meta.profile`. A narrative (`text.div`) is checked for
what FHIR allows in one: a single `div` in the XHTML namespace, only the basic formatting
elements, no script, and some text.

### Finding a patient: `Patient/$match`

`POST [base]/Patient/$match` takes the FHIR R4 `Parameters`: `resource` (a Patient, required),
`onlyCertainMatches` (boolean), and `count` (integer). It takes nothing else. A `resource` that has a
`managingOrganization` [limits it to that organization's Patients](#one-organizations-patients). It
answers a `searchset` Bundle, best match first. Each entry has `search.mode` `match`, a
`search.score` from 0 to 1, and the `match-grade` extension (`http://hl7.org/fhir/StructureDefinition/match-grade`) on `search`:

```bash
curl -s -X POST http://localhost:8080/Patient/\$match -H 'content-type: application/fhir+json' -d '{
  "resourceType": "Parameters",
  "parameter": [
    {"name": "resource", "resource": {
      "resourceType": "Patient",
      "name": [{"family": "Okafor", "given": ["Ada", "Chinwe"]}],
      "birthDate": "1985-03-02",
      "telecom": [{"system": "phone", "value": "0803 123 4567"}]
    }},
    {"name": "onlyCertainMatches", "valueBoolean": false}
  ]
}'
```

The algorithm is the server's own. FHIR leaves it to the server. A stored Patient gets the first grade whose
conditions it meets, and one that meets none is not returned.

| Grade | When | Score |
|-------|------|-------|
| `certain` | An identifier has the same `system` and the same `value`, compared exactly | 1 |
| `probable` | The name, the full birth date, and a phone number or email address in `telecom` are the same | 0.75 to 0.95 |
| `possible` | The name and the full birth date are the same | 0.40 to 0.70 |

`certainly-not` is a grade FHIR defines, and the server never returns it. A Patient that cannot be
the person is left out. A birth date that differs is not a match, however much else is the same.
The caller decides whether a `probable` match may be treated as the person. The server does not
know whether a phone number or an email address was ever checked.

Each entry also says what it was found by, in `match-evidence` extensions on `search`
(`https://refhir.dev/StructureDefinition/match-evidence`), one for each thing. Each has a `kind`,
and some a `value`:

| `kind` | Means | `value` |
|--------|-------|---------|
| `identifier` | An identifier of the request is on the Patient | `valueIdentifier`: the system and value as the request wrote them. One extension for each that matched |
| `replaced-record` | The Patient is not what the request matched but what replaced it. Comes first. The other evidence on the entry is what this Patient itself shares with the request. That can be less than the replaced one had | `valueReference`: the replaced Patient. One extension for each replaced Patient it was found through |
| `name` | A name of the request is a name of the Patient | |
| `name-reordered` | Said as well as `name` when the words are the same but not in the same places (a family name written as a given name) | |
| `birth-date` | The same full birth date | |
| `phone`, `email` | A phone number or an email address of the request is the Patient's | `valueContactPoint`: the number or address **as the request wrote it**, not the Patient's copy. One extension for each that matched |
| `gender`, `gender-differs` | Both have a gender, and it is the same, or is not | |

```json
"search": {
  "mode": "match",
  "score": 0.85,
  "extension": [
    {"url": "http://hl7.org/fhir/StructureDefinition/match-grade", "valueCode": "probable"},
    {"url": "https://refhir.dev/StructureDefinition/match-evidence",
     "extension": [{"url": "kind", "valueCode": "phone"},
                   {"url": "value", "valueContactPoint": {"system": "phone", "value": "0803 123 4567"}}]},
    {"url": "https://refhir.dev/StructureDefinition/match-evidence",
     "extension": [{"url": "kind", "valueCode": "name"}]}
  ]
}
```

This is what a caller needs to decide whether a `probable` match may be treated as the person. If
the caller sends a phone number it has verified, the `phone` evidence with that number shows that
the Patient has that number. An email address that matched but was not verified shows as `email`.
Only what matched is said. A phone number of the request that the Patient does not have is not
there.

How things are compared:

- **Names** are compared by their words. Case, accents (including the dots and tone marks of Yoruba
  and Igbo), apostrophes, hyphens, spacing, and the order of the words do not matter. So
  `Ọláwálé Adébáyò`, `ADEBAYO olawale`, and a family name written in the given name's place are one
  name. The letters of Hausa that have no accented form (`ɓ`, `ɗ`, `ƙ`) match the letters they are
  written as. A word missing or added is a different name, and a name of fewer than two words is
  not enough to go on. Any name of the request is compared with any name of the Patient, and a
  name given as `text` alone is read word by word. A name in another order scores a little lower.
- **Birth dates** must be full dates (`YYYY-MM-DD`) on both sides. A year, or a year and month,
  is never enough, and a `birthDate` that is not a date is a `400`.
- **Phone numbers** are compared by what they dial. `+234 803 123 4567`, `0803 123 4567`,
  `2348031234567`, and `00234 (0) 803-123-4567` are one number. A number written without a country
  code is taken to be Nigerian (`234`). Email addresses ignore case. Only the Patient's own
  `telecom` counts, never `Patient.contact`. A `telecom` with `use` `old` does not count, since
  numbers are given to someone else once they are given up. A `telecom` without a `system` is read
  as an email address if it has an `@`, and as a phone number otherwise.
- **Identifiers** count only with both a `system` and a `value`, and not when `use` is `temp`.
- **Gender** only moves the score within its grade: a gender that agrees is a little higher, and
  one that differs is lower. It never decides a grade. `unknown` is no gender: it neither agrees
  nor differs.

A Patient with `active` false is never returned. Neither is one that another Patient replaced: it
has a `link` of type `replaced-by`, with `active` false or not. A match on a replaced Patient is
still a match on the person. So the server follows the link to the Patient that replaced it, and
returns that one:

- Only a relative `Patient/id` in this store is followed, through up to five links, and never around
  a cycle. It ends at a Patient that is in use and has not been replaced itself. A link to a Patient
  that is gone, that was switched off, or that is on another server leads nowhere. Then nothing is
  returned for that match.
- The Patient it finds has the grade of the match on the replaced one, but at most `probable`. The
  server compared the replaced Patient with the request, not this one. The link was made by
  whoever merged them. So it is never `certain`, and `onlyCertainMatches` never returns it.
- The entry says so with `replaced-record` evidence: a `valueReference` to each replaced Patient it
  was found through. So a caller or the person looking can see where the match came from. The rest
  of its evidence is what the returned Patient shares with the request. It holds nothing that the
  replaced one had and the returned one does not. If the replaced Patient had the birth date or the
  phone number and this one does not, the entry does not say `birth-date` or `phone`.
- A Patient found both ways, itself and through a replaced one, is one entry: whichever scores
  higher, and itself when they score the same.

`onlyCertainMatches` is for linking without a person looking. When it is `true`, the server returns
a match only if exactly one Patient is a potential match (one with any grade) and that one is
`certain`. When more than one is, nothing is returned for it, even if one of them is certain. Two
records that carry the same identifier are for a person to settle. So are one that does and another
with the same name and birth date. `count` limits the entries and is applied after that, so it never
turns many potential matches into one.

#### One organization's Patients

One server can hold the Patients of many organizations, each with its `managingOrganization`.
Without a limit, `$match` compares the request with all of them. So a clinic that asks about a
person also gets the same person's records at the other organizations. Records that are not the
clinic's can use up `count`. And `onlyCertainMatches` returns nothing for a person who is at two
organizations that share an identifier (it is two certain matches). R4 gives `$match` no parameter
for the organization, so the Patient in `resource` says it. Give it the `managingOrganization`
that the organization's own record of the person has. Then only that organization's Patients are
compared.

```bash
curl -s -X POST http://localhost:8080/Patient/\$match -H 'content-type: application/fhir+json' -d '{
  "resourceType": "Parameters",
  "parameter": [
    {"name": "resource", "resource": {
      "resourceType": "Patient",
      "identifier": [{"system": "https://boolbyte.health/fhir/NamingSystem/boolbyte-id", "value": "BB-1"}],
      "managingOrganization": {"reference": "Organization/clinic-a"}
    }},
    {"name": "onlyCertainMatches", "valueBoolean": true}
  ]
}'
```

The `managingOrganization` has to be the reference `Organization/id`. A bare id, a URL, a
`#contained` reference, a reference to another type, or one with only an `identifier` or a
`display` is a `400`. The server does not answer for every organization, because a sender who
named one did not ask for that. To compare with every organization's Patients, leave the element
out. There is no `organization` parameter. `$match` does not take one, in the `Parameters` or as a
query parameter. Either is a `400`, like any other unknown parameter. A query parameter of another
name is ignored, as it is for the other operations.

The server does not look for the Organization. It compares the reference with the one the Patients
carry, so use that one. A reference that no Patient has, a mistyped one included, is answered as a
person who is not there is. The `managingOrganization` only chooses the Patients to compare with.
It is not compared with theirs: it is not in the `match-evidence`, and it changes no grade or score.

- Only the Patients whose `managingOrganization.reference` is that reference are candidates. The
  reference is compared as it is written, as a search does. So `Organization/clinic-a` is not
  `Organization/clinic` or a URL that ends in it. A Patient with no `managingOrganization` is in no
  organization's set.
- Everything above then applies to that set alone. This includes the grades and the Patients that
  are not in use. It includes `onlyCertainMatches`: a person with one certain match at the
  organization is returned although the other organization has a certain match too. It includes
  `count`, which is applied after the limit, so that another organization's records cannot take
  the places.
- A `replaced-by` link is followed only to a Patient of the same organization. A Patient of another
  organization is never returned, and is not a way to reach one. A link that leaves the
  organization, even one that comes back to it, leads nowhere.
- When no Patient is in the set, the answer is an empty `searchset` (`total` 0), not an error. The
  same is true for an organization that no Patient has.
- Only the organization's Patients count toward the 20,000 below.
- Without a `managingOrganization` on the Patient sent, nothing is different: every organization's
  Patients are compared.

The limit is a filter on what is compared, not an access check. A token that may search Patients
may leave it out, or name any organization.

A Patient with nothing to look up matches nothing, and the Bundle is empty. That is a Patient with
no identifier with a system and a value, and no name with a full birth date. More than 20,000
Patients sharing an identifier or the birth date is a `422` (`too-costly`) rather than an answer
that left some out. A resource with more than 50 identifiers, names, or telecoms is a `400`.

Only the store the request is made to is searched. The caller needs a scope that may search
Patients (`user/Patient.read` or `user/Patient.rs`). A token limited to one patient is refused,
because the operation reads every Patient there is. The audit trail records it as an operation on
`Patient`, without the Patient in the request.

Over `/sync`, it is a `Mutation` named `Patient/$match`, with the same `Parameters` as its `args`.
The same three parameters as the members of a plain object work too. The `searchset` Bundle comes
back as `result`:

```json
{"type": "Mutation", "requestId": 7, "udfPath": "Patient/$match", "args": {"resourceType": "Parameters", "parameter": [
  {"name": "resource", "resource": {"resourceType": "Patient", "identifier": [{"system": "https://id.example.org/profile", "value": "PRF-1001"}]}}
]}}
```

A server without SMART answers it as REST does, with no scopes to check. **With SMART on, `/sync` does
not offer it:** the scope table that every `/sync` operation is checked against has no entry for
`$match`. So the `Mutation` answers `forbidden` (`unsupported operation $match`) whatever the token
holds, a token that may search Patients included. Send it over REST, where it needs the scope above.
See [the protocol](sync-protocol.md#mutation).

Beyond REST:

- **GraphQL** at `POST /graphql`. `{ PatientList(name: "Ann") { id } }` searches,
  `{ Patient(id: "a") { id } }` reads, and `mutation M($p: Patient!) { PatientCreate(resource: $p) { id } }`
  writes, as `PatientUpdate`, `PatientPatch` and `PatientDelete` do. `variables` are read, with their
  defaults. One that is `null` or left out leaves its argument out, so a search runs without it:
  declare it `String!` where it must have a value. A request may ask for several fields, each
  answered under its name or alias. Mutations run in order, and one that fails undoes none of the
  others: it is `null`, with an entry in `errors` whose `path` names it. `operationName` picks one of
  several operations. A token needs [the scopes that the fields need](smart.md#graphql). In a tenant
  over its
  [`storage_bytes` limit](clustering.md#connections-and-limits-per-tenant), a mutation other than a
  delete is a `507`.
- **Subscriptions.** `Subscription` resources with a `rest-hook` or `websocket` channel are
  delivered by the primary. The WebSocket channel is `GET /[type]/[id]/$websocket`. See
  [Subscriptions](#subscriptions) for what is and is not notified.
- **Live queries** over [`/sync`](sync-protocol.md).
- **Governance endpoints** `/_usage`, `/_requests`, `/_audit`, and `/_audit/verify`. See
  [governance](governance.md).
- **Health probes** `/livez`, `/readyz`, and `/healthz`. See [Operations](operations.md#health-probes).

### Finding a carer or parent: `RelatedPerson/$match`

Before a parent or carer is registered for a patient, `POST [base]/RelatedPerson/$match` says
whether they already are. FHIR R4 defines `$match` on `Patient` only, so this is the same operation
for the other type. It has the parameters of [`Patient/$match`](#finding-a-patient-patientmatch):
`resource`, `onlyCertainMatches`, and `count`. It has the same answer: a `searchset` Bundle, best
first, with `search.score`, the `match-grade` extension, and `match-evidence`. It has its own entry
in the CapabilityStatement, `https://refhir.dev/OperationDefinition/RelatedPerson-match`. `Patient/$match` is unchanged: it
still takes a Patient, and a RelatedPerson sent to it is a `400`. `resource` is a RelatedPerson, and
what is returned is RelatedPersons.

```bash
curl -s -X POST http://localhost:8080/RelatedPerson/\$match -H 'content-type: application/fhir+json' -d '{
  "resourceType": "Parameters",
  "parameter": [
    {"name": "resource", "resource": {
      "resourceType": "RelatedPerson",
      "patient": {"reference": "Patient/kid-1"},
      "name": [{"family": "Eke", "given": ["Ngozi"]}],
      "telecom": [{"system": "phone", "value": "08031234567"}]
    }},
    {"name": "count", "valueInteger": 5}
  ]
}'
```

A RelatedPerson has no `managingOrganization`: it belongs to the organization of the Patient it is
for. So `resource.patient` (`Patient/id`, a Patient of this server) is required. Only the
RelatedPersons of Patients that have the same `managingOrganization` as that Patient are compared.
What a RelatedPerson of another organization has in common with the request is never returned, and
never counts. It does not count toward `count` or toward `onlyCertainMatches`. One certain match at
the organization is returned although another organization has one too. A Patient with no
`managingOrganization` limits nothing, as for `Patient/$match`. A `patient` that is missing, is not
`Patient/id`, or names a Patient that is not there is a `400`. Without a valid Patient, there would be no
organization to limit the answer to. A Patient whose `managingOrganization` is not
`Organization/id` is a `400` too. The Patient is only where the organization comes from. RelatedPersons of other
Patients of the organization are compared too. One person can be the carer of two children (a
mother registered for each), and she is a match.

A carer is identified by who they are, and a birth date is often not recorded, so it is not needed:

| Grade | When | Score |
|-------|------|-------|
| `certain` | An identifier has the same `system` and the same `value`, compared exactly | 1 |
| `probable` | The name and a phone number or email address in `telecom` are the same | 0.75 to 0.95 |
| `possible` | The name is the same | 0.40 to 0.70 |

A birth date that both have and that is the same raises the score within the grade (`birth-date`
in the evidence). A full birth date that both have and that differs is not a match, whatever the
name and number. A year is not compared. A phone number or email address alone is not a match: it
is shared by a family. Names, phone numbers, and email addresses are compared as `Patient/$match`
compares them. So `0803 123 4567` is `+234 803 123 4567`, and `Okafor Ada` is `ada OKAFOR`.

A RelatedPerson with `active` false is never returned. Nothing replaces a RelatedPerson, so there
are no `replaced-record` entries. The audit trail records it as an operation on `RelatedPerson`.

How candidates are found: by identifier, by name, by the email address as the request wrote it, and
by the phone number in the forms a number is usually stored in (`2348031234567`, `08031234567`,
`8031234567`, `23408031234567`), whatever spaces and punctuation it is stored with. A name is looked
for as written and word by word, by prefix, and the search does not fold accents (the comparison
does): a RelatedPerson whose name differs from the request only in accents is found by its number.
A word of fewer than 3 characters (an initial) is compared but not searched
for, because it would read every name that begins with it. An email address is searched for as
written and in lower case. The search is case-sensitive, so an address stored in another case is
found through the name. A request with more than 50 name strings and words is a `400`. More than
20,000 RelatedPersons of the organization sharing a name, a number, or an identifier with the
request is a `422` (`too-costly`). So is more than 100,000 RelatedPersons of every organization.

The caller needs a scope that may search RelatedPersons (`user/RelatedPerson.rs`). It also needs
one that may search Patients (`user/Patient.rs`), because the server reads the Patient named in
`resource.patient` to find its organization. A token limited to one patient is refused. Over `/sync`, it is a `Mutation` named `RelatedPerson/$match` under the same
rules as `Patient/$match`.

## Subscriptions

`Subscription` is the R4 resource: a `criteria` string such as `Patient?active=true`, and a
`channel` of type `rest-hook` or `websocket` (`email` and `sms` are not delivered). Only the
primary delivers, so a replica neither sends notifications nor serves `$websocket`
([clustering](clustering.md)).

**What is notified.** A *create or update* of a resource of the criteria's type that matches its
query. The query is judged as of the commit that wrote the resource. It is judged on the version
that commit wrote. For a chained parameter or `_has`, it is judged on the other resources as they
were then. The notification carries that version. So a delivery that runs late still tells of every
version that matched, in the order they were written. It never sends a version that did not match.
`meta.versionId` says which version it is. Read the resource for its current state. As R4 defines
it:

- A **delete** sends nothing.
- A resource that **stops matching** (`Patient?active=true` after `active` becomes `false`) sends
  nothing. So a receiver cannot learn from a Subscription that a resource left. A
  [`/sync` live query](sync-protocol.md) reports a result gaining and losing members, and is the
  tool for that.
- A Subscription whose `status` is `off` is skipped. Any other status delivers, `requested` and
  `error` included. The server does not move `requested` to `active` when it accepts one.
- A transaction Bundle notifies once for each matching resource it wrote.
- `_sort`, `_count`, `_include`, and the other parameters that shape a result do not change what is
  notified.
- A change to the Subscription's `criteria` applies to what is written after it. A notification that
  has not gone out yet does not go out if the Subscription has been deleted or set to `off`. It also
  does not go out after a change to `channel.type`, `channel.endpoint`, or `criteria`. A change to
  `channel.header` applies to it.

**How criteria are read.** As the same `GET`: R4 gives criteria "the same interpretation as if they
were appended to the base URL". A `%` escape is decoded, `&` ends a parameter unless it is written
`%26`, and a `+` is a space. Write a plus as `%2B` (`Observation?date=ge2026-01-01T00:00:00%2B01:00`)
and a percent sign as `%25`. A `/` before the type is allowed, and so is text outside ASCII that is
not escaped.

**Criteria the server cannot search by** match nothing, so it says so:

- A write of a Subscription with such criteria is refused with `400`, and the message is the one the
  `GET` is refused with: an unknown type or parameter, a value that its parameter cannot read, a
  `_filter` over its [limits](#limits-on-expressions). Nothing is written. A Subscription whose
  `status` is `off` is told of nothing, so it is taken as it is, and checked when it is turned on.
- One that is stored already gets `status` `error`, with the reason in `error`. The server looks for
  these when it starts, since a new release can refuse what the one before it took. It also does so
  when a resource of the type is written that such a Subscription could not be told of, since a
  package can change or remove a parameter.
- To mend it, write criteria that the server can search by, and set `status` to `active`. If the
  server can search by them again as they are, the next notification that gets through does that.
  What was written in between is not notified: search for it with `_lastUpdated`.

**Who may write one.** A Subscription is sent everything its criteria match. So with SMART, the
token that writes one, or opens its `$websocket`, must be allowed to search all of that without a
query limit. That is the criteria's type, the type of each `_has`, and every type that a chained
parameter can refer to. A type that does not have the parameter now also counts, because a package
installed later can add it. A token limited to one patient may do neither.

**`rest-hook`.** Each notification is a `POST` to `channel.endpoint`. The body follows
`channel.payload`, as R4 describes:

- With `payload` set (for example `application/fhir+json`), the body is the full resource as JSON,
  with `Content-Type: application/fhir+json`. A `channel.header` entry can set another
  `Content-Type`, in any case. The server sends JSON for every `payload` value.
- Without `payload`, the body is empty and the request has no `Content-Type`. Read the resource to
  get its content.

Each request has the header `X-Refhir-Event-Id`. Its value is
`{commit}/{type}/{id}/_history/{version}`: the commit timestamp and the resource version. The value
is the same each time the server sends that notification, so a receiver can use it to remove
duplicates. Any `2xx` is delivery. The server does not follow redirects, so a `3xx` is a failed
delivery. A `rest-hook` channel with no endpoint fails the same way.

The endpoint must be a public address. The server checks the addresses that its name resolves to
as it connects. A loopback, private, link-local, or other internal address (a cloud metadata
service, an admin port, the database) fails the delivery with `the endpoint is not a public
address`. So whoever may write a Subscription cannot make the server call what only it can reach.
This failure has no retry, and the Subscription goes to `error` at once. A failed delivery records
only `the endpoint could not be reached`, `the endpoint is not a public address`, or the HTTP
status. It never records what the connection said.

**A receiver on your own network.** To send notifications to one, list its origin:

```toml
[features]
subscription_allowed_endpoints = ["http://ops.internal:3301"]
```

Each entry is an origin: a scheme, a host, and a port. A notification goes to a listed origin,
whatever address its host has. Every other endpoint must still be public.

The server parses the endpoint as it dials it. All three parts must then be the same as the
entry's. So each of these is another origin: another port, `https` for `http`, another name for the
same machine, or a dot after the name. In `http://ops.internal:3301@10.0.0.5/`, the host is
`10.0.0.5`. A port that is left out is the scheme's own (80 or 443). An entry with a path, a user
name, or a wildcard stops the server from starting.

The list says where notifications may go, not whose Subscriptions may send them. On a server with
many tenants, the list applies to every tenant. So make each receiver in the list check a
credential that the Subscription sends in `channel.header`.

Use the list rather than `[features] subscription_private_endpoints = true`. That setting allows
every address, for whoever may write a Subscription. Use it only on a network where the server can
reach nothing that such a person may not reach.

Notifications for different Subscriptions go out side by side, so a receiver that is slow or does
not answer holds up only its own. A tenant's server sends to at most 16 Subscriptions at once. At
most 8 of those are ones whose last notification failed, so endpoints that are down do not keep
the others waiting. A receiver that is behind loses nothing for it. The server holds about 1,024
notifications for each Subscription in memory. Past that, it matches the rest again from its log
when it gets to them.

**Delivery guarantees.** Delivery follows the change log from a checkpoint that the server stores
in the database (the `feed_checkpoints` table). The log has no gaps below the published watermark,
so the log itself is the outbox. No broker or other service is necessary.

- **At least once.** The server sends each `rest-hook` notification until the receiver accepts it
  or the attempts run out. A notification can come more than once, but only after a failure: a
  restart, a failover, a timeout, or a receiver that answered after the server stopped waiting.
  Use `X-Refhir-Event-Id` to remove duplicates.
- **Order.** The notifications of one Subscription go out in commit order. A notification that
  fails stays first, and the notifications after it wait until it is delivered or given up on.
  The order of notifications across Subscriptions is not defined.
- **A restart.** About once each second, the server stores where delivery got to. It stores the
  last commit it matched. For each Subscription with notifications still to send, it stores the
  commit before the oldest of them. After a restart, the server reads these values and matches those commits again.
  It sends again what it delivered after the last stored value. The count of attempts starts
  again.
- **A failover.** Delivery runs in the process that holds the tenant's writer lease. A standby
  that takes the lease reads the same checkpoint and continues from it. A process that lost the
  lease cannot write the checkpoint.
- **`websocket`.** A socket belongs to one process and closes when that process stops. The server
  does not keep notifications for a closed socket. After a restart or a failover, open the socket
  again. It gets the notifications of the commits that the new primary matches after the socket
  opens, which can include commits from shortly before the restart. To find what changed while the
  socket was closed, search with `_lastUpdated`.
- **Stored state.** The checkpoint is a few small rows. A Subscription that is deleted, or set to
  `off`, loses its row at the next write.

`/healthz?verbose=1` shows how delivery is doing, in `subscriptions`:

| Field | Meaning |
|---|---|
| `matched_ts` | The last commit that delivery matched. |
| `checkpoint_ts` | The last commit that the stored checkpoint names. |
| `lag_ts` | The number of commit timestamps between the published watermark and the oldest notification that is not delivered. |
| `pending` | The number of Subscriptions with notifications still to send. |
| `oldest_pending_ms` | How long the oldest notification that is not delivered has waited. |
| `failing_count` | The number of Subscriptions whose last notification failed. |
| `failing` | Up to 20 of them: `id`, the `attempts` made at the notification that waits, and `pending_ms`. |

Set an alert on `lag_ts` or `oldest_pending_ms`.

A Subscription whose `criteria` are `Subscription` is told about every one that is written. When
the resource is itself a Subscription, its `channel.header` entries are left out of the body,
because they are credentials for its own receiver. Do not put a secret in the URL, because the
`endpoint` is not left out.

`channel.header` is honored. Each entry is `Name: value` (for example
`Authorization: Bearer 7f3c…`) and is added to the request. A name can be given once. Some entries
make the notification fail at once, with no request and no retry. These are an entry that is not
a valid header, that repeats a name, or that sets `Host`, `Content-Length`,
`Transfer-Encoding`, `Connection`, `Keep-Alive`, `Upgrade`, `TE`, `Trailer`, `Expect`, `Cookie`,
`X-Refhir-Event-Id`, or a `Proxy-` header. The
Subscription then goes to `error`, as described below. Use a credential that is good only for that
receiver. Header values are stored in the Subscription like any other element, so anyone who can
read the Subscription (or its history) can read them. Grant the right to write a Subscription as
carefully as you would `$install`. Whoever may write a Subscription also chooses the URL the server
posts to and the headers it sends. The endpoint can be any public address, or any origin in
`subscription_allowed_endpoints`. With `subscription_private_endpoints`, it can be any address at
all.

`end` is **ignored**: a Subscription does not expire.

**Failures, retries, and `status`.** Each Subscription has its own retry state. The server tries a
failed notification three times, a moment apart. Then it waits before each next attempt. The first
wait is 1.5 seconds, and each wait after it is two times longer, up to 60 seconds. By default, the
server makes 8 attempts in all, which takes about 47 seconds. To change the attempts and the waits,
use `[subscriptions]` in the [configuration](configuration.md). The notifications that come after
the failed one wait for it, so the order stays the same.

Before each retry, the server reads the Subscription again. If the Subscription is deleted, is
`off`, or has another endpoint, the server drops the notification. A changed header is the one that
the server sends.

A change to `channel.type`, `channel.endpoint`, or `criteria` also drops every notification that
waits for the Subscription. The server sends only the notifications that it matches after the
change. With `--sdc-archiver`, no notification carries a `QuestionnaireResponse`.

After the last attempt, the server drops the notification and goes to the next one. It updates the
Subscription as R4 describes:

- `status` becomes `error`, and `error` holds the time and what went wrong, in at most 500
  characters. After the last failed attempt, it holds the attempts and the last failure. For a
  header that cannot be sent, a missing endpoint, or an address that is not public, it says which
  one.
- This is written when the status changes, not for each failed notification. An endpoint that
  stays down leaves `error` as it was first written, and costs one new version.
- Delivery goes on while the status is `error`. The next notification, or retry, that gets through
  sets `status` back to `active` and removes `error`. To stop delivery, set `status` to `off`. The
  server never changes an `off` Subscription.
- The change is an ordinary update: a new version in `_history`, and a wake-up for `/sync`
  queries over `Subscription`. The server makes it with no request behind it, so it is not an
  `AuditEvent` (see [governance](governance.md#rate-limits-quotas-metering-and-audit)). It is
  decided on what is stored when the notification ends, not on what was stored when the
  notification was made. It is made only if `status` and `channel.endpoint` are still what it was
  decided on. So an edit by a client in the meantime is not overwritten.
- A Subscription whose criteria match `Subscription` is notified of this write like any other
  change. That cannot start a chain, because a write follows only a delivery result that
  disagrees with the stored `status`.

Notifications that wait to be sent, or to be tried again, are held **in memory** on the primary, so
a restart drops them. The stored `status` and `error` are in the database and survive it. (Only
[`$export`](operations.md#export-jobs) jobs are durable.)

**`websocket`.** `GET /{type}/{id}/$websocket` upgrades to a WebSocket, where `{id}` is the id of
a Subscription with a `websocket` channel. For each matching create or update, the server sends the
resource as a raw JSON text frame. There is no handshake (R4's `bind` and `bound` messages are not
implemented). Frames from the client are ignored. The route is a `404` unless `{type}` is
`Subscription` and `{id}` names one. With SMART it is a `403` unless the token may search all that
the criteria reach, as for a token that writes a Subscription. One Subscription can have several
sockets. A notification made while no socket is connected is lost. When the server makes more
notifications, it disconnects a client that is more than 1024 notifications behind. Delivery does not
wait for a slow client. There is no delivery to fail, so `status` becomes `error` for this channel
only when the server cannot search by the `criteria`.

R5 topic-based Subscriptions (`SubscriptionTopic`) are not supported.

## Change feed

`GET /$changes` returns every committed change after a checkpoint, in commit order, as NDJSON. A
data platform, a warehouse, or another service can follow every write with it, with no broker. The
consumer keeps its own checkpoint, and the server keeps no state for it.

To turn the feed on, set `feed_endpoint = true` under `[events]` in the
[configuration](configuration.md). When the feed is off, the server answers `404`.

### Read the feed

1. Send `GET /$changes?since=0`.
2. Process each line of the response.
3. Store the value of the `X-Refhir-Checkpoint` response header.
4. Send `GET /$changes?since={checkpoint}` to get the changes after it.

The `Link` header with `rel="next"` holds the next request. A response with no lines is not the end
of the feed. It means that no change of the types you asked for came after the checkpoint.

| Parameter | Meaning |
|-----------|---------|
| `since` | The checkpoint: a value of `X-Refhir-Checkpoint`. The default is `0`, the start of the log. |
| `_count` | The most resources in one response, from 1 to 10000. The default is 1000. A response never splits a commit, so a large transaction can go over this number. |
| `_type` | A comma-separated list of resource types. The feed returns only these types. |
| `_wait` | A number of seconds from 0 to 60. If no change comes after `since`, the server waits this long for a commit before it answers. The default is 0. |

Each line is one changed resource:

```json
{"key":"Observation/o1","resourceType":"Observation","id":"o1","version":"42","ts":42,"deleted":false,"commitSize":2,"position":0,"resource":{"resourceType":"Observation","id":"o1","meta":{"versionId":"42","lastUpdated":"2026-12-25T10:00:00.000Z"},"status":"final"}}
{"key":"Patient/p2","resourceType":"Patient","id":"p2","version":"42","ts":42,"deleted":false,"commitSize":2,"position":1,"resource":{"resourceType":"Patient","id":"p2","meta":{"versionId":"42","lastUpdated":"2026-12-25T10:00:00.000Z"}}}
{"key":"Patient/p1","resourceType":"Patient","id":"p1","version":"43","ts":43,"deleted":true,"commitSize":1,"position":0,"resource":null}
```

| Field | Meaning |
|-------|---------|
| `key` | `{type}/{id}`. The changes to one resource are in the order they were written. |
| `version` | The `meta.versionId` that the change wrote. |
| `ts` | The commit timestamp. The resources of one transaction have the same `ts`. |
| `deleted` | `true` for a delete. The `resource` of a delete is `null`. |
| `commitSize` | The number of resources of this commit in the response. |
| `position` | The place of this resource in its commit, from 0. |
| `resource` | The resource as stored. |

### What the feed promises

- **No gaps.** The feed reads the log only up to the newest commit that is published. Every commit
  at or below the checkpoint is in a response that you got, or it wrote nothing that you asked
  for.
- **At least once.** If you lose a response, ask again with the same checkpoint. To remove
  duplicates, use the key and the version, or use `ts` as an idempotency key.
- **Whole transactions.** A response never splits a commit. Use `ts`, `commitSize`, and
  `position` to group the resources of one transaction.
- **History.** The log keeps every version, so a new consumer can start at `since=0`.

A replica serves the feed up to its own snapshot. To move the load of the consumers off the
primary, send them to a replica.

### Who may read the feed

When SMART is on, the feed needs a token with a system read scope for each type that it returns,
such as `system/Observation.read` or `system/*.rs`.

- Without `_type`, the feed returns only the types that the token can read.
- With `_type`, the server refuses the request with `403` if the token cannot read one of the
  types.
- A scope that is limited by a search, such as `system/Observation.rs?category=laboratory`, does
  not let the feed return that type.
- A `user/` or `patient/` scope does not let a token read the feed.
- A `Binary` with a `securityContext` is returned only if the token can read the resource that it
  names.

The feed returns the resources of one tenant only: the tenant of the server that answers.

If `view = "deidentified"` is set under `[events]`, the feed applies the
[de-identified view](#de-identified-view) to each resource. A token with the `deidentified` scope
gets the view in all cases. The view keeps the key, the id, and the version. Its pseudonyms stay
the same from one response to the next, so a consumer can match records across responses.

The [audit trail](governance.md) records each read of the feed as `changes-read`, with the
checkpoint, the number of resources, and the types. It records a read even when `[audit] reads` is
off.

## Reference checking

`--references` (or `reference_policy` under `[conformance]`) chooses how a reference is checked when a resource
is written:

| Policy | Rule |
|--------|------|
| `strict` (default) | The reference must be a relative `Type/id`, and its target must exist in the snapshot the write sees. Inside a transaction Bundle, an entry may refer to another entry by `fullUrl`, also when that entry refers back to it. A `#id` reference to a resource in `contained` is allowed (see below) |
| `fhir` | Absolute URLs and targets that are not on this server are allowed. A type outside the element's `targetProfile` is still rejected |

Every element that can hold a reference is checked, including the ones that may hold something else instead. `ChargeItem.productReference`, `Invoice.lineItem.chargeItemReference`, and `MedicationRequest.medicationReference` are refused when what they name does not exist. An element that holds a `CodeableConcept` (`productCodeableConcept`) or nothing is not asked for a reference. This covers every such element of every resource, not only the billing ones. `Task.input.valueReference`, `Communication.payload.contentReference`, `QuestionnaireResponse.item.answer.valueReference`, and `Parameters.parameter.valueReference` must name something on this server too (or, under `fhir`, anything).

Under either policy, a reference may name a resource held in the same resource's `contained` as `#id`. For example, a `MedicationRequest` can hold its `Medication` and refer to it with `"medicationReference": {"reference": "#med1"}`. An `ActivityDefinition` can keep its `SpecimenDefinition` inside it. The contained resource has to be there with that id, of a type the element may point at. Every contained resource has to be referred to from the resource that holds it, or refer to that resource with a bare `#`. Anything else is a `400`. Each contained resource names its `resourceType`, and no two have the same id. Its own references are checked as if it were written by itself. So under `strict`, it names resources on this server, another contained resource (`#id`), or the one that holds it (`#`). A contained resource cannot have `contained`, a `meta.versionId`, a `meta.lastUpdated`, or `meta.security` of its own. It is kept exactly as it was sent, and is read and searched with the resource that holds it. It is not a resource on the server of its own. A search by reference does not find the resource that holds it (`subject=Patient/p` does not match `"subject": {"reference": "#p"}`). `_include` adds nothing for it.

## De-identified view

Add `_deidentify=true` to a read, a search, or another operation, and the answer leaves out who the
record is about. It keeps what happened to them: codes, values, units, statuses, the year a date of
birth falls in, and the references that tie a record together.

```http
GET /Patient/p1?_deidentify=true
GET /Observation?code=http://loinc.org|8480-6&_deidentify=true
GET /Patient/p1/$everything?_deidentify=true
```

You ask for the view with a request parameter, not a header or a different address. So it travels
with the request everywhere a FHIR request goes: in a page link, in a batch entry's `url`, in a
`/sync` live query's arguments, and in an MCP connection. The `next` link of a de-identified search
keeps `_deidentify`. The same flag works on all of them, and a request without it is answered as
before. A token can also be held to the view. See
[A token limited to the view](#a-token-limited-to-the-view).

### What the view does

Each element is handled by the policy for its resource type and element, then by the policy for
its data type, and otherwise kept. The built-in policy:

| Where | What is done |
|-------|--------------|
| `HumanName`, `ContactPoint` (names, phone numbers, email addresses) | removed |
| `Address` | generalized: only `use`, `type`, `state`, and `country` are kept |
| `Identifier` | masked: `system`, `use`, and `type` are kept, and `value` becomes a pseudonym |
| `Attachment` | generalized: the content and its address are removed. `contentType`, `language`, `size`, and `creation` are kept |
| `Narrative`, `Annotation`, `Signature` (the `text` of a resource, notes, signatures) | removed |
| `Patient.birthDate`, `RelatedPerson.birthDate`, `Practitioner.birthDate`, `Patient.deceased[x]` | generalized to the year. A birth date more than 90 years ago is removed |
| `Patient.photo`, `Patient.contact`, `RelatedPerson.photo`, `Practitioner.photo` | removed |
| `Binary.data` | removed |
| Free text (`string` and `markdown` elements the policy does not name) and bytes (`base64Binary`) | removed, except `Coding.display`, `Quantity.unit`, `Reference.reference`, and `linkId` |
| `MedicationRequest.dosageInstruction.text`, `QuestionnaireResponse.item.text` | kept |
| `QuestionnaireResponse.item.answer.value[x]` | dates to the year, and free-text answers removed |
| Extensions | removed, unless the configuration keeps them by url |
| `modifierExtension` | the url is kept, unless the configuration keeps the whole extension by url. Its value and nested extensions are judged as any element |
| Element ids | masked |
| `meta.source` | removed |
| A Bundle's `identifier` and `signature` | masked and removed, as for any `Identifier` and `Signature` |
| A Bundle entry's `request.url` | the query after `?` is removed |
| A Bundle entry's `request.ifNoneExist` | removed |
| A `Parameters` value of a complex type (`valueIdentifier`, `valueHumanName`, `valueMeta`) | judged as any element of that type |
| Other dates, times, codes, URIs, numbers, and flags | kept |

A primitive value of `Parameters` (`valueString`, `valueBoolean`) is kept. It is an answer of the
operation, such as the display of a code.

Resource ids and references are kept, so a de-identified `Observation` still points at its
`Patient/p1`, and the two can be read and searched together. Definitions that describe no one
(`Questionnaire`, `ValueSet`, `CodeSystem`, `StructureDefinition`, `Medication`, `OperationOutcome`,
and the like) are returned as they are stored.

Free text is the hard part of de-identification. A note, a `CodeableConcept.text`, or a free-text
answer can say anything. The view leaves it out rather than try to find names in it. That is why
`code.text` is gone while `code.coding` stays. It is also why a type whose free text you know to be
safe has to be kept by configuration.

A pseudonym is `pseudonym-` followed by 24 hex digits. It is made with a keyed hash (HMAC-SHA256)
under a key that the server makes for each request and never sends. Within one answer, the same
value always has the same pseudonym, so two resources with the same MRN can be matched up. In the
next request it has another, so pseudonyms cannot be collected across requests. They also cannot be
reversed by hashing a list of likely values. A `/sync` live query keeps one key for as long as it is
subscribed, so a value has the same pseudonym in every push.

A de-identified resource says what was done to it, in `meta`:

- `meta.security` has `REDACTED` (something was removed or generalized) and `PSEUDED` (something
  was replaced by a pseudonym) from `http://terminology.hl7.org/CodeSystem/v3-ObservationValue`,
  as they apply.
- `meta.tag` has `SUBSETTED`: this is not the whole resource.

### What the view is not

The view hides who a record is about from whoever reads it. It does not make the data anonymous.
It is not de-identification under HIPAA's Safe Harbor method, and it is not anonymization under GDPR:

- **Dates of care are kept exactly** (an observation's time, an encounter's period). Safe Harbor
  removes every date about a person except its year. With a birth year, a state, and exact dates, a
  rare condition can be enough to tell who someone is.
- **Resource ids and references are kept**, so anyone reading the view can follow one patient's
  records from request to request, whatever their pseudonyms. Ids can carry meaning: a medical
  record number used as a `Patient` id, or ids loaded from another system with update-as-create.
  Such ids say who the patient is.
- **Tags and security labels are kept.** A tag whose code names a person is not removed.

Treat what the view returns as you would a limited data set. Share it under an agreement that says
what may be done with it, and with whom. Where the data has to be anonymous, export it and
de-identify it with a method made for that.

The view also changes what is there in ways a reader should know about:

- **Missing is not absent.** An `Observation` whose value was text (`valueString`), or a
  `Condition` coded only in `code.text`, comes back without it. Do not read the gap as "no value"
  or "no diagnosis".
- **Extensions are removed** unless kept by url, including US Core race, ethnicity, and birth sex.
- **Pseudonyms hold within one answer only.** Each page of a search is its own request, so the
  same identifier has another pseudonym on the next page. Match records across pages by their
  ids.

### What the view refuses

Some requests would find or return what the view hides. They are refused with `403` and an
`OperationOutcome` that says why:

- **A search by a hidden element**: `Patient?name=`, `Patient?birthdate=`, `Patient?identifier=`,
  `Patient?address-postalcode=`, a chain through one (`Observation?subject.name=`,
  `Observation?subject:Patient.family=`), `_has` or `_filter` that reaches one, `_sort` on one,
  `:text`, `_text`, `_content`, `_query`, and `_source`. A search by what the view keeps (`gender`, `code`,
  `date`, `value-quantity`, `subject=Patient/p1`, `_id`, `_lastUpdated`) is answered.
- **Operations that would match or export people**: `Patient/$match`, `RelatedPerson/$match`,
  `$export`, and any other operation not listed below.
- **A transaction.** A batch is answered entry by entry, each in the view.
- **A change that would overwrite what the view hides**: an update or patch of a resource whose
  stored form has elements the view removed or changed. The client has not seen them, so it cannot
  send them back. Creating a resource, or changing one that has nothing hidden, is allowed.
- **A Subscription**, which would send resources as they are stored.

The view answers reads, `vread`, history, searches, `$everything`, `$summary`, `$document`,
`$meta`, terminology operations, `$validate` of a resource sent with it, create, update, patch, and
delete.

### A token limited to the view

Give a SMART client the `deidentified` scope, and every request its tokens make is answered in the
view, whether it says `_deidentify` or not. `_deidentify=false` does not turn it off. Register the
client with `deidentified` in its allowed scopes. The scope is then added to every token the client
is given, so the client cannot leave it out. Such a token is also refused, with `403`:

- `$export` and its files, which would hand over whole records.
- `/_audit`, `/_usage`, and `/_requests`, which say who did what.
- Issuing a SMART Health Card, which signs the whole record.

The [change feed](#change-feed) answers such a token in the view.

Over `/sync` and MCP, the same token gets the same view, on every query, push, and tool call.

### Changing the policy

You can change the policy in the configuration file, under `[deidentify]`. Each entry replaces the
built-in one of the same name:

```toml
[deidentify]
keep_extensions = ["http://hl7.org/fhir/StructureDefinition/patient-genderIdentity"]

[deidentify.data_types]
Address = "remove"

[deidentify.types.Patient.elements]
birthDate = "remove"

[deidentify.types.Observation]
free_text = "keep"
```

An action is `remove`, `mask`, `generalise`, or `keep`. `mask` gives a pseudonym. A date has no
pseudonym, so `mask` removes it. `generalise` takes a date to its year, an address to its state and
country, and an attachment to what it is. An
element is named by its path below the type (`item.answer.value`), without the `[x]` of a choice.
A repeated element is named by the path it repeats. `free_text` and `extensions` are `remove` or
`keep`. `keep_types` replaces the list of types returned as stored. `keep_extensions` lists the
extension urls kept everywhere. A setting the server does not know stops it from starting.

## Stale-safe writes

A client that reads, decides, and then writes can be wrong by the time it writes. Someone else may
have changed what it read in between. A write can say what it rested on, and is refused if any of
it has changed.

Every MCP read returns a basis: the `Type/id@versionId` of each resource it returned. A write
over MCP, or a `/sync` mutation, gives the basis it decided on as `_basis`. This is an array of
tokens, or one comma-separated string. A token written as `Type/id/_history/versionId` is read the
same way:

```json
{"type": "Mutation", "requestId": 7, "udfPath": "Observation/create",
 "args": {"resource": {"resourceType": "Observation", "...": "..."},
          "_basis": ["Patient/p1@4", "Condition/c9@2"]}}
```

The versions are checked inside the write's own database transaction, so nothing can change them
between the check and the commit. A change that commits first makes the write fail its check when
it runs again. A write whose basis has changed is refused with `409 Conflict`. The
`OperationOutcome` names each resource and the version it is at now, or says that it was deleted.
The client should read again and decide on what is there now.

## Resource ids

The server assigns the id of every resource it creates. `POST [type]` ignores an `id`, a `meta.versionId`, or a `meta.lastUpdated` in the body (FHIR R4 create). It answers `201` with the new id in `Location`. GraphQL and `/sync` `create` do the same.

- **`PUT [type]/[id]`** updates a resource that exists. For an id that does not, it answers `405` with an `OperationOutcome`, because update-as-create is off. `GET /metadata` says so (`updateCreate: false` on every resource). It also reports the conditional interactions that are implemented (`conditionalCreate`, `conditionalUpdate`, `conditionalDelete: single`).
- **Transactions** give entries that create resources their ids up front. Entries that refer to one another name each other by `fullUrl`, as FHIR defines. Give the creating entry `"fullUrl": "urn:uuid:..."`, and use that string in the references. A `Patient/p1` written in the bundle by hand does not name the resource the server creates.
- **Conditional references.** In a transaction, a reference can be a search instead of an address: `"subject": {"reference": "Patient?identifier=http://hospital.example|123"}`. The server runs the search and stores the reference to the resource it finds. The search sees what the transaction leaves: it finds a resource that another entry creates or updates, and does not find one that an entry deletes. It must find exactly one resource. If not, the server stores nothing and answers `412`. With SMART, the token needs a scope that can search all resources of that type. A token limited to one patient cannot send one.
- **Update-as-create** is a deployment choice in FHIR. To let `PUT [type]/[id]` create the resource under that id (`201`), start with `--update-as-create` (or `update_as_create = true` under `[conformance]`). `/metadata` then reports `updateCreate: true`. A `PUT` to an id that is in use still replaces what is there, unless it carries [`If-None-Match: *`](#create-only-where-nothing-is-if-none-match). Data that has ids of its own, such as the demo data, is loaded this way. The environment variable `REFHIR_UPDATE_AS_CREATE=true` turns it on too. With SMART enabled, a `PUT` then needs the `create` permission as well as `update`, since it may create. An SDC `$extract` whose templates name a `resourceId` (or an `id`) returns those entries as `PUT [type]/[id]`. So a server needs this setting to accept the bundle it returns. A server without the setting answers each such entry with `405`.

## Terminology

`ValueSet/$expand` takes `url`, and optionally `valueSetVersion`, `filter`, `count`, `offset`, and `activeOnly`. Send them as a `POST` (a JSON body or a Parameters resource), or as a `GET` with the same names in the query string:

```bash
curl 'http://localhost:8080/ValueSet/$expand?url=http://hl7.org/fhir/ValueSet/organization-type&filter=hospital&count=10'
```

The other terminology operations (`$validate-code`, `$lookup`, `$subsumes`, `$translate`) take their parameters the same way. They take a `POST`, or a `GET` with plain names in the query string (`system`, `code`, `display`, `url`, `valueSetVersion`, `version`, `systemVersion`, `codeA`, `codeB`, `targetsystem`, `abstract`). Send a parameter that is not a plain value as a `POST`: a `coding`, the `codeableConcept` of `$validate-code` and `$translate`, or the `codingA` and `codingB` of `$subsumes`. R4 also defines operations at the instance level: `$expand` and `$validate-code` on a value set, `$validate-code` and `$subsumes` on a code system, and `$translate` on a concept map. The paths are `POST` or `GET /ValueSet/[id]/$expand`, `/ValueSet/[id]/$validate-code`, `/CodeSystem/[id]/$validate-code`, `/CodeSystem/[id]/$subsumes`, and `/ConceptMap/[id]/$translate`. The instance is a resource that the server stores, one written through the API. The operation asks the value set, code system (at its `version`), or concept map that its `url` names, so no `url` or `system` is given. The body may be empty. An id that the server does not store is `404`. An id whose `url` a package defines too is `409`. The terminology holds one definition of a url and cannot tell which is meant, so ask by `url`. A value set that came from a package has no id to ask for, and is expanded by `url`. (`CodeSystem/$lookup` is defined on the type only.)

These operations change nothing. So with SMART, they need only the `read` permission, whichever way they are sent. A client that may only create is refused.

It returns the expansion, or `422` with an `OperationOutcome` when the value set cannot be expanded. Each cause is one issue. The issue has the failing part of the value set in `expression` (for example `ValueSet.compose.include[1]`). It has the code system, its `content` mode, and the filter in `diagnostics`. The usual causes are a code system that is not installed, or a filter that this server does not evaluate. Another is a code system that holds only part of its content (`fragment`, or `not-present`, as the R4 SNOMED CT stub does). A partial expansion is never returned without saying so, because a client cannot tell it from a complete one.

One partial case is expanded, and says so. A code system whose `content` is `example` holds a few representative concepts. HL7 publishes value sets that are nothing but a whole-system include of one (`service-category` and `service-type`, which offer choices for `HealthcareService`). Such a value set expands to the concepts that the server holds for the system. The expansion names each system that is only a sample in an `expansion.parameter` called `<system>|<version>#CodeSystem.content`, as R4 describes. The parameter has the content mode as its value:

```json
"expansion": {
  "parameter": [{
    "name": "version",
    "valueUri": "http://terminology.hl7.org/CodeSystem/service-category|4.0.1"
  }, {
    "name": "http://terminology.hl7.org/CodeSystem/service-category|4.0.1#CodeSystem.content",
    "valueCode": "example"
  }],
  "total": 38, "offset": 0, "contains": ["…"]
}
```

A client that needs a closed list checks for such a parameter. Only an include of the whole system is expanded this way. A filter on a sample, an exclusion of one, a sample that holds no concepts, and a `fragment` are still refused. An `exclude` that names a value set of such a system is refused too, when the value set it is in still lists a code of that system, or holds only a sample of it: the server cannot tell whether what is left is excluded. When nothing of that system is left, the answer is exact, and it is given. `$validate-code` against such a value set answers from the same list. For a code outside the list, it answers with `result` false and a `message` that says the list is only a sample. A resource whose binding is to one is not rejected for a code the sample lacks. The validator reports that the code cannot be checked. A search with `:in` or `:not-in` finds no resource by such a code, and [says so](#search).

The ValueSet that an expansion comes in has the `status` of the value set it was expanded from (`active` when that says nothing). The expansion carries the `timestamp` that R4 requires: the time the server produced it for the request. It also carries an `identifier`: a `urn:uuid` made from what the expansion says, so it is the same for two answers that say the same. What was asked that shaped it is listed in `expansion.parameter`: `filter`, `count`, `offset`, and `activeOnly`. After those comes a `version` parameter for each version of a code system that the expansion was made from, with `system|version` as its value. An entry says which version its code is from in `version`. A code that the value set includes in two versions of its system is two entries. Neither is given for a code system that has no version. An entry says `"inactive": true` when its code system says the concept is inactive (no longer to be used, but kept to make sense of old data). The entry is still listed, unless the request said `activeOnly=true`. That leaves such codes out, and the `total` counts what is left.

An expansion marks an entry `"abstract": true` when its code system says the concept is not to be selected as a value. This is the `notSelectable` property. HL7's v3 code systems use it for their grouping concepts, such as `_ActCoverageTypeCode` and `_ActInsuranceTypeCode` in `coverage-type`. The entry is still listed, for navigation, so a picker leaves out the entries that carry the flag. `$validate-code` takes R4's `abstract` input. With `abstract=false`, an abstract code is not valid (`result` false, and the `message` says why). With `abstract=true`, it is valid. Without the input, it is valid, and the `message` says it is a grouping concept.

HL7 publishes `ValueSet/currencies` (the binding of `Money.currency`) as an include of ISO 4217, with no CodeSystem for it. So ReFHIR installs one itself at start: the active alphabetic currency codes. There are 178, with their numeric codes and English names, for example `NGN` Nigerian Naira. `$expand` of `currencies` lists them, and `filter=naira` finds `NGN`. `$validate-code` accepts a real code and refuses an unknown one. `$validate` and a write refuse a `Money` with an unknown `currency`. It is installed once, as the package `refhir.builtin.terminology`, after the packages the server installs. So it works with packages you add with `--package` too. A server that has no package has nothing to use it, and gets it at the first start after it has one.

A value set is composed as R4's [composition rules](https://hl7.org/fhir/R4/valueset.html#compositions) say. Several includes add up. Within one include, every condition has to hold: a code is listed when the `system` selects it (after `concept` or `filter`) and it is in **every** value set that `valueSet` names. So an include with a `system` and a `valueSet` lists only codes of that system, and none when the value set has none of them. To list the codes of either of two value sets, give each an include of its own. An `exclude` is read in the same way, and removes only the codes that meet all of its conditions. (R4's description of `include.valueSet` says "union" where its rules say "in all the referenced value sets". R5 corrects the description, and HL7 publishes R4's `action-participant-role`, which names two value sets that share no code, with 0 concepts.)

Codes are compared by system and code. When the include names a version of the system, the codes are that version's. When it names none, they are from the version that the value sets list them from.

A code system can be installed in several versions, and each is kept. To use one version, name it with `system|version` (or `include.version`). The expansion then uses exactly that one. A version that is not installed is refused, and the error lists the versions that are. With no version named, a value set from a package uses the versions its own package holds. A value set you write through the API, or one whose package does not hold the system, uses the version of the FHIR release the server serves (`4.0.1` for R4). If that version is not installed, it uses the latest installed version. The expansion says the version it read. `$lookup`, `$subsumes`, and `CodeSystem/$validate-code` take a `version` parameter. `$lookup` and `$validate-code` also use the `version` of a `coding`. The answer of `$lookup` says the `version` it is from.

A package may hold several versions of one code system. A new version of the package can then keep the old codes beside the new ones, so that a record coded last year is still understood. A package may hold several versions of a value set too. The one at the FHIR release of the package answers for the URL, or the newest when none is at that release. Any other answers a reference that names it: `url|version` in `$expand`, in `ValueSet/$validate-code`, in the binding of a profile, in FHIRPath's `memberOf`, in a search with `:in` or `:not-in`, and in the `include.valueSet` of another value set. So does one that another installed package holds. A value set written through the API replaces the one with the same URL.

`$expand` and `ValueSet/$validate-code` also take the version as `valueSetVersion`, which means the same as `url|version`. Two that differ are refused with `400`. A version that the server does not hold is not answered by another one, because it would be the answer to a different question:

- **`$expand`** answers `422`, and the `diagnostics` list the versions that are installed.
- **`$validate-code`** answers an `OperationOutcome` whose issue is `not-found`, with the same list.
- **A search with `:in` or `:not-in`** answers `400`, as it does for a value set that is not loaded or cannot be expanded.
- **An `include.valueSet` or `exclude.valueSet`** makes the value set it is in one that cannot be expanded. `$expand` of that one answers `422`, and says which include failed and which versions are installed. When the version is installed later, the value set is expanded then.
- **A binding** is not checked, and the validator says so in a warning. HL7's own bindings name the FHIR release (`|4.0.1`), and two in R4 name a value set that gives itself another version: `v3-NullFlavor` and `v3-EntityNameUseR2`. Codes in those two are not checked.

`ValueSet/$validate-code` judges a code at the version it comes with. That is the `systemVersion`, or the `version` of the `coding`:

- **The value set includes that version, and lists the code from it.** `result` is true, and the `display` is that version's.
- **The value set includes only other versions.** `result` is false, and the `message` names the versions it includes. The server does not need to hold the version to say so.
- **The value set names no version for the system.** R4 leaves the version to the context of use, so the code is judged against that version of the system. A code that is only in an older version is valid when it comes with that version, and it is not in the plain `$expand`, which reads the newest. If the server does not hold the version, the answer is an `OperationOutcome` that lists the versions it holds. A value set that lists its codes one by one needs no code system, and answers for any version.

With no version, a code is valid when the value set lists it from any version it includes.

`$validate-code` on a value set or a code system takes one of `code`, `coding`, and `codeableConcept`, as R4 has it. A request with two of them is refused with `400`. A `codeableConcept` is valid when one of its codings is. Each coding is judged as a `coding` is, at its own `version`, and a concept with one coding gets the answer of that `coding`. With several:

- **One is valid.** `result` is true, and the `display` is that of the first valid coding that has one. Nothing is said of a coding that is not valid, because R4 lets others stand beside the valid one. A `message` holds what there is to say of the valid ones, for example that a `display` does not match, and names a coding that could not be judged.
- **None is.** `result` is false, and the `message` says why for each. It names each coding as `system|version#code`, and separates them with `; `.
- **None is, and one cannot be judged,** for example because its version is not installed. That one may be the valid one, so there is no `result`. The answer is an `OperationOutcome` with an issue for each reason, as it is for that `coding` by itself.
- **The concept has no code, only `text`.** `result` is false.

`system`, `systemVersion`, and `display` describe a `code`. Beside a `codeableConcept` they are refused with `400`, because each coding has its own. `CodeSystem/$validate-code` still takes the `url` and the `version` of the code system, and needs the `url` for a concept with several codings. A coding from another code system is not valid there, even when the code is the same. The server does not check whether the codings of a concept agree with each other, which R4 leaves open.

FHIRPath's `memberOf` takes a `code`, a `Coding` or a `CodeableConcept`, as R4 defines it. A `CodeableConcept` is a member when any of its codings is. When the value set is not loaded or cannot be expanded, `memberOf` is an error, not `false`. A constraint that uses it is then reported as a warning that it was not checked.

`$validate`, and the check on every write, judge a `Coding` in a resource in the same way, by its `version` and by the version of the value set that the binding names. So a record coded with an older version of a code system stays valid when a newer version is installed beside it. A code from a version that the value set does not include is not valid. The error for a `required` binding names the versions it does include.

A `CodeableConcept` can hold several codings, for example a hospital's own code beside a standard one. R4 asks for one of them to be from the value set, and lets the others stand beside it:

- **One coding is in the value set.** The binding is met. Nothing is said of a coding that is outside the value set, whether its system or its version is another one.
- **None is.** Under a `required` binding, each coding is an error, and the write is refused. Under an `extensible` binding, each is a warning, because only a person can tell whether a code of the value set applies.
- **None is, but one cannot be checked.** It may be the one that is asked for, so nothing is refused. That coding gives a `not-supported` warning, and the others give a warning.
- **The concept has no code, only `text`.** Under a `required` binding this is an error, because R4 does not take text in place of the code. It is one even where the value set cannot be read, because no code can be in it. Under an `extensible` binding it is accepted.

A code that its code system marks as inactive does not meet a `required` binding. It is an error, or a warning when another coding meets the binding. An element of type `Coding` or `code` holds one code, and that code is checked by itself.

**A version that is not installed never refuses a write.** Where the value set names no version of the system, or lists the code from another one, the validator cannot say, and reports a `not-supported` warning with the versions that are installed. This is the one difference from `$validate-code`, which answers `result` false for a version that the value set does not include, installed or not. A code that is in none of the versions the value set does name is still an error. An answer to a question with an `answerValueSet` is judged by the same rule.

`$lookup` of a code that the code system does not have answers `404`, with an `OperationOutcome` whose issue is `not-found`. So does `$lookup` in a code system, or a version of one, that is not installed. `$validate-code` answers `200` for such a code, because "not valid" is its answer.

`$subsumes` compares two codes of one code system, which `system` names. Each is a code (`codeA`, `codeB`) or a coding (`codingA`, `codingB`). They are compared in the `version` that the request names, or else in the one the codings come with. R4 has it answer with an error when it cannot tell how the two are related, so `not-subsumed` always means that both codes were found:

- **A code, a code system, or a version that the server does not hold** answers `404`, as `$lookup` does.
- **A coding from another code system than `system`** answers `400`. The server knows of no relationship between code systems.
- **Two codings of different versions**, with no `version` named, answer `400`.

`$translate` takes one of `code`, `coding`, and `codeableConcept`, and refuses two of them with `400`. A `codeableConcept` is translated by each of its codings, and each match is listed once. A coding with no `system` is not translated. `system` and `version` describe a `code`, and are refused beside a `codeableConcept`. `result` is true only when a match has an `equivalence` other than `unmatched` or `disjoint`. A map can list those to say that a code has no translation, so read the `equivalence` of each match.

A value set that includes a code system, or a value set, that another package carries is expanded when both are installed, whichever came first. After any install, the server tries again the value sets that have no expansion, and it stores what it can now expand. See `$expandability` for the ones that still have none.

`POST /ValueSet/$expandability` reports whether each value set named in `url` can be expanded, and why not. `url` is a string, an array, or `url` parameters of a Parameters resource. With none named, it lists every loaded value set that cannot be expanded. Use it as a deployment check for the value sets a UI depends on. `POST /ImplementationGuide/$install` adds a warning to its response for any value set the package made unexpandable. The server logs how many there are at startup.

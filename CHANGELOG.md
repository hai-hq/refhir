# Changelog

All notable changes to ReFHIR are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

While the version is 0.x, a release can change configuration, the HTTP API or the `/sync`
protocol. When it does, the entry says so under **Changed**. Database upgrades are forward-only
([Schema migrations](docs/migrations.md)): back up before you upgrade.

## [Unreleased]

### Added

- **A commit reports its time by cause.** `GET /healthz?verbose=1` adds `time_ns.enter_wait` (the wait
  for the committer lock) and `time_ns.check` (the conflict check) next to `validate`, `persist`,
  and `publish_wait`. The `work` trace of each write has the same four times.
- **The conflict check searches sorted read sets.** A read adds its interval to a buffer. The
  buffer is sorted and merged in batches and before the commit, so the check finds a key with one
  search. A pending commit adds no work until another commit checks it. Its keys are scanned at the
  first check and sorted for later checks, which walk whichever side is smaller. `read_intervals`
  in the `work` trace now counts merged intervals.
- **Live queries are checked outside the committer lock.** A commit queues what it wrote in
  commit order. The live queries are checked from that queue under their own lock, through an
  interval map for each index, so a commit no longer holds the committer while they run. A commit
  still returns after its live queries are told, and a transaction `Bundle` still wakes a query
  once.
- **The server limits writes in progress.** It runs at most `[server] max_commits_in_progress`
  writes at once (`REFHIR_MAX_COMMITS_IN_PROGRESS`). The default is 32 for each database
  connection, so 256 with the default pool. Above the limit, a write gets `503` at once, with
  `Retry-After: 1`. See [Overload](deploy/production.md#overload).
- **Commits that wait together are written together.** The committer writes waiting commits in
  one SQL transaction (group commit). A write waits at most 1 ms for a group of 3. A group holds at
  most 128 commits and 20,000 rows. Each commit still publishes in commit order.
  `/healthz?verbose=1` shows `group_commit.writes` and `group_commit.commits`.
- **Postgres writes several groups of commits at once,** up to half the connection pool. SQLite
  keeps one write at a time on its one writer connection.
- **Most of the conflict check runs before the committer lock.** A commit checks its reads against
  the published commits first, in parallel with other commits. Under the lock it checks only the
  commits published since then and the commits on their way. `time_ns.precheck` in
  `/healthz?verbose=1` and `precheck_ns` in the `work` trace show the time of the first check.
- **One request has limits on what it reads and writes.** `[transaction]` sets `max_rows_read`
  (100,000), `max_bytes_read` (64 MiB), `max_read_ranges` (16,384), and `max_writes` (10,000).
  Past a limit, the request gets `422` with an `OperationOutcome` (`too-costly`) that names the
  limit. `refhir import` has no limits. See
  [Transaction limits](docs/configuration.md#transaction-limits-transaction).
- **The server keeps the count of each resource type in memory.** Each commit updates it. A
  search of a whole type answers `_summary=count` and `_total=accurate` from it, so no row is
  counted in storage. The search planner skips counting index rows for a type with few resources.
  The first count of a type, which fills the count in memory, does not count against
  `max_rows_read`.
- **The server keeps documents and small index ranges in memory across requests.** A read by id,
  and a read of an index range of at most 128 rows, fills the cache when it reads the newest
  snapshot. Each commit removes what it wrote. Conformance resources and small types are then
  read from memory. The cache holds at most 64 MiB of documents and 32 MiB of ranges.
  `/healthz?verbose=1` shows `cache.hits` and `cache.misses`.
- **A tenant can be archived, and loaded again years later.** `GET /admin/tenants/{name}/archive`
  answers one file with everything the tenant holds: every version of every resource, deletions, its
  files in the object store, and its audit trail with its hashes. It works for a tenant that is open or
  closed. `POST /admin/tenants/{name}/archive` makes a tenant from that file, under the same name or
  another, with the same version ids, dates, and history. An archive that was cut short or changed is
  refused and leaves nothing. The file has no credentials in it, and its format is documented, so that
  it can be read without ReFHIR. See [Tenant archives](docs/tenant-archive.md).
- **A tenant can be read-only.** `read_only` in `POST /admin/tenants`, `PATCH /admin/tenants/{name}`, or
  `?read_only=true` when an archive is loaded. Every read goes on and is audited. Every write, by any
  route, is a `403`. See [A read-only tenant](docs/clustering.md#a-read-only-tenant).
- **A deleted tenant can be kept with no end, and how long it is kept can be changed.**
  `DELETE /admin/tenants/{name}?grace=none` closes a tenant and keeps its rows until you say otherwise.
  Sent for a tenant that is already deleted, `grace` changes its day, and `grace=0` removes it now.
  `refhir tenant delete --grace` does the same. Before, a `grace` for a deleted tenant was ignored. See
  [Deleting a tenant](docs/clustering.md#deleting-a-tenant).
- **The server refuses requests above a limit instead of running out of memory.** It answers at
  most `[server] max_requests_in_flight` requests at once (`REFHIR_MAX_REQUESTS_IN_FLIGHT`). The
  default is 8 for each database connection, so 64 with the default pool. Above the limit, a
  request gets `503` at once, with `Retry-After: 1` and an `OperationOutcome` (`transient`). The
  probes are outside the limit, and an open `/sync` or `$websocket` connection does not count.
  Reads may not take the last quarter of the places, so slow searches cannot refuse every write. See
  [Overload](deploy/production.md#overload).
- **A `batch` or a `transaction` takes a read of one version.** An entry can be
  `GET [type]/[id]/_history/[vid]`, as FHIR R4 allows, and answers the resource at that version with
  its `etag`. Before, such an entry was a `400`. It needs what the same request needs by itself: the
  scope, and the patient that a token is limited to, which is judged on the version and not on the
  resource as it is now. The audit trail has it as a `vread`.
- **A `transaction` takes `PATCH` and `HEAD`**, and a `batch` takes `HEAD`. A patch is a
  `Parameters` of FHIRPath Patch operations or a JSON Patch array. It runs with the `PUT`s, and its
  result is checked as an update is. A `HEAD` answers the status and the `etag` with no resource.
- **An entry of a `batch` says its `etag`** when it answers a resource, as an entry of a
  `transaction` did.
- **FHIRPath has `join()`**, which makes one string of a collection, as in
  `name.given.join(' ')`.
- **`ValueSet/$expand` and `ValueSet/$validate-code` take `valueSetVersion`.** It was ignored. It
  means the same as `url|version`, and a `url` that names another version is refused.

### Fixed

- **A `_has` search of a common code reads no document to resolve a reference.** A search such as
  `Patient?_has:Condition:patient:code=http://snomed.info/sct|314529007&_count=20` found the
  Conditions with the code. Then it read the Patient of each Condition again to check that the
  reference was to a Patient. On benchmark scale S, every one of the 1,123 patients matched, and
  the search took about 300 ms. Now a reference to a Patient is read as it is written, because only
  a stored Patient can match. When each parameter of a search is a `_has` that was found first,
  the search decodes only the documents of the page. The matches do not change.
- **A composite search of a code and a quantity reads only the documents of the page.** A search
  such as `Observation?code-value-quantity=http://loinc.org|72514-3$gt5.005&_count=20` read and
  checked every match, with its document, to count them for `total`. Now a composite index holds a
  range of quantities by where the range starts and by where it ends. It also holds each value by
  its system and code when it has both. A search with the prefix `gt`, `ge`, `lt`, `le`, `sa`, or
  `eb` counts its matches from the index. The search must give no unit, or a system and a code for
  the unit and a system for the first code. The matches do not change. **Schema migration 13 (19 in
  the shared tenant layout) makes the first start after an upgrade rebuild each composite index.**
  In the shared tenant layout, migration 19 also rebuilds each quantity index, which migration 18
  did not do. Back up the database first ([Schema migrations](docs/migrations.md)).
- **A large transaction Bundle does not slow down as its read set grows.** A transaction merges
  the index ranges it reads, so that its commit can check a key with one search. Past half the
  limit of 16,384 ranges, it merged the whole set again after almost every read. In a local test,
  the merges of a Bundle of 3,400 resources touched 22.8 million ranges. A Bundle of 2,550
  resources touched 44,000. The `ingest` workload of the S data set on one connection ran about 6
  times slower than on 0.3.0. Now the merged ranges are in a B-tree, and a read costs O(log n) at
  any size of the set. The read set and the conflict checks do not change.
- **A quantity search in the UCUM system reads only the documents of the page.** A search such as
  `Observation?value-quantity=gt0.635|http://unitsofmeasure.org|ug/mL&_count=20` read and checked
  every match, with its document, to count them for `total`. The index did not hold the system of a
  value, so each match needed a check. On benchmark scale S, this search read 131,516 documents for a
  page of 20. Now a quantity index holds each UCUM value under a UCUM key, in the canonical unit of
  its dimension or in its own unit. A search in the UCUM system counts its matches from the index
  and reads only the page. The matches do not change. A search of a code with no system reads the
  UCUM keys and the keys of the code. **Schema migration 12 (18 in the shared tenant layout) makes
  the first start after an upgrade rebuild each quantity index.** Back up the database first
  ([Schema migrations](docs/migrations.md)).
- **A search that sorts its matches holds one part of them at a time.** A search such as
  `Observation?category=vital-signs&_sort=-date&_count=20` read every match, with its document,
  before it kept the page. Many such searches at once made the server run out of memory. Now the
  search reads its index range 2048 rows at a time. It keeps only the page and the matches that
  sort before it. The answer does not change. A search without `_sort` that checks each row also
  reads in parts, and with `_total=none` it stops after the page. A search that reads several
  ranges, or that has `_has`, still reads all its rows at once.
- **A decimal keeps the digits it is sent with.** `38.60` was stored and answered as `38.6`, `0.010` as
  `0.01`, and `5.00` as `5.0`. R4 has these be different values, because the digits say how precise a
  measurement is. Now every way in and out keeps them: create, update, both kinds of patch, Bundles,
  versions and history, search results, GraphQL, `/sync`, Subscriptions, `refhir import`, and
  `$export`. See [Decimals](docs/fhir-api.md#decimals).
  - `$extract` and `$populate` keep them too. `answer.value.toDecimal()` gives `92` for `'92'`, where
    it gave `92.0`, and `38.60` for `'38.60'`.
  - Numbers are still compared by value, in FHIRPath, in the `fixed[x]` and `pattern[x]` of a
    profile, in the `test` of a JSON Patch, and in Questionnaire answers. Searches by a number or a
    quantity find what they found.
  - An update that changes only the digits is a new version, as every update is, and a live query is
    sent the new result.
  - The `seed` commands of the Go and TypeScript clients send a decimal as its file has it.
  - **No migration is needed, and what is stored stays as it is.** A resource written by an earlier
    release has lost its trailing zeros, and gets them only when it is written again.
  - A number with an exponent is answered with one: `1e2` comes back as `1e+2`, where it was `100.0`. A
    number too large for a double, such as `1e999`, was a `400` as JSON that cannot be read, and is now
    refused as an invalid decimal.
- **The TypeScript client keeps the digits of a decimal.** It read `38.60` as the number `38.6`, so
  an app that read a resource and wrote it back dropped the zero. Now the digits are beside the
  number, and the client writes them back: from a watch, a mutation, and the SDC functions. An app
  needs no change, and a value is still a plain number.
  - `decimalText` gives `"38.60"` to show, and `withDecimal` sets it. `parseJSON` and
    `stringifyJSON` do for `doRequest` and for a cache what the client does for itself. See
    [Decimals](clients/ts/README.md#decimals).
  - The digits are under a symbol key of the object that holds the number. A deep comparison that
    looks at symbol keys, such as `toEqual` in a test, finds `38.60` different from `38.6`.
  - This needs `JSON.rawJSON` (Node 21 and later, and current browsers). In Node 20 the client works
    as it did.
- **A resource can be sent as XML.** Only a resource made of flat values, such as a Patient with an `id`
  and `active`, was read. An element with other elements in it lost its name, a number was read as
  text, and an element that repeats but was there once was not an array. So an Observation with a
  `code` was refused. Now a body in `application/fhir+xml` is read as the same resource in JSON, for
  a create, an update, a Bundle, a FHIRPath Patch, and the `Parameters` of an operation. This includes
  extensions on primitive values, contained resources, and narratives. See
  [XML](docs/fhir-api.md#xml).
  - The types and the elements that repeat come from the installed StructureDefinitions. A type that is
    not installed is a `400` that names it.
  - `Patient/$match`, `RelatedPerson/$match` and `ChargeItemDefinition/$apply` take XML. It was a `415`.
  - An element that the type does not have, a second value of an element that does not repeat, an empty
    element, and an element in another namespace are a `400` with the line and the column.
- **An answer in XML is valid FHIR XML, and can be sent back.** `_format=xml` was right only for a
  resource made of simple elements. The elements are now in the order of the StructureDefinition,
  where they were in alphabetical order. A `contained` resource and the resource of a Bundle entry are
  in an element with the name of their type, so a search can be read as XML. The `id` of an element
  and the `url` of an extension are attributes. The extensions of a primitive value are inside its
  element, where they were in one called `_birthDate`. A narrative keeps its `status` and its markup,
  and a line break in a value stays a line break.
  - A narrative with markup that FHIR does not allow is still written as text.
  - An XML answer has `X-Content-Type-Options: nosniff` and a `Content-Security-Policy` that lets a
    browser run and load nothing in it.
- **More answers can be XML.** A read of a version, a history, a conditional update, a search in a
  compartment, `GET /metadata`, and every error were JSON whatever was asked for. The
  CapabilityStatement lists XML in `format`.
  - A write takes `_format` too. It looked only at `Accept`.
  - `_format=application/fhir+xml` works without escaping the `+`. It answered in JSON.
  - The links of a history that was asked for with `_format=xml` ask for XML too.
  - **A browser now shows `/metadata`, a history and an error in XML**, as it did a read, because it
    asks for XML in its `Accept`. Add `_format=json` to see JSON.
- **FHIRPath reads the decimals of a resource as decimals.** `Observation.value.value.toString()` and
  `toDecimal()` gave nothing, and `valueDecimal = 38.6` was not true of a `38.6` read from a
  resource. Division keeps the digits it works out, so `1/8` is `0.125` and not `0.1`. `round()`
  rounds a half away from zero, so `2.5.round()` is `3`. `~` rounds to the less precise of two
  decimals, without counting zeros at the end. `ceiling()`, `floor()`, and `truncate()` give an
  Integer. These are as the FHIRPath specification has them.
- **`ChargeItemDefinition/$apply` answers amounts to the cent.** An amount or a total has the digits of
  the amounts it is made of. Amounts of `38.60` and `1.40` come to `40.00`, where they came to `40`.
- **A `transaction` does the same whatever the order of its entries.** It processes `DELETE`, then
  `POST`, then `PUT` and `PATCH`, then `GET`, then conditional references, as FHIR R4 says, and
  answers in the order of the request. Before, most entries ran where they were listed. A search
  listed before a create did not find what it created, a read listed before a conditional update had
  the old content, and a read listed before a delete answered the resource. See
  [Interactions](docs/fhir-api.md#interactions).
- **A conditional reference finds what the same `transaction` writes.** `Patient?identifier=...` can
  name a Patient that another entry creates or updates, and no longer finds one that an entry deletes.
  Before, it saw only what was stored before the transaction, so the first was a `412`.
- **The entries of a `transaction` can refer to each other.** FHIR R4 allows two Observations that
  each name the other in `hasMember`, or an entry that names itself. With the `strict` reference
  policy, the entry stored first was refused as naming a resource that does not exist. Now the server
  stores them all, and then checks and indexes each. A reference inside a `contained` resource can
  also name an entry that is listed later.
- **A conditional create that finds a resource says the version of that resource.** In a
  `transaction`, the `etag` and the `location` of such an entry had the version of the commit, which
  the resource was never at, or version 0 when the transaction wrote nothing. A client that sent the
  `etag` as `If-Match` got a `412`.
- **A `batch` sent over `/sync` with a token takes FHIRPath Patch.** A `PATCH` entry with a
  `Parameters` was refused, because its URL names another type. Over HTTP it was taken.
- **A live search no longer keeps showing a resource that has left it.** When a resource left a
  sorted live search while another write was on its way to storage, the server held the new result
  back for a moment and could then forget to send it. The client kept the old result until the next
  change to that search. The same could happen to a resource that was added or changed.
- **A read in a `transaction` that also writes the resource says the right version.** When the
  body of the `PUT` had a `meta.versionId`, the `etag` of the read was the version before the write.
- **A token that may only read can send a batch of reads.** With SMART on, or with
  `X-Refhir-Access`, `POST /` needed the scope to create every type, whatever the Bundle held. A
  token with `patient/*.read` got a `403` for a batch of reads that it could send one by one, and
  one with `system/Patient.cruds` could not send a Bundle of Patients. A batch or a transaction now
  needs only what its entries need. If the scopes do not allow an entry, the whole Bundle is a
  `403` that names the entry's method and type, and none of it runs, as over `/sync`. A token that
  may create every type is let in as before, and a Bundle with no entries still needs that scope.
  See [Bundles](docs/smart.md#bundles).
- **A token that may only read can query GraphQL.** `POST /graphql` needed the scope to create every
  type too, and refused a patient-scoped token whatever its scopes. It now needs what the fields of
  the request need, each on its own type, and a patient-scoped token reaches its own patient's
  records. If the scopes do not allow one field, the request is a `403` whose `errors` name it, and
  none of it runs. This changes one thing for a token that was let in before, one that may create
  every type but not read them all: a request with a field it may not run answered the others, and
  is now refused whole. See [GraphQL](docs/smart.md#graphql).
- **`QuestionnaireResponse/$extract` gives a resource for each entry of a repeating group.** Two
  entries in a group of medicines with a `definitionExtract` came back as one MedicationStatement
  with both names in one element, which is not valid FHIR. Now each repetition gives its own
  resource, filled from that repetition alone, as SDC says. The same holds for `templateExtract`,
  which took only the first entry, and for the answers to a repeating question that extracts.
  Groups that extract the same type no longer mix, and a value named for one type is no longer
  written into a resource of another.
- **The resources that `$extract` gives can refer to each other.** An id from `extractAllocateId` is
  now a `urn:uuid:`, so the server resolves it when the Bundle is written. One on the Questionnaire
  is the same for the whole Bundle, and one on a repeating item is new for each repetition. The
  `fullUrl` of a `definitionExtract` or a `templateExtract` is read as the FHIRPath string that SDC
  defines, and before it was ignored. Every entry they give has a `fullUrl` of its own.
- **`$extract` writes each value as the type of its element.** The answer to a choice question went
  into a `code` such as `Patient.gender` as a whole Coding, which is not valid FHIR. Now the code is
  written there, a CodeableConcept where the element is one, and the display where it is a string. An
  option with no code writes no code. A number becomes a Quantity, a dateTime a date, and an id from
  `extractAllocateId` a Reference, where the element needs that. A value that has no such form stays
  as it is.
- **A `definition` can name a choice element in each way that SDC does.** `Observation.value` and
  `Observation.value[x]` take the type of the answer, and `Observation.value[x]:valueQuantity.value`
  is the same as `Observation.valueQuantity.value`. Before, these were written as members with those
  names.
- **A group with a `definition` gives a new element for each repetition.** Two entries in a group of
  names with `Patient.name` could end up in one HumanName, with the given names of both.
- **The `fixed-value` of a `definitionExtractValue` is written.** It was ignored.
- **`ifNoneExist`, `ifMatch`, `ifNoneMatch` and `ifModifiedSince` of an extraction go into the entry's
  `request`**, and the `resourceId` of a `templateExtract` is the id of the resource, which makes the
  entry a `PUT`. They were ignored, so a form that was sent twice created its patient twice.
- **Templates are filled as SDC says.** The FHIRPath string of a `templateExtractContext` or a
  `templateExtractValue` is evaluated, where only an `Expression` was. An element with a context is
  repeated for each result, or removed when there is none, and what is inside it starts from that
  result. The value of a primitive replaces the one in the template, and no longer stays in `_text`.
  All the results of a value are written where the template has an array.
- **An `include.valueSet` that names a version is that version.** `url|version` in an include or an
  exclude was read as the version in use, unless its own package held the one named beside it. It is
  now the version named, from any installed package. When none holds it, the value set cannot be
  expanded: `$expand` answers `422`, and says which include failed and which versions are installed.
  **A value set that includes a version you have not installed had an expansion of another version,
  and has none after the upgrade.** Install that version to get it back. No value set in HL7's R4
  package or in IPS 2.0.1 is such. A database that stores an expansion of a value set with a
  versioned include has its expansions made again at the first start, once. The others are stored
  exactly as they were. See [Terminology](docs/fhir-api.md#terminology).
- **`:in`, `:not-in`, `:above` and `:below` read a code in its own system.** They also read it as a
  code of any system. So `:in` found a resource with a code of your own that HL7 happens to use too,
  `:not-in` did not find it, and `:above` and `:below` placed it in the hierarchy of the system in
  the query.
- **A search that carries a warning is answered for a caller with several scopes limited by a
  search.** It was refused with `400` (`unsupported search parameter name on OperationOutcome`).
  With `handling=lenient` such a caller got that too.
- **FHIRPath's `memberOf` reads a `CodeableConcept`.** It answered `false` for every one, so a
  constraint that asks it of a `CodeableConcept` refused each resource that has one. It is now
  `true` when any of the codings is in the value set, as R4 defines it.
- **An include with several conditions lists only the codes that meet all of them.** An include that
  names a `system` and a `valueSet` listed codes of other systems that the value set holds, and
  listed the whole system when the value set held no codes. One that names several value sets
  listed the codes of any of them, where R4 has a code be in all. So `$expand` offered, and
  `$validate-code` and bindings accepted, codes that are not in the value set. An `exclude` was
  read in the same way, and removed too much. A value set that relied on one include to join two
  value sets now needs an include for each. In R4 itself only `action-participant-role` is composed
  in this way, and it expands only where SNOMED CT is installed. A database that stores an
  expansion of such a value set has its expansions made again at the first start after the upgrade,
  once. The ones that do not depend on such a value set are stored exactly as they were, so tenants
  that share a package go on sharing them. See [Terminology](docs/fhir-api.md#terminology).
- **An `exclude` of a value set that holds only a sample of a code system is not passed off as
  complete.** When the value set includes a whole system of which the server holds only a few
  concepts (`content` is `example`), the exclude removed those few and said nothing of the rest. So
  `$expand` could list, and `$validate-code` accept, a code that is excluded. Where that leaves a
  code undecided, the value set is now refused with `422` and the reason `code-system-incomplete`,
  as an exclude that names the system itself already was. Where nothing of the system is left, it is
  expanded as before. No value set of R4 is composed in this way. A database that stores the
  expansion of one that excludes a value set has its expansions made again at the first start after
  the upgrade, once.
- **`ValueSet/$validate-code` and `CodeSystem/$validate-code` take a `codeableConcept`.** The
  documentation said so, and the request was refused with "code is required". The concept is valid
  when one of its codings is, each judged at its own `version`. When none is, the `message` says why
  for each. When none is and one cannot be judged, the answer is an `OperationOutcome`, as it is for
  that `coding` by itself. See [Terminology](docs/fhir-api.md#terminology).
- **`ConceptMap/$translate` takes a `codeableConcept`, and `CodeSystem/$subsumes` takes `codingA`
  and `codingB`**, as R4 has them. They were refused with "code is required" and "codeA is
  required". A concept is translated by each of its codings. Two codings are compared in the
  version they come with, unless the request names one.
- **A package keeps every version of a code system it holds.** Two versions of one CodeSystem in a
  package were stored under the same key, so only the first one read was kept, and a request that
  named the other was refused. Each is now stored under `url|version`, as one written through the
  API was. Several versions of a ValueSet in one package are kept as well: a reference that names no
  version gets the newest. What a server stored before still answers. A version that was lost comes
  back when a version of the package that this release has not stored yet is installed. On a database
  that tenants share, the first tenant to install a package after the upgrade stores a new shared
  copy of it.
- **A link host sweeps a Postgres schema without waiting for hosts on other schemas.** The lock that
  lets one copy of the host sweep at a time held for the whole database. A host on another schema of
  that database then skipped its sweep, and kept the files of expired links. The lock now names the
  schema.
- **A benchmark run stops when the server stops.** After a cell with requests that got no answer,
  `rest`, `sync`, `feed`, and `replay` check the server with hostd and `/readyz`. If it is down, the
  cell gets a `problem` in `run.json`, and the run stops. Before, every later cell recorded refused
  connections as results.
- **A stopped benchmark run keeps its cells.** The harness writes `run.json` after each cell, through
  a temporary file and a rename. The file says `"unfinished": true` until the last cell.
- **Benchmark results folders name their setup.** A folder is `<date>-<suite>-<setup>-<commit>`,
  with the backend when the setup does not name it. `s3.sh results` refuses a key that holds the
  `run.json` of another run.
- **The benchmark harness writes a data set's manifests again when an older harness wrote them.**
  `s3.sh dataset` used the `manifest.json` of the research bucket as it was. A manifest from before
  quantity searches compared in UCUM units expected 36 matches for one search. The server gives
  131,516, so `prepare` failed its check after a 1 h 42 min import. Each manifest now has a version
  that changes when an expected count can change. `s3.sh dataset <scale> --put-manifest` replaces
  the copy in the bucket. When only the check fails, `prepare` keeps the database, and
  `prepare --check` checks it again without a new load.
- **Suite B and `ingest` work when the server runs on another machine.** The `live` arm of `sync`
  and the agents of `replay` failed at once with "refusing cleartext to a host that is not
  loopback". `reset.sh` now writes `"cleartext": true` to the targets file, and the harness then
  allows HTTP and WebSocket without TLS. The rest-hook receivers of `sync` and `feed` listened on
  `127.0.0.1`, so the server could not reach them. They now listen on the address of the load
  machine on the route to the server. An `ingest` Bundle that gets no answer in `--ingest-timeout`
  counts as failed, and the cell is reported. Before, one client timeout stopped the workload. A
  failed `rest` run named the backend of the `--backend` flag, which is `sqlite` on a remote run.
  It now names the backend of the targets file.

### Changed

- **An expression in `definitionExtractValue` starts from the item it is on**, as SDC says, and not
  from the whole response. `%resource` is the whole response, in a template too, where it was the
  item. A form whose expression on an item reads another part of the response must now say so: write
  `%resource.item.where(linkId='date').answer.value` for `item.where(linkId='date').answer.value`.
  An expression can also read `%questionnaire` and `%qitem`.
- **An expression inside a `templateExtractContext` starts from the result of that context**, as SDC
  says, and not from the item. In a context of `item.where(linkId='phone')`, write `answer.value`
  for `item.where(linkId='phone').answer.value`, or give the context a `name` and use that.
- **The templates of one `$extract` make at most 100,000 elements.** One that makes more is refused.
- **`$extract` gives nothing for an item that has no answer.** A group that extracts gave an empty
  resource when nobody filled it in, and a value set by an extension on a question was written
  without its answer. An extraction on the Questionnaire itself always gives a resource, and the
  values set there are now written.
- **A request waits at most 5 seconds for a database connection.** The default of
  `REFHIR_DB_CHECKOUT_TIMEOUT` was 30 seconds. After the wait, the request gets `503` with
  `Retry-After: 1`.
- **Work stops when its client goes away.** A request whose client closed the connection stops
  at its next wait for a database connection, or before its next retry of a conflicting write.
- **`refhir import` into SQLite keeps its rate as the database grows.** The import holds the
  search index rows in a file beside the database, `<database>-bulk`, in the order they arrive.
  At the end, it sorts them and writes them to the index in key order, then removes the file. It
  moves the rows of an index earlier if the import reads that index. Before, each commit wrote
  pages all over the index, and a large import was limited by the write IOPS of the disk. During
  the import, the disk needs room for the held rows, about the size of the index.
- **`refhir import` into Postgres keeps its rate as the database grows.** The import copies the
  search index rows to an unlogged table of their own, `indexes_held`, in the order they arrive.
  At the end, it writes them to the index in key order and drops the table. It moves the rows of
  an index earlier if the import reads that index. Before, each commit read and wrote pages all
  over the index, and a large import was limited by the IOPS of the disk.
- **`CodeSystem/$lookup` of an unknown code answers `404`.** It answered `200` with an
  `OperationOutcome` as the body, so a client that read only the status took it for a concept. An
  unknown code system, or a version of one that is not installed, answers `404` too, and the
  diagnostics list the versions that are installed. Over `/sync` and MCP the operation now fails
  with `not-found` where it returned the outcome as its value.
- **`ValueSet/$validate-code` judges a code at the version it comes with.** It ignored the `version`
  of a `coding`, and used `systemVersion` only to check that the version was installed. A version
  that the value set does not include now answers `result` false, with a `message` that names the
  versions it does include. A value set that names no version is read at the version of the code, as
  R4 has it. A client that sends a `coding` with a version that this server does not hold can now
  get an `OperationOutcome` where it got `result` true. See [Terminology](docs/fhir-api.md#terminology).
- **`$validate-code` refuses a request with more than one of `code`, `coding` and
  `codeableConcept`**, with `400`. R4 allows only one. The `code` was used, and the others were
  ignored.
- **`CodeSystem/$validate-code` reads the `system` of a `coding`.** When the request also named the
  code system, a `coding` from another one was answered as if it were from the one named, so
  `result` was true for a code that both have. It is now false, with a `message` that names the two.
- **`CodeSystem/$subsumes` answers `404` for a code, a code system or a version that the server does
  not hold.** It answered `not-subsumed`, or `equivalent` when the two codes were the same. R4 asks
  for an error when the relationship cannot be determined.
- **`ConceptMap/$translate` answers `result` true only when a match is a translation.** It was true
  as well when the map lists the code only as `disjoint` or `unmatched`. The matches are still
  listed. A request with both a `code` and a `coding` is refused with `400`, because R4 allows only
  one.
- **`$validate` and the check on a write judge a code at the version it comes with**, as
  `ValueSet/$validate-code` does. The `version` of a `Coding` was ignored. A record coded with an
  older version of a code system is now valid beside a newer one, where it was refused for a code
  the newer one dropped. **This can refuse a write that was accepted:** a `Coding` at an installed
  version that a `required` binding does not include is an error. A version that is not installed
  refuses nothing that was accepted: it is a warning that the code cannot be checked. `memberOf` in
  a constraint, and `answerValueSet` in a form, read the `version` too. See
  [Terminology](docs/fhir-api.md#terminology).
- **A `CodeableConcept` under a `required` binding needs one coding from the value set**, as R4 has
  it. Every coding was checked by itself, so a write was refused for a local code beside a standard
  one. It is now refused only when none of its codings is in the value set. Where one is, nothing is
  said of the others, under an `extensible` binding too, which gave a warning for each. A coding
  that cannot be checked refuses nothing. **This can refuse a write that was accepted:** a concept
  with no code, only `text`, is an error under a `required` binding, because R4 does not take text
  in place of the code. `Condition.clinicalStatus` is one such element. See
  [Terminology](docs/fhir-api.md#terminology).
- **A value set named by `url|version` is that version.** A binding, a constraint and a search lost
  the version, and a version that the server does not hold was answered by the one in use. Each
  version that an installed package holds now answers for itself. For one that none holds, `$expand`
  answers `422`, `ValueSet/$validate-code` a `not-found` `OperationOutcome`, and a search with `:in`
  or `:not-in` answers `400`. A binding to one gives a warning. HL7's R4 bindings to
  `v3-NullFlavor|4.0.1` and `v3-EntityNameUseR2|4.0.1` are such, because those value sets give
  themselves another version, so codes in them are no longer checked.
- **A search with `:in` or `:not-in` answers `400` when the value set cannot answer it.** With a value
  set that is not loaded, or that cannot be expanded, `:in` found nothing and `:not-in` found every
  resource, and neither said so. The `OperationOutcome` now says why. This holds behind a chain or
  `_has`, in a live query and in a conditional request too. A stored Subscription with such criteria
  gets `status` `error` at the first start after the upgrade. With `Prefer: handling=lenient` the
  parameter is left out, and the Bundle says so. See
  [Search](docs/fhir-api.md#search).
- **A search with `:not-in` finds only what is known not to be in the value set.** Some value sets
  list only a sample of a code system, such as HL7's `service-type` and `service-category`. A code of
  that system that is not in the sample may be in the value set or not. `:not-in` found such a
  resource, and did not say that it could not tell. It no longer finds it, so a conditional delete
  or a scope limited by such a search does not reach it either. A search by such a value set, with
  `:in` too, now has an `OperationOutcome` entry (`search.mode` `outcome`) in its Bundle, with a
  warning that says what is left out. A client that reads every entry as a match must skip it, as
  it does with `handling=lenient`. See [Search](docs/fhir-api.md#search).
- **A search with `:in` or `:not-in` judges a code at the version it comes with**, as
  `ValueSet/$validate-code` does. It ignored the `version` of a `Coding`. So `:in` did not find a
  record with a code that a newer version of its system dropped, and found one coded in a version
  that the value set does not include. A code whose version is not installed is judged as before, as
  one that comes with none. See [Search](docs/fhir-api.md#search).
- **`ValueSet/$expand` says which version of its code system each code is from**, in
  `expansion.contains.version`, and names each version it used in a `version` parameter of
  `expansion.parameter`. A code that a value set includes in two versions of its system is two
  entries, where it was one. `CodeSystem/$lookup` returns the `version` its answer is from.
- **A `transaction` that writes one resource twice is a `400`**, and nothing is written, as FHIR R4
  says. This holds for any two of `DELETE`, `POST`, `PUT` and `PATCH`, and for the resource that a
  conditional update or delete finds. Before, the entry that ran last won. Send one entry for each
  resource. `$submit` still takes Bundles that each `PUT` the same resource.
- **A `transaction` with a resource that refers to one it deletes is a `400`** with the `strict`
  reference policy, in any order. Before, it was accepted when the delete was listed last.
- **The benchmark data sets load with `refhir import` at every scale.** `prepare` in `bench/data`
  used the import only for scales M and L. It loaded S through the API, which took hours.
  `--import off` loads through the API.

### Security

- **A Bundle does not tell a patient token which Patients there are.** A batch that read
  `Patient/[id]` of another patient was a `403` if that Patient existed and a `404` for the entry if
  not. Both are now a `403`, as they are when the read is sent by itself.
- **A write refused inside a batch is in the audit trail.** The batch was recorded as answered, and
  nothing said that the caller had tried a write and was refused it. The entry now leaves a row with
  its own status, as an entry that reads did.
- **A `transaction` holds each entry to the patient that its token is limited to, while it runs.** An
  entry that names a resource by id was checked just before the transaction, and not in it. A resource
  that moved to another patient between the two could be read, changed or deleted. Now the check is
  part of the transaction, which is a `403` as a whole when the resource is not the patient's. An id
  with nothing under it is the same `403`. Before, it was a `404`, or a `405` for a `PUT`, which told
  it from the id of another patient's resource. A `PUT` can still create a resource where the server
  allows that.
- **A `POST` in a `transaction` cannot create a second Patient for a token limited to one.** A token
  that may create Patients could send its own patient's id in the body, and the server stored a new
  Patient under another id. Now what a `POST` stores must be the patient's, as for a create sent by
  itself, or the transaction is a `403`.

## [0.3.0] - 2026-12-30

### Added

- **A read answers `304` for a version the client has.** `GET [type]/[id]`, or a version of it, with
  an `If-None-Match` that names its version (or `*`) answers `304 Not Modified` with the `ETag` and
  no body, as FHIR R4's conditional read. `/metadata` says `conditionalRead: not-match`. See
  [Create only where nothing is](docs/fhir-api.md#create-only-where-nothing-is-if-none-match).
- **A gateway can say what a connection or a request may do.** `X-Refhir-Access` on the `/sync`
  upgrade names the SMART scopes the connection is held to for as long as it is open:
  `system/*.rs` lets it read and refuses every write, entries of `Bundle/batch` and
  `Bundle/transaction` included, with `forbidden`. It is for a server that runs without SMART behind
  a gateway that knows its callers. Before, such a server let every connection do everything, and
  the gateway had to read each message exactly as ReFHIR does to keep a caller from writing. The
  header can limit types too (`system/Patient.rs`). It holds in the same way for REST, GraphQL, MCP
  and `$websocket`, and a replica passes it on to the primary. With SMART on it takes away from what
  the token allows and never adds to it. A value that is not understood, or a header sent twice, is
  refused with `400`. Without the header nothing changes. Only a gateway that nothing else can go
  around may be trusted to send it
  ([Held to what a gateway says](docs/sync-protocol.md#held-to-what-a-gateway-says)).
- **A gateway in front can prove itself with a token.** With `[server] gateway_tokens` (or
  `REFHIR_GATEWAY_TOKENS`) set, every request to the FHIR listener must carry one of them in the
  `X-Refhir-Gateway-Token` header: REST, `/metadata`, GraphQL, MCP, `/sync`, Subscription WebSockets,
  the commit stream, and the admin API on that listener. Any other request gets a `401` that says
  nothing of the tenant it named. `/livez`, `/readyz` and `/healthz` stay open. Before, a server
  without SMART knew its gateway only by where it was on the network, so one wrong firewall rule
  opened every record. Several tokens are accepted at once, so one can be replaced with no stop. A
  server with a token starts on any address without `allow_unauthenticated`. A replica sends the first
  of its tokens to its primary. A token under 16 characters stops the start. The default is none, and
  nothing changes. See [Gateway tokens](docs/configuration.md#gateway-tokens).
- **A Subscription can send to the receivers you name on your own network, and to nothing else there.**
  `[features] subscription_allowed_endpoints` is a list of origins, such as
  `["http://ops.internal:3301"]`, that a `rest-hook` may send to although they are at a private
  address. The scheme, the host and the port must all match, in the URL as it is dialled, and every
  other endpoint must be public as before. Until now the only way to reach one such receiver was
  `subscription_private_endpoints`, which lets whoever may write a Subscription reach every address
  the server can. That setting works as it did; the list is the one to use. See
  [Subscriptions](docs/fhir-api.md#subscriptions).
- **`/healthz?verbose=1` shows the state of the search index.** With `backend = "tantivy"`, the
  `search` part says whether the index is ready, its lag, the plain searches that the index and
  the database answered, and how long the first build took
  ([The state of the index](docs/configuration.md#the-state-of-the-index)).
- **Bulk import.** `refhir import` loads transaction Bundles, single resources, and NDJSON files
  into an empty database. It validates, assigns ids, and indexes each resource with the code of the
  FHIR API, and writes many Bundles in one commit: `COPY` on Postgres, and large transactions on
  SQLite. Readers and replicas see the data when the import ends. A server does not start on a
  database with an unfinished import, and the same command run again loads it from the start. The
  benchmark harness uses it for scales that start with M or L. See [Bulk import](docs/import.md).
- **A replica can follow the primary's commits over one connection.** With
  `[cluster] commit_bus = "primary"` (or `REFHIR_COMMIT_BUS=primary`), a replica opens one WebSocket
  to `/cluster/commits` on its `--primary-url`. The primary sends a note for each commit, with the
  index keys it wrote. The replica applies each note to its snapshot and live queries, and does not
  read the index log. When it misses a note or loses the connection, it reads the log, as before.
  While every replica of a tenant is connected, the primary sends no Postgres `NOTIFY` for that
  tenant. Every process needs the same `REFHIR_CLUSTER_SECRET`. The default, `"database"`, keeps
  the current behavior. `/healthz?verbose=1` shows the stream under `commit_stream`. See
  [The commit stream](docs/clustering.md#the-commit-stream).
- **A search index beside the database, off by default.** With `[search] backend = "tantivy"`,
  each ReFHIR process keeps a Tantivy index of each tenant in `[search.tantivy] dir`. It answers
  plain token, string, reference, and URI searches from that index, with `_sort` and `_total`.
  Every other search uses the database path. A search also uses the database path when the index
  is more than `max_lag` behind. The server checks each result from the index against the database.
  The default stays `backend = "database"`, and with it the search path does not change
  ([Search index](docs/configuration.md#search-index-search)).
- **Tests of quantity, `ap`, and composite searches on SQLite and Postgres.** Each search states the
  ids it must find. See [Searching by a quantity](docs/fhir-api.md#searching-by-a-quantity) for how
  a search with a unit treats a value stored in another unit.
- **Object storage for `$export` files and large `Binary` content.** The new `[objects]` section
  sets `backend = "s3"` to use any store with the S3 API and SigV4 signatures. A `Binary` larger
  than `binary_inline_limit` goes to the store under its SHA-256 before the write commits. FHIR
  reads put the content back in `data`. A raw file read can redirect to a signed URL after the
  usual scope and `securityContext` checks. Export files go to the store, and the job status lists
  signed URLs. When the store is down, a write that needs it answers `503` and commits nothing.
  `refhir import` stores large `Binary` content too. `backend = "local"` is the default and
  changes nothing. See
  [Object storage](docs/configuration.md#object-storage-objects).
- **Files in the object store count towards a tenant's storage limit.** `served.storage_bytes` and
  `limits.storage_bytes` include the `Binary` content that a tenant keeps in the object store, so a
  tenant over its limit by its files is refused new data with `507`. An object counts once, however
  many resources or versions refer to it, until the sweep deletes it. `$export` files do not count.
  The new `served.object_bytes` and `refhir_tenant_object_bytes` show that part alone, and
  `served.disk_bytes` stays the disk of the database. Content that an earlier build stored is counted
  from the first start. **Schema migration 8 (SQLite), 9 (Postgres), or 13 (shared tenant layout)
  adds the `binary_objects` table**, which holds the sizes. With `backend = "local"`, no figure changes.
  See [Files in the object store](docs/clustering.md#files-in-the-object-store).
- **A tenant's limits can be changed after it is made.** `PATCH /admin/tenants/{name}` takes
  `limits`: `requests_per_second`, `burst`, `storage_bytes`, and `connections`. A limit left out
  stays as it is, and `null` goes back to the host's default. Every process applies the change with
  no restart, and the tenant is not opened again. A full tenant with a higher `storage_bytes` takes
  its next write. A lower one refuses new writes and deletes nothing. A value that is not valid
  changes nothing. Before, a tenant's limits were set only when it was made. See
  [A tenant's limits](docs/clustering.md#a-tenants-limits).
- **What a tenant takes on disk.** `GET /admin/tenants/{name}` answers `served.disk_bytes`, the disk
  the tenant's records take: every version of every resource (deleted ones included), attachments,
  search rows, and the tenant's share of the Postgres indexes on them. `served.audit_bytes` is the
  same for its audit trail, and is not part of `disk_bytes`. Installed packages are in neither. Both
  are estimates, since tenants share tables, and `served.disk_measured_seconds_ago` is their age.
  They are measured when that tenant is asked for. The list of tenants and `GET /admin/metrics`
  (`refhir_tenant_disk_bytes`, `refhir_tenant_audit_bytes`, `refhir_tenant_disk_measured_seconds_ago`)
  show the last figures and measure nothing. The new `[tenants] disk_check_interval`, off by default,
  also measures every tenant in the background that often.
  See
  [What a tenant takes on disk](docs/clustering.md#what-a-tenant-takes-on-disk).
- **A client that dials again resumes its connection.** Before, a client added every live query
  again after a dropped socket, and the server sent every result in full. Now a client asks for a
  `session` id with `"resumable": true`. After a drop, it sends `Resume` with that id and the last
  version it saw. The server sends only the results that changed. When the server cannot resume,
  it sends `ResumeFailed`, and the client does the full start. The Go and TypeScript clients do
  this on their own. A client that does not ask gets the same protocol as before
  ([Resume](docs/sync-protocol.md#resume)).
- **R4 Subscription delivery survives a restart and a failover.** Delivery follows the change log
  from a checkpoint in the new `feed_checkpoints` table. After a restart, or when a standby takes
  over, the new process sends the notifications that the old one did not send. Each notification
  has an `X-Refhir-Event-Id` header, which is the same when it is sent again, so a receiver can
  drop duplicates. A failed notification keeps its place, so each Subscription gets its
  notifications in commit order, and a failing endpoint does not hold up other Subscriptions. The
  new `[subscriptions]` section sets the retries. `/healthz?verbose=1` shows the delivery lag and
  the failing Subscriptions. **Schema migration 7 (SQLite), 8 (Postgres), or 12 (shared tenant
  layout) adds the table** ([Subscriptions](docs/fhir-api.md#subscriptions)).
- **Text search can read index rows.** With `[search] text_rows = true`, ReFHIR writes a row for
  each word of the narrative, and a row for each three-character part of each string parameter.
  `_text` and `:contains` then read those rows, and not every resource of the type. `_text`,
  `_content`, and `:contains` ignore case and accents. Each word of a `_text` or `_content` value
  must start a word of the resource. On the XS data set, the rows add 16% to the index log. The
  switch is off by default, and with it off nothing changes. When it is turned on, the server
  builds the rows at start
  ([Searching text](docs/fhir-api.md#searching-text)).
- **Secrets from files.** Each secret environment variable has a `_FILE` form, such as
  `REFHIR_POSTGRES_URL_FILE`, that names a file with the secret. The new flags `--postgres-file`,
  `--smart-dcr-token-file`, and `--smart-confidential-secret-file` do the same. `refhir migrate`
  and `refhir tenant` take `--postgres-file` too. The server warns when other users can read a
  secrets file. See [Configuration](docs/configuration.md).
- **`[smart] public_client_scopes`.** This sets the scopes that the built-in `public` client can
  get. An empty list turns the client off.
- **`[server] max_bundle_entries`.** This sets the most entries in one batch or transaction. The
  default is 10000.
- **`[server] max_blocking_threads` and `blocking_keep_alive_seconds`.** These size the pool of
  threads that run database work.
- **An optional `mimalloc` allocator.** Build with `--features mimalloc` to use it.
- **link-host: `MAX_CONCURRENT_UPLOADS`.** This sets the most file uploads that link-host reads at
  once. The default is 8.
- **A Helm values schema.** `helm install` refuses a value that the chart does not know.
- **`REFHIR_DB_CHECKOUT_TIMEOUT` and `REFHIR_DB_STATEMENT_TIMEOUT`.** These limit the wait for a
  free database connection (default 30 seconds) and the run time of one Postgres statement
  (default 300 seconds). See [Configuration](docs/configuration.md).
- **A `_filter` can say `not`.** `Patient?_filter=active eq true and not(phone pr true)` finds the
  active Patients without a phone. The parentheses are part of the R4 grammar. Before, a filter with
  `not(…)` was a `400`.

### Changed

- **Configuration files refuse unknown keys.** A misspelled key stops the start with an error.
  `[smart.oidc]` stops the start when SMART is off.
- **A token for one patient reaches only that patient.** The engine applies the patient compartment
  to every read, search, history, conditional write, form, and operation. A `patient/` scope with
  no patient grants nothing. A scope with no suffix, such as `patient/Observation`, grants nothing.
- **The `public` client cannot get `user/` scopes** by default. Set `[smart] public_client_scopes`
  to change the list.
- **Refresh tokens rotate in families.** A refresh token that is used twice revokes its grant. A
  refresh token for `online_access` lives 12 hours.
- **`$websocket` takes its token in the `refhir.bearer.<token>` subprotocol.** The socket checks its
  token again while it is open, and closes when the token ends. One Subscription can have several
  sockets.
- **A write sent as a form or as plain text is refused with `415`.**
- **A server on a bind other than loopback needs `REFHIR_SIGNING_KEY_PASSPHRASE`** when it keeps
  SMART signing keys in the database. Set `allow_unencrypted_signing_key` to start without it.
- **Proxy hops need trusted peers on a public bind.** `[server.proxy] trusted_hops` without
  `trusted_peers` stops a start on a bind other than loopback.
- **A host on a public bind does not serve an existing tenant without SMART.** Such a tenant answers
  `503` until you set `allow_unauthenticated` or give the host a
  [gateway token](docs/configuration.md#gateway-tokens), which is the better of the two behind a
  gateway. With SMART off, such a host does not start without one of them.
- **MCP without a token checks `Host`.** A request whose `Host` is not the server's own is refused
  with `403`. To serve `/mcp` without SMART on a domain name, set `public_url`.
- **A Subscription whose criteria the server cannot search by is refused.** Such a write was accepted
  with `201`, and the Subscription was never told of anything. Now it is a `400` with the reason the
  same `GET` is refused with, such as an unknown parameter or a `_filter` over its limits, and
  nothing is written. A Subscription with the `status` `off` is not checked until it is turned on
  ([Subscriptions](docs/fhir-api.md#subscriptions)).
- **Subscription criteria are read as a URL.** A `+` in them is now a space, and `%` with two
  hexadecimal digits is the character it encodes, as in the same `GET`. Before, both were matched as
  they were written. **If a Subscription you have stored has a plus or an escape in its criteria,
  check it**: write a plus as `%2B`, and a percent sign as `%25`. A date with a time zone such as
  `+01:00` is refused, and one that is stored goes to `error`. In a text or a code there is no error:
  `Patient?phone=+15550100` now looks for a value that starts with a space, as the `GET` does.
- **Searches have limits.** A `_filter` is at most 4096 bytes and 32 levels deep. A chain or `_has`
  has at most 4 links. `_offset` is at most 100000. A page includes at most 5000 resources. A
  FHIRPath expression is at most 64 KB and has a work budget. See
  [Limits on expressions](docs/fhir-api.md).
- **Compartments use relative references only.** A reference to another server does not put a
  resource in a patient's compartment.
- **The de-identified view hides more.** It masks element ids and Bundle identifiers, removes
  `meta.source` and signatures, and refuses `_source` and long chains. See
  [De-identified view](docs/fhir-api.md).
- **Each Bundle entry counts against the rate and the quota.** Before, a Bundle counted as one
  request. GraphQL and MCP writes count against the write quota too.
- **`max_sync_connections` (10) and `max_live_queries` (100) apply by default,** also with the rate
  limit off.
- **`$export` files are in key order.** The files are read at one snapshot, and other users cannot
  read them.
- **A page reads at most about 32 MiB of `Binary` content from the object store.** After that, each
  `Binary` on the page has no `data` and has the `SUBSETTED` tag. Read it by its id.
- **A downloaded FHIR package must match what you asked for.** Its name and version must be the ones
  you asked for. When the registry publishes a digest, the package must match it.
- **A history comes in pages.** A page holds at most 1000 versions and has a `next` link while
  more remain. See [Pages of a history](docs/fhir-api.md#pages-of-a-history).
- **A database error shows no database text.** The response says that the database failed and
  gives the request id. The server log has the details.
- **The server warns once about a plain-text Postgres connection** to a host that is not on this
  machine. Set `sslmode` to stop the warning.
- **New SQLite files are for their owner only** (mode 0600).
- **New migrations.** SQLite 9, Postgres 10, and shared layout 14 add a history index. Shared
  layout 15 adds a key for each tenant. SQLite 10 stores the search index without row ids. It
  copies the index table once at startup, so make sure that the disk has room for a second copy.
  See [Migrations](docs/migrations.md).
- **Terminology servers are fetched at most once a minute** after commits.
- **A `$websocket` client that falls behind is disconnected at once.** Before, delivery waited up to
  1 second for it.
- **A replica keeps one connection to the primary for each `/sync` socket** that sends writes. The
  connection closes after 30 seconds idle.
- **Faster storage.** A Postgres commit takes 3 round trips instead of 6 or 7. Governance rows go to
  Postgres in one statement for each table. Large raw `Binary` uploads go to the object store as
  they arrive.
- **The compose files publish ports on `127.0.0.1` only,** and the image runs as user 10001.
- **SQLite opens more read connections on larger hosts.** The default is the CPU count, at least 4
  and at most 16. Before, it was 4. Set `--db-pool` to change it.
- **The server uses axum 0.8.** Each `$websocket` notification and each commit stream frame is
  made once, and every socket sends that one copy.
- **Release builds use thin LTO and one code generation unit.**
- **TypeScript client: the `/sync` token goes in the subprotocol.** Set `tokenInQuery` to send it in
  the URL. The client refuses `http://` addresses unless you allow them.

- **Tantivy search support is experimental.** The server logs a warning at start when
  `search.backend = "tantivy"`. Its settings and behavior can change in a minor release.
- **A search in a UCUM unit finds the values stored in other units of the same dimension.**
  `Observation?value-quantity=gt80|http://unitsofmeasure.org|kg` now finds 85000 g and 190 [lb_av],
  and not only the values stored in kg. A value converts when its system is UCUM and the server
  knows its unit. A composite search, and a unit with no system, do not convert
  ([Searching by a quantity](docs/fhir-api.md#searching-by-a-quantity)). A quantity index now holds
  each value whose code is a known UCUM unit in the canonical unit of its dimension, in place of
  its own unit, so a write makes the same number of index rows as before. **Schema migration 6 (7 on Postgres, 11 in the
  shared tenant layout) makes the first start after an upgrade rebuild each quantity index.** The
  server runs these backfills as it starts, before it answers requests. The migration is
  forward-only. Back up the database first, as for any migration
  ([Schema migrations](docs/migrations.md)).
- **The indexing that follows an upgrade reads each resource type once, in a bounded amount of
  memory.** Before, the server read every resource of a type again for each job that waited for it,
  and held all the index keys of the type in memory. Now one pass does the work of all the jobs, and
  the memory does not grow with the number of resources. A database with many resources of one type
  is ready sooner after an upgrade. If the server stops half way, the next start continues from there,
  as before ([The indexing after an upgrade](docs/migrations.md#the-indexing-after-an-upgrade)).
- **A build of text rows uses a bounded amount of memory.** With `[search] text_rows = true`, a start
  that builds the rows again held all the text rows of a resource type in memory. Now it compares
  them 64 MB at a time. It also leaves a row that is correct as it is. Before, it wrote every text
  row of a resource again when one of them was out of date
  ([Search](docs/configuration.md#search-search)).
- **A live sorted search changes only the entries that a commit wrote.** Before, each write that
  touched a live query ran the whole search again. Now the server keeps the last result of a plain
  sorted search whose page holds every match. It searches only the resources that the commits
  changed, and puts them in place. The client gets the same `Transition` as before. Other searches
  run in full, as before ([Updates without a full run](docs/sync-protocol.md#updates-without-a-full-run)).
- **Connections that watch the same live query share one run.** Before, each connection ran its
  own copy of each query after each commit. Now the server runs a query once for every connection
  with the same arguments and the same access, and sends each connection its own `Transition`.
  Callers with different scopes or a different patient never share a result
  ([Shared runs](docs/sync-protocol.md#shared-runs)).
- **A write that loses every OCC retry is a `503`, not a `409`.** The server sheds it with
  `503 Service Unavailable`, `Retry-After: 1`, and an `OperationOutcome` whose code is `transient`.
  Before, it was a `409` with the code `conflict`, so clients and load balancers could not tell it
  from a real version conflict. A stale `If-Match` is still a `412`, and a stale `meta.versionId` is
  still a `409`. In a `batch` Bundle the entry gets `503 Service Unavailable`. A `transaction`
  Bundle gets `503` as a whole and writes nothing. GraphQL answers `503` with `Retry-After`. MCP
  tools and `/sync` mutations carry the code `transient`. To retry these writes, honor
  `Retry-After` ([Interactions](docs/fhir-api.md)).
- **The REST benchmark report counts shed requests.** The table for each kind of request has a
  **Shed (503)** column, apart from **Wrong content**.
- **A Subscription with no `channel.payload` gets an empty body.** This is what R4 specifies.
  Before, the server sent the resource. To keep getting the resource, set `channel.payload`.
- **A rest-hook endpoint that is not a public address goes to `error` at once.** Before, the
  server tried it again, and the address failed the same way each time.
- **A failed rest-hook notification is tried 8 times, with waits that double up to 60 seconds.**
  Before, the attempts were at least 1.5 seconds apart. Set the attempts and the waits in
  `[subscriptions]`.
- **An empty tenant takes about 0.07 MB of the database, not 13 MB.** On a host that serves many
  tenants (`--all-tenants`), every tenant had its own copy of the search parameters and value set
  expansions of the packages that tenants share. Now a tenant reads them in place, and holds a row only
  where it differs: a parameter still to be indexed, or an expansion that its own packages or
  code systems change. Answers do not change, and neither do `served.disk_bytes` and
  `served.storage_bytes`, which never counted these rows. **Schema migration 10 of the shared tenant
  layout does this for the tenants that exist, and gives the space back to the disk.** It takes about
  0.6 seconds for each tenant, as the server starts and before it answers requests. The migration is
  forward-only. After the upgrade, a 0.2.1 binary refuses to start on the database. Back up the
  database first ([Schema migrations](docs/migrations.md)). Databases that hold one tenant do not
  change.

### Fixed

- **A stored Subscription that the server cannot match says so.** When a new release or a package made
  the server refuse the criteria of a Subscription, it stayed `active` and was told of nothing. Now
  its `status` becomes `error`, and `error` has the reason. The server looks for these when it
  starts, and when a resource is written that such a Subscription could not be told of. So a
  Subscription with a `_filter` over the new limits goes to `error` at the upgrade
  ([Subscriptions](docs/fhir-api.md#subscriptions)).
- **Encoded Subscription criteria match.** `Patient?_filter=active%20eq%20true` was accepted and never
  matched, although the same `GET` found the Patients. The same was true of `/Patient?active=true`.
  The scopes of the token that writes a Subscription were checked for the decoded criteria, and are
  now checked for exactly what is matched.
- **A search in a new tenant on Postgres no longer takes minutes.** Until Postgres next counts the rows
  of a table (`ANALYZE`), a tenant made since the last count is not in its statistics. Postgres then
  expected it to have no rows, and could read everything the tenant had for each key a search wanted, or
  a type's whole log for each record that was read. The statements that requests run most now plan for a
  tenant of the average size, and the one behind a search reads each index once and looks each record up
  by its id. Tenants that are counted get faster answers too. No setting or stored data changes.
- **A write with `If-None-Match: *` does not replace a resource that is there.** The header, and a
  Bundle entry's `request.ifNoneMatch`, were ignored, so a client that asked to create a resource
  only if nothing had its id wrote over the one that did. Now such a `PUT` answers `412` and writes
  nothing. In a `transaction` that fails the whole Bundle, and in a `batch` only that entry. A new
  id, or a deleted one, is created. Of two requests at once for one new id, one gets `201` and the
  other `412`. An ETag refuses the write when the resource is at that version. `PATCH`, `DELETE`, and
  `/sync` take it too (`ifNoneMatch`). A value that cannot be read, one sent with `If-Match`, and one
  on a conditional update or delete are a `400`. See
  [Create only where nothing is](docs/fhir-api.md#create-only-where-nothing-is-if-none-match).
- **A replica sends a REST batch that writes to the primary.** It ran the batch itself, and each entry
  that writes failed with `500` inside a `200`. `/sync` already sent it on. A replica also leaves an
  `If-Match` in a Bundle or over `/sync` to the primary, and does not judge it on a snapshot that
  can be behind.
- **An `If-Match` that cannot be read refuses the write.** One that is not ASCII, and an `ifMatch`
  that is not a string in a Bundle or over `/sync`, were ignored, so the write went ahead at any
  version. Now it is a `400`, and nothing is written.
- **A conditional update or delete with `If-Match` changes only the version it names.** On
  `PUT [type]?...` and `DELETE [type]?...`, the header, a Bundle entry's `request.ifMatch`, and the
  `ifMatch` of a `/sync` mutation were ignored, so the write changed what the search found at any
  version. Now it answers `412` and writes nothing when that resource is at another version. A search
  that finds none is a `412` as well: an update with `If-Match` creates nothing, and a delete with it
  is no longer a `404`. See [Interactions](docs/fhir-api.md#interactions).
- **A create with an `If-None-Exist` that cannot be read is refused.** A header that is not ASCII, and
  an `ifNoneExist` that is not a string in a `transaction`, were ignored, so the create made a second
  resource. Now it is a `400`, and nothing is written. So is a conditional create, update or delete
  with no search in it: it matched every resource of the type, so when there was only one, the create
  answered with it, the update changed it, and the delete deleted it. See
  [Interactions](docs/fhir-api.md#interactions).
- **A conditional write finds a name with an accent.** The search of a conditional create, update or
  delete, and of a `GET` entry in a `batch`, was not read as UTF-8, so `name=Zo%C3%AB` found nobody,
  and a create or an update made a second resource.
- **A conditional update or delete searches for the value that was sent.** The search of
  `PUT [type]?...` and `DELETE [type]?...` was decoded twice, so a phone number sent as `%2B234...`
  was searched with a space for its `+` and found nobody, and the update made a second resource. An
  `&` in a value (`%26`) cut the search in two.
- **A token in the URL of a conditional update or delete is not kept in the audit trail.** With
  `?access_token=...`, `PUT [type]?...` and `DELETE [type]?...` took the token for a part of the
  search: they answered `400`, and the audit trail kept the token with the rest of the search. Now
  the token is left out of the search, as it is for a `GET`, and the write is made. Tokens kept by
  such requests before are still in the trail until its rows are deleted: revoke any that can still
  be used.
- **A replica refuses an `X-Refhir-Assumptions` header that is not ASCII.** It sent the write to the
  primary without the header, and the primary wrote it with nothing checked. Now the replica answers
  `400`, as the primary does.
- **A token's limits hold over `/sync` whatever the arguments are.** A message whose `args` were not
  an object, such as `[]` or `null`, ran without the token's scopes. `{Type}/history` then answered
  with every resource of the type to a token that may read only some of them, by a scope with a
  query (`user/Observation.rs?category=vital-signs`) or by a Binary's `securityContext`. Now such a
  message is refused with `forbidden`. A type that the token's scopes do not name was refused before
  too, and so was a history for a token bound to one patient.
- **A chain or `_has` needs the scope for every type it reads, wherever the search runs.** With SMART
  scopes, a search could depend on a type that the token may not search. Now every link of a chain
  or a `_has` is checked, also in a conditional create, update or delete, in a conditional reference
  and in a transaction entry, and is a `403` without the scope. A query in a Questionnaire finds
  nothing without it. The de-identified view checks every link too. See
  [Search](docs/fhir-api.md#search).
- **A token limited to one patient stays limited through every link.** The limit now holds for all
  that a chain, a `_has`, `_include` or `_revinclude` reaches, and in a query in a Questionnaire. See
  [Search](docs/fhir-api.md#search).
- **The scope check of a chain with no types stays short.** It follows each type once for each link of
  the chain, however many links the name has.
- **The whole name of a `_has` is read.** What came after the fourth part of the name was ignored, so
  `_has:Encounter:subject:service-provider:Organization.name:exact` was not exact, and a `_has` that
  leads to another `_has` was a `400`.
- **A chain with no type works when the parameter and its element have different names.**
  `Patient?general-practitioner.identifier=urn:x|abc` was a `400` that named AdverseEvent, because
  the server looked for an element called `general-practitioner`. Now the server takes the types from
  the `SearchParameter`. A type that does not have the chained parameter is left out, so
  `Observation?subject.name=ann` works too: it was refused because a Group has no `name`. The search
  is a `400` only when no type has the parameter, and the message names the types. A chain that leads
  to more than 2,000 types is also a `400`. Chains that name their type, and `_has`, are unchanged.
  See [Search](docs/fhir-api.md#search).
- **A token search that names a system and no code finds every element of that system.**
  `Practitioner?identifier=http://example.org/licence|` found nothing. Now it finds each Practitioner
  with an identifier in that system, as R4 says. It works for an `Identifier`, a `Coding`, a
  `CodeableConcept` and a `ContactPoint`, with `:not`, in a comma list with other values, through a
  chain and `_has`, and in a live query, a Subscription's criteria and the query of a SMART scope.
  `Task?owner:identifier=http://example.org/staff|` finds the Tasks whose owner has an identifier in
  that system. Every `:identifier` search now reads index rows. Before, it read every resource of the
  type. A write makes one more index row for each system in a token parameter, and up to three for
  each reference that holds an identifier. **Schema migration 11 (16 in the shared tenant layout)
  makes the first start after an upgrade add these rows for the resources that are stored.** The
  server does this as it starts, before it answers requests. The migration is forward-only. Back up
  the database first ([Schema migrations](docs/migrations.md)). A Tantivy search index is built again
  ([Search](docs/fhir-api.md#search)).
- **A token search that names a code and no system (`|[code]`) finds the elements that have no
  system.** `Practitioner?identifier=|abc` found nothing. Now it finds each Practitioner with an
  identifier `abc` that has no `system`, as R4 says, and not one whose `abc` is in a system.
  `Task?owner:identifier=|u1` did the opposite: it found `u1` in any system. Now it finds only an
  identifier with no system. **A client that wrote `owner:identifier=|u1` to find the value in any
  system must write `owner:identifier=u1`.** It works wherever `[system]|` does. A conditional create
  or update with `identifier=|abc` now finds the resource that is there. The index rows do not change.
  See [Search](docs/fhir-api.md#search).
- **A search for a phone number finds it however it is written.** `Patient?phone=08031234567` missed a
  number stored as `0803 123 4567`. A token search on a `ContactPoint` that is dialled (`phone`, `fax`,
  `pager`, `sms`) now ignores spaces and punctuation, as R4 allows, also in a live query, through a
  chain and with `:not`. It adds two index rows for each such number, which the same first start adds
  for the resources that are stored. `RelatedPerson/$match` finds a carer by a number stored with
  spaces. See [Search](docs/fhir-api.md#search).
- **A full tenant refuses writes over `/sync` too.** A tenant over its `storage_bytes` limit refused
  REST writes with `507`, but took every write a `/sync` socket sent. Now such a mutation fails with
  a `too-costly` outcome, also on a socket that was open before. Reads and deletes go on. See
  [Connections and limits per tenant](docs/clustering.md#connections-and-limits-per-tenant).
- **A full tenant refuses GraphQL mutations too.** A tenant over its `storage_bytes` limit took every
  mutation at `POST /graphql`. Now a create, an update, or a patch there is a `507`. Queries and
  deletes go on.
- **A client that sends a large body sees why it is refused.** A process that serves many tenants
  answered a request for a tenant that is full, over its rate, deleted, or not open before it read
  the body, so the client could see a broken connection instead of the `507`, `429`, `410`, or
  `503`. Now it reads the body first, up to `max_request_bytes`, and keeps none of it. A client
  that sends `Expect: 100-continue` is answered at once and does not send the body.
- **A deleted tenant's files leave the object store.** The removal of a deleted tenant left its
  `Binary` content and export files in the bucket. Now they are deleted, before the tenant's rows.
  If the store does not answer, the tenant stays registered and the removal is tried again. The
  same holds for `refhir tenant purge` and `refhir tenant delete --grace 0`, which need the
  `[objects]` settings and the keys of the store. `refhir tenant purge` now exits with status 1 if
  it could not remove a tenant, and says why. A `restore` during the removal is a `409`. See
  [Consistency](docs/configuration.md#consistency).
- **A tenant made again right after a purge is served at once.** When `refhir tenant purge` had
  removed a deleted tenant and the same name was created again, the answer was a `201`, but the
  tenant could answer `503` for some seconds.
- **A full tenant can still be read over MCP.** A tenant over its `storage_bytes` limit refused every
  MCP request with `507`, also one that opened a session, read or searched. Now only the tools that
  create or update a resource are refused, with a `too-costly` outcome. See
  [Writes](docs/mcp.md#writes).
- **Changes sent to one tenant at the same moment all stand.** Each `PATCH /admin/tenants/{name}`
  wrote all of the tenant's settings, so of two at once the later one undid the other. Now a change
  is made to the settings that the other one left. A `PATCH` for a tenant that is deleted meanwhile
  is a `409`. Before, it was a `200` and changed nothing.
- **Rotating a tenant's health card key does not hide a settings change.** A process that rotated
  the key before it had heard of a change another process made to that tenant took the change for
  applied. It served the old settings until the tenant's next change or a restart. Now it applies
  the change with the rotation.
- **A replica does not go on refusing writes for a tenant that has room again.** After
  `GET /admin/tenants/{name}` on a replica, the replica compared the limit with the size it had
  measured then, and never measured again. Now only the primary, which writes, holds a tenant to
  its `storage_bytes`.
- **A UCUM unit with a denominator or an exponent converts with the right factor.** The parser
  multiplied by each prefix and base, also in a denominator, and did not apply an exponent. So
  `mg/dL` converted as 0.0001 g/l, not 0.01 g/l, and `cm2` as 0.01 m2, not 0.0001 m2. FHIRPath
  comparisons of such quantities gave wrong answers. With canonical quantity search (above), a
  search in `mg/dL` also found values in `g/L` that are smaller. A database indexed by an earlier
  build of this release holds wrong quantity keys: build it again.
- **`and` and `or` in a `_filter` are read left to right.** `and` was read before `or`, and R4 gives
  neither precedence. So `active eq true or active eq false and active pr false` is
  `(active eq true or active eq false) and active pr false`, which matches nothing, and no longer
  finds the active Patients. **The answer of a filter that mixes `and` and `or` without parentheses
  changes** when an `and` comes after an `or`. That holds for a search, a Subscription's criteria
  and a live query: add parentheses to keep the old answer. Parentheses group as before.
- **`pr` in a `_filter` answers the right way round.** `RelatedPerson?_filter=phone pr true` found the
  people without a phone, and `phone pr false` those with one. Now `pr true` finds the resources that
  have a value and `pr false` those that have none, as R4 says. **The answer to every `pr` changes**, so
  a search, a Subscription's criteria or a live query that was written the wrong way round to get the
  right answer must swap `true` and `false`. `pr TRUE` is read too, since R4 says that case does not
  matter in a filter's values. `:missing` was right and is as before.
- **`near:missing` finds the places without a position.** `Location?near:missing=true` found every
  Location, and `near:missing=false` found none. Now `true` finds those without a position and `false`
  those with one. `near pr` in a `_filter`, which asks the opposite, had the same fault. A position
  without both a latitude and a longitude counts as none, as no `near` search can find it. The same is
  fixed for a composite parameter of your own whose first component is a number or a quantity.
- **A composite parameter that begins with a number or a quantity finds its matches.** A search by a
  composite `SearchParameter` of your own, such as `quantity-code=gt5$72514-3`, found nothing when its
  first component was a number or a quantity: it read index rows that are never written. It now checks
  each resource instead. No re-index is needed. No R4 parameter is like this.
- **A composite parameter in a package can be made of another package's parameters.** A package with a
  composite `SearchParameter` whose components are parameters of R4, such as
  `Observation-value-quantity` and `clinical-code`, installed without an error. A search by it then
  answered `unsupported search parameter`, and installing the package again did not help. Now the
  search works once both packages are installed, whichever came first. A database that has such a
  parameter builds its index the next time the server starts, before it answers requests. A composite
  that you write as a resource worked before, and does not change.
- **A package's search parameter on `DomainResource` or `Resource` is searched.** A package that holds
  such a `SearchParameter` and no resource types of its own installed without an error, and a search by
  it answered `unsupported search parameter` on every type. Now it is searched on each type that is
  installed, whichever package came first. A type that already has a parameter by that code keeps its
  own. A database that has such a package builds the indexes the next time the server starts, before it
  answers requests. A new version of the package builds them again. A parameter that you write as a
  resource worked before, and does not change.
- **`component-value-quantity` finds a blood pressure.** On an `Observation` with two or more
  components, the search found nothing. The expression `Observation.component.value as Quantity`
  failed on more than one value. A search expression now applies `as` to each value. This also
  applies to the other R4 parameters that use `as` on a repeated element.
- **The pages of a search do not repeat or skip a resource when others write.** The `next` link
  held only the position of the next page. A create or a delete between two pages moved the
  resources, so a page repeated or skipped one. The `next` link now also holds the time of the
  first page, and each page reads the resources as they were at that time. A `next` link made
  before this change still works, and reads the latest data.
- **Observation and other profiled types keep the common search parameters.** A package can have
  profiles of a type, such as `vitalsigns` for Observation. When the server read a profile before
  the type itself, the type lost `_lastUpdated`, `_tag`, `_profile`, `_security`, `_source`,
  `_text`, and `_content`. The order depended on the file system. Now a profile does not change the
  parameters of its type. To get the missing parameters on an existing database, install the
  package again.
- **A composite search of a code and a value reads the index rows that can match.** A search such as
  `Observation?code-value-quantity=http://loinc.org|72514-3$gt5.005` read every Observation with the
  code, and then compared the value of each one. On 1,000 patients it read 24,378 Observations for
  1,848 matches. Now it reads 1,848 index rows. The matches do not change. Without `_sort`, they now
  come in the order of the value. A composite index now holds a pair key for each code and value,
  when the first component is a token and the second is a number, a quantity, or a date. **Schema
  migration 5 (6 on Postgres, 9 in the shared tenant layout) makes the first start after an upgrade
  rebuild each composite index.** On 1,000 patients, this grew the database from 8.35 GB to 8.95 GB.
  The server runs these backfills as it starts, before it answers requests. The migration is
  forward-only. After the upgrade, a 0.2.1 binary refuses to start on the database. Back up the
  database first, as for any migration ([Schema migrations](docs/migrations.md)).
- **A backfill writes only the keys that change.** A backfill wrote every key of each changed
  resource again, and each one became a second row. It also read each stored key with its whole
  document. Now it reads the keys alone, keeps the rows of the keys that do not change, and writes
  the new keys. On 1,000 patients, the old way grew the database to 11.05 GB in place of 8.95 GB,
  and used more than 4 GB of memory before it wrote the first resource. On the XS data set, the
  first start after this upgrade grows the database from 168 MB to 178 MB, in place of 212 MB.
- **A compartment search reads the resources of its compartment.** `GET /Patient/{id}/Condition`
  read every Condition and kept those of the patient. Now it reads the Conditions that the index of
  each compartment parameter lists for the patient. A search by a token that is limited to one
  patient is read in the same way. On the S benchmark data set (1,000 patients, 951,444 resources),
  the search for a patient's 14 Conditions read all 38,846 Conditions. Now it reads 14. The search
  for a patient's 1,631 Observations read all 546,157 Observations. Now it reads 1,631. A live query
  of a compartment now runs again only for a write to the resources of that patient.
- **`_has` searches the other type first when that type holds less.**
  `Patient?_has:Condition:patient:code=http://hl7.org/fhir/sid/icd-10|C00.0` read all 1,123
  Patients, and then the Conditions that refer to each one. On the S data set, that is all
  38,846 Conditions. Now it finds the one Condition with that code, and then reads its Patient.
- **A chain reads the resources that refer to what it found.**
  `Observation?subject:Patient.family=Abbott774&code=http://loinc.org|72514-3` decoded all 24,378
  Observations with the code. Now it reads the 167 Observations of the one patient that the chain
  finds, and keeps the 10 with the code. When the patients have many Observations, it reads the ids
  of the Observations with the code, and decodes only the matches. For `family=Ullrich385`
  (8 patients, 7,224 Observations), it decodes 476 of the 24,378.
- **A chain compares the type of a reference, not only its id.** A chain that found `Patient/1` also
  matched a reference to `Group/1`. Now it matches `Patient/1` only.
- **A Subscription's `$websocket` needs the scope for every type its criteria reach.** Opening one is
  a `403` unless the token may search, without a query limit, the type of the criteria and the types
  behind each `_has` and chain, as for a token that writes the Subscription. See
  [Subscriptions](docs/fhir-api.md#subscriptions).
- **An element with an extension and no value exists.** FHIR writes such an element only as its `_name`
  member, for example a phone number whose `_system` holds a `data-absent-reason`. FHIRPath took it for
  absent, so an invariant that asks for the element refused the resource: `cpt-2` for that phone
  number, `ext-1` for an extension with only `_valueString`. Now `exists()`, `count()`, `children()`
  and `descendants()` find it, `hasValue()` is false, and an operator that needs its value gets
  nothing. This holds for choice elements (`_valueString`) and for `null` in an array too. The
  extensions of any primitive are also read as a member (`birthDate.extension`), and `dom-3` accepts a
  contained resource that only such an extension refers to. Two things follow:
  - A rule that compares an element if it exists is not met by one with no value: `tim-4`, `tim-5` and
    `ras-2` now refuse a duration, a period or a probability that has only an extension.
  - A search treats the element as missing, as before. One parameter reads it differently: a Patient
    whose `_deceasedBoolean` or `_deceasedDateTime` has no value was found by `deceased=false`, and now
    by `deceased:missing=true`. The first start after an upgrade corrects the index entry of a Patient
    stored before, as schema migration 11 indexes it again.
- **A quoted value in a GraphQL query is read whole.** The arguments of a field ended at the first
  `)`, also inside quotes. So `{ PatientList(name: "Ann (Bee)") { id } }` searched for `Ann (Bee` and
  returned whole resources, and a mutation whose `resource` held a `)` was a `400`. Now a `)`, a
  brace, a comma or an escaped quote inside a quoted value reaches the search or the write as it is.
  The escapes of a GraphQL string are read (`\"`, `\\`, `\n`, `\u00e9`), so a resource can be sent as
  one, and arguments need no comma between them. A query with a quoted value or a parenthesis that is
  not closed was answered as something else, and is now a `400`. Values in single quotes and values
  with no quotes are read as before.
- **GraphQL queries read their `variables`.** They were ignored, so `PatientList(name: $name)`
  searched for the text `$name` and found nothing. Now a variable is the value the request sends for
  it, or its default. One that is `null` or left out leaves its argument out, as GraphQL says, so
  declare it `String!` where the search must not run without it: a request without a value for such a
  variable is a `400`, as is a variable the query does not declare. A resource can be sent as the JSON
  object it is.
- **A GraphQL request answers every field it asks for.** Only the first field was answered, and the
  rest were left out without a word: a mutation with two writes made one. Now each field is answered
  under its name, or its alias (`old: PatientList(active: false)`), and mutations run in order. A field
  that fails is `null` beside the others, with an entry in `errors` whose `path` names it, and what the
  others wrote stays written: use a transaction Bundle where it must be all or nothing. When every
  field fails, the status is the failure's, as for one field. A request that cannot be read as a whole
  is a `400` that runs nothing: an argument that is missing, two fields with one name, a directive on a
  field, or several operations with no `operationName`. The fields are capped by `max_bundle_entries`
  and count against the rate limit and the quotas as the entries of a batch do.

### Security

- **This release closes gaps in access control and in resource limits found in an audit.** Upgrade
  every deployment. The fixes:
  - The patient compartment holds for every path into the engine, also for a token that ends while
    its request runs.
  - Ids are checked after percent-decoding.
  - SMART pages refuse framing and send `Cache-Control: no-store`. Consent needs the browser that
    started the sign-in.
  - Origins are checked for MCP, `$websocket`, and form posts. DNS rebinding does not reach `/mcp`.
  - Parsers and evaluators for FHIRPath, CQL, ELM, UCUM, FHIR mapping, and `_filter` have depth,
    size, and work limits, so a request cannot exhaust the stack or the processor.
  - Unauthenticated requests do not spend a tenant's rate. Wrong admin tokens lock out only their
    own address.
  - The audit log keeps a row for each read in a batch, and records when its buffer drops rows.
    The request log keeps parameter names only.
  - Audit and request log ids do not show how many rows other tenants wrote.
  - A tenant purge checks that the database role may delete before it removes anything.
  - Database errors, object store keys, and object store errors do not reach clients.
  - A client cannot send a reference to an object in the object store.
  - A Subscription to QuestionnaireResponse is refused on an archiving server.
  - link-host caps embedded and stored bytes for each client.
  - The release workflow publishes only from `main`, in a protected environment, with pinned
    actions and build attestations.

## [0.2.1] - 2026-12-23

### Fixed

- **A date search with two bounds reads the days between them.** A search such as
  `Observation?date=ge2019-10-03T00:00:00Z&date=lt2019-10-04T00:00:00Z` read every Observation on
  one side of a bound, and then checked the other bound on each one. On 8,747 Observations it took
  125 ms. Now it reads the dates in the window and the resources that reach across it, and takes
  16 ms. The results do not change. A date index now holds a span key for each resource whose
  dates are two or more days apart, such as a long `Period`. **Schema migration 4 (5 on Postgres, 8 in the shared tenant layout) makes the first
  start after an upgrade rebuild each date index.** The server runs these backfills as it starts,
  before it answers requests. The migration is forward-only. After the upgrade, a 0.2.0 binary
  refuses to start on the database. Back up the database first, as for any migration
  ([Schema migrations](docs/migrations.md)).
- **A date search reads one day of the index past each end of its value, not two.** A stored time
  is at most 14 hours from the day that its text names, so one day holds every match.
  `Observation?date=2019-10-03` reads 331 index rows in place of 483, and takes 12 ms in place of
  17 ms.

## [0.2.0] - 2026-12-23

### Added

- **MCP protocol 2026-07-28.** `/mcp` answers a request that names `2026-07-28` in its
  `MCP-Protocol-Version` header and `_meta`, with no session. It serves `server/discover`, the
  tools, the resources, and `subscriptions/listen`, whose stream carries
  `notifications/resources/updated` for the URIs it names. Claude Code connects in this version.
  The 2025 versions and their sessions work as before. See
  [Transport and sessions](docs/mcp.md#transport-and-sessions).
- **MCP events.** In protocol `2026-07-28`, `/mcp` offers the events extension
  (`io.modelcontextprotocol/events`) with one event type, `fhir.resource.changed`. A client gets
  the event on an `events/stream` stream or with `events/poll`, and gives it to the agent. Event
  streams and listen streams have the scopes, audit, and limits of a session. See
  [Events](docs/mcp.md#events).
- **Conditional references in a transaction.** A reference in a transaction Bundle can be a search,
  such as `Practitioner?identifier=http://hl7.org/fhir/sid/us-npi|9999984591`. The server stores
  the reference to the one resource that the search finds, and answers `412` when it finds none or
  more than one. Synthea writes its transaction Bundles this way. Before, the server refused them
  with "must be a relative reference". See [Resource ids](docs/fhir-api.md#resource-ids).
- **Go client: `WithHTTPClient` and `Watch.Updates`.** `WithHTTPClient` sets the HTTP client that
  dials `/sync` and makes REST calls. `Updates` gives the number of results that the server has
  sent for a live query.

### Changed

- A `/mcp` request in a protocol version that the server does not speak now gets the error
  `-32022`, with the supported versions in `data.supported`. Before, it got `-32600`.
- **Tenants share a package from a directory, a `.tgz`, or the registry.** The first tenant that
  installs a package stores it once for the database. Each other tenant that installs the same
  files links to that copy in milliseconds, and keeps the compiled catalog that tenants share.
  This also applies to packages given to every tenant with `--package`. Before, each tenant
  stored its own copy and compiled a catalog of its own, which took 5 to 10 s and about 40 MB for
  each package. See [How long a new tenant takes](docs/clustering.md#how-long-a-new-tenant-takes).
- **One package version can have several shared copies.** A package with the same version and
  other files gets a shared copy of its own, which tenants with the same files share. Before, that
  tenant stored a copy for itself alone and compiled a catalog of its own.
- **A tenant reads only the shared packages it has.** Row-level security now hides the
  definitions, terminology, search parameters, and expansions of a shared package from a tenant
  that does not have it. Before, every tenant could read every shared package.
- **Removing a tenant removes the shared packages that only it had.** Before, its packages stayed
  in the database. The tenant that a host makes to get ready for new tenants keeps them.
- **A new tenant with an extra package compiles no catalog.** The process kept at most 2 compiled
  catalogs, and a tenant with an extra package passes through 3. So each such tenant compiled 2
  catalogs again, 4 to 10 s. A catalog that a tenant holds now does not count toward the 2.
- **A list of packages loads the catalog once.** A tenant opened with several packages loads its
  catalog after the last one, not after each.
- **Large code systems stay in memory together.** The cache of code systems read on use holds
  32 MB, not 8 MB. ICD-10 and ICD-11 fit together, so a caller that uses both does not read
  and index one again on each change.

### Fixed

- **A search with several parameters reads the narrowest of them.** `Patient?active=true&general-practitioner=Practitioner/x`
  read every active patient, and `Observation?code=...&patient=...` every Observation with that code,
  because the parameter that came first chose the index. The server now counts a few index rows of
  each parameter and reads the one that holds the least. A live query of such a search also ran again,
  and pushed an unchanged result, for a write to any active patient. Now it runs again only for a
  write to a resource that the narrowest parameter finds. The matches, their order, the pages, and
  the total stay the same. A date, number, or quantity does not narrow a search that also has a
  token, a reference, or a string.
- **A burst of commits no longer ends a live query.** When commits kept landing on what a live query
  reads, the server gave up after 8 runs and sent `QueryFailed` with the code `transient` and the text
  `query stayed stale`. Now the query stays open, and the client gets the result after the last
  commit. The same applies to a query that is added during a burst, and to replicas. See
  [Bursts of writes](docs/sync-protocol.md#bursts-of-writes).
- **A burst of commits no longer ends an MCP watch.** While commits kept landing on what a watched
  URI reads, `resources/subscribe`, `subscriptions/listen` and `events/stream` could answer
  "kept changing", and a URI that was already watched was let go: an event stream ended with "can no
  longer be read", and a session got one last notification. Now the watch stays, and the client is
  told of the last commit.
- **An MCP session tells of a change though its stream closed.** When the `GET /mcp` stream closed
  before it took a notification, the notification was lost. It is now sent on the session's next
  stream.
- **With SMART off, discovery names no authorization server.** `/.well-known/oauth-protected-resource`
  (also under `/mcp`), `/.well-known/oauth-authorization-server`, and
  `/.well-known/smart-configuration` answer `404`. Before, they answered `200` and named `/oauth/*`
  endpoints that answer `404`. An MCP client such as Codex then started a sign-in that failed. A
  tenant that trusts another authorization server still names it. See
  [Authorization](docs/mcp.md#authorization).
- **A small page of a search reads its resources in one query on Postgres.** A search with one
  parameter and a `_count` of 100 or less, such as
  `Patient?general-practitioner=Practitioner/x&_count=100`, sent one query for each resource of the
  page. On a local Postgres, a page of 40 now takes 3.6 ms instead of 15.6 ms, and the difference is
  larger when the database is further away. The resources that a `_revinclude:iterate` rule finds
  for one resource are also read in one query. SQLite is as fast as before. The matches, their
  order, the pages, and the total stay the same.
- **Subscriptions keep up with writes, and a late notification is not lost.** Each write is judged
  as of its own commit, chained parameters and `_has` included. Before, it was judged on the
  database at the time of delivery, so a resource that had changed again by then sent nothing.
  Delivery matches only what a commit wrote, once for all Subscriptions with the same criteria, and
  takes several commits at a time when it is behind. Before, it ran the whole search for each
  Subscription and each resource. A database error during delivery is tried again and no longer
  drops the commit. `_count` and `_summary` in the criteria no longer limit what is notified. See
  [Subscriptions](docs/fhir-api.md#subscriptions).
- **A Subscription endpoint that hangs no longer delays the others.** Each Subscription's `rest-hook`
  notifications and retries are sent apart from the rest, and endpoints that are failing use at most
  half of the senders. Before, an endpoint that did not answer held up the next notifications of
  every Subscription, by five seconds for each attempt.
- **A new tenant gets a package's Questionnaires on a shared database that was upgraded from
  0.1.1.** In the shared Postgres layout, 0.1.2 gave a new tenant the copy of a package that 0.1.1
  stored, which has no Questionnaires. Now a new tenant gets a second shared copy of the package,
  with its Questionnaires. A tenant that already has the package keeps the copy it has.

### Upgrading

- The shared layout gets migration 7. Upgrade every process of a deployment together. A process
  of 0.1.2 or earlier that is still running fails to install a package that has two shared copies.

## [0.1.2] - 2026-12-20

### Added

- **A tenant can trust another authorization server.** `POST` and `PATCH /admin/tenants/{name}`
  take `smart_trust`: the issuer, its key set, the audience, and the endpoints, scopes, and
  capabilities to name in discovery. `null` removes it. The tenant accepts the issuer's RFC 9068
  JWT access tokens (`RS256`, `ES256`, or `EdDSA`) and enforces their `scope`, `patient`, and
  `fhirUser` as it enforces its own tokens, over REST, `/sync`, and MCP. The audit trail records
  their `client_id` and `sub`. Discovery and the CapabilityStatement name the trusted server. A
  token that fails a check gets `401`, also on a tenant with SMART off. Such a tenant serves a
  request with no token as before. See
  [A trusted authorization server](docs/clustering.md#a-trusted-authorization-server).
- **A package's Questionnaires are kept and resolved.** A package install keeps its Questionnaires, and
  the install log counts them. A completed `QuestionnaireResponse` and `$validate` find a package's
  Questionnaire by `url|version`, or by `url` alone for the latest version. Before, they refused the
  response with "questionnaire … was not found". A stored Questionnaire with the same `url|version`
  wins. See
  [Checking a completed QuestionnaireResponse](docs/fhir-api.md#checking-a-completed-questionnaireresponse).

## [0.1.1] - 2026-12-20

### Fixed

- **A required item in an absent or disabled group is no longer required.** In a completed
  `QuestionnaireResponse`, a required item nested in a group is required only when the response
  has that group. When `enableWhen` disables an item, all of its descendants are disabled too, as
  FHIR R4 says. Before, ReFHIR refused such a response with "required item is missing an answer".
  Each instance of a repeating group now needs its own answer to a required item.
- **`QuestionnaireResponse/$validate` checks the response against its Questionnaire.** It reports
  the same issues that a create refuses, such as an unknown `linkId` or a missing required answer.

## [0.1.0] - 2026-12-19

### Security

- **A client assertion's audience is always checked** (CVE-2026-25537). A SMART backend client
  signs a JWT addressed to the endpoint it calls. When its `aud` was not a string (a number, say),
  jsonwebtoken treated the claim as absent and skipped the audience check, so an assertion made
  for one endpoint could be used at another. `exp`, `iss`, `sub` and `aud` are now required, and
  an assertion whose claims are the wrong type is refused with `401 invalid_client`. Signing it
  still takes the client's own private key.
- **The TypeScript client needs ws 8.23.3 or later** (the fix is in 8.23.0), which stops a server
  from exhausting the client's memory with automatic pong replies.
- **The SMART Health Links host takes hono 4.13.27 and @hono/node-server 2.1.13 or later** (the
  fixes are in 4.13.16 and 2.1.6). They fix middleware that `mount()` or some encoded paths could
  skip, form validation skipped for some multipart requests, a backslash read as a path separator,
  and a crash on a reset connection during a WebSocket upgrade.
- **ReFHIR takes rsa 0.10**, whose arithmetic runs in constant time, which ends the Marvin timing
  attack (RUSTSEC-2023-0071, CVE-2023-49092). ReFHIR never signed or decrypted with rsa, only made,
  stored and published the SMART signing key, so it was not exposed, but no longer carries the
  exception. Keys stored under `REFHIR_SIGNING_KEY_PASSPHRASE` by earlier releases still open.
- **ReFHIR takes jsonwebtoken 12** (GHSA-h395-gr6q-cpjc, fixed in 10.3.0), on its pure-Rust
  crypto. The claim checks of the client assertion already closed the hole this advisory describes;
  the library now refuses a mistyped claim itself too.
- **A token's scopes hold for everything a request runs, not only its URL.** Batch and transaction
  entries, GraphQL, compartment searches, `_include`/`_revinclude`, `_has`, chained parameters,
  `If-None-Exist` and conditional updates and deletes are each checked against the scopes for
  what they read or write, so a token for one type can no longer reach another through them.
  A scope limited by a query (`user/Observation.rs?category=…`) limits reads and searches to what
  that query finds, and is refused for writes. `$meta-add` and `$meta-delete` need update.
  The query limit also holds for the resource `$everything`, `$document`, `$summary`,
  `$health-cards-issue`, `$meta` and `$validate` run on, and for what a document, summary, health
  card, `$everything` page or form (`$populate` and the other SDC operations) gathers. Before, those
  checked the type alone. A query that names ids (`?_id=p2`) now finds only those ids: before, a
  read of any other id matched it.
- **A patient token cannot read another patient's old version.** `vread` and instance history
  check every version they return, so a resource moved from one patient to another does not
  show the first patient's data to the second.
- **Deeply nested XML, FHIRPath and CQL are refused rather than crashing the server.** Each
  parser stops at a fixed depth (XML 128 elements, FHIRPath and CQL 64 levels), and FHIRPath
  string functions (`&`, `+`, `replace`, `replaceMatches`) refuse to build a string over 1 MiB.
- **Subscriptions are held to their writer's scopes, and rest-hooks reach public addresses only.**
  Writing a Subscription, or opening its `$websocket`, needs search without a query limit of all
  its criteria reach; a patient token may do neither. A rest-hook connects only to public
  addresses, checked as it connects, so it cannot be pointed at a cloud metadata service, an admin
  port or the database; `[features] subscription_private_endpoints = true` allows private
  receivers. A failed delivery is recorded as "could not be reached", "not a public address" or
  the HTTP status rather than the transport error. Deliveries to different Subscriptions run side
  by side, and a `$websocket` client 1,024 notifications behind is let go.
- **An export holds only what its caller may read, and only that caller fetches it.** `$export`
  writes the types the token may read in full, records the client and user that started it, and
  answers 404 to anyone else polling or fetching it. One caller may start 20 an hour, finished
  files are removed after a day, and the file is streamed.
- **Binary content is served so it cannot run, and `securityContext` is enforced.** Content
  comes with `X-Content-Type-Options: nosniff` and `Content-Security-Policy: sandbox`, and HTML,
  XML, SVG, script and PDF as attachments. A Binary whose `securityContext` names a resource is
  read, changed and found by search exactly as that resource may be, in transactions too; a
  patient token reads one whose context is in its compartment. That holds on every way to a
  Binary (#90): a transaction's `GET` entries, read or search; conditional create, update and
  delete, judged on the Binary they match; a patch, judged on what it would store; adding or
  reading its tags; a type's `_history`; a `$document` or `$summary` that refers to one; and
  `$export`.
- **A tenant host follows `x-refhir-tenant` only when the path and host name name no tenant.**
  Behind a proxy that passed headers on, a client could add it to reach a tenant the proxy would
  not send it to.
- **The admin API is harder to reach and to guess.** With `admin_bind` it is served only on that
  listener; the host's `/healthz` lists tenants only there or with the admin token; 60 wrong
  admin tokens in a minute shut the admin API for the rest of it; and the admin token must have
  16 characters or more.
- **An all-tenants host will not run as a role that bypasses row-level security** unless
  `[tenants] allow_row_security_bypass = true`. The cluster compose file now connects as an
  ordinary role that owns the database.
- **The audit trail cannot be edited in place on Postgres, and can be put out of ReFHIR's reach.**
  `UPDATE` on `audit_log` is refused, and the hash chain is checked a minute after start and then
  daily, with a break logged as an error. Only the table's owner may delete, truncate or unprotect
  audit rows: run ReFHIR as a role that does not own the tables (`refhir migrate --apply` as the
  owner first) and nothing that takes the server over can rewrite the trail. The cluster compose
  file now does this; such a server's retention keeps audit rows for the owner to delete.
- **Introspection says less.** A refresh token is described only to its own client, as
  `token_type: refresh_token`, and a caller with only a bearer token may introspect only its own
  client's tokens.
- **A signed-in patient is always their own launch patient.** Someone whose `fhirUser` is a
  Patient is never shown the patient picker, whatever `patient_from_fhir_user` says.
- **No request builds an unbounded answer.** A search or history page holds at most 1,000 matches
  whatever `_count` asks (with a `next` link for the rest), GraphQL lists get the server's page,
  and `$everything` is paged with `_count`, `_offset` and a `next` link.
- **`$install` installs only from the package registry.** A version such as `1.tgz` was read as a
  file on the server.
- **The server will not start without SMART on an address other than loopback** unless
  `[server] allow_unauthenticated = true` (`REFHIR_ALLOW_UNAUTHENTICATED=1`) says a gateway in
  front decides who gets through. Without SMART anyone who reached it could read, change and
  delete every resource, and nothing said so.
- **The SMART Health Links host believes `X-Forwarded-For` only from its proxy.** `TRUSTED_PROXIES`
  names it (loopback and private ranges when unset), and the documented `docker run` publishes on
  `127.0.0.1`.
- **A link host's rate limits and wrong-token shut-out count an IPv6 caller by its `/64`,** and a
  shut-out is never forgotten to make room for new callers.
- **A link host limits what one client keeps:** 1,000 live links and 1 GiB by default
  (`MAX_LIVE_LINKS`, `MAX_STORED_BYTES`, or per client), refused with `429` and `413`.
- **The link host's compose files no longer pass `/admin/*` and `/metrics` on from the internet.**
- **`RECORD_CLIENT_INFO=false` also keeps addresses and recipient names out of the link host's
  logs and events,** and the guide's example script gives a link the expiry the host allows.

### Added

- **A write can rest on what queries returned, and is refused if they changed** (commit-time
  revalidation, #94). A write carries assumptions, each a query (`udfPath` and `args`, as a live
  query names it) and the fingerprint of the result the client relied on: in the
  `X-Refhir-Assumptions` header over REST, or `assumptions` on a `/sync` `Mutation`. The server runs
  each query again in the write's own transaction and refuses the write with `412` (`conflict`,
  naming the query) if a result changed, which catches a resource that newly joins a result, like
  an allergy recorded while an agent decided to prescribe. A commit into what the queries read,
  between the check and the write's commit, makes the write run again, so there is no window.
  Queries run with the caller's scopes and compartment. `[server].max_assumptions`
  (`REFHIR_MAX_ASSUMPTIONS`, 16 by default) limits how many one write carries. A search that names
  no `_count` is held to 1000 matches. Each is metered as a search and recorded in the audit trail
  as a search by the caller, beside the write. A `batch` Bundle cannot carry them.
- **The TypeScript and Go clients take assumptions from live queries.** `watch.assumption()`
  (TypeScript) and `Watch.Assumption` (Go) capture what a live query holds when a decision is made,
  and `create`, `update`, `delete`, `transaction` and `mutate` take them: `{ assume: [basis] }`, or
  `refhir.Assume(basis)` in Go. `fingerprint` computes one for a result read some other way.
- **A de-identified view.** `_deidentify=true` on a read, a search, `$everything`, history, a
  batch, a `/sync` live query or an MCP connection answers without who the record is about: names,
  contact details and photos are removed, addresses keep only their state and country, a date of
  birth keeps its year, identifiers become pseudonyms that hold within one answer (or one live
  query), and free text is left out. Codes, values, units, dates of care and references are kept.
  Each resource is labelled `REDACTED`/`PSEUDED` and `SUBSETTED`. Searches by what the view hides,
  `$match`, `$export`, transactions and Subscriptions are refused. The `deidentified` SMART scope
  holds a client's tokens to the view everywhere. `[deidentify]` in the configuration file changes
  the policy. The view hides who a record is about from its reader; it keeps dates of care and
  resource ids, so it is not anonymous data or HIPAA Safe Harbor de-identification. See
  [FHIR API](docs/fhir-api.md#de-identified-view).
- **An MCP endpoint at `/mcp`** for AI clients (Streamable HTTP): `fhir_read`, `fhir_search` and
  `fhir_everything` tools, `fhir://` resources a client can subscribe to and is told of when they
  change, and the same tokens and scopes as REST, with RFC 9728 metadata for clients that sign in.
  Writes are off; with `[mcp] writes = true` and `write_types`, write tools are offered that need
  approval, validate first (`dryRun`), label what they write `AIAST` and record a Provenance
  naming the connection. Each tool call is audited as the operation it ran, and a refused one as
  a refusal. A session may hold `max_watches` subscriptions and a caller `max_sessions_per_caller`
  sessions. See [MCP](docs/mcp.md).
- **Stale-safe writes.** Every MCP read returns the `Type/id@versionId` basis of what it returned,
  and an MCP write or a `/sync` mutation that gives `_basis` is refused with `409` and the names of
  what changed when any of it has changed since. The check runs inside the write's transaction. MCP
  writes need a basis unless `[mcp] require_basis = false`.
- **`refhir migrate --apply`** brings a Postgres database to this build's schema and exits, for a
  deployment where one role owns the schema and the servers connect as another.

### Changed

- **The Go client's writes take options last**: `Create`, `Update`, `Delete`, `Transaction` and
  `Mutate` end in `...WriteOption`. Calls compile as before, but an interface of your own that
  lists the old methods (a mock, say) no longer matches `*Client`: add `opts ...refhir.WriteOption`
  to it.
- **A REST request with `X-Refhir-Assumptions` is refused where assumptions are not checked.** Only
  writes check them, so a read, an operation or GraphQL that carries the header answers `400`
  rather than running as if it had none.
- **The Go client needs Go 1.27 or later** (it needed 1.23), and takes coder/websocket 1.8.17.
- Requests the scope checks above refuse used to succeed: a conditional `PUT` now needs search of
  its type as well as update (and create when it may create), a batch or transaction entry needs
  the scopes its own URL would, and a Subscription needs search of what it matches.
- `_count` above 1,000 gets 1,000 and a `next` link; `$everything` answers a page at a time (the
  server's page size unless `_count` says otherwise); GraphQL lists are paged the same way.
- **Without SMART, a bind other than loopback refuses to start.** This includes the container
  image, which listens on `0.0.0.0`: run it with `-e REFHIR_ALLOW_UNAUTHENTICATED=1` (and publish
  the port on `127.0.0.1`), or turn SMART on. Behind a gateway that authenticates, set
  `[server] allow_unauthenticated = true`; the Helm chart's value is `server.allowUnauthenticated`.
- `GET /export/{id}` and its file answer only the client and user that started the export.
- The host's `/healthz` shows only `status` and `role` without the admin token.
- With `admin_bind` set, `/admin` on the public listener is `404`.
- An all-tenants host as a superuser or `BYPASSRLS` role, or with an admin token under 16
  characters, refuses to start.
- Postgres databases move to schema version 4 (6 for the shared layout). The migration takes
  `UPDATE`, `DELETE` and `TRUNCATE` on `audit_log` back from every role but the table's owner.

## [0.0.15] - 2026-12-16

### Added

- **SDC `weight()` and the FHIRPath aggregates `sum()`, `min()`, `max()` and `avg()`.**
  `answer.value.weight()` (also `ordinal()`, its name before SDC 3.0) gives an answer's score: the
  Coding's own `itemWeight` or R4 `ordinalValue` extension, or that of the matching `answerOption`
  in `%questionnaire`. So `%resource.item.answer.value.weight().sum()` totals a PHQ-9 or GAD-7.

### Changed

- **Large transaction bundles are faster again.** A 1,000-entry transaction of Schedules, Patients
  and Slots on PostgreSQL takes about 0.64 ms per entry, from 0.88, and one of `PUT Slot` about
  0.38 ms, from 0.55. Validating and indexing each resource copies much less: element definitions
  are no longer copied for every node, and index and type names are made once and shared.
  Validation answers and index rows are unchanged.

### Fixed

- **A versioned canonical finds that version.** A QuestionnaireResponse whose `questionnaire` is
  `url|version` was refused on write with "questionnaire … was not found", and so were `$extract`,
  `$populate`, `$assemble` and `$next-question` given one. Now `url|version` is the Questionnaire
  with that url and that version (FHIR R4 canonical references), and a completed response is
  checked against that version. A canonical with no version means the latest: versions made of
  numbers order as numbers (`10` after `2`), others by when they were written. An unknown version
  is still not found. `$populate` now names the form it filled as `url|version` when it has one.
- **Definition-based `$extract` writes repeating elements as arrays.** `Patient.name`,
  `HumanName.given`, `Patient.telecom` and any other element whose definition allows more than one
  were written as single values, so ReFHIR refused the Patient it had just extracted. Now
  extraction follows each element's cardinality: several items naming `Patient.name.given` add to
  one array, and a second item naming a single element such as `Patient.telecom.value` starts a
  new ContactPoint.
- **`answer.value` reads a QuestionnaireResponse answer in SDC expressions.** In a
  `calculatedExpression` (and every other SDC expression), `%resource.item.answer.value` found
  nothing, so a form's score added up to 0. `%resource` and `%questionnaire` are now typed as the
  resources they are, so `value` is the choice element `value[x]` (`valueCoding`, `valueInteger`,
  ...) with its type for `ofType()` and `is`, as FHIRPath on FHIR says. Where no model is loaded
  (the WebAssembly behavior export), a choice element is found by its FHIR JSON name.
- **FHIRPath `|`, `union()`, `distinct()`, `isDistinct()`, `subsetOf()` and `supersetOf()` compare
  with `=`.** They compared with `~`, so items that are equivalent but not equal counted as the
  same: `(1.5 | 2)` was `1.5` alone, because equivalence rounds to the less precise decimal,
  `'a' | 'A'` was one string, and `(1.5).subsetOf(2)` was true.

## [0.0.14] - 2026-12-08

### Changed

- **An `If-Match` that no longer matches is a `412 Precondition Failed`,** as FHIR R4 says. It was
  a `409 Conflict`. The `OperationOutcome` code is still `conflict`, so `/sync` clients see no
  change. A `meta.versionId` in the body that does not match is still a `409`, and so is a write
  the server gave up retrying.

### Fixed

- **A Bundle entry's `request.ifMatch` is checked.** It was ignored, so a `PUT` or `DELETE` with a
  stale version was saved: two clients that each read a Slot and booked it in a transaction both
  succeeded. Now a stale `ifMatch` fails the entry with `412`. In a `transaction` that fails the
  whole bundle and nothing is written; in a `batch` only that entry fails, with a `412` response
  entry. This holds for bundles sent over `/sync` as well. `PATCH` entries in a `batch` are checked
  the same way. The check uses the version the transaction has already read, so it adds no round
  trip to storage.
- **A plain `DELETE` honours `If-Match`** (and `{Type}/delete` over `/sync` takes `ifMatch`), as a
  `PUT` and `PATCH` already did.
- **`_summary=count` returns no `next` link.** A count has no matches to page through, but a count
  search over more matches than one page answered with a `next` link, and following it gave another
  empty page with another `next` link. Now the answer has the `total`, no entries and only a `self`
  link, and the server's default page size is no longer added to it.

## [0.0.13] - 2026-12-08

### Changed

- **Large transaction bundles are much faster.** On PostgreSQL a transaction cost 20 to 25 ms for
  each entry, so a bundle of about 1,450 `PUT Slot` entries took half a minute and a client that
  waited 30 seconds gave up before it was answered. A transaction of a thousand `PUT` or `POST`
  entries now takes about half a millisecond an entry. Its rows are written in a few statements
  instead of one for each row, every resource its entries write or refer to is read in one request,
  and three steps that grew with the square of the number of entries no longer do. What a bundle
  writes, the versions and history it makes, the errors it answers, and what `/sync` and
  subscriptions see are as they were: a transaction is still one commit, made before it is
  answered.
- **Validating and indexing a resource are faster,** for every write. Validation no longer compiles
  a pattern for each value it checks, and FHIRPath reads a resource where it is instead of copying
  it for each expression. A `batch` is faster with it, from about 45 to about 5 ms an entry; it is
  still committed one entry at a time, so it waits on the database for each.

### Security

- **serde_json is 1.0.157** (it was 1.0.151), for RUSTSEC-2026-0650: a JSON body built around the
  key `$serde_json::private::RawValue` got past the parser's nesting limit, so one request could
  overflow the stack and stop the server. Any client that can send ReFHIR a body could do it. The
  update also fixes RUSTSEC-2026-0649 and RUSTSEC-2026-0659.

## [0.0.12] - 2026-11-27

### Changed

- **Under `--references fhir`, a `#id` reference must name a contained resource.** Before, any
  reference starting with `#` was accepted under `fhir`, whether or not the resource held anything
  with that id. It is now a `400` under either policy unless a contained resource has that id and is
  of a type the element may point at.

### Fixed

- **A reference to a contained resource is accepted.** `"subject": {"reference": "#p"}` with a
  Patient `p` in the resource's `contained`, as R4 allows, was refused under the default `strict`
  policy with "must be a relative reference". It is now accepted under `strict` and `fhir` when a
  contained resource has that id and is of a type the element may point at, and refused when none
  does. A contained resource nothing refers to is still refused (dom-3), and so are two with one id
  and one with no `resourceType`. The references inside a contained resource are checked as if it
  were written by itself, `strict` included; a bare `#` from one names the resource that holds it.
  `contained` is kept as it was sent; a `#id` reference is not a search value of its own, so a
  search for `Patient/p` does not find it and `_include` adds nothing for it.
- **A contained resource with `contained` of its own is refused (dom-2).** In FHIRPath, a resource
  in `contained`, `Bundle.entry.resource` or `Parameters.parameter.resource` was read as the
  abstract `Resource`, which has none of its elements, so `contained.contained` was always empty
  and dom-2 never failed. Such a resource is now read as the type it names, and `ofType` and `as`
  still take it for a `Resource` (and a `DomainResource`, unless it is a Bundle, Binary or
  Parameters).
- **Two writes to one resource at once both succeed under load.** A write that lost to another
  retried at once, before the other had been published, so it read the same snapshot and lost to
  the same write again; when the store was slow, all four retries were used up in microseconds and
  the client got a `409`. A retry now waits for the write it lost to be published first.

## [0.0.11] - 2026-11-27

### Fixed

- **A free-text answer to an `open-choice` question is accepted.** R4 `open-choice` takes a Coding
  from the item's `answerOption`s or free text in `valueString`; a completed QuestionnaireResponse
  answering one in the patient's own words was refused with "answer is not an allowed option". A
  `choice` item still takes only its options, and so does a coding answered to `open-choice`. The
  rule is the same over REST and `/sync`, with a contained or a canonical Questionnaire.
- **A coded answer is its option whatever its `display`.** An answer was compared with an
  `answerOption` as a whole, so a `valueCoding` with the option's system and code but another
  `display` (or none) was "not an allowed option". A Coding now matches on `system` and `code`, and
  on `version` when both name one.
- **A `choice` item can have integer, date, time and Reference options.** Every answer to one was
  refused with "answer type does not match the item"; a `choice` answer may now be any type R4
  allows in `answerOption.value[x]`, and must still be one of the options.
- **A `RiskAssessment` prediction without a probability is accepted.** ras-2,
  `probability is decimal implies (probability as decimal) <= 100`, failed when there was no
  probability. In an R4 invariant, a type test of nothing (`{} is T`) is now `false` where it is an
  operand of `and`, `or`, `xor` or `implies` (as the HL7 validator has it), so the guard holds;
  anywhere else it is still empty, as FHIRPath 2.0.0 says.
- **A required Reference may be display-only.** An element such as `Composition.author` needed a
  `reference` in it ("Composition.author.reference is required"), though R4 `Reference.reference`
  is 0..1. Any Reference now meets it, one with only a `display` or an `identifier` included; this
  applied to every resource with a required top-level Reference. A missing element is refused with
  "{Type}.{element} is required".

## [0.0.10] - 2026-11-24

### Added

- **A tenant's packages can be changed after it is made.** `PATCH /admin/tenants/{name}` takes
  `packages`, the list `POST /admin/tenants` takes: what is new or newer in it is installed in the
  tenant while it serves (a newer version replaces the older, the same version is skipped), and the
  list is kept in the tenant's settings. A package that cannot be read is a `422` and changes
  nothing. Before, a tenant's packages were set only when it was made.

### Security

- **`url` is 2.5.9** (it was 2.5.8), for RUSTSEC-2026-0592: `Url::origin()` on a `blob:` URL nested
  deeply enough overflows the stack.

## [0.0.9] - 2026-11-20

### Added

- **`Binary` as FHIR R4 has it.** A `Binary` can be created or updated with the file itself as the
  body: its `Content-Type` becomes `contentType` and `X-Security-Context` becomes `securityContext`.
  A read whose `Accept` names a type that is not a FHIR format, with no `_format`, returns the file
  with its own `Content-Type`. Before, such a create was a `400` (`invalid JSON`) and such a read
  returned the resource.
- **`[server].max_request_bytes`** (`REFHIR_MAX_REQUEST_BYTES`): one limit on a request's size for a
  server, a replica and every tenant of a host, 32 MiB by default.

### Changed

- **A tenant host takes requests up to 32 MiB**, the same as a single server. Before, a request to a
  tenant above 2 MB was refused (a 10 MB file is about 13.4 MB as JSON), as was one a replica
  forwarded. Above the limit the answer is now a `413` with an `OperationOutcome` (`too-costly`) on
  every path, and a `/sync` mutation above it gets a failed `MutationResponse` with that outcome
  instead of a socket that closes.
- **`_format` wins over `Accept`** when they ask for different formats, as FHIR has it.

### Fixed

- **A host with many tenants no longer exits when its writer lease check is slow.** The session
  that holds the tenants' leases checks them every 2 seconds and gives each check 5 seconds. A check
  that ran out of time, on a busy machine or behind a lock, made the host exit (`writer lease lost,
  exiting: ... db error`) though the session and its leases were intact. It now checks again on the
  next tick. A session that really fails is replaced, and each lease taken back on the new one where
  no other process has taken it in between; the host exits only when it cannot open a session at
  all. The reason it logs now carries the database's own message.

## [0.0.8] - 2026-11-13

### Added

- **A tenant of `refhir --all-tenants` can have an address of its own.** Before, a tenant's address
  came only from the host's `[tenants] public_url` template, with `{tenant}` standing for its name,
  so a tenant served by a gateway at an address no template could make (one with an `_`, which a
  tenant name cannot hold) named the wrong address in its SMART discovery, its token issuer and
  audience, its links and the `iss` of its Health Cards, and its cards could not be verified.
  `POST /admin/tenants` now takes an optional `public_url`, and `PATCH /admin/tenants/{name}` sets
  or changes it (`{"public_url": "https://gw.example.com/fhir/acme_1"}`; `null` goes back to the
  template). It is kept with the tenant, comes before the template wherever the tenant names its
  address, and a change is served from the tenant's next request by every process, with no restart.
  It must be an absolute `http` or `https` URL with no user name, query or fragment (its trailing
  slash is dropped); one that is not is a `400`, and one another tenant is reached at is a `409`,
  and nothing is created or changed. How a request
  finds its tenant does not change. `GET /admin/tenants/{name}` reports the address in effect as
  `public_url` and the tenant's own as `settings.public_url`. Health Cards issued before an address
  changes still name the old one as `iss`. A process of an earlier release cannot read a tenant
  that has one, so upgrade every process before setting it. See
  [a tenant's own address](docs/clustering.md#a-tenants-own-address).

### Changed

- **Building ReFHIR from source needs Rust 1.89** (it was 1.88). `rust-toolchain.toml`, the
  workspace `rust-version` and the image's build stage say 1.89. The SQLite update below needs
  `rusqlite` 0.41, which needs Rust 1.89.

### Security

- **The SQLite built into ReFHIR is 3.54.1** (it was 3.46.0), for RUSTSEC-2026-0459
  (CVE-2026-119375). An earlier SQLite can return memory it never filled in when it opens a
  database file together with a `-wal` file whose page size differs, so ordinary queries can read
  stale bytes from the process. It needs a pair of files someone else wrote, so a server is exposed
  only if someone it does not trust can write its SQLite database or its `-wal` file.

## [0.0.7] - 2026-11-05

### Added

- **`POST [base]/RelatedPerson/$match`: is this parent or carer already registered?** A system
  that registers a person for a patient had to search RelatedPersons by name, phone number, email
  address and identifier and score the hits itself. R4 defines `$match` on Patient only, so this is
  the same operation on RelatedPerson, with the parameters and the answer of `Patient/$match`
  (`resource`, `onlyCertainMatches`, `count`; a `searchset` Bundle, best first, with `search.score`,
  the `match-grade` extension and `match-evidence`), and its own CapabilityStatement entry,
  `https://refhir.dev/OperationDefinition/RelatedPerson-match`. `Patient/$match` is unchanged and
  still refuses a RelatedPerson. A RelatedPerson has no organization of its own, so `resource.patient`
  (`Patient/id`, required) says which: only the RelatedPersons of Patients with the same
  `managingOrganization` as that Patient are compared, and another organization's are never returned
  or counted. A carer's birth date is often not recorded, so the grades differ: `certain` for the
  same identifier, `probable` for the same name and the same phone number or email address (written
  any way: spacing and country code are ignored, as for Patients), `possible` for the same name. A full
  birth date that both have and that is the same raises the score, and one that differs is not a
  match. A RelatedPerson with `active` false is never returned. A `patient` that is missing, is not
  `Patient/id` or is not on the server is a `400`; so is a Patient whose `managingOrganization` is not
  `Organization/id`. More than 20,000 RelatedPersons of the organization sharing a name, number or
  identifier with the request (or 100,000 of every organization) is a `422` (`too-costly`). A token needs
  `RelatedPerson.rs` and `Patient.rs`, as the Patient is read for its organization. See
  [FHIR API](docs/fhir-api.md#finding-a-carer-or-parent-relatedpersonmatch).
- **`Patient/$health-cards-issue` answers signed SMART Health Cards over `/sync`, as it does over
  REST.** A `Mutation` with `udfPath` `Patient/$health-cards-issue` and `{"id": ..., "resource":
  <Parameters>}` answers the `Parameters` REST answers: a `verifiableCredential` for each card,
  signed with the server's (or tenant's) key under the same `kid` and naming the same `iss`, and a
  `resourceLink` for each resource at the same address. REST and `/sync` now sign through one
  function. On `--all-tenants` it is the tenant's own issuer and newest key, including after a
  rotation while the socket is open. A server or tenant with no Health Cards key answers REST's
  `not-supported` `OperationOutcome` in the `MutationResponse`. With SMART on it needs the read scope
  REST needs, and a patient-scoped token is issued only its own patient's cards.

### Changed

- **`/sync`: a live query of `Patient/$health-cards-issue` is refused** with a `QueryFailed` whose
  `code` is `not-supported` (a new code in the [query failure codes](docs/sync-protocol.md#query-failure-codes)).
  Each run signs a new card, so a subscription would issue one on every write to the patient's
  record. Before, with SMART off, an `Add` of it was accepted and pushed the unsigned selection of
  the record, and a `Mutation` of it answered that selection; with SMART on, both were refused as
  `unsupported operation`, with `code` `invalid` for the `Add`.

## [0.0.6] - 2026-11-04

### Added

- **A tenant of `refhir --all-tenants` can name an issuer for its SMART Health Cards, and replace
  its signing key without ending the cards the old key signed.** `health_cards` on
  `POST /admin/tenants` is now `true`, `false` or an object, `{"enabled": true, "issuer":
  "https://cards.example.com"}`, and `PATCH /admin/tenants/{name}` changes it on a tenant that
  exists: its cards then carry exactly that `iss` (trailing slash dropped; `https`, or `http` on
  loopback, with no user name, query or fragment, otherwise a `400` and nothing changes), served by
  every process of the deployment within moments with no restart. `POST
  /admin/tenants/{name}/health-cards/rotate` makes a new P-256 key that signs from then on and keeps
  the replaced key's public half in the tenant's key set for good (at
  `/t/{name}/health-cards/.well-known/jwks.json` and its host-name equivalent, each under its
  thumbprint `kid`, never a private member); it answers the new and the replaced `kid`. Replaced keys
  survive a tenant being deleted and restored. Both changes are recorded in the tenant's audit trail
  (`health-cards-settings`, `health-cards-rotate`: who, which tenant, which `kid`s; never a key).
  `GET /admin/tenants/{name}` reports `settings.health_cards` as an object and the `kid`s of the
  tenant's key set. Set an issuer only once every process runs this release: an earlier one cannot
  read it. [A tenant's issuer and keys](docs/health-cards.md#a-tenants-issuer-and-keys).

## [0.0.5] - 2026-11-04

### Added

- **One process can serve every tenant of a shared Postgres database, and tenants are created over
  HTTP.** `refhir --all-tenants` (with `[tenants]` settings) replaces a process, and a Kubernetes
  object, per tenant: each request is routed to its tenant by path (`/t/{tenant}/…`) or host name
  (`{tenant}.{domain}`), and each tenant keeps its own resources, SMART clients and keys, health
  card key, audit trail, `/sync` sessions, Subscriptions and export files, at its own public
  address (`Location` headers, Bundle links, SMART discovery and `/health-cards/.well-known/jwks.json`
  are per tenant). The tenants share one connection pool (each limited to a share of it), one
  session for all their writer leases, one connection for announcing commits and one for listening
  for them, so a process needs the pool plus three connections however many tenants it serves.
  Primaries, standbys and replicas work as before, tenant by tenant.
- **An admin API, with a bearer token of its own** (`REFHIR_ADMIN_TOKEN`, optionally on its own
  listener): `POST /admin/tenants` (idempotent; packages, `update_as_create`, SMART, health cards,
  limits), `GET /admin/tenants` and `/admin/tenants/{name}` (status, size, package versions),
  `DELETE /admin/tenants/{name}` (a soft delete with a grace period, an export of the tenant's
  resources first and a hook URL told afterwards), `POST /admin/tenants/{name}/restore`, and
  `GET /admin/metrics`. Every process of a deployment follows the tenant registry within moments.
- **Tenants that hold the same definitions share one compiled catalog in a process.** A process
  that serves many tenants kept a full copy of the catalog for each (tens of megabytes for the R4
  core); now every tenant given only the release's own packages holds the one copy, and a change a
  tenant makes (a package, a SearchParameter or terminology it writes) is made to a copy of its
  own, so it is never seen by another. The built-in terminology is stored once for the tenants
  of a database, like the release's packages (tenants made before keep the copy they have).
  `GET /admin/tenants/{name}` says whether a tenant holds the shared catalog (`served.shared_catalog`).
- **Per-tenant limits and metrics:** requests a second, storage in bytes and a share of the
  connection pool, and Prometheus counters labelled by tenant.
- `refhir tenant` gained `show`, `restore` and `purge`, and `create` takes a tenant's settings as
  flags; it changes the same registry the admin API does.

- **A health card's issuer can be an address of its own, and a replaced key can stay public.**
  `[health_cards] issuer` (or `REFHIR_HEALTH_CARDS_ISSUER`) is the `iss` of every card, in place of
  `[public_url]/health-cards`, for a clinic's own address or one address shared by many servers;
  it must be `https` (or loopback `http`) with no query or fragment, and the server does not start
  with one that is not. `[health_cards] extra_keys_file` (or `REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE`)
  is a JWKS file of public keys that the key set at `/health-cards/.well-known/jwks.json` publishes
  beside the signing key, so cards a replaced key signed still verify; a file with a private member
  is refused. Neither is set by default, and without them nothing changes. See
  [SMART Health Cards](docs/health-cards.md#an-issuer-of-your-own).
- **The SMART Health Links host manages its clients over an API, with no restart.** A host that
  several apps or projects share can now make a client for each and revoke it again while it runs.
  `POST /admin/clients` makes one (a name, the addresses it may call from, its limits, and the media
  types its links may hold) and answers a token that is shown once; `GET /admin/clients`,
  `GET`/`PATCH`/`DELETE /admin/clients/{id}` and `POST /admin/clients/{id}/rotate` list, read,
  change, revoke and rotate. They need the `ADMIN_TOKEN`. Clients are kept in the host's database
  (Postgres or SQLite, as links are), so a change is in force at once in every copy of the host.
  A revoked client, and a token that was rotated, are refused from that moment; `DELETE` takes
  `?endLinks=true` to switch off the client's live links too, 500 a call, repeated until `more` is `false`. `CLIENTS_FILE` still works for a small
  host: its clients are read at start, and a name in it cannot also be made over the API.
- **A client sees only its own links.** `GET /shl` lists the calling client's links, a page at a
  time, and a client reads the access list (`GET /shl/{id}/access`) of, and switches off, only the
  links it made, with its own token as well as the link's. Each link is now kept under the client
  that made it, and a database from before is brought up to date when the host starts, giving each
  link to the client named by who made it. See the
  [link host](link-host/README.md#who-may-make-links).
- **`allowedContentTypes` for a client**: the media types its links may hold, in addition to the
  host's `ALLOWED_CONTENT_TYPES`.
- **Who issues a health card.** [SMART Health Cards](docs/health-cards.md#who-is-the-issuer)
  now sets out the two ways to answer it, the server or tenant as the issuer (what ReFHIR does, and
  needs no change) and a key for each organization inside a tenant (not built), with what each
  costs and gives.

- **A client can outlive its token.** The Go and TypeScript clients take a token source
  (`WithTokenSource`, or a function as the TypeScript `token` option) that they ask for the first
  `/sync` upgrade, for every redial and for every REST call. The server ends a socket whose token
  expired, and the client dials again with a renewed one, so a service that holds live queries open
  for hours behind a gateway that issues short-lived tokens keeps its watches and its session. On a
  401 at a redial the client asks the source once more before it gives up; a second 401, a source
  that returns the token just refused, and a 403 still end the session, and an error from the source
  is retried with the dial backoff. `Bearer(token)` and a plain `token` string are a source that
  always gives the same token, so they behave as before. A token is renewed by redial: there is no
  message that replaces the token of an open socket.
- **`QueryFailed` carries a `code`.** It is the FHIR IssueType that applies (`deleted`, `not-found`,
  `forbidden`, `throttled`, `too-costly`, `invalid`, `transient`, `exception`), so a client can tell a
  watched resource that was deleted from a scope refusal, a rate limit or a cap without reading the
  text of `error`, which is still sent and still not a contract. The Go client returns it as a
  `*QueryError` from `Watch.Next`, and the TypeScript client as a `QueryError`.
- **A client can tell a mutation that was never sent from one in doubt.** `Mutate` on a Go client that
  is dialling again fails at once with `ErrNotSent` (`NotSentError` in TypeScript), and
  `Connected()` (`connected`) says whether it has a socket. A mutation lost with the socket fails
  with `ErrDisconnected` (`DisconnectedError`), which may have been applied. TypeScript `mutate` and
  `watch` take an `AbortSignal`.

### Changed

- `refhir tenant delete NAME --yes` now deletes with a grace period (7 days, `--grace` changes it):
  the tenant is not served from then on, and `restore` undoes it until the rows are removed. The old
  behaviour, which removes everything at once and refuses while a primary runs, is `--grace 0`.
- Shared databases get a fifth migration that adds the registry's `settings`, `deleted_at`,
  `purge_after` and `updated_at` columns. Existing tenants are served as they were.

- **The link host's `ADMIN_TOKEN` is `adminToken`, apart from `clients`.** A host started from its
  settings is unchanged, and `ADMIN_TOKEN` still makes links as the client `admin`. A host built in
  code from `createHost` that listed the admin token in `clients` should pass it as `adminToken`;
  only `adminToken` turns on `/admin/clients`. A `Store` now has the methods that keep clients
  and list a client's links, and the link host's database gets a migration (`002_clients`) that
  runs when it starts. A client name of the shape `cl_` and 22 characters is refused, as it is
  the id of a client made over the API.

- **A call whose caller gave up is not sent after a redial.** The Go client's session goroutine
  redials without reading its commands, so a `Mutate` or `Watch` made meanwhile used to wait and go
  out when the socket was back, whatever its context said; a caller that had timed out could not
  know the write was applied later. A command whose context has ended is now dropped unsent, and a
  `Mutate` made while the client dials again fails at once instead of waiting.

### Fixed

- **A tenant made on a `refhir --all-tenants` process took tens of seconds, and does not any
  more.** Every new tenant compiled the whole catalog twice (once for the state its search
  parameters had before their backfills, and again to expand the value sets that wait for another
  package), and read the whole prepared packages file, to pass over the packages it had already
  been given. A tenant with the release's packages now compiles nothing and does not read the
  file: it is linked to the packages stored for all tenants, finds the catalogs that were compiled
  before it, and has its search parameters and expansions copied. The process makes those ready
  when it starts: its primary makes a tenant of its own (`refhir-warm`, a name no one can have; it
  is never listed or served) in the background, opens it as any tenant is opened, and removes it,
  keeping the catalogs it compiled in memory for as long as the process runs (two more catalogs
  next to the tenants'). The first tenant of a database no longer pays for storing the packages,
  and the first after a restart no longer compiles. Measured on a laptop under load with the R4
  release (the 21.5 MiB prepared file): 17.6 s for each tenant after the first before, about 5 s
  now (0.5 s of CPU); the first tenant 38 s before. A tenant made with packages of its own
  compiles a catalog of its own, as before.
  [How long a new tenant takes](docs/clustering.md#how-long-a-new-tenant-takes) says what to
  expect. The process logs `compiled a catalog for tenants to share` whenever it compiles one, and
  `ready to make tenants` when it is ready. `[tenants] warm_up = false` (or
  `REFHIR_TENANTS_WARM_UP=0`) turns the warm-up off.
- **A data race in the Go client's `Watch.Close`.** A watch cancelled while its `Add` was still being
  sent read its id while the session goroutine wrote it. The id is now handed over under the watch's
  lock, and a query whose watch was closed first is never registered, so none is left running on
  the server.

### Documentation

- `Patient/$match` is available over `/sync`, as a `Mutation` with the REST `Parameters` as its
  `args`, on a server without SMART; the docs said it was not. With SMART on `/sync` still refuses it
  (and `$apply` and `$submit`), as it has no scope entry for them. The page also gives the argument
  shape of the terminology operations over `/sync` (flat names) and of instance-level operations such
  as `ChargeItemDefinition/$apply` (`{id, resource}`).

## [0.0.4] - 2026-10-27

### Added

- **`Patient/$match` can be limited to one organization, by the Patient sent.** One server holds
  many organizations' Patients, and `$match` compared the request with all of them: a clinic that
  asked about a person also got the same person's records at the other organizations, `count` could
  be filled by records that were not the clinic's, and `onlyCertainMatches` returned nothing for a
  person at two organizations that share an identifier, which is two certain matches. R4 gives
  `$match` no parameter for it, so the Patient in `resource` says it: when it has a
  `managingOrganization` (`Organization/id`), only the Patients whose `managingOrganization` is that
  reference are candidates, as `Patient?organization=` finds them in a search. The grades,
  `onlyCertainMatches` and `count` then apply to that set alone, and a `replaced-by` link is not
  followed to a Patient of another organization, nor through one. The `managingOrganization` is not
  compared: it is no evidence and changes no grade or score. One that is not `Organization/id` (a
  URL, a `#contained` reference, only an `identifier`) is a `400`; an organization with no match is
  an empty `searchset`; without one nothing changes, and the CapabilityStatement says so with the
  other `$match` notes. `$match` still takes only `resource`, `onlyCertainMatches` and `count`.
  See [FHIR API](docs/fhir-api.md#one-organizations-patients).

### Changed

- **`Patient/$match` reads the `managingOrganization` of the Patient sent.** In 0.0.3 it was ignored
  and every organization's Patients were compared. Now a `managingOrganization` of `Organization/id`
  limits the answer to that organization's Patients, and one that is not (an absolute URL, a
  `#contained` reference, only an `identifier` or a `display`) is a `400`. A caller that sends a
  stored Patient as `resource` should leave the element out to compare with every organization.

## [0.0.3] - 2026-10-21

### Added

- **`POST [base]/ChargeItemDefinition/[id]/$apply`.** It answered `405`. It now takes `chargeItem`
  (and optionally `account`) as FHIR R4's `Parameters` and answers with a draft `Invoice`, not stored,
  that prices the ChargeItem under the definition: the definition's `applicability` conditions are
  evaluated as FHIRPath with the ChargeItem as `%context` (every one of the definition's must be true,
  or the answer is a `422` that names it), and the price components of each `propertyGroup` whose
  conditions are true are put on the line. `totalNet` is the base price plus surcharges less
  deductions and discounts, and `totalGross` adds tax; `informational` components are only shown.
  Amounts are added as decimals, keep the definition's currency, and are never converted: two
  currencies are a `422`, as are two base prices that apply and a sum too large to hold. A condition
  follows a reference only to a type the token may read. R4 leaves the answer as "Any" resource, so the Invoice is a choice, made
  because its line has price components shaped like the definition's. A definition that is not there is
  a `404`, a ChargeItem or Account that is not there a `422`. With SMART the token needs to read the
  definition, the ChargeItem and the Account; a token limited to one patient cannot use it. See
  [FHIR API](docs/fhir-api.md#pricing-a-charge-item-chargeitemdefinitionapply).
- **`POST [base]/Claim/$submit` and `POST [base]/CoverageEligibilityRequest/$submit`.** Both answered
  `405`. They now take FHIR R4's `Parameters` with a `resource`, a `Claim` or `CoverageEligibilityRequest`
  or a `Bundle` of them (or that resource as the body), store them with whatever the Bundle brings
  (entries refer to each other by `fullUrl`, as in a transaction), and answer with a `ClaimResponse` or
  `CoverageEligibilityResponse` that has `outcome` `queued`, `status` `active`, `request` pointing at the
  stored request, and `patient`, `insurer` and `use` (or `purpose`) copied from it. FHIR leaves the
  deciding to the payer, and a server is not one, so this is the choice made here: the response is stored
  and announced like any other create, a Subscription on `ClaimResponse?outcome=queued` tells whoever
  adjudicates, and they update the response with the decision. A submission is one transaction, so a
  request that is invalid, or names something that does not exist, stores nothing and is answered with the
  validator's errors. A request that `ifNoneExist` finds already stored is answered with the response it
  has, and no second one is made. Bundles inside the Bundle each have their own `fullUrl`s. The token
  needs to be able to create every type the submission writes (a `PUT` with a query creates, so it counts). The
  CapabilityStatement lists the operations. See
  [FHIR API](docs/fhir-api.md#submitting-a-claim-or-an-eligibility-request).
- **The terminology operations answer a `GET`.** R4 defines `$expand`, `$validate-code`, `$lookup`,
  `$subsumes` and `$translate` as having no side effects, and they were `POST` only (a `GET`
  answered `405`). Their parameters go in the query string (`url`, `filter`, `count` and `offset`
  for `$expand`; `system`, `code`, `display`, `abstract` and so on for the rest), and the answer is
  the one the `POST` gives. A `coding` or `codeableConcept` is still sent as a `POST`. See
  [FHIR API](docs/fhir-api.md#terminology).
- **Expansions are complete R4 ValueSets.** The ValueSet an expansion comes in has the `status` R4
  requires (that of the value set expanded, `active` when it says nothing), and the expansion has
  the required `timestamp` (the time the server produced it for the request), an `identifier`
  (a `urn:uuid` made from what the expansion says), and in `expansion.parameter` what was asked that shaped
  it (`filter`, `count`, `offset`, `activeOnly`). An entry carries `"inactive": true` when its code
  system says the concept is inactive.
- **`$expand` takes `activeOnly`.** `activeOnly=true` leaves out the codes whose code system calls
  them inactive; the `total` counts what is left.
- **The terminology operations answer at the instance.** `ValueSet/[id]/$expand` and
  `/$validate-code`, `CodeSystem/[id]/$validate-code` and `/$subsumes`, and
  `ConceptMap/[id]/$translate`, as `POST` or `GET`, with R4's instance forms (`CodeSystem/$lookup`
  is the type only). The instance is a resource the server stores, and what is asked of it is asked
  of the value set, code system or concept map its `url` names (`409` when a package defines that url
  too, since the terminology cannot tell which is meant). A value set that came from a package
  is expanded by `url`.
- **HL7's service categories and service types expand.** `http://hl7.org/fhir/ValueSet/service-category`
  and `service-type` (and `program` and `appointment-cancellation-reason`) are a whole-system include
  of a code system whose `content` is `example`, and were refused for that. They now expand to the
  concepts the server holds, and the expansion says it is only a sample with an `expansion.parameter`
  named `<system>|<version>#CodeSystem.content` whose value is `example`, as R4 describes. A filter on
  such a system, an exclusion of one, one with no concepts installed, and a `fragment` are still
  refused. `$validate-code` agrees with `$expand`; a code outside the sample is `false` with a
  message that says the list is only a sample, and the resource validator reports the code as one it
  cannot check, not as an error.
- **Expansions mark abstract codes.** An entry of `$expand` carries `"abstract": true` when its code
  system marks the concept `notSelectable`, as HL7's v3 code systems do for their grouping concepts
  (R4's `ValueSet.expansion.contains.abstract`). `coverage-type` flags `_ActCoverageTypeCode`,
  `_ActHealthInsuranceTypeCode`, `_ActInsurancePolicyCode`, `_ActInsuranceTypeCode` and
  `_ActProgramTypeCode`, and no other entry. `ValueSet/$validate-code` takes R4's `abstract` input:
  `false` refuses an abstract code, `true` accepts it, and without it the code is valid and the
  `message` says it is a grouping concept.
- **A value set that waits on another package's code system is expanded when that package
  arrives.** A package stores the expansions of its own value sets, made from its own resources,
  so a value set that includes a code system (or a value set) that another package carries was
  left with no expansion, and installing that other package later, or earlier, did not give it
  one until the next rebuild. After any install, the value sets that have no expansion are tried
  again, and the ones that can now be expanded are expanded and stored under the package whose
  definition they are of. It is one attempt at each value set that has none (94 for the R4 and SDC
  packages, about a sixth of a second) and not a rebuild.
- **ISO 4217 currency codes are built in.** HL7 publishes `ValueSet/currencies` (the required
  binding of `Money.currency`) as an include of `urn:iso:std:iso:4217` and no CodeSystem for it, so
  the value set could not be expanded and a currency could not be checked. The server now installs the
  code system itself, at start, once: the 178 active alphabetic codes with their numeric codes and
  English names. `$expand` of `currencies` lists them, `$validate-code` accepts a real code and
  refuses an unknown one, and a `Money` with an unknown `currency` is rejected. A database that
  already has the R4 packages gets it at its next start, as the package `refhir.builtin.terminology`.
- **`Patient/$summary`: an International Patient Summary.** `GET` or `POST` it on a patient (or on
  `Patient`, with an `identifier`) and it returns an IPS document Bundle: a Composition with
  allergies, problems and medications (always there, with `emptyReason` when there is nothing),
  and immunizations, laboratory results and procedures (left out when empty), each with a table
  in its text, together with the patient's own resources and what they point at. It holds only
  what the caller's scopes let them read, and never another patient. With the IPS package
  installed, the summary validates against the IPS profiles. See
  [Patient summary](docs/patient-summary.md).
- **`Patient/[id]/$health-cards-issue`: SMART Health Cards.** With a P-256 key in
  `[health_cards].key_file` (or `REFHIR_HEALTH_CARDS_KEY_FILE`), the server signs cards that hold the
  patient's name and birth date and the resources asked for by `credentialType`, shrunk as the card
  format asks, and publishes the public key at `/health-cards/.well-known/jwks.json`. `_since` holds
  a card to what was written at or after it. See [SMART Health Cards](docs/health-cards.md).
- **`meta.lastUpdated`, `_lastUpdated`, and history by date.** The server sets `meta.lastUpdated` on
  every version it writes, to the millisecond, in UTC. `_lastUpdated` finds resources by it (it
  matched nothing before, because nothing was ever set), and `_since` on a type's or the server's
  history takes a date and time as FHIR has it (it was a `400` for anything but a version id). A
  version id still works. Versions written before this release have no time: they are not found by
  `_lastUpdated`, and get one the next time they are written. A deletion has no time, so a history
  by date lists a deletion from just before the date, never leaves one out. See
  [When a resource was written](docs/fhir-api.md#when-a-resource-was-written).
- **A guide to SMART Health Links**, with a script that fetches a summary, encrypts it and
  makes the link, and a host for the links (`link-host`, below). The server does not host links: a
  separate host holds the encrypted files, so the key is never on a server that holds the record.
  See [SMART Health Links](docs/health-links.md).
- **A link host to run, as a package of its own.** `link-host` is a [Hono](https://hono.dev) server in
  TypeScript that stores the encrypted files of SMART Health Links in Postgres, or in a SQLite file for
  one machine with no database server, and answers whoever opens a link. It never has a key, so a host
  that is broken into holds nothing that can be read. `link-host/deploy` starts it with Caddy, which
  gets and renews an HTTPS certificate, and Postgres (`compose.yaml`) or a SQLite volume
  (`compose.sqlite.yaml`), from one `.env` file. The host:
  - **Keeps nothing on its own disk** with Postgres, so any number of copies run against one
    database, and a new one may start before the old one stops. With SQLite several copies share the
    file on one machine, and `refhir-link-host backup` copies it while they run. Either way a guess at
    a passcode is counted once whichever copy receives it: in a transaction on the link's row in
    Postgres, and by running again a change that finds the link changed under it in SQLite. The schema
    is made on first start.
  - **Clears away what has ended.** The encrypted files of a link that expired, was switched off or ran
    out of attempts are deleted, and the record is kept for 30 days so its owner can read who asked.
    A link without an `expiresAt` lasts 30 days, and the answer says when.
  - **Limits how often it is asked**: by address, by link, for owners, for making links, and a caller
    who keeps getting a token wrong is shut out. Requests, headers, time and concurrency are bounded.
  - **Says who may make links**: a clients file with a token (or its hash) and limits for each,
    addresses the owner routes or a client are tied to, and `REQUIRE_PASSCODE`. Owner routes cannot
    be called from another site's page unless it is named.
  - **Says what it does**: a JSON line for each request and event, naming a link by its first eight
    characters and logging nothing that opens one; the address, browser and outcome of each caller in
    the link's access list; `/readyz`, which fails when the database cannot be written; `/metrics`;
    and a stop that tells the balancer first and then finishes what it is answering.
  - **Can be changed in code**: `authenticate`, `authorizeCreate`, `authorizeManifest` (to check who a
    recipient is), `onEvent`, and a `store` that another database can stand in for.

- **`POST [base]/Patient/$match`.** A server that is asked whether it already holds a person used
  to answer `405`. It now takes FHIR R4's `Parameters` (`resource`, `onlyCertainMatches`, `count`)
  and answers a `searchset` Bundle, best first, with a `search.score` and the `match-grade`
  extension on each entry: `certain` for an identifier with the same system and value, `probable`
  for the same name, full birth date and a phone number or email address, `possible` for the same
  name and full birth date. Names ignore case, accents and order (a family name written as a given
  name matches), phone numbers ignore spacing and whether they have a country code (`+234`, or the
  `0` of a national number, is Nigeria's), and a different birth date is not a match. A Patient that
  is not active is never returned, and a match on one that another replaced (`link` type
  `replaced-by`) is the Patient that replaced it, followed through up to five links in the store,
  `probable` at the most and never `certain`. `onlyCertainMatches` returns nothing when more than
  one Patient is a potential match. Each entry says what it was found by in `match-evidence`
  extensions on `search`: the name, birth date, identifier, phone number or email address that
  matched (the last three as the request wrote them, so a caller can tell which of its own phone
  numbers matched), and the replaced Patient a match came through. The request is JSON: an XML body
  is refused with a `415`. The CapabilityStatement lists the operation on `Patient`. A scope that
  may search Patients may use it; a token limited to one patient may not. See
  [FHIR API](docs/fhir-api.md#finding-a-patient-patientmatch).

### Changed

- **A newer version of a package takes the place of the older version.** A package at a higher
  version used to be stored next to the one the database held, and what both defined stayed in
  force: a version that changed a search parameter's expression stopped the server from starting
  (`search parameter ChargeItem.status expression conflicts with an installed package`), one that
  gave a parameter another code left the old code answering beside the new, one that left a
  parameter out kept it, and a profile that a new version changed could lose to the older one's.
  The newest version of a package is now the one in force, and the database holds one version of
  each package: installing a newer one replaces the older one, and the older one's profiles, value
  sets, code systems and search parameters are removed at the next start, which is how a replica
  can go on reading them until it has moved to the new catalog. A search parameter the new version
  defines again takes its definition, and the resources already stored are indexed again for it
  when its expression, type or targets changed (before the server answers requests, or before
  `$install` returns); one that did not change is left as it was. A parameter whose code changed is searched by the new code only,
  a parameter the version leaves out is no longer accepted or listed in the CapabilityStatement,
  and what was indexed under a code that is gone is cleared. The same holds for a package that
  another package depends on. Other packages are never replaced, and a clash between a parameter
  and one of theirs still refuses the install. Installing the same version again, or a version
  older than the one the database holds, changes nothing, so a server can be started again on an
  earlier release of its package. An install that fails leaves the database on the version it had,
  and a search parameter that an install left waiting for its index (it stopped before the
  backfill was queued) is queued at the next start. A version written differently but meaning the
  same, such as `0.10` for `0.10.0`, replaces the one installed. A replica keeps answering from its
  previous catalog until the primary has finished indexing: it still finds what the replaced
  version held, and answers a parameter whose expression changed from an index that is being
  rebuilt. A shared Postgres package leaves the shared catalog when the last tenant that had it has
  given it up. Resources of a type that only the older
  version defined stay in the database but are not served.
  See [Upgrading a package](docs/configuration.md#upgrading-a-package).
- **A date search follows R4 for ranges: `eq`, `ne`, `ge`, `le`, and a period as a range.** A value
  and a stored date each stand for a range of time (a year, a day, a second), and `eq` took any
  overlap, so a stored `2026` was found by `eq2026-10-31`. `eq` now finds what lies wholly inside
  the value and `ne` what does not, and `ge` and `le` find what `gt` and `lt` find and what lies
  wholly inside the value (a month that ends with the day is no longer `ge` that day). A `Period`
  was read as two separate points, its start and its end; it is now the range between them, and
  one with no `end` has not ended and one with no `start` has no beginning, as R4 reads them. **An
  Encounter stored with only `period.start` is now found by every window after its start**, since
  it is going on; write `period.end` when it finishes. `ap` finds what overlaps the value. A
  period with no end, or no start, that was saved before this release is found by `gt` and `ge`
  (no end) or by `lt` and `le` (no start) only near the date it does have until it is written
  again, since the index holds a key for the open end only from now on (see
  [Searching by a date or a time](docs/fhir-api.md#searching-by-a-date-or-a-time)).
- **A date that does not exist is refused when it is stored.** A `date`, `dateTime` or `instant`
  with day `00` (`2026-10-00`), year `0000`, a sign before the year, or a day that is not one of its
  month (`2026-02-30`, `2023-02-29`) was accepted, and every one of them but year `0000` was a date
  that no search could read, so the resource was stored and nothing found it. It is now a `400`
  that names the element, as R4 asks. `date=0000` in a search is a `400` too. Such a date that is
  already stored stays stored, and is still found by no search.
- **A time with no zone is refused when it is stored.** `"effectiveDateTime": "2026-10-31T22:30:00"`
  was accepted, though FHIR asks for a zone with every time in a `dateTime`, and a search by a date
  read it as UTC whatever zone its writer meant. It is now a `400` that names the element. A date
  with no time (`2026-10-31`) still needs no zone, and a search value with no zone is still read as
  UTC. A system that sends times with no zone has to say which zone they are in.
- **`_sort` on a date orders by the moment, not by the text.** `_sort=date` put
  `2026-10-31T22:30:00-05:00` (a time on 1 November, UTC) among the times of 31 October, and
  `…T23:30:00+01:00` after `…T23:00:00Z` though it is earlier. It now orders by when each date
  starts, so the order is the same whatever zone the times were written in.
- **With SMART, the terminology operations need the `read` permission, not `create`.** `$expand`,
  `$expandability`, `$validate-code`, `$lookup`, `$subsumes` and `$translate` change nothing, but a
  `POST` of one was authorised as a create, so a client with only `read` could not use them and
  one with only `create` could. They are reads, as a `GET` of them is. A client that was given only
  `create` for these resources to call them needs `read` now.
- **Stored expansions are rebuilt once at the first start after this version**, so a database
  that holds the R4 packages gains the expansions above. It is the same one-time rebuild an upgrade
  has done before, and the next start finds nothing to do.
- **A date search compares to the millisecond and in the zone a time is written in.** It compared
  in whole seconds, so two times in one second could not be told apart (`lt` on a time missed a time
  33 ms before it), and it read `+01:00` and `Z` as the same, so a time with an offset was found an
  hour or more away from where it is. A value that is a date, or that has no fraction, still
  stands for all of the day or the second it names.
- **`gt` and `lt` on a date follow FHIR.** `gt2026-10-18` found a resource that ended after the
  day's end, and `lt` one that began before the day's start, as `sa` and `eb` did: a period or a
  day that straddles the value was left out. `gt` and `lt` now take what reaches beyond the value;
  `sa` and `eb` take only what lies wholly beyond it.
- **A slice's minimum and maximum are checked.** A profile that asks for at least one value in a
  slice (an IPS section a summary must have, say) now fails a resource that has none, and one that
  allows a slice once fails a resource that has it twice. A slice that is told apart by a profile
  is still not checked.
- **A health card's `iss` is an address a verifier can reach.** The server refuses to start with a
  signing key on a non-loopback address when no `public_url` is set, and says so when `public_url`
  is not `https`. `credentialType` takes the clinical types the summary holds, and no other.
- **`Patient/$summary` and `$health-cards-issue` read a bounded part of a record.** Each kind is
  read newest first, up to 2,000 resources, and a section holds the 100 most recently written.
- **`$document` for a token tied to one patient holds nothing of another patient.** A reference
  that names a host (`http://other.example/Patient/1`) is no longer taken as a resource of this
  server.
- **A date search no longer misses a time because of how the time is written.** The index was
  read in the order of the text, which is not the order of time: `ge2026-10-18T04:45:53Z` found
  nothing where a time was stored as `...:53.065Z` (a `.` sorts before a `Z`), and a time in another
  zone was cut off the same way. A date search now reads every day it could reach, and a date
  written to the year or the month is read by its own key, and the comparison above decides.
- **A resource inside a Bundle entry is validated as the resource it is.** `entry.resource` (and
  any other element that holds a whole resource, such as a Parameters part) was checked as the
  abstract `Resource`, so every element of every entry was "unknown" and a Bundle with entries
  could not be validated. It is now checked against its own type, the profiles the entry's slice
  names and the ones it states in `meta.profile`. HL7's own example IPS summaries now validate.
- **A narrative is checked, not refused.** `txt-1` and `txt-2` use FHIR's `htmlChecks()`, which
  the server did not implement, so `$validate` of any resource with a narrative failed with
  "unsupported function htmlChecks". It now checks that the narrative is one `div` in the XHTML
  namespace with only the basic formatting elements, no script and some text.
- **A complex extension is validated by the values inside it,** as is anything else a profile
  slices: the `value[x]` of a part of an extension (the `lang` and `content` of a translation)
  was looked for under that literal name and reported missing. Slices of an element that sits
  inside a slice of its parent (each section of a Composition slicing its `entry`) are now told
  apart, and no longer applied to every value of the element.
- **`$document` returns a valid document.** It has an `identifier`, a `timestamp` and a `urn:uuid`
  `fullUrl` for each entry, references that point at them, and holds what the Composition's
  resources reference as well as what it references itself, each once. A document of more than
  1000 resources is a `422`.
- **`$everything` and `$document` hold only what the caller's scopes let them read.** They used to
  read every kind of resource of the compartment or the document regardless of the token.
- The built-in Patient compartment holds `MedicationStatement` and `Immunization`, for a server
  with no `CompartmentDefinition` installed.

### Fixed

- **A reference inside a choice element is checked like every other.** `--references strict` (the
  default) refused a missing target for `Invoice.account` or `Observation.focus`, and saved
  `Invoice.lineItem.chargeItemReference` = `ChargeItem/nope` and `ChargeItem.productReference` =
  `Medication/nope`, because an element that FHIR lets hold a reference or something else
  (`xxx[x]`) was never looked at. Every such element is now checked: the target must exist (or, in a
  transaction Bundle, be named by the `fullUrl` of an entry), and be a type the element allows. As
  everywhere else under `strict`, a reference to a contained resource (`#id`) is refused, so a
  `MedicationRequest` whose `medicationReference` is `#med1` is now refused too. This is every
  such element of every resource, not only the billing ones: a `Task` input, a `Communication`
  payload, a `QuestionnaireResponse` answer or a `Parameters` value that is a reference must name
  something on this server as well.
  `--references fhir` stays lenient. A resource that already holds a dangling reference of this
  kind is not changed, but a later update that keeps it is refused. See
  [FHIR API](docs/fhir-api.md#reference-checking).

## [0.0.2] - 2026-10-19

### Added

- **A first start installs prepared packages, with no registry and little memory.** Release archives
  and container images now carry the release's FHIR packages (R4 core, SDC and what they depend on)
  in a file, `refhir-packages.bundle`, that is made when they are built: the packages are
  downloaded, read and expanded once, there. A server finds the file beside its binary (or in
  `../share/refhir/` from it, or at `[conformance].package_bundle` / `REFHIR_PACKAGE_BUNDLE`; `off`
  says not to look) and stores what is in it, so the first start needs no network and no package
  cache, and a first start peaks at a small fraction of the memory it did. A file that is there and
  cannot be used (damaged, or made for another release) stops the start with an error that says so.
  `refhir package-bundle` makes the file for a binary you built yourself, or for other packages
  (`--spec`). See [Preparing the packages](deploy/production.md#preparing-the-packages).
- **A repeated search parameter in a live query.** A `/sync` query's arguments are a JSON object, so
  a parameter that a URL would give twice (AND) had no way to be written. It is now an array of
  strings: `{"schedule.actor": ["HealthcareService/h1", "Location/l1"]}` finds the Slots whose
  Schedule has both as actors, as `schedule.actor=…&schedule.actor=…` does over REST. An empty
  array, or one with anything but strings in it, is refused (`QueryFailed`). The Go and TypeScript
  clients carry an array through `Watch`, `Query` and `search`.
- **`[server].default_page_size`** (or `REFHIR_DEFAULT_PAGE_SIZE`). See Changed.
- **Subscriptions send `channel.header`.** Each entry (R4 says `Name: value`, for example
  `Authorization: Bearer …`) is added to the `rest-hook` request, so a receiver that needs a
  token can be served. A name can be given once. An entry that is not a valid header, that
  repeats a name, or that sets a header the server controls (`Host`, `Content-Length`,
  `Transfer-Encoding`, `Connection`, `Keep-Alive`, `Upgrade`, `TE`, `Trailer`, `Expect`,
  `Cookie`, `Proxy-*`) fails the notification and puts the Subscription in `error` with the
  reason. A `Content-Type` entry replaces the default, whatever its case.
- **A Subscription's `status` follows its deliveries.** When a `rest-hook` notification still
  fails after its eight attempts (about ten seconds), the server sets `status` to `error` and
  `error` to the time and the reason. The next notification that gets through sets `status` back
  to `active` and clears `error`. Delivery continues while the status is `error`; only `off`
  stops it, and the server never changes an `off` Subscription.
- **`Prefer: handling=lenient` on a search `GET`.** A search whose parameter value cannot be read
  (see Changed) can ask for the parameter to be left out instead: the search runs on the rest, the
  Bundle carries an `OperationOutcome` entry (`search.mode` `outcome`) with a warning for each
  parameter set aside, and its `self` link no longer has them. The response says
  `Preference-Applied: handling=lenient`, and search responses now carry `Vary: Prefer`.
  `handling=strict` is the default. Conditional create, update and delete, `batch` and
  `transaction` entries, GraphQL and live queries are never lenient. See
  [FHIR API](docs/fhir-api.md#search).
- **Many tenants in one Postgres database.** A process started with `--tenant NAME` (or
  `REFHIR_TENANT`, or `tenant` under `[database]`) serves one tenant of a database that many tenants
  share. Each tenant is a separate FHIR server: its own resources, SMART clients, audit trail,
  writer, and standbys and replicas. `refhir tenant create | list | delete` manages them, and a
  process whose tenant the database does not have refuses to start. The first `create` makes an
  empty database a shared one, and a database keeps the layout it was made with: a database that
  already holds a ReFHIR without tenants cannot hold them, and the reverse. **Nothing changes
  without `--tenant`**: the same tables, migrations and SQL as before.
  - **The packages tenants have in common are stored once.** The FHIR core and what it depends on
    are read from a prepared file (see above) into the database one time, and each tenant is given
    them, with its own search parameters and its own value set expansions. Packages installed from a
    registry or a directory, and everything a tenant writes, stay the tenant's own.
  - **The database keeps each tenant to its own rows.** Every table that holds tenants' rows has
    row-level security, enabled and forced, so a connection sees and writes only the tenant it
    serves. A superuser and a role with `BYPASSRLS` are never bound by it, so a process that connects
    as one works and logs a warning. Take backups with such a role: `pg_dump` run as the ordinary
    role refuses the database, and `--enable-row-security` dumps no tenant's rows.
  - **A replica cannot write into the wrong tenant.** It sends its tenant with everything it
    forwards, over REST and over `/sync`, and a primary of another tenant answers `421`.
    `/healthz` names the tenant, `refhir migrate --status` says when a database is shared, and a
    tenant's package cache and export directory default to a folder named for it. The Helm chart
    takes `database.tenant` (one release per tenant).
  - **A tenant announces its commits to its replicas at most every 20 ms.** Every tenant's replicas
    listen in one database, so an announcement for each commit woke all of them and made busy
    tenants slow each other down. The first commit after a quiet spell is announced with the commit
    itself, and a burst ends with one announcement after its last commit. A database without tenants
    announces every commit as before.

  Each tenant adds a writer, so give the Postgres server room for all of them together. See
  [Tenants on one database](docs/clustering.md#tenants-on-one-database).

- **`_sort=near`, and the distance of each place `near` finds.** `Location?near=6.45|3.40|10|km&_sort=near`
  returns the places nearest first (`-near`: farthest first, places the same distance away by id),
  and every place a `near` search finds carries its distance in `entry.search.extension`, as the
  FHIR `location-distance` extension (`valueDistance`, in kilometres, or miles when the search said
  `mi`). Paging keeps the order across `next` links. A search that cannot be measured from one
  point (no `near`, two of them, or a comma's alternatives) is refused as any other `_sort` that
  cannot be applied (see Changed). See [FHIR API](docs/fhir-api.md#search).

### Changed

- **`near` reads the places round the point, not every place.** The search used to read and
  measure every Location, so its time grew with the table: `Location?near=6.60|3.35|10|km&_count=20`
  took 0.4 s over 40,000 Locations and 0.7 s for 50 km. `Location.position` now has an index (a
  Z-order curve over latitude and longitude, in the byte-ordered keys SQLite and Postgres both
  hold, so no extension is needed), a search reads the few ranges of it that cover the circle, and
  the places found are measured exactly as before (a search that also names an `identifier` reads
  that identifier and only checks the circle, as it always read it). Over 40,000 Locations the same searches take
  5 ms on SQLite and 16 ms on Postgres (a 50 km search that finds 209 places, 14 ms and 42 ms).
  On Postgres the ranges are read in one statement, not one for each: a search sent 33 statements
  and now sends 2, and any search that is checked row by row over several index ranges gets the
  same. What a search finds is unchanged: the distance is still measured with the same formula, and
  a place exactly at the distance is still in. **Schema migration 3 (4 in the shared tenant layout)
  makes the first start after upgrading build the index** for the places already stored: it puts
  `near` back to pending and queues a backfill, which the server runs as it starts, before it
  answers requests. That takes about 5 seconds for 40,000 places on SQLite and about 3 minutes on
  Postgres, which commits 16 places at a time. Until it is done `near` answers `400` (unsupported
  search parameter) on a replica, and a replica waits for the migration as for any other. Back the
  database up first, as for any migration ([Schema migrations](docs/migrations.md)); there is no
  going back to an earlier release afterwards.
- **`_has` is answered for the places the rest of the search leaves, and `_include` and `_revinclude`
  are read for the whole page at once.** `Location?near=…&_has:OrganizationAffiliation:location:network=…` ran the
  `OrganizationAffiliation` search over every affiliation in the database, built a Bundle of all of
  them and read their references, whatever few places `near` had left: with 10,000 places it took
  10 to 30 seconds, the same for a circle of 6 places as of 223, and the directory search that adds a
  second `_has`, an `_include` and two `_revinclude` took about twenty. When the other parameters
  leave up to a few thousand resources, each is now looked up in the index of the reference
  (`OrganizationAffiliation.location`), and what refers to it is checked against `network=…`, so the
  cost follows the places near and not the size of the database. An `_include` and a `_revinclude` read
  what their rules lead to for every match of the page in one request to the database for each
  rule, where each used one for each match. SQLite and Postgres answer such a read in one statement for each 200 and 50 index ranges
  instead of one each. The answers are the same: a search that leaves many resources, a `_has` that is
  not a plain parameter of the type (a chain, `_id`, a parameter the type lacks), and a server run with
  `--references fhir` (where a reference can be a URL that an index lookup would not find) take the
  search of the whole type, as before. **Numbers.** A directory of 10,000 places (and as many
  organizations, services and affiliations) in a SQLite file, the releases before and after started
  on copies of it, one request at a time on a busy machine (load average 90 to 240, so read the
  ratios): `Location?near=6.6|3.35|100|km&_sort=near&_count=100` with a `_has` on the service
  category took 4.5 s and now takes 52 ms; with a `_has` on the network, 8.7 s and now 61 ms; a 5 km
  circle with the `_has` on the network, 10.0 s and now 3 ms; and the directory search (`near`, both
  `_has`, an `_include` and two `_revinclude`), 15.0 s and now 199 ms, its CPU time falling from 4.2 s
  to 0.15 s. Every Bundle is identical entry for entry. On Postgres 16 in a local container, with 2,000 places and the same
  data for both, one request at a time on a machine at load about 15, the same searches went from
  145 ms to 12 ms, 161 ms to 13 ms, and 446 ms to 38 ms for the directory search (the statements that
  read many ranges are prepared once for each connection, so they are planned a few times and not
  on every request). A `_has` that nothing else narrows still costs what the whole type costs,
  about 9 s at 10,000 places on SQLite: it is asked of its places one at a time only while that is
  25 statements or fewer (5,000 places on SQLite, 1,250 on Postgres), and past that is answered as
  before.

- **A control the server cannot apply is refused, not echoed.** `Location?_sort=bogus` answered
  `200` and its `self` link still said `_sort=bogus`, as if the order had been applied, though FHIR
  says that link holds the parameters the server used. The same held for `_sort` by a parameter
  the server cannot order by (a number, a quantity, an age), `_summary` or `_total` with a value
  they do not take, and an `_include` or `_revinclude` naming a resource type or parameter that
  does not exist or is not a reference. Each is now a `400` that names it, unless the request has
  `Prefer: handling=lenient`, which runs the search without it: it is not in the `self` or `next`
  link, and the `OperationOutcome` entry says what was left out. `_sort=_id` sorts by the resource
  id. **A client that sent such a term and relied on its being ignored now gets a `400`:** remove
  it, or send `Prefer: handling=lenient`. See [FHIR API](docs/fhir-api.md#search).

- **A running server holds what every request needs and an index of the rest, and reads the rest
  the first time a request uses it.** It used to hold every StructureDefinition, code system,
  value set expansion and concept map of the installed packages in memory: about 100 MB for R4
  core, SDC and what they depend on, nearly all of what the process used. It now holds the base
  types (every resource, data type and primitive), the value sets their bindings check a code
  against and the code systems behind those, which is what a request of any common kind is
  validated with, and an index of everything else, about 27 MB in all. A profile, an extension, a
  concept map or a table nothing binds is read from the database the first time a request uses it,
  and kept, up to about 8 MB of each kind, until other reads push it out; a server that has been
  asked about every value set the packages define holds about 48 MB. On macOS the running
  server's private memory went from about 90 MB to about 27 MB. A request of a common kind reads
  nothing from the database, the first time or after (a test checks it); the first request that
  names a profile waits for a read of a few milliseconds, and the next does not. What a request is
  answered does not change, and a catalog loaded this way is checked against one that holds
  everything, for every definition and expansion of R4 core. Validating a resource is about a
  third faster, because a definition is shared and no longer copied for each request. A restart
  reads what is held, which can take up to half a second longer. When the catalog is rebuilt (a
  package, a change to a search parameter) or a replica or standby reloads it after the primary
  changed it, the new catalog reads what the old one had in use before it takes its place, while
  the old one is still answering, so requests are not sent back to waiting. A replica that lags the
  primary can read a row the primary has just written that its index does not describe yet.
- **A request that cannot read a definition or a code system from the database fails.** With the
  reads above, a database error while reading a profile, an extension or a code system used to be
  logged and the request answered as if it did not exist: a write refused as invalid, or one
  accepted because nothing was left to check it by. It is now a `500` (`exception`) that names what
  could not be read, nothing is committed, and the same request is answered once the database is.
- **A first start stores each package as it reads it.** The prepared file (see below) holds a
  package as values of about 4 MB of rows, and the database takes them one at a time inside one
  transaction, so a package is stored whole or not at all, as before. The largest default package
  is over 120 MB of JSON, and a first start used to hold all of it; it now holds a few megabytes
  of it at a time, on SQLite and on Postgres. On SQLite the heap peaks at about 42 MB where it
  peaked at about 129 MB (resident memory 120 MB where it was 300 MB); on Postgres at about
  51 MB where it peaked at about 164 MB. Postgres keeps a buffer as large as the biggest
  statement a connection has sent for as long as the connection lives, which after storing the
  default packages would be about 16 MB for the life of the server, so a connection that stored
  a large package is closed afterwards and the pool opens another. A prepared file made by an
  earlier build of this version has another format and is refused with an error that says so:
  make it again with `refhir package-bundle`.
- **The server downloads packages only if it is told it may.** It used to fetch the release's
  packages from packages.fhir.org on a first start, and anything named in `[conformance].packages`
  or `$install`. Now nothing is downloaded unless `[conformance].package_download = true` (or
  `REFHIR_PACKAGE_DOWNLOAD=true`; the Helm chart has `conformance.packageDownload`). Without it a
  package that is not installed and not in the package cache is refused: a first start with no
  prepared file stops with an error that says what to do, and `$install` answers `403`. Release
  archives and images are not affected, because they carry their packages. **If you build ReFHIR
  yourself and relied on the first-start download, set `package_download = true`, or make a file
  with `refhir package-bundle`.** Packages from a directory or a `.tgz` need no setting.
- **A package that is only a dependency and holds examples is not installed.** SDC lists
  `hl7.fhir.r4.examples`, which holds the example resources of R4 and a second copy of every core
  definition, none of which a server uses; it was downloaded, read, stored and loaded for
  nothing. It is left out when a package only depends on it, with a line in the log. Name it in
  `[conformance].packages` (or give it to `$install`) to install it, and a database that has it keeps
  it. The one visible difference is which package holds the value sets that core and the examples
  package both define: core, where it was the examples package, with the same codes in each
  expansion.
- **A search `GET` that names no `_count` returns a page of 100 matches with a `next` link.** It
  used to return every match in one response (1,520 Slots in one 0.3 s answer, which a client then
  handed on whole). FHIR leaves the page size to the server. The `self` link shows the `_count` that
  applied, `total` still counts every match, and a `_count` in the request is used as sent
  (`_count=0` is the total alone). A client that read every match from one response must now follow
  `next`, or ask for a `_count` large enough. **A page without `_sort` is in index order**, which is
  not an order to rely on: send `_sort`. This covers `GET [type]` and a compartment search. Live
  queries, GraphQL, the entries of a Bundle, conditional update and delete and the searches behind
  a chain, `_has` or `_include` are not paged. Set `[server].default_page_size` or
  `REFHIR_DEFAULT_PAGE_SIZE` to change the page, or to `0` to return every match as before.
- **`_sort` with a small `_count` no longer costs a millisecond for every match.** On a server with
  1,520 free Slots, `Slot?status=free&start=ge…&_sort=start&_count=3` took 0.9 s (5.2 s with 6,080),
  because the search worked out both sort keys again for every comparison of the sort, and kept
  every match until it was done. Each match now gets its sort key once, only the `offset + count`
  that sort first are held, and the order and the bundle are unchanged. Reading a plain path such as
  `Slot.start`, `Schedule.actor` or `Appointment.participant.actor` out of a document no longer
  copies the whole document first, which cuts what it costs to check a row and to index a write.
  The same search takes 20 ms (78 ms with 6,080 Slots), and about what the search takes without
  `_sort`. The time still grows with the number of Slots the filters leave to be read, by about
  13 µs each; narrowing by a parameter the index decides (`status`, `schedule`) keeps it small.
- **Naming more than one database on the command line is now an error.** `--sqlite`, `--memory`
  and `--postgres` are alternatives, but ReFHIR used to start without complaint and use one of
  them: `refhir --memory --sqlite x.db` ran in memory and never created `x.db`. It now exits with
  `pass only one of --sqlite, --memory, or --postgres`, as the
  [CLI reference](docs/configuration.md#cli-reference) has always said, and that includes the same
  flag twice. `--sqlite` or `--postgres` followed directly by another flag is refused too, where
  it used to take the flag as its value (`--sqlite --memory` opened a file called `--memory`).
  `refhir migrate` does the same for `--sqlite` and `--postgres` (exit status 2). A single flag
  still overrides the database the config file or the environment names. If a script passes two,
  remove the one you did not mean.
- **A `rest-hook` endpoint that redirects has not received the notification.** Redirects are no
  longer followed, and a `3xx` is a failed delivery. A `301`, `302` or `303` used to turn the
  `POST` into a `GET`, and the notification counted as delivered.
- **Retries are spaced.** A failed notification waits at least a second and a half between
  attempts. The retry queue also runs after every commit, so on a busy server all eight attempts
  could be used up in a moment. Before each retry the Subscription is read again: if it has been
  deleted, is `off` or sends somewhere else the notification is dropped, and a changed header is
  the one sent.
- **A `rest-hook` channel with no endpoint ends in `error`.** It was skipped without a word.
- **A notification for a Subscription leaves out its `channel.header`.** A Subscription whose
  `criteria` are `Subscription` is told about every one written, and would otherwise have been
  sent their credentials.
- **The server now writes to Subscriptions.** The `status` and `error` change above is an
  ordinary update, so a Subscription can gain a version you did not write (visible in its
  `_history`, not in the audit trail: there is no caller to name). An `If-Match` that names an
  older version fails with `409`, as for any concurrent edit.
- **Subscription behavior is documented in full** ([Subscriptions](docs/fhir-api.md#subscriptions)):
  only creates and updates are notified, as R4 defines it (a delete, or a resource that stops
  matching, sends nothing); `channel.payload` and `end` are ignored; nothing limits where an
  endpoint may point; retries are in memory and a restart drops them; the WebSocket channel has
  no handshake and keeps one socket per id. `docs/design.md` no longer lists Subscription
  delivery with the durable jobs: only `$export` is durable.
- A comma in a search value now separates alternatives wherever the value comes from: a query
  string, `If-None-Exist`, a conditional update or delete, a Bundle entry. A client that sent a
  value holding a comma without escaping it (`identifier=a,b` for the identifier `a,b`) now matches
  the resources with `a` or with `b` instead, so a conditional create can be blocked by, and a
  conditional update or delete can act on, a different resource than before. Write `\,` for a
  comma that is part of a value.
- A search parameter given more than once is AND, as FHIR defines it, in a query string, in the
  URL of a Bundle entry and in Subscription criteria (only the last one counted in the last two).
  The values were joined with a comma, which now means OR, so
  `date=ge2026-01-01&date=lt2026-02-01` would have become a match on either bound.
- `_revinclude=*` is a `400` naming the problem. It used to return no reverse includes and say
  nothing.
- `_include` and `_revinclude` no longer add another patient's resources for a patient-scoped
  token, as a search does not return them. A match that another match refers to is no longer
  repeated as an include. The CapabilityStatement's `rest.documentation` states how search treats
  commas, repeated parameters, `:iterate` and the limits above.
- A bare id given to a reference parameter that can point at any resource (`Task?subject=123`) or
  that lists no `target` is now a `400` that asks for `Type/id`; it used to find nothing.
- **A search whose parameter value cannot be read is now a `400`, where it used to return an empty
  result.** `GET /Patient?birthdate=notadate` and `GET /Observation?value-quantity=abc` answered
  `200` with an empty Bundle, which looks the same as a search that matches nothing; they now answer
  `400` with an `OperationOutcome` that names the parameter, the value and what was expected. It
  covers a date, number or quantity that does not parse, a composite with the wrong number of
  parts, a `near` that is not `latitude|longitude`, `:missing` without `true` or `false`, and
  `:of-type` without exactly `system|code|value`, also behind a chain or `_has` and inside a
  `_filter` (where a parameter that does not exist is now refused too). Strings, tokens, uris and
  references are free text and are not affected. The same check now refuses a conditional
  create, update or delete that used such a value, which used to match nothing (and so create), a
  live query over `/sync`, which answers `QueryFailed` at once instead of staying empty, and a
  query in a Questionnaire that `$populate` runs, which now fails with the message instead of
  populating from nothing. Each alternative of a comma list, and each occurrence of a parameter
  given twice, is read on its own. A client that relied on the empty result can send
  `Prefer: handling=lenient`.
- **A first start installs the default packages more than twice as fast on PostgreSQL.** The
  time went to round trips and commits, not to work: every definition, search parameter and
  piece of terminology was a statement of its own, every resource type a package adds search
  parameters to cost four committed transactions of bookkeeping (even with no resource stored to
  index), the catalog was rebuilt a second time only to mark those parameters ready, and the
  packages one install needs were downloaded and unpacked one after another. A package now goes
  in a few statements per table, the bookkeeping is queued and finished in one step per package
  (a type with no stored resources is not scanned), only the search parameters are recompiled
  after it, and the packages a dependency walk needs at the same time are fetched side by side.
  The log has a new line, `fetched N package(s) to install in …`, for the part before the first
  package is stored. With the default R4 packages from a local mirror (so no download time) the
  start after the lease took about 70 s on PostgreSQL and about 25 s now, and on SQLite about
  26 s and about 24 s; peak memory did not rise. A database whose packages are already installed
  starts as before.
- **A first start needed several gigabytes of memory.** Installing the default packages (R4 core,
  SDC and the seven packages SDC depends on) peaked at over 2 GiB, so a container given 512 MiB or
  2 GiB was killed (exit status 137) while it was still installing, and a server that started
  fine kept that memory for as long as it ran. Loading the conformance tables and reading a
  package now work through them a page at a time instead of parsing every document and holding
  all of it, and what they keep is shared: the R4 packages hold about 66,000 constraints of
  which 299 differ, and each is now kept once. A first start with the default packages peaks at
  about a quarter of what it did, and a restart on a database that already has them takes about a
  tenth of the memory it did and starts faster. On Linux the memory a load frees is now handed
  back to the system, so a running server does not stay at its start-up peak. See
  [Memory](deploy/production.md#fhir-version-and-implementation-guides).
- **A comma between the values of one search parameter is OR.** `Slot?status=free,busy` and
  `HealthcareService?_id=a,b` matched nothing, because the whole value was compared as one. This
  holds for ids and every parameter type, with `\,` for a literal comma, and a value lists at most
  1000 alternatives. `:not` and `:not-in` with a list leave out every value in it.
- **`_include:iterate` and `_revinclude:iterate` are accepted** instead of refused as an unknown
  parameter. They apply a rule to the matches and to the resources already added, until none is
  added, and a search that would add more than 1000 resources that way is a `400`.
- **A reference search given just an id found nothing.** `Observation?patient=123` now returns
  what `Observation?patient=Patient/123` returns. A bare id is looked up as a reference to each
  type the search parameter can point at, so `subject=123` finds a `Patient/123` or a `Group/123`.
  Live queries over `/sync` read ids the same way, and are woken only by writes that reference
  that id.
- **A replica and a standby now follow terminology written through the API.** Creating, updating
  or deleting a CodeSystem, ValueSet or ConceptMap changed the catalog of the process that took
  the write and told no other. A replica went on validating and expanding against the
  terminology it loaded at start, and a standby took over with it, until something else (a package
  install, a SearchParameter write) happened to make them reload; a restart also fixed it. The
  write now tells them, and each reloads the terminology within a moment of it.
  - **What a replica does now.** It reloads only the terminology (the value sets, code systems and
    concept maps and the expansions kept for them) in the background, and answers from the old
    one until the new one is ready. It does not read the structure definitions or the search
    parameters, so it takes a fraction of a full reload: about a third of the time on the R4
    package alone, and less saved where a lot of terminology is installed. A package install or a
    SearchParameter write still reloads everything. A script that writes many code systems or
    value sets one by one keeps every replica reloading until it stops; send them in one
    `transaction` Bundle, or install them as a package, to have each reload once.
  - **A running backfill does not hold it back.** A replica still never loads a search parameter
    whose index is incomplete, and a terminology reload loads none, so the replica hears of a
    terminology write at once even while a backfill is running.
  - **Upgrading.** There is no migration: the change is a new counter, `terminology_version`, in
    the `persistence_globals` table, created by the first write. It takes effect when the
    primary, the replicas and the standbys all run this version: an older replica or standby does
    not follow it, and an older primary does not move it, so those behave as before.
- **A write whose announcement failed is announced again, and a primary announces when it
  starts.** When the server has committed a CodeSystem, ValueSet, ConceptMap or SearchParameter
  and then fails to tell the other processes (the counter write after the tables were in order),
  the repair that follows used to find nothing to fix and say nothing, so replicas and standbys
  stayed on the old catalog until the next change. The repair now tells them again, and they
  reload everything, unless it published, which tells them. The request succeeds either way,
  because the write is committed and right: a failure to tell the others is logged, and they
  catch up at the next change to the catalog or at their next start. The repair that runs as a
  primary starts does the same, so a primary that stopped between writing and telling is made up
  for. The cost is that every replica and standby loads the whole catalog (a few seconds of one
  thread each) when a primary starts or a standby takes over.
- **Claiming jobs on Postgres can no longer take more than was asked for.** The statement that
  picks the waiting jobs (`$export` and the other durable jobs) let the planner run its locking
  subquery again for each row it updated, skipping the rows it had just locked, so one claim could
  take more jobs than the worker asked for. It now picks once, whatever the plan.

## [0.0.1] - 2026-10-15

The first release. Everything below is new.

### Added

- **A FHIR R4 (4.0.1) server.** Every resource type in the installed packages gets read, vread,
  create, update, JSON Patch, delete, history, search, conditional create, update and delete, and
  `batch` and atomic `transaction` Bundles. Reads can be returned as XML. Resources are validated
  against the installed StructureDefinitions, and references are checked on write (`strict` by
  default, `fhir` optionally). The server assigns resource ids; `--update-as-create` lets `PUT`
  create under a client-chosen id.
- **Search** over the full R4 search parameter set, compiled from the installed packages and
  backfilled in the background when a package or a `SearchParameter` adds one. Chaining, `_has`,
  `_include`, `_revinclude` and compartment search.
- **Operations:** `$everything`, `$export` (system, type and instance, as durable jobs),
  `$validate`, `$meta`, `$meta-add`, `$meta-delete`, `$document`, `$install` for packages,
  terminology (`$expand`, `$lookup`, `$validate-code`, `$subsumes`, `$translate`,
  `$expandability`), and Structured Data Capture 4.0.0 (`$populate`, `$extract`, `$assemble`,
  `$next-question`, `$behavior`, with an optional form-archiver mode).
- **GraphQL** at `/graphql`, and **Subscriptions** with `rest-hook` and `websocket` channels.
- **Reactive queries** over a `/sync` WebSocket: subscribe to the result of a FHIR query and
  receive each committed change to it, with a transaction Bundle arriving as one step. Go and
  TypeScript clients (the latter with a React hook, `useFHIRQuery`). REST reads that follow a
  write can wait for a replica to catch up, through `X-Refhir-Commit-Ts` and `X-Refhir-Min-Ts`.
- **SMART App Launch 2.2** as authorization server and resource server: authorization code with
  PKCE, EHR launch, refresh tokens, backend services (`private_key_jwt`), dynamic client
  registration, token introspection and revocation, v1 and v2 scopes, and patient-compartment
  enforcement on REST and `/sync`. Users sign in through OpenID Connect, with an allowlist,
  binding to a `Practitioner` or `Patient`, and token introspection for a gateway.
- **Governance:** per-client metering (`/_usage`), a request log (`/_requests`) and an audit trail
  of `AuditEvent`s (`/_audit`) that is hash-chained and verifiable (`/_audit/verify`), all on by
  default; rate limits and quotas that you configure. `/sync` is governed like HTTP.
- **Storage** in SQLite (a file, or in memory) or Postgres, with Postgres TLS (`sslmode`,
  `sslrootcert`, `sslcert`, `sslkey`) and forward-only schema migrations. `refhir migrate
  --status` and `--dry-run` report what a start would do.
- **Several processes on one database:** a writer lease with fencing, standbys that take over,
  and read replicas that forward writes. `/livez`, `/readyz` and `/healthz` probes.
- **Packages** installed from packages.fhir.org, a mirror, an S3 bucket, a `.tgz` or a folder, at
  start-up or through `$install`. Value sets are expanded with their own package's terminology,
  and cross-version copies do not shadow R4's.
- **Deployment:** a container image, a Helm chart (single process or a Postgres cluster), a
  Docker Compose cluster behind HAProxy, and an Inferno profile for SMART conformance runs.
- `refhir --version`.

[Unreleased]: https://github.com/hai-hq/refhir/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/hai-hq/refhir/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/hai-hq/refhir/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/hai-hq/refhir/compare/v0.1.2...v0.2.0
[0.1.2]: https://github.com/hai-hq/refhir/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/hai-hq/refhir/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/hai-hq/refhir/compare/v0.0.15...v0.1.0
[0.0.15]: https://github.com/hai-hq/refhir/compare/v0.0.14...v0.0.15
[0.0.14]: https://github.com/hai-hq/refhir/compare/v0.0.13...v0.0.14
[0.0.13]: https://github.com/hai-hq/refhir/compare/v0.0.12...v0.0.13
[0.0.12]: https://github.com/hai-hq/refhir/compare/v0.0.11...v0.0.12
[0.0.11]: https://github.com/hai-hq/refhir/compare/v0.0.10...v0.0.11
[0.0.10]: https://github.com/hai-hq/refhir/compare/v0.0.9...v0.0.10
[0.0.9]: https://github.com/hai-hq/refhir/compare/v0.0.8...v0.0.9
[0.0.8]: https://github.com/hai-hq/refhir/compare/v0.0.7...v0.0.8
[0.0.7]: https://github.com/hai-hq/refhir/compare/v0.0.6...v0.0.7
[0.0.6]: https://github.com/hai-hq/refhir/compare/v0.0.5...v0.0.6
[0.0.5]: https://github.com/hai-hq/refhir/compare/v0.0.4...v0.0.5
[0.0.4]: https://github.com/hai-hq/refhir/compare/v0.0.3...v0.0.4
[0.0.3]: https://github.com/hai-hq/refhir/compare/v0.0.2...v0.0.3
[0.0.2]: https://github.com/hai-hq/refhir/compare/v0.0.1...v0.0.2
[0.0.1]: https://github.com/hai-hq/refhir/releases/tag/v0.0.1

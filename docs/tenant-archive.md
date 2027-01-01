# Tenant archives

An archive is one file with everything a [tenant](clustering.md#many-tenants-in-one-process) holds:
every version of every resource, its files, and its audit trail. Use one to take a tenant out of the
database and keep it somewhere else, and to open it again years later. ReFHIR writes an archive and
loads one. It does not encrypt or store it. An archive holds health records as plain text, so
encrypt it before you store it.

- [Write an archive](#write-an-archive)
- [Load an archive](#load-an-archive)
- [What is in an archive, and what is not](#what-is-in-an-archive-and-what-is-not)
- [The format](#the-format)
- [Read an archive without ReFHIR](#read-an-archive-without-refhir)

## Write an archive

```bash
curl -f "$REFHIR/admin/tenants/acme/archive" -H "authorization: Bearer $ADMIN_TOKEN" \
  -o acme.tenant-archive
```

The answer is `200` with the archive as its body (`application/vnd.refhir.tenant-archive`). The body
is a gzip file. It is sent as it is read, so its length is not known in advance, and no part of it is
written to the server's disk.

The archive shows the tenant at the moment of the request, whatever is written to it meanwhile. It
works for a tenant that is open and for one that is deleted and whose rows are still there. To keep
the rows until you have checked the archive, delete the tenant with
[`?grace=none`](clustering.md#the-admin-api). While an archive of a tenant is being read, the tenant
is not removed.

| Status | When |
|--------|------|
| `404` | There is no such tenant, or its rows are gone |
| `409` | The tenant is being removed, or is being loaded |

An archive reads from one snapshot, on one database connection that is not from the server's pool. Until
it is done, Postgres cannot clean up old rows of any tenant in that database. Archive a large tenant at a
quiet time.

**Check what you stored.** An error after the first byte cannot change the `200`. The server then
ends the connection without ending the body, which many clients report and some do not. Only the last
line of the archive shows that it is whole. Check it, as [below](#read-an-archive-without-refhir),
before you remove the tenant. A client that takes nothing for 10 minutes is given up.

## Load an archive

```bash
curl -f -X POST "$REFHIR/admin/tenants/acme-2031/archive?read_only=true" \
  -H "authorization: Bearer $ADMIN_TOKEN" -T acme.tenant-archive
```

This creates the tenant that the path names. The name can differ from the one in the archive. The
tenant has the same resources with the same version ids, `lastUpdated`, and history, the same files,
and the same audit trail. ReFHIR builds the search indexes again.

`read_only=true` makes the tenant [read-only](clustering.md#a-read-only-tenant), and
`read_only=false` lets it take writes. Without it, the tenant is as the archived one was.

The answer is `201` with the tenant, as `POST /admin/tenants` gives it, and two members more:

```json
{
  "loaded": {"documents": 48210, "objects": 312, "audit_rows": 90455},
  "missing_packages": ["example.forms@1.2.0"]
}
```

`missing_packages` lists the packages that the archived tenant had and that this server could not
get. The tenant works without them. What only they define (a profile, a search parameter, a value
set) is not there until you give the tenant the package
([packages](clustering.md#a-tenants-packages)).

| Status | When |
|--------|------|
| `409` | A tenant has that name, open or deleted, or an archive is being loaded under it |
| `422` | The archive cannot be loaded: it was cut short or changed, it has another `version`, or it is for another FHIR version. Also when it holds files and the server has no [object store](configuration.md#object-storage-objects). `error` says which |
| `503` | The object store did not answer, or the tenant was loaded and could not be opened |

On any of these there is no tenant, and nothing of the archive is kept. You can send the same request
again.

- **The tenant is served when the answer comes, and not before.** `GET /admin/tenants/{name}` gives
  `"status": "loading"` until then. If the process stops half way, what it had loaded is never served.
  Another process removes it, and you can send the archive again.
- **The answer can take a while after the last byte.** The indexes are built then. Set no short
  timeout in your client, or in a proxy, for the whole request or for the first byte of the answer. If
  the connection ends after all of the archive was sent, the load goes on. Ask for the tenant to see
  how it ended.
- **There is no limit on the size** of an archive, and no limit on how long it takes to send. If
  nothing arrives for 10 minutes, the load is given up.
- **The address.** A tenant loaded under its old name keeps its `public_url` and its Health Cards
  `issuer`, unless another tenant has that address. Under another name it has neither.
- **The trail's key.** To verify the loaded [audit trail](governance.md), the server needs the
  `REFHIR_AUDIT_KEY` that the trail was written with. Keep the key as long as you keep the archive.

## What is in an archive, and what is not

In it:

- Every version of every resource, superseded versions and deletions included.
- The content of each `Binary` that was in the object store.
- The audit trail, with its hashes.
- The tenant's settings, and the names and versions of its packages.

Not in it:

- **Secrets and credentials.** SMART clients, client secrets, access and refresh tokens, and
  sessions. The tenant's Health Cards signing keys. Register clients again after a load. A tenant
  that issues Health Cards gets a new key, so cards signed before do not verify against the loaded
  tenant's key set.
- Export jobs and their files.
- The request log, and the usage counters.
- Search indexes. A load builds them again.
- The content of the packages. The archive has only their names and versions. Keep the packages
  yourself if they could disappear from the registry.

A resource is in the archive as the client stored it. If a client put a secret in a resource, such as
a token in `Subscription.channel.header`, the archive has it.

## The format

This section describes version 1. ReFHIR refuses an archive of a version it does not know.

An archive is a gzip file ([RFC 1952](https://www.rfc-editor.org/rfc/rfc1952)) of JSON lines: UTF-8
text, with one JSON object on each line, and a line feed (`0x0A`) after each line, the last one
included. `kind` says what a line is. The lines come in this order: one `manifest`, the `document`
lines, the `object` lines, the `audit` lines, and one `trailer`. Nothing follows the trailer.

Version ids are strings of digits. A larger number is a later write in the same tenant.

### `manifest`

```json
{"kind":"manifest","format":"refhir-tenant-archive","version":1,"tenant":"acme","refhir_version":"0.3.0","taken_at":"2027-01-01T11:46:46.574Z","fhir_version":"4.0.1","last_version_id":"48377","settings":{"packages":["example.forms@1.2.0"],"update_as_create":true},"packages":["hl7.fhir.r4.core@4.0.1","example.forms@1.2.0"]}
```

| Member | Meaning |
|--------|---------|
| `format`, `version` | Always `refhir-tenant-archive` and `1` |
| `tenant` | The name the tenant had |
| `refhir_version` | The ReFHIR that wrote the archive |
| `taken_at` | When the archive was made (UTC) |
| `fhir_version` | `4.0.1` for R4 |
| `last_version_id` | The newest version id the tenant had given out. A loaded tenant gives out larger ones |
| `settings` | The tenant's settings, as [`POST /admin/tenants`](clustering.md#the-admin-api) takes them |
| `packages` | The FHIR packages the tenant had, as `name@version` |

### `document`

One line for each version of a resource, ordered by type, then id, then version. So the last line of a
resource is its current version.

```json
{"kind":"document","resource_type":"Patient","id":"p1","version_id":"2","previous_version_id":"1","last_updated":"2027-01-01T11:46:46.117Z","deleted":false,"resource":{"resourceType":"Patient","id":"p1","meta":{"versionId":"2","lastUpdated":"2027-01-01T11:46:46.117Z"},"active":true}}
{"kind":"document","resource_type":"Patient","id":"p1","version_id":"5","previous_version_id":"2","last_updated":null,"deleted":true,"resource":null}
```

| Member | Meaning |
|--------|---------|
| `previous_version_id` | The version this one replaced. `null` for the first, and for the first after a deletion |
| `last_updated` | When the version was written. `null` for a deletion: ReFHIR keeps no time for one. The audit trail does |
| `deleted` | `true` for a deletion, which has no content (`resource` is `null`) |
| `resource` | The FHIR resource, character for character as it was stored. Numbers keep their digits only if your JSON reader keeps them |

A `Binary` whose content is in an `object` line has no `data`. It has this instead, where the value is
the object's `sha256`:

```json
"_data":{"extension":[{"url":"https://refhir.dev/StructureDefinition/object-sha256","valueString":"49f8c899…"}]}
```

### `object`

The content of a file, ordered by `sha256`. Each file is there once, however many `Binary` versions
have it. A large file takes several lines, one after the other.

```json
{"kind":"object","sha256":"49f8c89973a516dcdace6e4938e32f5180afd8a6b0fca9f74aa282a39acf001e","offset":0,"last":true,"data":"ZmZm…"}
```

| Member | Meaning |
|--------|---------|
| `sha256` | The SHA-256 of the whole file, in hex. It is the file's name |
| `offset` | Where in the file this part starts, in bytes |
| `last` | `true` on the file's last line |
| `data` | The bytes of this part, in Base64. Decode each line by itself |

### `audit`

One line for each row of the [audit trail](governance.md), oldest first.

```json
{"kind":"audit","time_ms":1798803937471,"request_id":"b3be9853-2f67-486b-8f86-010e3314d99d","source":"http","action":"U","subtype":"update","outcome":0,"status":200,"principal":"client:portal","client_id":"portal","user":"u-17","fhir_user":"Practitioner/17","remote_ip":"192.0.2.7","resource_type":"Patient","resource_id":"p1","patient":"p1","query":null,"detail":null,"prev_hash":"e1348c4b…","hash":"c38473c7…"}
```

| Member | Meaning |
|--------|---------|
| `time_ms` | Milliseconds since 1970-01-01 UTC |
| `request_id` | The same for every row of one request |
| `source` | How the request came, such as `http`, `sync`, or `admin` |
| `action` | `C` create, `R` read, `U` update, `D` delete, `E` execute (a search or an operation) |
| `subtype` | The interaction, such as `read`, `search-type`, or `tenant-delete` |
| `outcome` | `0` success, `4` minor failure, `8` serious failure, `12` major failure |
| `status` | The HTTP status |
| `principal` | Who the request was counted for. `client_id`, `user`, and `fhir_user` name them, if known |
| `remote_ip` | The address the request came from |
| `resource_type`, `resource_id`, `patient` | What was touched, and whose record it is |
| `query`, `detail` | The search parameters, and anything else there is to say |
| `prev_hash`, `hash` | The chain, in hex. Both are `null` for a row older than the chain |

`hash` is an HMAC-SHA256 with the key that the server had in `REFHIR_AUDIT_KEY`, or a plain SHA-256 if
it had none. It covers these bytes, in this order:

1. `prev_hash` as 32 bytes. It is the `hash` of the row before, and 32 zero bytes for the first row.
2. `time_ms` as an unsigned 64-bit number. Every number here is big-endian.
3. `request_id`, `source`, `action`, and `subtype`. Each is a *text*: its length in bytes as an
   unsigned 32-bit number, and then its UTF-8 bytes.
4. `outcome` as one byte, and `status` as an unsigned 16-bit number.
5. `principal`, as a *text*.
6. `client_id`, `user`, `fhir_user`, `remote_ip`, `resource_type`, `resource_id`, `patient`, `query`,
   and `detail`. Each is one byte `0` if it is `null`, or one byte `1` and then a *text*.

### `trailer`

```json
{"kind":"trailer","documents":11,"objects":1,"audit_rows":15,"sha256":"47890f30eb1e5a452d526c2a72b86c29cb736e2d3ae881b661764836d385b2a2"}
```

| Member | Meaning |
|--------|---------|
| `documents` | The number of `document` lines |
| `objects` | The number of files, which can be fewer than the `object` lines |
| `audit_rows` | The number of `audit` lines |
| `sha256` | The SHA-256, in hex, of every uncompressed byte before the trailer line |

**A file without a trailer that matches is not an archive.** The hash shows damage and a file that was
cut short. It does not show a change by someone who also wrote a new trailer. To show that, keep the
SHA-256 of the whole file, or a signature, somewhere else.

## Read an archive without ReFHIR

Any language with gzip, JSON, and SHA-256 can read one. This Python program checks an archive. Then it
writes the current version of each resource to `resources.ndjson`, and each file to `files/`:

```python
import base64, gzip, hashlib, json, os, sys

digest, counts, trailer = hashlib.sha256(), {"document": 0, "object": 0, "audit": 0}, None
current, files = {}, {}
os.makedirs("files", exist_ok=True)
with gzip.open(sys.argv[1], "rb") as lines:
    for raw in lines:
        line = json.loads(raw)
        if line["kind"] == "trailer":
            trailer = line
            break
        digest.update(raw)
        if line["kind"] == "document":
            counts["document"] += 1
            # Later versions come later, so the last one stays. A deletion is null.
            current[line["resource_type"], line["id"]] = line["resource"]
        elif line["kind"] == "object":
            counts["object"] += line["last"]
            with open(os.path.join("files", line["sha256"]), "ab" if line["offset"] else "wb") as out:
                out.write(base64.b64decode(line["data"]))
        elif line["kind"] == "audit":
            counts["audit"] += 1

expected = trailer and (trailer["documents"], trailer["objects"], trailer["audit_rows"], trailer["sha256"])
if expected != (*counts.values(), digest.hexdigest()):
    sys.exit("not a whole archive")
with open("resources.ndjson", "w") as out:
    for resource in current.values():
        if resource is not None:
            out.write(json.dumps(resource) + "\n")
print("whole:", counts)
```

It keeps the current resources in memory. For a large archive, write each one out as the next resource
begins.

# SMART Health Cards

A [SMART Health Card](https://hl7.org/fhir/uv/smart-health-cards-and-links/cards-specification.html)
is a small, signed piece of someone's health record, such as their immunizations or a lab result.
It is a JSON Web Signature, which fits in a QR code or a file. Anyone who has it can check that
this server issued it and that it has not been changed. The only call to the server is to fetch its
public key once.

When you give ReFHIR a key to sign with, it issues cards through `Patient/[id]/$health-cards-issue`.
A card holds the data itself, so it is for something small. For a whole
[patient summary](patient-summary.md), use a [health link](health-links.md), which holds an address
and a key instead.

## Turn it on

Make a signing key. It is a P-256 private key. It is the one secret that makes cards yours:

```bash
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out health-cards.pem
chmod 600 health-cards.pem
```

Point the server at the file:

```toml
[server]
public_url = "https://refhir.example.org/fhir"

[health_cards]
key_file = "/etc/refhir/health-cards.pem"
```

You can also set `REFHIR_HEALTH_CARDS_KEY_FILE`. The file must be a PKCS#8 `PRIVATE KEY` and not
encrypted. The server refuses a key in the older `EC PRIVATE KEY` form, and gives the command that
converts it (`openssl pkcs8 -topk8 -nocrypt`). A key that cannot be used stops the server from
starting, and the server says why.

A card says where its public key is, so the server has to know the address that it is reached at.
Set `public_url`. It is required on a bind that is not loopback. A server behind a proxy on the same
machine needs it too. Without it, a card names `http://127.0.0.1`, and the server says so when it
starts. Verifiers accept only an `https` address.

With a key, the server does these things:

- It signs cards for `iss` = `[public_url]/health-cards`, or the
  [issuer you set](#an-issuer-of-your-own).
- It publishes the public key at `[public_url]/health-cards/.well-known/jwks.json`. This address
  needs no token, and it can be read from any origin, as a card verifier that runs in a browser needs.
- It lists `health-cards` among the `capabilities` of `/.well-known/smart-configuration` when that
  document is served (SMART on, or a trusted authorization server). It also lists
  `health-cards-issue` among the operations of `Patient` in the CapabilityStatement.

Without a key, it issues no cards, and `$health-cards-issue` answers `501`.

## Ask for a card

`POST [base]/Patient/[id]/$health-cards-issue`, with a `Parameters` body:

```bash
curl -X POST 'http://localhost:8080/Patient/p1/$health-cards-issue' \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType": "Parameters", "parameter": [
        {"name": "credentialType", "valueUri": "Immunization"}
      ]}'
```

The answer is a `Parameters` resource. Each card is a `verifiableCredential` parameter that holds the
signed text. Each resource in it has a `resourceLink` that says where on this server it came from:

```json
{"resourceType": "Parameters", "parameter": [
  {"name": "verifiableCredential", "valueString": "eyJ6aXAiOiJERUYi..."},
  {"name": "resourceLink", "part": [
    {"name": "vcIndex", "valueInteger": 0},
    {"name": "bundledResource", "valueUri": "resource:1"},
    {"name": "hostedResource", "valueUri": "https://refhir.example.org/fhir/Immunization/i1"}
  ]}
]}
```

When the patient has nothing to put in the card, the answer is an empty `Parameters`, not an error.

| Parameter | |
|---|---|
| `credentialType` | Required, repeatable. The kind of resource the card holds: one of `AllergyIntolerance`, `Condition`, `DiagnosticReport`, `Immunization`, `MedicationRequest`, `MedicationStatement`, `Observation`, or `Procedure`. The older `https://smarthealth.cards#immunization` and `https://smarthealth.cards#laboratory` mean `Immunization` and `Observation`. The second keeps only laboratory results. A type the server cannot make a card of is a `400`. Two or more types are "and": one card holds all of them. If the patient has none of one of them, there is no card. |
| `includeIdentityClaim` | Repeatable. The `Patient` elements that say who the card is about: `Patient.name`, `Patient.birthDate`, `Patient.gender`, `Patient.identifier`, `Patient.telecom`, or `Patient.address`. Without it, a card says the name (family and given) and the birth date. |
| `credentialValueSet` | Accepted and ignored, which the specification allows. |
| `_since` | Only what was written at or after this time goes in the card. It is a date (the start of that day, in UTC) or a date and time (a time with no zone is UTC). Give it no more than once. A resource from before the server kept times has no time of its own, so it is left out. When nothing is new, there is no card. See [When a resource was written](fhir-api.md#when-a-resource-was-written). |

Resources that are entered in error or refuted are not put in a card.

A card does not hold a resource that a patient wrote. A card says that the issuer vouches for what
it holds, and the issuer cannot vouch for what a patient entered. When a patient-scoped token
creates, updates, or patches a resource, the server adds this tag to `meta.tag`:

| `system` | `code` |
|---|---|
| `https://refhir.dev/CodeSystem/source` | `patient-written` |

A patient-scoped token cannot remove the tag with `$meta-delete`. To vouch for the resource,
update it with a token that is not limited to one patient. Send the update without the tag.

### Over /sync

A client that talks to the server over [`/sync`](sync-protocol.md) asks for a card with a
`Mutation`. The `Mutation` has the patient's id as `id`, and the same `Parameters` as `resource`:

```json
{"type": "Mutation", "requestId": 9, "udfPath": "Patient/$health-cards-issue", "args": {"id": "p1", "resource": {"resourceType": "Parameters", "parameter": [
  {"name": "credentialType", "valueUri": "Immunization"}
]}}}
```

The `result` of the `MutationResponse` is the `Parameters` above, made by the same code as the REST
answer. It is signed with the same key under the same `kid`, with the same `iss` and the same
`resourceLink` addresses. On a tenant, it is the tenant's key and issuer. A key replaced or an
issuer changed while the socket is open applies to the next card. A refusal is REST's
`OperationOutcome`, with `success: false`. Without a key, it is the `not-supported` that REST answers
with a `501`.

A card cannot be a live query. Each run signs a new one, so a subscription would issue a card on
every write to the patient's record. An `Add` of `Patient/$health-cards-issue` is answered
`QueryFailed` with `code` `not-supported`. Ask for the card when it is needed.

## What a card holds

A card is a compact JWS signed with ES256. Its header names the key (`kid`, the RFC 7638
thumbprint of the public key) and says that the payload is compressed (`zip: DEF`). Its payload
holds:

- `iss`, `nbf` (when it was issued), and no `exp`. A health card does not expire.
- `vc.type`: `https://smarthealth.cards#health-card`, and `#immunization` or `#laboratory` where
  the card holds them.
- `vc.credentialSubject.fhirVersion` and `fhirBundle`, a `collection` Bundle.

The Bundle holds the patient (`resource:0`) with the identity claims asked for, and the resources
asked for. To keep it small, it follows the card format. The resources have no `id`, no `meta`
except `meta.security`, and no narrative. A `CodeableConcept` that has a coding loses its `text`,
and a `Coding` loses its `display`. A reference points at the entry that it names (`resource:1`). A
reference to something that the card does not hold keeps its `display` if it has one. Otherwise,
the reference is dropped.

A JWS longer than 1195 characters cannot be one QR code. An immunization record fits. A long
laboratory history may not fit, and a patient summary does not. The chunked form that the
specification used for this is deprecated. For larger data, use a [health link](health-links.md).

## An issuer of your own

By default, a card's `iss` is `[public_url]/health-cards`. `public_url` is also the address of the
server's SMART and OAuth issuer. A card may need to name another address, such as a clinic's own
site, or one stable address that stands for many servers. For that, do not change `public_url`. Set
the issuer for cards on its own:

```toml
[health_cards]
key_file = "/etc/refhir/health-cards.pem"
issuer = "https://health.clinic.example"
```

You can also set `REFHIR_HEALTH_CARDS_ISSUER`. A card's `iss` is then exactly that value, with a
trailing slash dropped. It must be an `https` address, with a host and no user name, query, or
fragment. For testing, `http` is allowed for `localhost`, `127.0.0.1`, and `[::1]`. A server with a
value that is not such an address does not start. The server also refuses the setting with no
`key_file`, because it would do nothing.

A verifier fetches `[iss]/.well-known/jwks.json`, so that address has to serve the key set. The
server serves it at `/health-cards/.well-known/jwks.json`. `iss` points there only when `iss` is
`[public_url]/health-cards`. With an issuer of your own, make `[issuer]/.well-known/jwks.json` reach
the key set. To do this, route that path to the server's `/health-cards/.well-known/jwks.json` on
the proxy that serves the issuer address. Or publish the same key set there. The resource links in
the answer to `$health-cards-issue` are still addresses of this server.

`issuer` and `extra_keys_file` are settings of a server that has one key file. A process that serves
[many tenants](clustering.md#tenants-on-one-database) with `--all-tenants` keeps each tenant's own
key in its database. It takes the issuer and the replaced keys of each tenant from the admin API
instead. See [a tenant's issuer and keys](#a-tenants-issuer-and-keys).

## Keep a replaced key public

A key set that holds only the signing key ends every card it signed the day the key is replaced.
To keep those cards valid, list the public keys of the keys that you replaced in a JWKS file. Then
point the server at the file:

```toml
[health_cards]
extra_keys_file = "/etc/refhir/health-cards-retired.json"
```

You can also set `REFHIR_HEALTH_CARDS_EXTRA_KEYS_FILE`. The file is a JWKS, `{"keys": [...]}`, of
EC P-256 keys. The key set that the server publishes holds the signing key first, and then these
keys. Each key has its `kid`, and `use` and `alg` of `sig` and `ES256`. The `kid` is the RFC 7638
thumbprint of the key, which the server works out. The server refuses a `kid` in the file that is
not the thumbprint. A file with no keys is fine. **A file with a private member (`d`) is refused and
the server does not start**, so a private key cannot be published by mistake. The last 64 bytes of a
public key in DER are `x` and `y`. To make the file from the PEM of a key that you are replacing,
run these commands:

```bash
openssl pkey -in old-health-cards.pem -pubout -outform DER | tail -c 64 > xy.bin
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
x=$(head -c 32 xy.bin | b64url); y=$(tail -c 32 xy.bin | b64url)
printf '{"keys":[{"kty":"EC","crv":"P-256","x":"%s","y":"%s"}]}\n' "$x" "$y" \
  > health-cards-retired.json
rm xy.bin
```

A key from several rotations is one more entry in `keys`. You can instead take the entry from the
key set the server was publishing (`/health-cards/.well-known/jwks.json`) before you replaced the
key. The server refuses a key whose point is not on the P-256 curve or whose `use` is not `sig`.

Every process that serves one deployment needs the same signing key, the same `issuer`, and the same
`extra_keys_file`. If not, a card verifies against the key set of some processes and not others.

## A tenant's issuer and keys

A process started with `--all-tenants` signs the cards of each tenant with a key of that tenant's
own. The key is kept in the tenant's rows. When `REFHIR_SIGNING_KEY_PASSPHRASE` is set, the key is
sealed with it, as the SMART signing key is. So every process that serves the tenant signs with the
same key, and no tenant's cards verify against another tenant's keys. A tenant issues cards when it
is created with `health_cards` on. You set its issuer and its keys over the
[admin API](clustering.md#the-admin-api), which needs the admin token. Every process of the
deployment serves each change within moments, with no restart.

**The issuer.** Without one, a tenant's cards name its own address plus `/health-cards`. To name
another, give `health_cards` as an object, when you create the tenant or later:

```bash
curl -X POST "$REFHIR/admin/tenants" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"name": "clinic", "health_cards": {"enabled": true, "issuer": "https://health.theclinic.example"}}'

curl -X PATCH "$REFHIR/admin/tenants/clinic" -H "authorization: Bearer $ADMIN_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"health_cards": {"issuer": "https://cards.example.com"}}'
```

**Its address.** A tenant's own address is the one that the host's `[tenants] public_url` makes for
it. The exception is a tenant given a `public_url` of its own over the admin API (see
[a tenant's own address](clustering.md#a-tenants-own-address)). An example is the address that a
gateway in front serves it at. Its cards then name that address plus `/health-cards`, from the next
card on. The gateway has to serve `[address]/health-cards/.well-known/jwks.json` from the tenant's
key set. **Cards issued before the address changed still name the old address as `iss`.** A verifier
fetches their keys from `[old address]/health-cards/.well-known/jwks.json`. So keep that address
served for as long as those cards are in use. You can give a tenant whose address may change an
issuer that does not change, as described below.

`true` and `false` are still accepted for `health_cards`. `"issuer": null` in a `PATCH` goes back to
the tenant's own address. Turning cards off (`false`) takes the issuer with it. The issuer is
checked as the setting of a server with one key file is (above). It must be `https`, or `http` on
`localhost`, `127.0.0.1`, and `[::1]`. It must have a host, and no user name, query, or fragment. A
trailing slash is dropped. A request with an issuer that is not valid is a `400`, and changes
nothing. The cards that a tenant issued before keep the `iss` that they were signed with, and their
key stays in its key set.

**Upgrade every process first.** A tenant with an issuer is stored with `health_cards` as an
object, which a process of an earlier release cannot read. Such a process would serve that tenant
with no health cards and none of its other settings. Set an issuer only once every process of the
deployment runs this release.

Many tenants may name one issuer (a service of yours that is the issuer for all of them). Or each
may name its own. A verifier fetches `[issuer]/.well-known/jwks.json`, so that address has to serve
the key set of every tenant whose cards name it. For an issuer of one tenant, route that path to the
tenant's `/t/{tenant}/health-cards/.well-known/jwks.json` (or its host-name equivalent). For an
issuer shared by many tenants, publish a key set that holds the public keys read from each tenant's
own key set.

**Replacing a key.** `POST /admin/tenants/{name}/health-cards/rotate` makes a new P-256 key for
the tenant. The new key signs every card from then on. The key that it replaces stays in the
tenant's key set for as long as the tenant exists. So the cards that the old key signed still
verify:

```json
{
  "tenant": "clinic",
  "kid": "dQ51w4a19UPq4VpjNWVv5wBz1wly3cwNwCcILtE8Idg",
  "replaced_kid": "had9GdZLpm40kdIJjDFDKoEyAinLz9MDo_VVrBobk7c",
  "keys": ["dQ51w4a19UPq4VpjNWVv5wBz1wly3cwNwCcILtE8Idg", "had9GdZLpm40kdIJjDFDKoEyAinLz9MDo_VVrBobk7c"]
}
```

`kid` is the thumbprint of the new key, and `replaced_kid` is the thumbprint of the key that it
replaced. `keys` is every key that the key set now holds, the signing key first. The key set at
`/t/{tenant}/health-cards/.well-known/jwks.json` holds the public half of each, and never a private
member. Rotating again keeps all of them. The keys a tenant replaced are kept when the tenant is
deleted and restored. `GET /admin/tenants/{name}` reports the same `kid` and `keys` for a tenant
that issues cards. A tenant that does not issue cards is a `409`.

A process other than the one that rotated the key starts signing with the new key within a few
seconds. Until then, it signs with the replaced key, which is still in every key set. So a card from
either key verifies. If you publish a key set of your own that holds the tenants' keys, read each
tenant's key set again after a rotation.

The tenant's [audit trail](governance.md) (`GET /t/{tenant}/_audit`) records both changes. Each is
an event with the subtype `health-cards-settings` or `health-cards-rotate`. The event holds the
issuer before and after, or the `kid`s, and the client `admin-api`. Keys are never written to it.

## Who is the issuer

A card's `iss` says who vouches for it. A verifier decides whether to trust a card by deciding
whether to trust that address and the key published under it. ReFHIR signs with one key per
server, and one `iss` for it. The `iss` is `[public_url]/health-cards` unless you
[set an issuer](#an-issuer-of-your-own). On a database that many
[tenants](clustering.md#tenants-on-one-database) share, each tenant has its own `public_url` and its
own key. So each tenant has its own issuer, which you can [set for it](#a-tenants-issuer-and-keys).
One tenant can hold the records of several organizations (clinics and hospitals). Then there are two
ways to answer "who issued this card". They differ in what a verifier sees and in what you look
after.

### A. The server or tenant is the issuer (what ReFHIR does)

Every card the server or tenant signs has `iss` = `[public_url]/health-cards`, whichever organization
the patient's record belongs to.

- **Needs no change.** It is what the server does now, and what the specification's examples show.
- **One key to keep.** One key file, one key set to publish, and one thing to back up or replace.
  Replacing it ends every card that it signed, as described below. But it is one event.
- **A verifier trusts the operator, not the organization.** A card says "this tenant issued it". It
  does not say which organization's records it came from. A verifier that wants to accept cards
  from one clinic and not another cannot tell them apart by `iss`. Little inside a card can say
  either, because a card drops `meta` and every `id`, so it carries no source of its own. The
  verifier has to trust the operator for all of them. For a platform where the operator is the party
  that the verifier already trusts, that is the natural reading.
- **A leak is one key, and everyone's cards.** If the key is stolen, every organization's cards
  are at risk. The key has to be replaced, which ends every card.
- **Every organization shares one trust decision.** A verifier cannot drop one organization from its
  trusted list, and an organization cannot leave without the operator's help.

### B. A key for each Organization, inside a tenant (not built)

Each organization that issues cards would have a key of its own. Its cards would say
`iss` = `[public_url]/health-cards/[org]`, with the key set at
`[public_url]/health-cards/[org]/.well-known/jwks.json`.

- **A verifier can trust one organization and not another.** `iss` says whose records a card
  holds, so a verifier's list of trusted issuers can name a clinic. A clinic that is removed from the
  list stops being trusted, without affecting the others.
- **An organization can take its key with it.** Replacing or retiring one organization's key ends
  only its cards. The organization can keep the key when it does not want the operator to hold it.
- **A leak is bounded** to that organization's cards.
- **More to look after.** Each organization needs a key to make, store, back up, rotate, and
  publish, and a key set at its own address. To store the keys, the operator keeps a file or a
  secret for each organization. The secrets must not be readable across organizations. The number of
  keys grows with the number of organizations, and onboarding an organization means making a key.
- **A new decision for the server.** It has to know which organization a card is for. That means a
  rule for finding it from the patient (`Patient.managingOrganization`, which may be absent or point
  outside the tenant). It also means a choice of what to do when there is none, and of who may ask
  for a card on an organization's behalf. It also changes what a published `iss` means to verifiers
  already holding the old address. Each organization's address has to be reachable and `https`.
- **Verifiers see more trust surface.** A verifier that trusts the operator today would now have an
  issuer for each organization to trust. A new organization is a new entry to add.

### Choosing

| | A. Server or tenant is the issuer | B. A key for each Organization |
|---|---|---|
| Change to ReFHIR | None | New key store, new routes, a rule for which organization a card is for |
| Keys to look after | One for the server or tenant | One for each organization |
| What a verifier can trust or drop | The server or tenant, as a whole | Each organization separately |
| If a key leaks | Every card of the server or tenant | One organization's cards |
| Fits when | The operator is the party the verifier trusts, or the tenant is one organization | Verifiers must tell organizations apart, or organizations must hold their own keys |

If each organization is a tenant of its own, A already gives each its own issuer and key. B is not
needed, because tenants are the unit that has a key. B is for several organizations inside one tenant
that must be told apart by their `iss`. The server does A today. B is not built.

## Who can ask

The caller needs to be able to read `Patient`. The card holds only the kinds of resource that their
scopes let them read. Under SMART, a token that is tied to one patient asks for that patient's card.
A request for another patient's card is a `403`. See [SMART on FHIR](smart.md). Over `/sync`, the
scopes are the same. A refusal is a `MutationResponse` whose `OperationOutcome` says `forbidden`.

## Look after the key

The key set that the server publishes holds the key that it signs with. It also holds the public
keys in `extra_keys_file`, if you set one. If you replace the key and do not keep the old public key
in the set, cards signed with the old key stop verifying. Their `kid` is no longer in the set. Keep
the key safe and back it up. Either keep a replaced key's public half in `extra_keys_file`, or treat
a change of key as the end of every card that it signed. A card cannot be revoked.

To keep the key out of the image and out of the configuration file, see
[Production deployment](../deploy/production.md#smart-health-cards-signing-key).

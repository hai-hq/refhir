# SMART Health Links

A [SMART Health Link](https://hl7.org/fhir/uv/smart-health-cards-and-links/links-specification.html)
shares a patient's data without handing it over. The link is an address and a key, small enough for
a QR code. The data stays on a server, encrypted. Whoever opens the link fetches it and decrypts
it on their own device. Because the data is behind an address, it can be a whole
[patient summary](patient-summary.md). It can also expire, ask for a passcode, or be switched off.

ReFHIR is where the data comes from. It does not host links. A host holds the encrypted files and
answers the people who open the links. ReFHIR holds the patient's record. They are kept apart on
purpose. A link's protection is that the key is in the link and nowhere else. A host that only
ever holds ciphertext cannot expose a record, even if someone breaks into it. A server that holds
the clinical record does not have to answer anyone who holds a link.

This guide sets up a host, a sender, and a link. The repository has a host to run, the
[link host](../link-host/README.md), and a sender, [`share-summary.mjs`](examples/share-summary.mjs).
The sender is plain JavaScript that needs Node 20 or later and no packages. The host is a TypeScript
server, with a few npm dependencies, that runs on Node 22.13 or later or as a container.

## How the pieces fit

```
patient app ──(SMART token)──▶ ReFHIR  Patient/p1/$summary   the data
     │
     │  encrypts it with a new key; the key goes in the link and nowhere else
     ▼
 link host   ◀── holds only the encrypted file, and answers whoever opens the link
     ▲
     │  fetches the encrypted file, decrypts it with the key from the link
receiver (a clinician's app, a viewer)
```

1. **The sender** is an app the patient uses. It signs in with SMART and asks ReFHIR for the
   summary with the patient's token. It then makes a new 256-bit key and encrypts the summary with it.
2. **The host** is given the encrypted file and gives the sender a link address (the manifest URL).
   It never sees the key.
3. **The link** is `shlink:/` and a base64url JSON payload with the manifest URL, the key, an
   expiry, and a label. The sender shows it as a QR code or sends it.
4. **The receiver** opens the link and asks the host's manifest URL for the list of files. It
   fetches the encrypted file and decrypts it with the key from the link.

## Run a host

The [link host](../link-host/README.md) stores the encrypted files and answers whoever opens a link.
It is a TypeScript server that keeps its links in Postgres, or in a SQLite file when it is one machine
and wants no database server. The quickest way to run one that is ready for the internet is Docker
Compose. It starts the host, a Postgres for it, and Caddy. Caddy gets and renews an HTTPS
certificate, and keeps the admin API, `/metrics`, and the health probes off the internet.
`compose.sqlite.yaml` is the same without the Postgres. In the `link-host/deploy` directory, with a
DNS name pointed at the
machine and ports 80 and 443 open:

```bash
printf 'DOMAIN=links.example.org\nADMIN_TOKEN=%s\nPOSTGRES_PASSWORD=%s\n' \
  "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" > .env
docker compose up -d
```

The host is also a container of its own, to run against a Postgres you have:

```bash
docker build -t refhir-link-host link-host
docker run -d -p 127.0.0.1:8090:8090 \
  -e DATABASE_URL=postgres://user:password@db.example:5432/links \
  -e ADMIN_TOKEN=<a secret of 16 characters or more> \
  -e PUBLIC_URL=https://links.example.org \
  -e TRUST_PROXY=1 \
  refhir-link-host
```

`PUBLIC_URL` is the address the host is reached at. The links it makes point to this address. It
has to be `https`. The host does not serve HTTPS itself, so it has to sit behind a proxy that does
(Caddy, nginx, or a load balancer). The port is published on `127.0.0.1` only, so that the proxy on
the same machine reaches it and nothing else does. `TRUST_PROXY=1` says there is one proxy in
front, and `TRUSTED_PROXIES` can name it.

> **Warning:** Set `TRUST_PROXY` when a proxy is in front. With `TRUST_PROXY=0`, every caller counts
> as the proxy and shares one rate limit. The host logs a warning when this happens.

The host's README lists the settings, every request it answers, and what it does for you. It limits
how often it may be asked, and shuts out a caller who keeps getting a token wrong. It deletes the
files of a link when the link ends. It logs without logging anything that opens a link, and says
whether it is ready. It can be tied to the addresses your senders use. It keeps nothing on its own
disk, so any number of copies can run against the one database. It is meant to be left running.

A host has to follow the manifest protocol of the specification. Any host that does works the same
way for the receiver. How a sender puts a file on a host and gets a link address is up to the
host. The specification leaves it out, so the steps below use this host's requests.

## The sender

This script does the part between ReFHIR and the host. It fetches the summary, encrypts it, and
makes the link.

```js
// Make a SMART Health Link for one patient's summary.
//
//   FHIR_BASE=https://refhir.example.org/fhir ACCESS_TOKEN=... PATIENT_ID=p1 \
//   MANIFEST_URL=https://links.example.org/shl/<id> EXPIRES_AT=<expiresAt> node share-summary.mjs
//
// MANIFEST_URL and EXPIRES_AT are the manifestUrl and expiresAt the link host answered when it made
// the link, so that the link says it ends when the host ends it. Set LINK_FLAGS to P for a link that
// asks for a passcode, or L for one that is meant to last.
//
// It asks ReFHIR for the summary, encrypts it with a key made here, writes the encrypted file to
// summary.jwe for you to put on the link host, and prints the link. The key is in the link and
// nowhere else: the host never has it.
import { writeFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';

const base64url = (bytes) => Buffer.from(bytes).toString('base64url');

// A JWE in compact form, "alg": "dir" and "enc": "A256GCM", as the SMART Health Links
// specification asks of a file. `key` is 32 bytes.
export async function encryptFile(text, key, contentType = 'application/fhir+json') {
  const header = base64url(JSON.stringify({ alg: 'dir', enc: 'A256GCM', cty: contentType }));
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const secret = await crypto.subtle.importKey('raw', key, 'AES-GCM', false, ['encrypt']);
  const sealed = new Uint8Array(
    await crypto.subtle.encrypt(
      // The protected header is authenticated along with the content.
      { name: 'AES-GCM', iv, additionalData: new TextEncoder().encode(header), tagLength: 128 },
      secret,
      new TextEncoder().encode(text),
    ),
  );
  const ciphertext = sealed.slice(0, -16);
  const tag = sealed.slice(-16);
  // header . (empty encrypted key) . iv . ciphertext . tag
  return `${header}..${base64url(iv)}.${base64url(ciphertext)}.${base64url(tag)}`;
}

// The link: `shlink:/` and the base64url of a JSON payload that names the manifest and holds the key.
export function makeLink({ manifestUrl, key, label, expiresAt, flag = '' }) {
  const payload = { url: manifestUrl, key: base64url(key), label, exp: expiresAt };
  if (flag) payload.flag = flag;
  return `shlink:/${base64url(JSON.stringify(payload))}`;
}

async function main() {
  const { FHIR_BASE, ACCESS_TOKEN, PATIENT_ID, MANIFEST_URL } = process.env;
  if (!FHIR_BASE || !ACCESS_TOKEN || !PATIENT_ID || !MANIFEST_URL) {
    console.error('Set FHIR_BASE, ACCESS_TOKEN, PATIENT_ID and MANIFEST_URL.');
    process.exit(1);
  }
  const response = await fetch(`${FHIR_BASE}/Patient/${PATIENT_ID}/$summary`, {
    headers: { authorization: `Bearer ${ACCESS_TOKEN}`, accept: 'application/fhir+json' },
  });
  if (!response.ok) throw new Error(`$summary answered ${response.status}`);
  // The link ends when the host ends it. Without EXPIRES_AT it says a week from now, which is right
  // only for a link the host was asked to keep for a week.
  const week = 7 * 24 * 60 * 60;
  const expiresAt = process.env.EXPIRES_AT ? Number(process.env.EXPIRES_AT) : Math.floor(Date.now() / 1000) + week;
  if (!Number.isInteger(expiresAt)) {
    console.error('EXPIRES_AT is the expiresAt the link host answered, in seconds since 1970.');
    process.exit(1);
  }
  const key = crypto.getRandomValues(new Uint8Array(32));
  await writeFile('summary.jwe', await encryptFile(await response.text(), key));
  console.log(makeLink({
    manifestUrl: MANIFEST_URL,
    key,
    label: 'Patient summary',
    expiresAt,
    flag: process.env.LINK_FLAGS ?? '',
  }));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
```

It writes `summary.jwe`, which you give to the host, and prints the link. `MANIFEST_URL` and
`EXPIRES_AT` are the `manifestUrl` and `expiresAt` the host answered when it made the link. The
link's `exp` is then when the host stops answering for it. Set `LINK_FLAGS` to `P` for a link that
asks for a passcode. Use `U` for one whose address is the file, or `L` for one that is meant to last. The
encrypted file is a compact JWE (`alg` `dir`, `enc` `A256GCM`), as the specification asks of a
file.

The script is not a SMART app. It takes a token you have. A sender that is one registers as
described in [SMART on FHIR](smart.md), and signs the patient in. It asks for the scopes it needs:
`patient/Patient.rs`, and a read scope for each kind of resource the summary should hold.

## One host for many senders

A host that several apps or projects share gives each its own **client**. A client has a name, a
token of its own, and the limits and addresses that fit it. You make, change, rotate, and revoke
clients over the host's API with the admin token. You do this in a running host, with no restart:

```bash
curl -s -X POST https://links.example.org/admin/clients \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -d '{"name": "clinic-app", "allow": ["203.0.113.0/24"], "maxLifetimeDays": 30,
       "allowedContentTypes": ["application/fhir+json"]}'
#    {"id": "cl_...", "name": "clinic-app", ..., "token": "..."}   the token is said once
```

The admin API is for the operator, so the compose files' Caddy answers `404` for `/admin/*` from the
internet. Call it from the machine with `docker compose exec caddy wget -qO- --header
"Authorization: Bearer $ADMIN_TOKEN" http://link-host:8090/admin/clients`. Alternatively, open it to
your own address as `deploy/Caddyfile` says. The `curl` above is for a host where it is open to you.

A client's token makes links, and lists them (`GET /shl`). A client reads the access list of, and
switches off, only the links it made. It sees nothing of another client's links. Revoking a client
(`DELETE /admin/clients/{id}`) refuses its token at once. To switch off its live links too, add
`?endLinks=true`. The [link host's README](../link-host/README.md#who-may-make-links) has the whole API.

## Put it together

```bash
# 1. The host makes a link that ends in a week, with a passcode.
curl -s -X POST https://links.example.org/shl \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -d "{\"passcode\": \"open sesame\", \"expiresAt\": $(( $(date +%s) + 7 * 24 * 60 * 60 ))}"
#    {"id": "...", "manifestUrl": "https://links.example.org/shl/...", "manageToken": "...", "expiresAt": ..., ...}

# 2. The sender fetches the summary, encrypts it, and prints the link, which ends when the host's does.
FHIR_BASE=https://refhir.example.org/fhir ACCESS_TOKEN=$PATIENT_TOKEN PATIENT_ID=p1 \
MANIFEST_URL=<the manifestUrl> EXPIRES_AT=<the expiresAt> LINK_FLAGS=P node share-summary.mjs

# 3. The encrypted file goes on the link.
curl -s -X POST "https://links.example.org/shl/<id>/file?contentType=application%2Ffhir%2Bjson%3BfhirVersion%3D4.0.1" \
  -H "Authorization: Bearer <manageToken>" -H "Content-Type: application/jose" \
  --data-binary @summary.jwe
```

Show the link from step 2 as a QR code, or send it. Whoever opens it is asked for the passcode,
which you tell them another way. To see what they would be given, ask the manifest yourself:

```bash
curl -s -X POST "<manifestUrl>" -d '{"recipient": "me", "passcode": "open sesame"}'
```

## Keep it safe

- **A link is a key.** Anyone who has it can read what it points at, until it expires or is
  switched off. Give it an expiry when the host makes it, and the same one in the link, as the
  steps above do. If it passes through places you do not control, also give it a passcode (flag `P`).
- **Keep the host apart** from the FHIR server. Give it another address, another credential, and
  no access to the database. A host that holds only ciphertext is a much smaller thing to lose.
- **Limit what the summary holds.** The summary holds only what the sender's token may read. Ask
  the patient for the scopes that match what they want to share.
- **Switch links off** when they are no longer needed, with `DELETE /shl/{id}`. A link that is gone
  stops working at once. A copy of the data that was already opened is out of everyone's hands.
- **Read the access list** (`GET /shl/{id}/access`) for a link that matters. It says who claimed to
  ask, from where, and whether a passcode was wrong. A host limits how often a link may be asked of.
  But a short passcode that is guessed in the attempts a link allows is still a guess that worked.
  Make it long, and send it another way.

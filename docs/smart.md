# SMART on FHIR

`--smart` turns the server into a SMART App Launch 2.2 authorization server and resource server:

- Discovery at `/.well-known/smart-configuration` and JWKS at `/.well-known/jwks.json`
- Authorization code + PKCE (`S256`), EHR launch (`/oauth/ehr-launch`), and standalone `launch/patient`
- Token endpoint: `authorization_code`, `refresh_token`, and `client_credentials` (asymmetric JWT)
- OpenID Connect `id_token`, token introspection, revocation, and dynamic client registration
- SMART v1 (`patient/*.read`) and v2 (`patient/*.rs`) scopes, plus patient-compartment enforcement
- The `deidentified` scope. The server answers every request of a token that has this scope in the [de-identified view](fhir-api.md#de-identified-view). This applies over REST, `/sync`, and [MCP](mcp.md). If a client has `deidentified` in its allowed scopes, every token it gets carries the scope, whether it asked for it or not. The server refuses such a token `$export`, the audit and usage records, and SMART Health Cards.
- Operations that read a patient's record (`$everything`, `$summary`, `$document`, and `$health-cards-issue`) hold only the kinds of resource that the token's scopes let it read. `$summary` and `$health-cards-issue` are reads even when sent with `POST`. They need read scope, not create scope. A token tied to one patient uses the instance form for that patient (`Patient/[id]/$summary`). That token gets a `403` for another patient, or when it finds a patient by identifier.

Default clients: `public` (no secret) and `confidential` (`--smart-confidential-secret`). Both have the loopback redirect URIs `/cb` and `/app`. App-launch tokens cannot include `system/` scopes. To limit the scopes that the `public` client can get, set `public_client_scopes` under `[smart]`. To turn the `public` client off, set `public_client_scopes = []`.

**EHR launch.** A confidential launcher that chooses the launch context sends its secret in an HTTP Basic header. The server ignores a `client_secret` in the query.

**Refresh tokens.** Each refresh gives a new refresh token, and the old one stops working. If a client sends a used refresh token again, the server revokes every token of that grant. A refresh token for `offline_access` lives 30 days. A refresh token for `online_access` lives only 12 hours. When you revoke a refresh token, the server also revokes the access tokens of its grant. A refresh that the server refuses leaves the refresh token usable. A token in the de-identified view stays in that view after a refresh.

**Patient-scoped tokens.** A token with `patient/` scopes reads and writes only in its patient's compartment. The server checks this for each resource that an operation reads or writes, over REST, `/sync`, and MCP. The server refuses a REST path whose resource type or id is percent-encoded. In a transaction, an entry that names a resource outside the compartment by its id, or that would store one there, gets a `403` for the whole transaction. An id with nothing under it gets the same `403`, unless the entry is a `PUT` that may create it. A patient-scoped token cannot send a conditional create, a conditional update, a conditional delete, a `PATCH`, `$match`, `$submit`, or `$apply`. A person whose `fhirUser` is a `Patient` cannot get `user/` scopes.

**Browser requests.** A write must have a FHIR or JSON `Content-Type`. The server answers HTTP 415 to a write sent as `text/plain`, a form, or `multipart/form-data`. This rule does not apply to `Binary` content, `_search`, or the `/oauth` pages. The server shows the consent page only to the browser that signed in. No page can put the consent page in a frame.

**Sign-in.** `--smart` needs a login. The server does not start without one. For real use, configure an OpenID Connect provider (`[smart.oidc]` or `--oidc-issuer`/`--oidc-client-id` plus `REFHIR_OIDC_CLIENT_SECRET`). The authorize step sends users to the provider. The verified `sub` and `fhirUser` claim go into the tokens. Under `[smart.oidc]`, `allowed_claims` and `allowed_email_domains` limit who may sign in. `fhir_user_lookup` binds a person to a `Practitioner` or `Patient` when the provider has no `fhirUser` claim. `patient_from_fhir_user` looks a person up to find the patient they are. These settings are optional, and all are off by default. If a person's `fhirUser` is a `Patient`, that patient is always the launch patient. The server never shows that person the patient picker. See [deploy/production.md](../deploy/production.md#smart-sign-in-openid-connect).

A gateway in front of ReFHIR can ask `POST /oauth/introspect` (confidential or backend client credentials) for the `client_id`, `sub`, `scope`, and `exp` of an access token. A client that holds only a bearer token may introspect only its own tokens. The server describes a refresh token only to its own client.

`--smart-demo-login` skips authentication entirely. It accepts any username of up to 64 characters made of letters, digits, `-`, and `.`. It exists only for local testing.

`POST /oauth/register` requires `--smart-dcr-token`. If you omit either flag, the server generates a value. When the process has a terminal, the server prints that value once to stderr. The server never writes secrets to logs. Redirect URIs must be `https` or loopback `http`. Backend clients register with `private_key_jwt`, inline `jwks`, and `system/` scopes. EHR launch context comes from `--smart-patient` / `--smart-encounter`, not from query parameters. When you combine `--smart` with a non-loopback `--bind`, `--public-url` is required.

**A trusted authorization server.** A tenant can accept access tokens that another authorization server issues (RFC 9068 JWTs), and enforce them as its own tokens. Set `smart_trust` with the admin API. For the settings and the checks, see [A trusted authorization server](clustering.md#a-trusted-authorization-server).

## Bundles

A batch or a transaction sent to `POST /` needs the scopes that its entries need, and no others. A token that may only read can send a batch of reads. A token for one type can send entries of that type.

- **Every entry must be allowed, or none of it runs.** The server answers `403`, and the `OperationOutcome` names the method and the type of the entry that it refused. `/sync` does the same with `Bundle/batch` and `Bundle/transaction`.
- **A token that may create every type** (`system/*.c`, `user/*.write`) is let in without this check. The entries of its batch that the scopes do not allow are answered `403` one by one, and the others run. A transaction is refused whole.
- **Each entry is checked again as it runs**, as the same request sent by itself is. That check covers what the method and the type do not show: a scope with a query, `_has`, a chain, an `_include`, a conditional request, a Binary's `securityContext`, and the patient of a patient-scoped token. In a batch, an entry refused here is a `403` for that entry.
- **Anything else sent to `POST /`**, such as a Bundle with no entries or of another `type`, needs the scope to create every type.

## GraphQL

A request to `POST /graphql` needs the scopes that its fields need, and no others. `{ PatientList { id } }` needs a scope to search Patients. `PatientCreate` needs a scope to create them.

- **Every field must be allowed, or none of them runs.** The server answers `403`. The `path` in `errors` names the field that it refused. Only the operation that `operationName` picks is checked, because only that operation runs.
- **A patient-scoped token may use GraphQL** for the records of its patient. As over REST, it may not patch.
- **Each field is checked again as it runs**, as the same request over REST is. A field refused here is `null`, with an entry in `errors`, and the other fields are answered.
- **A request with no query** needs the scope to create every type.

# SMART on FHIR

`--smart` turns the server into a SMART App Launch 2.2 authorization server and resource server:

- Discovery at `/.well-known/smart-configuration` and JWKS at `/.well-known/jwks.json`
- Authorization code + PKCE (`S256`), EHR launch (`/oauth/ehr-launch`), standalone `launch/patient`
- Token endpoint: `authorization_code`, `refresh_token`, and `client_credentials` (asymmetric JWT)
- OpenID Connect `id_token`, token introspection, revocation, and dynamic client registration
- SMART v1 (`patient/*.read`) and v2 (`patient/*.rs`) scopes, plus patient-compartment enforcement
- The `deidentified` scope: every request of a token that has it is answered in the [de-identified view](fhir-api.md#de-identified-view), over REST, `/sync` and [MCP](mcp.md). Register a client with `deidentified` in its allowed scopes and every token it is given carries it, whether it asked for it or not; such a token is refused `$export`, the audit and usage records and SMART Health Cards
- Operations that read a patient's record (`$everything`, `$summary`, `$document` and `$health-cards-issue`) hold only the kinds of resource the token's scopes let it read. `$summary` and `$health-cards-issue` are reads even when sent with `POST`, so they need read scope and not create. A token tied to one patient uses the instance form for that patient (`Patient/[id]/$summary`); another patient, or finding one by identifier, is a `403`

Default clients: `public` (no secret) and `confidential` (`--smart-confidential-secret`), with loopback redirect URIs `/cb` and `/app`. App-launch tokens cannot include `system/` scopes. To limit the scopes the `public` client can get, set `public_client_scopes` under `[smart]`. To turn the `public` client off, set `public_client_scopes = []`.

**EHR launch.** A confidential launcher that chooses the launch context sends its secret in an HTTP Basic header. The server ignores a `client_secret` in the query.

**Refresh tokens.** Each refresh gives a new refresh token, and the old one stops working. If a client sends a used refresh token again, the server revokes every token of that grant. A refresh token for `offline_access` lives 30 days, and one for `online_access` only lives 12 hours. Revoking a refresh token also revokes the access tokens of its grant. A refresh that the server refuses leaves the refresh token usable. A token in the de-identified view stays in it after a refresh.

**Patient-scoped tokens.** A token with `patient/` scopes reads and writes only in its patient's compartment. The server checks this for each resource that an operation reads or writes, over REST, `/sync`, and MCP. A resource type or id in a REST path cannot be percent-encoded. A patient-scoped token cannot send a conditional create, a conditional update, a conditional delete, a `PATCH`, `$match`, `$submit`, or `$apply`. A person whose `fhirUser` is a `Patient` cannot get `user/` scopes.

**Browser requests.** A write must have a FHIR or JSON `Content-Type`. The server refuses a write sent as `text/plain`, a form, or `multipart/form-data` with HTTP 415. `Binary` content, `_search`, and the `/oauth` pages are not affected. The consent page is shown only to the browser that signed in, and it cannot be put in a frame.

**Sign-in.** `--smart` needs a login and will not start without one. For real use, configure an OpenID Connect provider (`[smart.oidc]` or `--oidc-issuer`/`--oidc-client-id` plus `REFHIR_OIDC_CLIENT_SECRET`): the authorize step sends users to the provider and the verified `sub` and `fhirUser` claim go into the tokens. Optional settings under `[smart.oidc]` limit who may sign in (`allowed_claims`, `allowed_email_domains`), bind a person to a `Practitioner` or `Patient` when the provider has no `fhirUser` claim (`fhir_user_lookup`), and look a person up to find the patient they are (`patient_from_fhir_user`); all are off by default. Someone whose `fhirUser` is a `Patient` is always that launch patient and never shown the patient picker. A gateway in front of ReFHIR can ask `POST /oauth/introspect` (confidential or backend client credentials) for the `client_id`, `sub`, `scope` and `exp` of an access token; a client holding only a bearer token may introspect only its own tokens, and a refresh token is described only to its own client. See [deploy/production.md](../deploy/production.md#smart-sign-in-openid-connect). `--smart-demo-login` skips authentication entirely (any username of letters, digits, `-` and `.` works, up to 64 characters) and exists only for local testing.

`POST /oauth/register` requires `--smart-dcr-token`. If either flag is omitted, a value is generated and printed once to stderr when the process has a terminal; secrets are never written to logs. Redirect URIs must be `https` or loopback `http`. Backend clients register with `private_key_jwt`, inline `jwks`, and `system/` scopes. EHR launch context comes from `--smart-patient` / `--smart-encounter`, not from query parameters. `--public-url` is required when `--smart` is combined with a non-loopback `--bind`.

**A trusted authorization server.** A tenant can accept access tokens that another authorization server issues (RFC 9068 JWTs), and enforce them as its own tokens. Set `smart_trust` with the admin API. For the settings and the checks, see [A trusted authorization server](clustering.md#a-trusted-authorization-server).

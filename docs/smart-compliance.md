# SMART App Launch support

ReFHIR implements SMART App Launch 2.2 as authorization server + FHIR resource server.

## Implemented

- Discovery (`/.well-known/smart-configuration`), JWKS, PKCE (S256), authorization code + refresh + client_credentials
- Interactive authorize (`/oauth/interact`): sign-in through an OpenID Connect provider (code + PKCE, nonce, ID token signature check), patient picker, and consent
- EHR launch with per-launch patient (public clients use configured `smart_patient` only)
- Dynamic client registration (initial access token)
- Scope enforcement on REST and `/sync`
- The server stores OAuth state (clients, codes, tokens, and login sessions) and the signing key in the configured database, outside the FHIR resources. It stores codes, tokens, and session ids as hashes.

## Configuration

```toml
[smart]
enabled = true

[smart.oidc]
issuer = "https://idp.example.com/realms/clinic"
client_id = "refhir"
# client secret: REFHIR_OIDC_CLIENT_SECRET
```

SMART does not start without a login. Configure `[smart.oidc]`. For testing, you can set `demo_login = true` instead. It accepts any username and verifies nothing. See [deploy/production.md](../deploy/production.md#smart-sign-in-openid-connect).

With `--memory`, OAuth state lives in the in-memory database and ends with the process.

## Sign-in notes

- Demo login (`demo_login`) is unauthenticated and for testing only. Production uses `[smart.oidc]`.
- ReFHIR does not support SAML. Use an OpenID Connect provider. You can broker most SAML identity providers through Keycloak.
- There is no group or role mapping. Every user who may sign in gets the scopes that the client requests. Narrow who may sign in with `allowed_claims` or `allowed_email_domains`.

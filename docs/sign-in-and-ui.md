# Sign-in and the web UI

## Sign-in through OpenID Connect

With `OIDC_ISSUER` set, the gateway takes access tokens from an OpenID Connect
provider such as Keycloak, as `Authorization: Bearer`, beside API keys.

```mermaid
sequenceDiagram
    participant B as Browser (/ui/)
    participant G as gateway
    participant P as Sign-in provider
    B->>G: GET /ui/ and /ui/config.json
    B->>P: Sign in (authorization code with PKCE)
    P-->>B: Access token
    B->>G: API call with Authorization: Bearer token
    G->>P: Fetch published keys (cached)
    G->>G: Check signature, issuer, audience, expiry
    G->>G: cdq-read / cdq-run / cdq-admin roles become scopes
    G-->>B: Incidents and evidence (read only)
```

- It checks the signature against the provider's published keys, the issuer,
  the audience (`OIDC_AUDIENCE`, default `cdq-api`) and the expiry.
- Roles named `cdq-read`, `cdq-run` and `cdq-admin` become scopes
  (`OIDC_ROLE_PREFIX` sets the prefix). `repair` is never given through
  sign-in.
- In multi-tenant mode the tenant comes from the `tenant` claim
  (`OIDC_TENANT_CLAIM`), and a token without one is refused.
- `OIDC_ISSUER` must be `https` unless `OIDC_ALLOW_HTTP=true`.
- `OIDC_INTERNAL_URL` sets where the gateway itself reaches the provider when
  browsers use another address, as in docker compose.

### Try it locally

```sh
echo OIDC_ISSUER=http://localhost:8180/realms/cdq >> .env
docker compose --profile oidc up --build
```

Open http://localhost:8180, sign in as `admin` / `admin-local-only`, add a user
to the `cdq` realm, give them the `cdq-read` role (and a `tenant` attribute in
multi-tenant mode), then sign in at http://localhost:8000/ui/. This Keycloak
runs in dev mode with a fixed password and plain http, so it is for trying it
out only.

### For real use

Run Keycloak yourself or use a hosted provider. Create a public client for the
UI with PKCE and the redirect `https://your-gateway/ui/`, an audience mapper
for `cdq-api`, and the `cdq-read`, `cdq-run` and `cdq-admin` roles, then set
`OIDC_ISSUER` on the gateway. `deploy/keycloak/cdq-realm.json` is a starting
point.

## The web UI

`/ui/` lists repair incidents and shows each fix's evidence chain: what
started it, each agent's finding with its evidence and tool calls, the fix and
its change, the trial run, and who decided.

- It only reads, and shows what the signed-in person or key may see.
  Approving a fix stays with the API and the CLI.
- People sign in through the provider (authorization code with PKCE, no
  client secret, client id `OIDC_UI_CLIENT_ID`, default `cdq-ui`) or paste an
  API key, which stays in that browser tab.
- The page loads nothing from other sites, and its content policy allows
  scripts from the gateway only.
- `UI_ENABLED=false` turns it off.

The files are in `services/gateway/ui/` and are built into the gateway binary.

# Control API token verification

Forge's access-token verifier uses public `jsonwebtoken` 10.4.0 (AWS-LC backend)
for JWT parsing, key conversion, signature and registered-claim validation, and
`reqwest` for HTTP. It accepts RS256 access tokens with the configured OIDC
issuer and mandatory API audience. Issuers retain their existing trailing-slash
normalization. ID tokens targeted to a browser/CLI client are rejected by API
audience validation. Hydra's `JWT` and access-token `at+jwt` types are accepted.
This does not advertise arbitrary OIDC provider support.

Forge owns the small key-fetch policy: one configured JWKS endpoint, 8 KiB token
limit, 64 KiB response limit, at most 32 published keys, 256-byte key IDs,
one-hour cache lifetime, ten-second HTTP timeout and thirty-second refresh
throttle. A mutex coalesces concurrent fetches. Unknown IDs never add cache
entries. A successful refresh replaces the key set; expired keys cannot be
served after a refresh failure. Fresh known keys remain usable during an outage.
Startup warms the cache. Empty, malformed, oversized or unusable key sets are
unavailable errors; invalid credentials are unauthenticated errors. Error text
does not contain credentials or upstream bodies.

The cache policy is local because the evaluated public helpers did not meet the
bounded-fetch contract: `jwt-authorizer` 0.15 uses older HTTP/JWT dependencies
and unbounded JSON response decoding; `jsonwebtoken-jwks-cache` 0.4 builds its
own HTTP client during fetch and decodes an unbounded body; `rs-identity-model`
0.8.1 adds a larger client stack. JWT cryptography and decoding remain entirely
library-owned. OAuth discovery and login flows were not reimplemented here.

Cluster VM classification remains in `vm_identity`: only a verified subject
matching its client ID with exactly the `forge` scope can resolve through the
explicitly configured Infra integration. Resolver failure cannot fall through
to human login. Forge still authorizes the creator against its actor and
repository state and bounds Git credential lifetime by the parent token.

The server uses `FORGE_OIDC_ISSUER`, `FORGE_OIDC_JWKS_URL`,
`FORGE_OIDC_AUDIENCE` and `FORGE_WEB_OAUTH_CLIENT_ID`. Browser discovery
uses the public issuer. The CLI reads issuer-relative paths and its audience
and client ID from [the local profile](../deploy/local/config.toml). Cluster
deployments configure `FORGE_CLUSTER_LOGOUT_URL` for Cluster session logout.
Keycloak uses its discovered end-session endpoint. The local realm adds
the API audience only to access tokens. The verifier rejects an explicit
non-Bearer token type in the claims.

One PostgreSQL database serves one issuer. First startup records the configured
issuer and subsequent startups reject changes. Before first use with existing
data, verify the issuer against the historical provider and back up the
database. The binding leaves subject links and actor IDs unchanged. Never
replace a provider's identity database while retaining the same issuer URL.
See [local setup](self-hosting.md) for the supported Keycloak configuration.

The PEM files in `crates/forge-server/tests/fixtures` are deliberately public,
throwaway RSA keys created for this test suite, never deployment credentials.

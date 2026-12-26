# Run Forge locally

Use Docker Engine and a Compose plugin with support for volume subpaths.
Reserve localhost ports
8080 and 8081. The first build downloads public dependencies and compiles Rust
and the web app. No Cluster account, cloud bucket or external identity service
is required.

```sh
docker compose up -d --build --wait
docker compose ps
```

Open [Forge](http://localhost:8080) on the Docker host. Use the hostname
`localhost` consistently for OAuth redirects. Sign in as `developer`. Read
the generated temporary password in a private terminal with
`docker compose exec identity cat /keys/first`. Keycloak requires a password
change at first login. The first repository creation assigns a handle automatically. You can also choose a custom handle.

This installation is for local development on a trusted machine. Both exposed
ports bind to IPv4 loopback. It uses HTTP and Keycloak development mode. Keep
it off the public Internet. Anyone with Docker access can read the stored keys.

## CLI and Git

Build the CLI with `make install` using the repository's Rust toolchain. Put
`$HOME/.local/bin` on PATH. Use a dedicated state directory to keep other
logins intact. Run the following from the Forge checkout.

```sh
export FORGE_STATE_DIR="$HOME/.forge-local"
mkdir -p "$FORGE_STATE_DIR"
cp deploy/local/config.toml "$FORGE_STATE_DIR/config.toml"
forge auth login --browser
forge auth setup-git
```

Keep that environment variable set for Git and Forge. Clear any existing
`FORGE_TOKEN`, `FORGE_SERVER` and `FORGE_AUTH_ISSUER` overrides. Device login
uses `forge auth login --device`. Open the approval link on the Docker host.
The Git helper is scoped to the configured origin in your global Git config.
To set a custom handle, run `forge auth handle YOUR_HANDLE`.

After upgrading from an older CLI or changing the issuer, client ID or audience,
run `forge auth logout` and sign in again. Each saved session belongs to one
OAuth profile.

From a Git checkout with commits, publish a new repository and push the branch.

```sh
forge repo create example --remote forge
git push forge HEAD:main
forge branch list
```

## Local administration

The [Keycloak console](http://localhost:8081/admin/) uses the temporary admin
account `admin`. Read its password with `docker compose exec identity cat /keys/admin`.
Create a permanent administrator and remove the temporary one. Manage accounts
in the `forge` realm. Users need the `offline_access` role for refresh tokens.
Self-registration is disabled. Forge manages repository permissions separately.

Compose generates random secrets once, imports the realm on first start and
creates the SeaweedFS bucket. Existing realms keep their stored configuration.
Caddy forwards native gRPC and gRPC-Web to the RPC listener, and Git and web
traffic to the HTTP listener. The database is bound to its configured issuer.
Use a fresh installation for a different issuer.

- Inspect startup with `docker compose logs --tail 100 forge gateway identity`.
- Stop with `docker compose down`. Start again with `docker compose up -d --wait`.
- Rebuild after source changes with `docker compose up -d --build --wait`.
- The named volumes `database`, `identity-database`, `objects`, `forge-keys`
  and `identity-keys` belong together. Back up all five while stopped and keep
  backups private. Restore all five together before startup. The Forge container
  cache can be discarded. **Adding `-v` to `docker compose down` deletes the
  installation, including Git history and identity data.**

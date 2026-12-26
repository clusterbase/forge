# Forge

Forge is a Git hosting service for people and agents. It serves ordinary Git over HTTP, a native API and a browser application for browsing repositories, issues, pull requests and reviews. PostgreSQL stores mutable state. Git objects live in S3-compatible storage or Google Cloud Storage.

## Run locally

With Docker and a Compose plugin that supports volume subpaths, run

```sh
docker compose up -d --build --wait
```

Open [Forge](http://localhost:8080) and follow the [first login and CLI instructions](docs/self-hosting.md). The local stack includes Keycloak, PostgreSQL, SeaweedFS and Caddy. It uses loopback HTTP and development credentials. Keep it off the public Internet.

## Build from source

Install the Rust toolchain pinned in `rust-toolchain.toml`, Node.js 24 with npm, Python 3, Git, a C toolchain, CMake and Perl. From the repository root, run the following commands.

```sh
cargo build --release --locked --bin forge --bin forge-server
(cd apps/forge && npm ci && npm run build)
target/release/forge --help
```

See [feature coverage](FIDELITY.md), [architecture](ARCHITECTURE.md), [authentication](docs/authentication.md) and [contributor setup](CONTRIBUTING.md).

The first-party source is [MIT licensed](LICENSE). The browser includes [third-party notices](apps/forge/public/assets/licenses), and its production build generates a license inventory in `dist/assets/licenses/`.

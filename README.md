# Forge

Forge is a Git hosting service for people and agents. It serves ordinary Git over HTTP, a native API and a browser application for browsing repositories, issues, pull requests and reviews. PostgreSQL stores mutable state. Git objects live in S3-compatible storage or Google Cloud Storage.

## Build from source

Install the Rust toolchain pinned in `rust-toolchain.toml`, Node.js 24 with npm, Python 3, Git, a C toolchain, CMake and Perl. From the repository root, run:

```sh
cargo build --release --locked --bin forge --bin forge-server
(cd apps/forge && npm ci && npm run build)
target/release/forge --help
```

The server requires a configured database, object store and compatible authentication service. The current login workflow uses Cluster OAuth client and audience conventions. An independently supported installation is still in development.

See [feature coverage](FIDELITY.md), [architecture](ARCHITECTURE.md), [authentication](docs/authentication.md) and [contributor setup](CONTRIBUTING.md).

The first-party source is [MIT licensed](LICENSE). The browser includes [third-party notices](apps/forge/public/assets/licenses), and its production build generates a license inventory in `dist/assets/licenses/`.

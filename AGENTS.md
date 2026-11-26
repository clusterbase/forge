# Forge

Forge is a Git hosting and collaboration system for human and AI development.
It stores and coordinates work; Cluster Infra executes code.

## Before changing code

Read:

1. [GLOSSARY.md](GLOSSARY.md) for the shared product vocabulary.
2. [ARCHITECTURE.md](ARCHITECTURE.md) for durable boundaries and invariants.

## Workspace

- `forge-core`: domain types and invariants; no infrastructure dependencies.
- `forge-git`: bounded Git protocol parsing, negotiation, and pack handling.
- `forge-objects`: immutable Git objects, segments, indexes, and object storage.
- `forge-postgres`: mutable transactional persistence.
- `forge-server`: API, orchestration, caching, and the only deployable binary.
- `forge-cli`: the local `forge` command; a client, never a service.

`forge-protocol` owns generated transport types in this workspace. Forge owns
the canonical schemas under `proto/cluster/forge/v1/` and generates Rust
and browser bindings together. Generator configuration and pins live in `proto/`.
Never hand-edit generated bindings.

Dependencies point inward toward `forge-core`. Keep database, object-store, and
transport types out of the domain crate.

Add no crate without a concrete ownership or dependency boundary.

## Rules

- Build the smallest working vertical slice.
- Keep Forge CLI commands simple, convenient, and optimized for the common
  developer workflow; require explicit flags only for meaningful overrides.
- Prefer concrete implementations and established libraries.
- Do not add compatibility layers, speculative abstractions, or microservices.
- Do not copy patterns from older Cluster services unless the task names one as
  a reference.
- PostgreSQL is authoritative for mutable state.
- S3-compatible or native GCS storage is authoritative for immutable Git data.
- RAM and NVMe are disposable caches and never part of correctness.
- Forge does not run code or implement runners.
- Ref publication becomes visible only after immutable data is durable.
- Never hold a database transaction open during object upload.
- Treat Git input as hostile and bound all resource use.
- Never put credentials in URLs, logs, Git remotes, or persisted VM records.

## Verification

Use red-green-refactor for behavior changes. Test meaningful failure paths with
real PostgreSQL, object storage, and Git clients where their semantics matter.
Avoid sleeps and excessive mocks.

Run the canonical gate before declaring work complete:

```sh
make check
```

It enforces formatting, compilation, strict Clippy, tests, rustdoc, the
800-line Rust file limit, advisories, dependency licenses, duplicate versions,
and dependency sources. It also checks pinned protocol bindings, browser code,
Python tests and shell syntax. For behavior changes, exercise the affected workflow
with the built CLI and a disposable test repository. See [docs/system-tests.md](docs/system-tests.md).

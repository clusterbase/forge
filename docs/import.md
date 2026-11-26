# Repository import

Forge supports atomic full-history import from a local normal or bare Git
repository:

```sh
forge repo import NAME --source PATH
```

The command captures the source's complete `refs/heads/*` and `refs/tags/*`
snapshot, hydrates shallow and partial sources in place when necessary, uploads
bounded immutable segments, and publishes one generation only after Forge has
validated the complete reachable graph. Source remotes are not changed.

## Guarantees

- An import targets a new empty Forge repository.
- Re-running the same command resumes accepted segment and ref receipts.
- A terminally failed attempt is replaced by a new deterministic attempt.
- Staged objects and refs remain invisible until atomic finalization.
- Changed source contents produce a different snapshot identity and cannot be
  mixed with an earlier attempt.
- Missing, corrupt, conflicting, expired, or unreachable data publishes
  nothing.
- Local Git discovery, remote hydration, upload requests, server graph walks,
  pack generation, and response streaming are all bounded.

The durable lifecycle and visibility invariants are defined in
[ARCHITECTURE.md](../ARCHITECTURE.md#resumable-repository-import).

## Fixed bounds

| Boundary | Current limit |
| --- | ---: |
| Immutable segment | 64 MiB |
| Objects in one segment | 65,536 |
| Segments in one import | 128 |
| Objects in one import | 1,048,576 |
| Encoded immutable segment bytes in one import | 8 GiB |
| One Git object | 8 MiB |
| Published refs in one repository | 65,536 |
| Upload-pack request | 3,485,696 bytes |
| Upload-pack wants | 65,536 |
| Upload-pack haves | 4,096 |
| Fetch request body read time | 1 minute |
| Fetch response lifetime | 10 minutes |

The import byte total counts encoded immutable segments, including their indexes;
individual object limits apply to decoded bodies. Compressed Git pack size alone
does not determine whether an import fits. A repository below the aggregate
limits can still fail when one object or segment exceeds its individual bound.

## Staging acceptance

On 2026-08-26, the exact committed CLI and server imported a disposable
TanStack Router source containing 356,182 objects and 4,297 branch and tag refs.
The acceptance proof compared every published ref, completed clean mirror and
normal clones, fetched a later update, and passed `git fsck --full`.

For a new representative repository, use a disposable source clone and require
the same checks before treating Forge as its authoritative remote:

```sh
forge repo import NAME --source source.git
git ls-remote --refs FORGE_URL
git clone --mirror FORGE_URL verified.git
git --git-dir=verified.git fsck --full
git clone FORGE_URL working-copy
git -C working-copy fetch origin
git -C working-copy fsck --full
```

Keep the source available until ref comparison, both clone shapes, fetch, and
object verification succeed. Re-run this acceptance proof after changing import
inventory, immutable storage, publication, upload-pack, ingress, or timeout
behavior.

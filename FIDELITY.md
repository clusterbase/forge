# Forge fidelity

This document records Forge's verified compatibility with ordinary Git and its
current semantic coverage of GitHub collaboration concepts. It is a capability
inventory, not a promise of GitHub endpoint compatibility or a roadmap.

## Reading the matrix

- **Supported** means the listed Forge contract works end to end within its
  documented bounds.
- **Partial** means the core workflow works but important Git or GitHub
  semantics named in the row are absent.
- **Unsupported** means Forge has no current contract for the capability.
- **Intentional non-goal** means the capability conflicts with Forge's durable
  product boundary.

GitHub product fidelity means comparable user-facing semantics. Forge does not
currently implement GitHub REST or GraphQL wire compatibility. Every Supported
or Partial row links to executable coverage or the defining protocol contract;
`make fidelity-check` rejects missing evidence and invalid statuses.

## Git protocol

| Capability | Status | Surfaces | Current contract and limits | Evidence |
| --- | --- | --- | --- | --- |
| Smart HTTP discovery, clone, and fetch | Supported | Git, HTTP | Protocol v0 advertises canonical refs and streams bounded packs for advertised SHA-1 roots. | [real Git clone tests](crates/forge-server/src/git_clone_tests.rs) |
| Smart HTTP push | Supported | Git, HTTP | Creates and compare-and-swap updates refs from validated SHA-1 pack v2 input. | [real Git push tests](crates/forge-server/src/git_push_tests.rs) |
| Atomic multi-ref push | Supported | Git, HTTP | Multiple updates must negotiate `atomic`; one request accepts at most 256 ref updates. | [receive-pack contract](crates/forge-git/src/receive_pack.rs) |
| Ref deletion | Supported | Git, HTTP | `delete-refs` is advertised; authenticated compare-and-swap deletions join ordinary atomic push batches, protected refs remain rejected, and immutable objects are retained. | [real Git push tests](crates/forge-server/src/git_push_tests.rs) |
| SHA-1 object format | Supported | Git, HTTP | Object IDs and advertised object format are SHA-1. | [Git advertisement contract](crates/forge-git/src/lib.rs) |
| SHA-256 object format | Unsupported | Git, HTTP | SHA-256 repositories and protocol negotiation are not accepted. | [SHA-1 parser contract](crates/forge-git/src/upload_pack.rs) |
| SSH Git transport | Unsupported | Git | Forge exposes smart HTTP only. | [server routes](crates/forge-server/src/lib.rs) |
| Shallow or filtered clone serving | Unsupported | Git, HTTP | Forge does not advertise shallow or filter capabilities to cloning clients. | [Git advertisement contract](crates/forge-git/src/lib.rs) |
| Full-history repository import | Supported | CLI, gRPC, HTTP | Normal, bare, shallow, and partial local sources hydrate as needed and publish one resumable atomic snapshot within fixed aggregate bounds. | [import acceptance](docs/import.md) |
| Repository integrity verification | Supported | CLI, gRPC | Checks the authoritative published graph without relying on disposable caches. | [integrity tests](crates/forge-server/src/repository_integrity.rs) |

## GitHub product semantics

| Capability | Status | Surfaces | Current contract and limits | Evidence |
| --- | --- | --- | --- | --- |
| Repository create, discover, and inspect | Partial | CLI, gRPC, gRPC-Web, web | Create, list, get, import, and integrity checks exist; delete, rename, archive, transfer, and authoritative visibility controls do not. | [repository service contract](proto/cluster/forge/v1/repository.proto) |
| Browser source view | Supported | gRPC, gRPC-Web, web | Commit history, exact commits, trees, blobs, and bounded commit comparison are available. | [source service contract](proto/cluster/forge/v1/source.proto) |
| Branch discovery and protection | Partial | CLI, gRPC, gRPC-Web, web | Branch listing and approval-based protection exist; general branch creation, rename, and deletion remain Git operations. | [repository service tests](crates/forge-server/tests/repository_grpc.rs) |
| Issues and comments | Partial | CLI, gRPC, gRPC-Web, web | Create, state-filtered list, view, comment, close, and reopen exist; edit, labels, assignees, and milestones do not. | [issue service tests](crates/forge-server/tests/issues_grpc.rs) |
| Pull-request equivalent | Supported | CLI, gRPC, gRPC-Web, web | Changes pin exact revisions and support create, list, view, review, close/reopen, dependencies, slices, and landing. | [change service contract](proto/cluster/forge/v1/change.proto) |
| Revision-pinned reviews | Supported | CLI, gRPC, gRPC-Web, web | Comment, approve, and request-changes decisions apply to one exact current revision and become stale when it changes. | [change review tests](crates/forge-postgres/tests/cases/change_reviews.rs) |
| Stacked changes and review slices | Supported | CLI, gRPC, gRPC-Web | Ordered dependencies land first; required and informational slices remain independently reviewable. | [stack tests](crates/forge-postgres/tests/cases/change_stacks.rs) |
| Change merge strategies | Partial | CLI, gRPC, gRPC-Web, web | Landing fast-forwards or creates a two-parent merge commit for conflict-free divergence, preserving the exact reviewed source. Conflicts and unrelated histories are rejected. Squash, rebase, queues, and auto-merge are absent. | [change merge tests](crates/forge-server/src/change_service_tests/merge_landing.rs) |
| Authentication and repository credentials | Partial | CLI, Git, gRPC, gRPC-Web, web | OAuth sessions and expiring repository-scoped Git credentials exist; organization ownership remains future work. | [clean-machine system test](tests/system/clean-machine.sh) |
| Audit history and repository events | Partial | CLI, gRPC, gRPC-Web, web | Durable mutation audit and checkpointed event streaming exist; GitHub-compatible webhooks do not. | [repository event tests](crates/forge-postgres/tests/cases/repository_events.rs) |
| Browser collaboration UI | Partial | web, gRPC-Web | Authentication persistence, dashboard, source, issues, pull-request listing/detail, pinned file diffs, creation from published branches, revision-pinned comment/approve/request-changes actions, and confirmed exact-revision fast-forward or merge-commit landing exist; explicit close/reopen exists. Review drafts and merge confirmations require explicit acknowledgment after revision changes, and unchanged mutation retries retain their idempotency keys. Inline diffs require the recorded refs to remain published and accept text files up to 128 KiB per side. | [browser pull-request tests](apps/forge/src/routes/pull-requests.test.tsx) |
| Actions and hosted runners | Intentional non-goal | — | Forge stores and coordinates work; Cluster Infra executes code. | [system boundary](ARCHITECTURE.md) |
| Releases and packages | Unsupported | — | Forge has no release, artifact registry, or package distribution contract. | — |
| Fork network | Unsupported | — | Forge has no repository-fork relationship or synchronization contract. | — |

## API compatibility

| Capability | Status | Surfaces | Current contract and limits | Evidence |
| --- | --- | --- | --- | --- |
| Forge native API | Supported | gRPC, gRPC-Web | Typed actor, repository, import, source, issue, and change services are the authoritative application API. | [protocol definitions](proto/cluster/forge/v1) |
| Forge CLI | Supported | CLI | The CLI exposes the common repository, issue, change, branch, commit, audit, publication, and authentication workflows. | [CLI contract](crates/forge-cli/src/lib.rs) |
| GitHub REST API | Unsupported | HTTP | Forge does not implement `/repos`, `/issues`, `/pulls`, or other GitHub REST endpoint compatibility. | — |
| GitHub GraphQL API | Unsupported | HTTP | Forge does not implement GitHub's schema, node IDs, pagination, or mutations. | — |
| GitHub webhook API | Unsupported | HTTP | Forge provides native checkpointed repository events, not GitHub webhook payloads or delivery semantics. | [event service contract](proto/cluster/forge/v1/repository.proto) |

## Maintenance rule

Update this matrix in the same change that adds, removes, or materially changes
an external capability. A status becomes Supported only after executable local
coverage and, when it crosses the server boundary, exact-revision staging proof.
Keep this inventory focused on current capabilities and their evidence.

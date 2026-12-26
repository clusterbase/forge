# Forge architecture

Forge is a Git hosting and collaboration system for human and AI software
development at large scale.

This document records durable system boundaries, authorities, invariants, and
core data flows. Canonical product terms and relationships are defined in
[GLOSSARY.md](GLOSSARY.md).
Verified Git and GitHub product coverage lives in
[FIDELITY.md](FIDELITY.md).

## Implementation scope

The source hosting, import, browsing, issues, changes, reviews, stacks, slices,
and managed VM authentication described here are implemented. Checks, harness
sessions, device registration, provenance attestations, durable evidence, teams,
and destructive garbage collection remain design contracts. Their descriptions
below specify intended boundaries, not available APIs. See
[FIDELITY.md](FIDELITY.md) for current externally supported capabilities.

## System boundary

```text
people, agents, Git clients
       |       |          |
 apps/forge  forge CLI  normal Git
       |       |          |
   gRPC-Web  gRPC     smart HTTP
       \       |          /
        Forge Rust service
        /                \
 PostgreSQL          object storage
 mutable state       immutable Git data and evidence
                          |
                     RAM/NVMe cache

agent/control layer
       |          \
       |           \ normal Forge Git URL + exact commit + scoped credential
       |            v
       +--------> Cluster Infra
                    Firecracker VM
                    ordinary Git checkout
```

Forge stores source, coordinates collaboration, and serves Git and native APIs.
It does not execute code.

Forge runs as one Rust service and one deployable process. Internal modules
have clear boundaries, but they do not become network services without a
measured scaling or isolation requirement.

## Protocol clients

Forge owns the canonical `forge.v1` schemas in `proto/cluster/forge/v1/`.
The `forge-protocol` workspace crate and browser bindings are generated from
those schemas with pinned public generators. Buf configuration and its version
pin live alongside the schemas in `proto/`. External Rust consumers pin a Forge
revision. No Go bindings are maintained without a concrete consumer.
`make protocol-check` regenerates all bindings and the operator descriptor and
rejects drift. Normal Rust and browser builds use checked-in artifacts and
need no generator or sibling checkout. Authentication and application policy
remain in the consuming service.

## State authorities

Each kind of state has one authority. No cache or derived artifact participates
in correctness.

### PostgreSQL

PostgreSQL is the authority for mutable, transactional state. Current tables cover:

- repositories and namespaces;
- refs and their current object IDs;
- publication generations;
- publication attempts, segment metadata, and object locations;
- actors, external identity links, permissions, and credentials;
- issues, change graphs, revisions, reviews, comments, and approvals;
- audit records;
- publication leases and unpublished-upload quarantine metadata.

Planned sessions, devices, evidence metadata, attestations, teams, and retention
policies must also use PostgreSQL as their authority when implemented. Checks
will require a transactional dispatch outbox; no such worker or outbox exists yet.

Ref updates use compare-and-swap semantics. An update succeeds only when the
caller's expected old object ID still matches.

### Object storage

An explicitly selected S3-compatible or native GCS store owns immutable Git
source data:

- blobs;
- trees;
- commits;
- annotated tags;
- immutable segments containing those objects.

Planned evidence and artifact bodies will use the same immutable authority.

Content is addressed by digest and cannot change after publication. Forge
uses the established `object_store` library for S3 and native GCS. Both backends
share immutable-write and read verification logic; provider selection does not
change publication correctness. GCS authenticates through application default
credentials, including workload identity in production.

The required object-store contract is narrower and stronger than "S3
compatible":

- conditional creation prevents overwriting an existing key;
- successful writes have strong read-after-write behavior;
- complete and range reads return the exact stored bytes;
- Forge can verify an application checksum independent of provider metadata;
- only the garbage collector may delete authoritative values.

The selected staging and production implementations must prove this contract.
Bucket listing consistency does not participate in publication correctness.

### RAM and NVMe

RAM and local NVMe cache validated object bodies. Fetch also stages segments
and generated packs in request-local temporary files. Parsed-tree caches,
negative lookup caches, and reusable generated-pack caches are not implemented.

Cache loss may affect latency but never correctness. Every entry is recoverable
from PostgreSQL and object storage.

## Client protocols

Forge separates control operations from source and artifact byte streams while
keeping one backend process and one public product boundary.

### Collaboration control plane

Protocol Buffers define a versioned `forge.v1` control-plane API:

- the `forge` CLI uses native gRPC over HTTP/2;
- `apps/forge` calls the same services through gRPC-Web;
- server-streaming RPCs carry resumable collaboration events;
- workflow-sized RPCs return complete bounded views instead of requiring
  client-side joins or repeated entity lookups.

Repository event streams replay the durable PostgreSQL audit sequence
oldest-first. Opaque HMAC-authenticated cursors bind an exclusive replay
position and stable high-water checkpoint to one repository; an empty cursor
starts at the current checkpoint rather than replaying history. One bounded
server-wide PostgreSQL high-water poller provides wake-ups, while every stream
re-reads durable rows so a missed or coalesced wake-up cannot lose an event.
Streams have explicit admission and buffer bounds, recheck current access, and
release their task and admission slot when the client disconnects.

Implemented services cover actors, repositories, imports, source, issues, and
changes. Mutations carry idempotency keys; handlers enforce authentication,
authorization, request bounds, and operation deadlines. Retries are defined per
operation; the transport does not retry mutations blindly.

The shared `forge-protocol` crate contains generated transport types. Handlers
map them explicitly to domain newtypes, enums, commands, and results in
`forge-core`. Generated types, status codes, and metadata never enter the domain
crate. Removed protobuf field names and numbers remain reserved, but Forge does
not run compatibility adapters for obsolete APIs.

Native gRPC and gRPC-Web authenticate OAuth access tokens through the
Forge access-token verifier using public `jsonwebtoken` and `reqwest` libraries,
with an explicit issuer and required audience. Its JWKS cache bounds response
bytes and key counts, serializes refreshes, and throttles unknown-key refreshes.
PostgreSQL pins a single issuer per installation.
First repository creation assigns a default handle to a verified subject without
interrupting publication. Concurrent publications and explicit handle claims
serialize on the subject. Claiming a custom handle updates the same durable
actor. Forge reserves the original generated path for that actor so bound
Projects and existing Git remotes keep working after a rename. PostgreSQL remains authoritative for identity links and
repository permissions. Authentication backend failures remain distinct from
rejected credentials. Smart Git HTTP uses separately issued opaque Forge
credentials because ordinary Git clients do not own the browser's OAuth
session.

### Data plane

Normal Git clone, fetch, and push use smart HTTP. Import segments use a bounded
HTTP upload endpoint. Source blob bodies stream through the `GetBlob` RPC over
native gRPC or gRPC-Web. Evidence and artifact transfers remain part of the
planned Checks contract. Credentials remain in headers or credential helpers
and never enter URLs.

The native gRPC, gRPC-Web, smart Git, health, and byte-stream routes share one
service lifecycle, authentication policy, observability model, and public TLS
origin. The process uses distinct internal HTTP and native gRPC listeners so
ingress maintains protocol-specific upstream connections; this adapter boundary
does not create another service.

## Source storage

### Git compatibility

Forge supports normal Git clone, fetch, and push over smart HTTP. Clients do not
need a Forge-specific transport.

The source engine is responsible for:

- Git object validation and hashing;
- packfile parsing and generation;
- ref advertisement and negotiation;
- atomic ref updates;
- reachability checks.

Shallow and partial clone serving are not implemented. Import can hydrate such
sources before publishing their full history.

Established Git-format libraries should be used where they are complete and
maintained. Protocol handling remains behind Forge-owned interfaces so storage
and publication rules stay explicit.

### Object layout

Forge does not turn every small Git object into an independent object-store request.
Incoming objects are stored in immutable segments with an index:

```text
(repository, object format, object ID)
    -> segment key, offset, length, object kind
```

PostgreSQL stores this durable locator. The segment's own index validates and
serves bounded range reads; it is not the global discovery mechanism. Segments,
locators, caches, and deduplication belong to exactly one repository. There is
no namespace-wide or global object pool in the initial product.

The first segment format is small and versioned. It contains:

- a format version and checksum;
- concatenated, validated object payloads;
- an index suitable for range reads;
- enough metadata to verify the complete segment.

Compaction and alternate encodings are added only when repository traces show
they are necessary.

### Identity and tenant isolation

SHA-1 repositories are supported first, while object-format identity remains
explicit in types and storage keys. SHA-256 later uses the same interfaces.

Repository authorization occurs before object lookup. Deduplication must never
allow one tenant to discover the presence or contents of another tenant's
objects.

Authorization alone does not make an object visible. Reads must also prove the
object is reachable from an authorized published root or from an explicit
capability such as a session ref. A caller who guesses the object ID of an
uploaded but unpublished object receives no evidence that it exists.

## Publication

Immutable bytes become visible only through a committed PostgreSQL generation.

A push is published by:

1. receiving and bounding the request;
2. recording a bounded publication attempt in a short transaction;
3. parsing and validating its objects;
4. verifying object IDs and graph references;
5. writing immutable repository-scoped segments with conditional creation;
6. reading back and verifying the durable writes;
7. committing one PostgreSQL transaction that:
   - registers segment metadata and object locations;
   - compares expected refs;
   - updates refs;
   - creates a publication generation;
   - records audit data;
   - marks the publication attempt complete;
8. acknowledging the push with a publication receipt.

No database transaction remains open while large object bodies are uploaded.
An active publication attempt protects its repository-scoped upload keys from
garbage collection without holding that transaction open.

If upload fails, refs do not move. If the database transaction fails, uploaded
bytes remain unreachable and garbage collection may remove them later. A
successful response means both the immutable bytes and authoritative ref update
are durable.

The domain publication primitive applies a selected batch of ref updates in one
transaction. Native Forge mutations use all-or-nothing batches. When a Git
client negotiates `atomic`, any rejected update rejects the complete requested
batch and receives Git `ng` report-status results without a receipt. An accepted
push records one authenticated receipt in the publication transaction with its
actor, generation, and every ref's previous and new object ID. The response
returns that durable receipt ID without weakening compare-and-swap behavior.
Ref deletion is a compare-and-swap update whose new object ID is absent. It
removes only the mutable ref row; immutable objects and their locations remain
subject to the ordinary retention and garbage-collection lifecycle.

### Resumable repository import

A large repository import is one publication assembled through bounded
attempt-scoped operations. It is not a sequence of pushes or partially visible
generations. Initial import supports only a repository with no published refs
or generations. This permits the repository identity to exist while every
imported ref and object remains invisible.

The source snapshot consists of:

- one object format;
- the source's default branch;
- a complete, canonical ordering of `refs/heads/*` and `refs/tags/*`; and
- every Git object reachable from those refs.

Starting an import binds an idempotency identity to the target repository and a
SHA-256 digest of the object format, default branch, and bytewise ref-name-sorted
`(ref name, object ID)` entries. Because Git object IDs bind the reachable
content, this digest identifies the complete source snapshot without a second
object manifest. The version-one aggregate limits are 128 segments, 8 GiB of
encoded segment data, 1,048,576 unique objects, and the existing 65,536
repository refs. An active attempt may be resumed for seven days from creation;
the deadline does not slide indefinitely. The server returns the attempt ID,
deadline, accepted totals, and these limits. Per-segment object, byte, and
object-size limits remain the ordinary publication limits.

The client uploads independently validated immutable segments and pages of at
most 256 final refs. Each item has a stable zero-based position and SHA-256
checksum. Repeating the same item is idempotent; reusing its position with
different content is a conflict. Object IDs occur at most once in the attempt,
ref names occur exactly once in the manifest, and upload order carries no graph
meaning. The durable attempt status returns accepted positions, checksums, and
totals so a new CLI process can continue without re-uploading accepted data.
Bounded operations accepted before the deadline keep the attempt usable, but
they never make source data readable through Git or repository object APIs.

Finalization first seals the exact segment and ref manifests. Sealing prevents
further uploads while allowing an interrupted finalization call to be retried.
Outside a database transaction, Forge verifies every immutable checksum,
segment index, object ID, object kind, ref target, tag target, and commit/tree
edge, and proves that the complete graph rooted at the manifest is present.
The default branch must be among the imported heads. Validation never relies on
objects uploaded by another repository or another attempt.

After validation, one PostgreSQL transaction:

1. locks the repository and sealed attempt;
2. rechecks that the repository still has no published refs or generations;
3. registers every segment and object location;
4. installs the complete ref manifest as generation 1;
5. records the authenticated receipt and audit data; and
6. marks the attempt published.

The transaction is the sole visibility boundary. Before it commits, ref
advertisement and repository reads observe an empty repository. After it
commits, they observe the complete imported snapshot at one generation. There
is no state in which only some imported branches, tags, segments, or objects
are published, and no database transaction remains open during upload or graph
validation.

Finalization is idempotent: retrying the same sealed attempt returns its durable
receipt. A changed source snapshot, conflicting staged item, expired or aborted
attempt, invalid graph, failed immutable verification, or repository that is no
longer empty cannot publish anything. Failed and expired attempt uploads remain
unreachable and follow the existing quarantine and garbage-collection path.

The CLI exposes this workflow as `forge repo import NAME --source PATH`. It
creates or resumes the named empty target, imports the source's complete branch
and tag snapshot without changing the source's remotes, reports durable
progress, and returns only after final publication. Rerunning the same command
with the same source snapshot resumes the attempt; changing the snapshot is a
different command and cannot reuse it.

## Reads

### Native API

Repository browsing and agent tools:

1. authorize the caller;
2. resolve the ref to an exact commit and publication generation;
3. verify each requested object is visible from that root or capability;
4. resolve objects through RAM, NVMe, then object storage;
5. validate and stream bounded results;
6. populate caches after integrity checks.

Repository integrity checks bypass RAM and NVMe to validate the current
ref-rooted graph against PostgreSQL and object storage. Repair mode invalidates
reachable disposable cache entries and attempts to repopulate them; cache
retention remains best-effort, and authoritative catalog or object data is
never rewritten.

Every multi-object response is pinned to one generation so a concurrent push
cannot produce a mixed view.

### Git fetch

Git clients:

1. authorize and advertise refs from PostgreSQL;
2. negotiate the required object set;
3. stage validated segments in a request-local disposable directory;
4. walk the requested graph and write a bounded temporary pack;
5. stream that pack and release the temporary files.

Generated packs are cache artifacts, not authoritative source data.
Initial pack generation accepts the full repository ref bound, stages validated
published segments on disposable NVMe, walks only the requested reachable
graph, and writes a bounded temporary pack before streaming it. The graph and
pack use the import-scale object and byte bounds, so a repository that Forge can
import can also be cloned without retaining its complete object bodies or
encoded pack in RAM. Unreachable catalog objects are never included.

## Managed VM CLI identity

Development microVMs can run the Forge CLI alongside Git and gh. Infra owns
explicit user enrollment, renewable VM-scoped Hydra clients, secret delivery,
and revocation. Forge accepts only a verified machine JWT with exactly the
`forge` scope, resolves its creator through Infra's authenticated HTTPS identity
endpoint, and applies ordinary Forge actor and repository authorization. Human
handle registration remains unavailable to machine credentials. Unknown,
expired, inactive, or incorrectly scoped machine identities fail closed;
identity-service outages remain unavailable errors rather than authorization.

First repository creation can also provision the verified VM creator. The guest receives only a
five-minute access token; its Hydra client secret remains outside the VM.
Forge's repository-scoped Git credentials cannot outlive that parent token.
Previously issued Git capabilities remain usable only until their bounded
expiry; native operations recheck the runtime through Infra each time.

Guest launchers supply `FORGE_SERVER` and `FORGE_CLI_LAUNCHER`, and reload the
current protected credential document for every command, including Git helper
calls. `forge repo create NAME --remote forge` publishes the current branch
alongside an existing GitHub origin while preserving its configured upstream.
Repository creation still refuses to overwrite an occupied selected remote.

## Cluster Infra boundary

Cluster Infra owns code execution. Forge integrates with it instead of
implementing runners. The revision-pinned status, retry, evidence, and landing
contract for deterministic validation lives in [docs/checks.md](docs/checks.md).

The stable boundary is ordinary Git plus a small checkout contract:

```text
CheckoutSpec {
    repository_url
    commit_oid
    destination_path
}

CheckoutGrant {
    read_credential
    expires_at
}
```

The commit ID is required and exact. A branch name may be included for display
but never replaces the commit ID.

The checkout spec is safe to persist. The grant is delivered through a separate
secret channel and is never persisted in a VM record. Its read credential is:

- short lived;
- scoped to one repository and, where practical, one commit and its reachable
  history;
- delivered separately from the repository URL;
- absent from logs, persisted VM records, shell history, and Git remotes.

Writing uses a separate short-lived capability scoped to the agent session ref.
Read access never silently grants push access.

The planned session/evidence execution flow is:

1. Forge records the harness session, its execution origin, and its association
   with an issue or change at an exact source commit.
2. Forge issues a scoped checkout capability.
3. The agent or control layer asks Infra to create a VM with the checkout
   contract.
4. Infra performs a normal Git clone and exact checkout inside the VM.
5. The agent edits and tests through Infra.
6. If authorized, the agent receives a separate write capability.
7. The agent pushes commits to its session ref in Forge.
8. Forge records the result as a change with evidence and attestations.
9. Infra owns VM shutdown and cleanup.

VMs have no direct object-store access. Infra knows nothing about Forge segments or
caches, and Forge knows nothing about Firecracker or Infra's internal RPCs.
The planned Checks integration uses one narrow authenticated job interface
between Forge and Infra. In that design, Forge commits a check request to its outbox before submitting work and never
holds a PostgreSQL transaction open across that call. The interface carries an
exact checkout specification and execution result; it does not expose either
system's internal storage or scheduler model.

## Agent collaboration model

Agents use the same repository model as people. Their behavior is represented
as durable collaboration state, not hidden execution state.

The canonical terms are defined in [GLOSSARY.md](GLOSSARY.md). This section owns
their durable relationships and invariants.

Session ancestry and review topology are independent. A delegated child session
may produce a mergeable change stacked on another change, a required or
informational slice of a larger change, or evidence without a source change.
Forge associates a root session with exactly one issue or change in a
repository. A child session inherits its parent's starting context. Completing
a session neither closes an issue nor lands a change. Forge does not replace
the harness's session ID with a separate product-facing session identifier. A
database record may have an internal key, but users always see the native
harness and session ID.

Every change revision pins its base, head, and publication generation. Reviews,
approvals, and evidence name that exact revision. Updating a revision makes its
approval stale without invalidating unrelated slices. Change dependencies form
an acyclic graph. A change cannot land until its dependencies have landed and
all current required slices are approved.

Landing fast-forwards when the reviewed head descends from the target. Otherwise,
Forge uses libgit2 in a disposable bare object database to construct a conflict-free
merge with the exact target and reviewed head as its ordered parents. Conflicts and
unrelated histories require a new source revision; Forge never resolves them by
silently choosing a side. Merge preparation accepts at most 65,536 reachable objects
and 64 MiB of source bodies and uses two admitted workers. Graph loading
resolves at most 256 known object IDs per published-catalog query, including on
warm caches, and reads at most eight independent bodies concurrently. Unique
objects are counted when discovered; catalog byte lengths are reserved before
starting a batch, including queued and outstanding reads. Dependency chains
still require successive queries. Body validation and repository-scoped
publication checks remain mandatory. Cancellation drops outstanding fetches.
Merge construction uses no worktree, external drivers, hooks, network transport,
or user Git configuration.
The scratch index carries the exact target tree's tracked `.gitattributes`,
including binary and union merge rules. User attributes are disabled. The Unix
service host must have no `/etc/gitattributes`; merges fail closed if it exists,
because libgit2 cannot disable that source per repository without changing global
process state. The immutable service image satisfies this requirement.

Generated objects receive an active upload lease and immutable read-back verification
outside the landing transaction. The transaction rechecks authorization, the exact
revision and both ref generations, dependencies, slices, and protected-ref reviews
before atomically cataloging the segment, publishing the target, recording the merge
commit receipt, and closing linked issues. The reviewed revision retains its original
head. Retries return the recorded landing commit even after later ref movement.

Explicit close/reopen operations require repository write permission and persist
an actor-scoped idempotency receipt with audit history. Replaying an old command
returns its original receipt without reapplying the state change. Close/reopen,
review, landing and ref publication serialize on the repository row before
locking the change. Closed changes retain revisions and reviews, reject new
reviews and landing, and do not track pushes. Reopening requires published base
and head branches and atomically captures their current source snapshot.
An unchanged snapshot preserves the current revision; changed commits, ref names
or publication generations create a new revision and make prior approvals stale. Landed changes remain terminal.

A change may link to any number of issues. A `relates` link records context
without changing issue state. A `closes` link closes its issue only when the
change lands into the repository's default branch. Landing into another branch
does not close issues. Forge applies those closing links in the same PostgreSQL
transaction that publishes the landing ref. Authorized users may also close
issues explicitly through a separate idempotent audited mutation, and may
reopen a closed issue. Issue reads carry the authoritative state, while bounded
listings select open, closed, or all issues in PostgreSQL before applying their
limit.

A slice cannot land independently. Its current head must remain reachable from
the current parent head. The initial product preserves child commit IDs through
composition; it does not claim provenance across squash or rebase operations.

Forge stores provenance beside Git commits instead of changing commit messages
or Git notes. An attestation records:

- the embedded Git author and committer;
- the actor that authenticated the push;
- the producing agent, harness name and version, and harness-native session ID;
- the execution origin kind and its device or environment ID;
- the verification level of each provenance claim;
- responsible humans in named roles;
- the publication generation and supporting evidence.

The agent identity is a Forge-scoped, typed name such as `bot:alice`; it is not
the harness or a session. The identity can persist across sessions and
harnesses, while every attestation still names the exact harness and its
session ID that produced the commit.

A local device ID is random and bound to a registered installation key. Forge
never derives it from a MAC address, disk serial, or other hardware fingerprint.
A Forge- or Infra-managed VM or sandbox uses its control-plane environment ID.
For other environments, the CLI records the provider and opaque environment ID
when available.

Origin claims have explicit strength. `managed` means Forge or Cluster Infra
attested the environment. `device-signed` means a registered installation key
signed the claim, which identifies that installation but does not prove its
physical location or isolation. `reported` means the harness or CLI supplied
the value without independent verification. The UI never presents reported
provenance as verified.

Forge attributes only commits introduced relative to the session's snapshot.
Inherited commits keep their existing provenance. An embedded Git identity maps
to a Forge account only through verified identity data. Linking a session to an
existing change succeeds only when Forge can prove that session published the
relevant commit range.

The model guarantees:

- every write is attributable to a human, service, or agent identity;
- every associated harness session advances one issue or change;
- every session starts from an exact commit;
- every child session records its parent without implying review dependency;
- concurrent sessions write isolated refs;
- agents and people use the same review and ref-update rules;
- authorization is explicit, scoped, expiring, and auditable;
- reviews and evidence remain pinned to exact change revisions;
- required slices gate their parent while informational slices do not;
- verified agent attribution names one harness and its native session ID;
- every execution origin states whether it is managed, device-signed, or
  reported;
- mutation APIs accept idempotency keys;
- stable structured APIs and event streams avoid screen scraping and broad
  polling.

The first workflow is one agent checking out an exact commit, changing it,
testing it, pushing to an isolated ref, attaching evidence, and submitting a
change. The companion CLI may combine validation, push, evidence, attestation,
and change submission into one idempotent command while normal Git remains
available. It can also create an issue and associate the current harness
session atomically so durable tracking does not add a second setup step, or
associate that session directly with an existing change for review follow-up.
Autonomous planning frameworks, model hosting, prompt management, and generic
workflow engines are outside this boundary.

## Security invariants

- Authorize every source and metadata operation at repository scope.
- Prove published-root or capability reachability before returning source.
- Use short-lived, least-privilege credentials.
- Enforce protected refs in the publication transaction.
- Enforce dependencies, required-slice approvals, and target compare-and-swap in
  the landing transaction.
- Bound push bytes, object counts, graph depth, inflation, and processing time.
- Verify object and segment checksums on writes and cache fills.
- Never place credentials in URLs or logs.
- Audit authentication, ref changes, approvals, and agent actions.
- Encrypt transport and durable storage.
- Implement deletion as retention state followed by auditable garbage
  collection.
- Treat Git parsing, pack inflation, path handling, and graph traversal as
  hostile-input boundaries.

## Recovery and garbage collection

PostgreSQL refs and generations identify visible roots. Object storage contains
the immutable graph reachable from those roots plus temporarily unreachable
uploads and retained history.

Recovery works from PostgreSQL and object storage without RAM, NVMe, or
generated packs. Current publication maintenance expires stale attempts and
quarantines unpublished uploads; it does not delete object-store data.
Repository deletion, retention policy, and destructive collection are not
implemented. A future garbage collector must:

1. snapshot authoritative roots at a known database point;
2. include retention, legal-hold, and in-flight publication roots;
3. mark live objects and their containing segments;
4. quarantine only wholly unreachable segments for a configured interval;
5. delete a segment only after a later pass confirms it remains wholly
   unreachable;
6. record an auditable deletion result.

Repository deletion first changes retention state. It never immediately issues
unbounded object deletes. Unreachable objects that share a segment with live
objects remain stored. Reclaiming those bytes requires compaction and is a
measured optimization, not an initial correctness dependency.

## Operational invariants

The current Prometheus registry exposes publication-stage counts and durations
and publication-maintenance row counts. See
[telemetry.rs](crates/forge-server/src/telemetry.rs) for metric names and labels.
Cache, RPC, stream-lag, database saturation, and garbage-collection byte metrics
are not yet implemented.

Structured publication logs include repository, attempt, segment, stage, outcome,
and elapsed time. Credentials and source contents must never be logged.

`/health` and `/ready` currently return static success responses after startup;
they do not probe PostgreSQL or object storage per request. Dependency and
cache-loss verification therefore requires the real Git and integrity workflows,
not an HTTP readiness response alone.

### Organization-owned Build repositories

A verified VM identity contains its creator's subject and its enrolled
organization UUID. A repository created through this identity belongs to that
organization's stable Forge namespace. A human publishing directly creates a
personal repository. Existing personal bindings retain their ownership.

Forge authorizes organization repository lookup, branch listing, Git credential
issuance, and each smart HTTP request against the current organization directory.
The POST to the configured `FORGE_MEMBERSHIP_URL` uses the Forge service's
`FORGE_MEMBERSHIP_TOKEN` and sends the authenticated subject and owning
organization UUID. Use HTTPS or an internal Kubernetes service protected by NetworkPolicies. HTTP 204 grants access. Membership decisions are not cached.
A VM is additionally restricted to its enrolled organization for organization
repositories. The namespace holds the repository grant. Credentials and
publication audit records identify the individual human.

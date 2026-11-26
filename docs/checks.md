# Checks design

Status: planned. Forge has no Checks API, persistence, dispatch worker,
`forge check` command, or required-check landing enforcement. The contract below
is a design for future implementation; managed VM checkout is a separate shipped
integration.

Forge Checks record deterministic validation of an exact change revision.
Cluster Infra executes the validation in an isolated build machine; Forge does
not implement runners or a workflow engine.

This document owns the Checks product model and the Forge-to-Infra contract.
The durable system boundary remains in
[ARCHITECTURE.md](../ARCHITECTURE.md#cluster-infra-boundary), and canonical terms
remain in [GLOSSARY.md](../GLOSSARY.md).

## Product model

A **check suite** groups the check runs requested together for one revision. A
**check run** is one named deterministic validation in that suite. A **check
attempt** is one execution of a run; re-running a check creates another attempt
without erasing prior results.

Every suite names one exact change revision, including its base commit, head
commit, and publication generation. A result for one revision never satisfies
another revision. When a change receives a new revision, earlier suites remain
visible as history and become stale relative to the current revision; `stale`
is a relationship to the change, not a terminal execution conclusion.

An attempt has a status and, once completed, a conclusion:

| Status | Meaning |
| --- | --- |
| `queued` | Forge accepted the attempt but Infra has not started it. |
| `running` | Infra is executing the attempt. |
| `completed` | Execution ended and the conclusion is immutable. |

| Conclusion | Meaning |
| --- | --- |
| `success` | Every configured step passed. |
| `failure` | A configured step exited unsuccessfully. |
| `cancelled` | An authorized cancellation stopped the attempt. |
| `timed_out` | An enforced execution deadline expired. |

The newest accepted attempt is the current result for its run. A pending or
unsuccessful current attempt does not fall back to an earlier success. Late or
duplicate Infra updates cannot change a terminal attempt or overwrite a newer
attempt.

Checks and reviews are different product concepts. A deterministic build,
test, lint, or scanner produces a check. A human or agent evaluating a change
produces a revision-pinned review, even when Cluster Infra hosts the agent's
sandbox. Review evidence may reference checks, logs, and artifacts without
turning the review itself into a check.

## Ownership

Forge owns:

- suite, run, and attempt identity;
- the exact revision and manifest digest attached to each suite;
- authorization, audit records, and idempotent mutations;
- status history and the current result;
- required-check policy and landing enforcement;
- user-facing API, CLI, and web presentation;
- durable evidence metadata and content-addressed evidence bodies.

Cluster Infra owns:

- build-machine admission, scheduling, and allocation;
- isolated execution and resource limits;
- step deadlines, cancellation, and teardown;
- runtime log collection, masking, caches, and artifact capture;
- the Infra job identifier and operational execution state.

Forge does not model nodes, VM images, Firecracker, queues, or Infra's internal
storage. Infra does not read Forge's PostgreSQL tables, object segments, or
caches.

## Configuration

The initial executor uses Infra's existing `.cluster-ci.yaml` format. Forge
does not add an Actions-compatible language or duplicate Infra's build-spec
parser.

For a revision-pinned run, Forge reads the manifest from the revision's exact
head commit, records its digest, and submits those exact bytes to Infra. Infra
remains the only validator of the build spec. Reading from the checked-out
working tree, default branch, or a moving ref is invalid because it could run
configuration different from the recorded revision.

A minimal manifest is:

```yaml
version: 1
timeout_sec: 3600

cache:
  - ecosystem: cargo

steps:
  - run: make check
```

## Submission and checkout

Creating an attempt and its dispatch event is one PostgreSQL transaction. A
background worker submits the committed event to Infra; Forge never holds a
database transaction open across an Infra request.

The durable checkout input is:

```text
CheckoutSpec {
    repository_url
    commit_oid
    destination_path
}
```

The commit ID is mandatory. Infra checks out that exact commit in detached
state and verifies `HEAD` before executing any configured step. A branch name
may be carried for display but is never an execution input.

Private checkout uses a separately delivered, short-lived read grant. The
credential is absent from the repository URL, build-job record, VM record,
logs, shell history, and persisted Git remote. It grants no write authority.
Infra receives the credential only through its secret-delivery path and installs
it through Git's credential mechanism for the checkout. Infra removes the
credential before any repository-controlled step runs; build commands never
inherit checkout authority.

The submission is idempotent by Forge attempt ID. Infra returns the same job
identity when Forge retries an accepted submission with identical inputs and
rejects reuse with different repository, commit, manifest, organization, or
limits.

## Results and evidence

Infra reports state against both the Forge attempt ID and its own job ID.
Updates are authenticated, retryable, and monotonic:

```text
queued -> running -> completed(success | failure | cancelled | timed_out)
```

Forge records timestamps, the producing service identity, execution environment
identity, exit summary, and immutable manifest and revision identities. Runtime
logs remain Infra operational data until Forge publishes them as evidence. Any
log or artifact retained as Forge evidence is copied into Forge's immutable
object storage, addressed by digest, and attached to the exact attempt and
revision. An Infra URL alone is not durable Forge evidence.

Cancellation is an idempotent Forge mutation. Forge records the request before
asking Infra to stop the job. A race with normal completion preserves whichever
terminal result Infra established first; neither side fabricates success.

## Landing policy

A repository may require named checks from named trusted producers. A required
check is satisfied only when the current revision's current attempt completed
successfully. A similarly named result from another producer, an older
revision, or an earlier attempt does not satisfy the requirement.

Landing rechecks the unchanged revision and every required result in the same
transaction that publishes the target ref. Strict testing of the synthesized
post-merge commit and merge queues are later capabilities; Forge does not imply
either from a successful head-revision check.

Manual runs use an organization the caller is authorized to fund. Before Forge
can trigger billed checks automatically, the repository must have an
authoritative execution organization. Forge does not create a parallel team or
temporary service-organization model for CI.

## Delivery sequence

The following describes planned Checks behavior. Project/Sandbox Forge source
binding, immutable resolution and fresh checkout are implemented in Cluster Infra.
Those runtimes use managed credentials; a check job has a separate credential
lifecycle because repository-controlled steps must not retain checkout authority.

The next increment is the checkout prerequisite: deliver a just-in-time read
grant scoped to one repository and exact checkout, use Git's credential mechanism,
and remove the credential before running repository-controlled steps. Verify
expiry and scope rejection, absence from persisted job data/remotes/logs, and a
real `hello-world` checkout with the environment's configured TLS trust. This
increment does not add automatic triggers or landing requirements.

## Manual slice

Once job checkout is verified, the first end-to-end Checks increment is narrow:

1. `forge check run CHANGE` resolves the current revision and reads its
   `.cluster-ci.yaml`.
2. Forge creates one suite, one run, and its first attempt.
3. Infra checks out the exact head commit in one isolated build machine and
   executes the manifest's ordered steps.
4. The CLI streams masked logs and exits with the attempt's result.
5. Forge shows the result against that exact revision in the CLI and change
   page.

Automatic triggers and required landing checks build on this working manual
path. Multiple jobs, dependency graphs, matrices, reusable actions, schedules,
deployments, marketplace actions, arbitrary repository-event automation, and
GitHub Actions compatibility are not part of the initial product.

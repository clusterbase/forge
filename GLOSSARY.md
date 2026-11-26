# Forge product glossary

This is the small set of Forge-specific words we use when discussing the
product. It is a glossary, not a system specification. Architecture, protocol,
storage, and lifecycle rules belong in [ARCHITECTURE.md](ARCHITECTURE.md).

Terms for sessions, devices, provenance, evidence, and Checks describe the
planned product model; their presence here does not imply implemented APIs.
See [FIDELITY.md](FIDELITY.md) for shipped capabilities.

Use ordinary Git and software-development language for everything not listed
here.

## People and work

| Term | Meaning |
| --- | --- |
| **User** | A person whose Cluster identity is explicitly linked to a Forge actor. |
| **Agent** | A named automated teammate working for a user or team, identified like `bot:alice`. |
| **Harness** | The software running an agent, such as Codex or Cluster. |
| **Issue** | A requested outcome with discussion, ownership, and status. Users and agents work from the same issues. |
| **Session** | A harness-owned conversation or run, identified by an opaque ID in that harness's namespace. A delegated subagent can have its own child session. |
| **Snapshot** | The exact repository commit and Forge generation from which a session started. |
| **Device** | A registered local Forge installation. Its opaque Forge ID is bound to an installation key, not derived from hardware identifiers. |
| **Environment** | The place a session ran, such as a local device, cloud VM, or sandbox. Managed environments have their own ephemeral IDs. |

A session can advance exactly one issue or change in a repository. A child
session inherits its parent's starting context. Parent and child sessions
describe who delegated the work; they do not decide how the resulting code
must be reviewed or merged. Finishing a session does not close an issue or
merge a change.

An issue is **open** while its requested outcome remains active and **closed**
when it is complete or no longer active. Authorized users may close or reopen
an issue explicitly; landing a closing change may also close it.

## Changes and review

| Term | Meaning |
| --- | --- |
| **Change** | Forge's equivalent of a pull request or merge request, shown as **Pull request** in the browser: a proposed set of commits to review and merge. A change can link to multiple issues. |
| **Revision** | One exact version of a change, identified by its base and head commits. New commits create a new revision. |
| **Stack** | Two or more changes that are reviewed separately and merged in dependency order. |
| **Slice** | Part of one larger change that is reviewed separately but merges only with its parent change. |
| **Review** | Feedback on one revision of a change or slice. |
| **Approval** | A review decision accepting one revision. It becomes stale when that revision changes. |
| **Check suite** | The deterministic validations requested together for one exact revision. |
| **Check run** | One named deterministic validation in a check suite. |
| **Check attempt** | One execution of a check run. A rerun creates a new attempt and preserves earlier results. |
| **Required check** | A named check from a trusted producer whose current attempt must succeed before its revision can land. |
| **Evidence** | Test results, checks, logs, or artifacts attached to a session or revision. |
| **Provenance** | Forge's record of which user, agent, harness session, and execution environment produced a commit or change, including how each claim was verified. |

An open change can receive revisions, reviews and landing. Authorized users can
close it without landing, then reopen it while its source branches exist.
Reopening captures a new revision when source commits, ref names or publication
generations changed while closed, making prior approvals stale. Closing preserves history and does
not close linked issues. A landed change cannot be closed or reopened.

A change can **relate to** an issue without closing it, or declare that it
**closes** an issue. Landing a change into the repository's default branch
closes every issue named by a closing link; landing elsewhere does not. Issues
can also be closed manually.

A required slice must be approved before its parent change can merge. An
informational slice improves visibility but does not block the parent.

Checks are deterministic validation; reviews are human or agent judgment. Both
name an exact revision and become stale relative to a change when that revision
is replaced. The complete Checks contract lives in
[docs/checks.md](docs/checks.md).

## Source state

| Term | Meaning |
| --- | --- |
| **Publication** | The successful operation that makes uploaded Git objects visible by updating repository refs. |
| **Generation** | Forge's numbered version of a repository's published ref state. It is not a Git commit. |
| **Import** | A resumable assembly of an empty repository's complete branch and tag snapshot that becomes visible as one publication. |

## Example

Pete starts a Codex agent session for an issue. That agent delegates a focused
part to the teammate `bot:alice`, which gets its own child session. If Alice's
work will merge first, it submits a change stacked below the parent change. If
the work will merge only as part of the larger change, it submits a slice
instead.

Pete can review Alice's required slice independently. His approval then allows
the parent change to merge.

If Pete later asks `bot:alice` to address review feedback on the existing
change, that new session starts from the change rather than creating another
issue.

Forge can show one of those commits as:

```text
85084bb · @pete · bot:alice · Codex session 06991542 · local device dev_7f3a (device-signed)
```

Here `@pete` is the responsible user, `bot:alice` is the agent identity, and
`06991542` is Codex's session ID. The origin could instead be a managed cloud VM
or sandbox with an environment ID. The Git author remains part of the commit.
Provenance is Forge metadata and does not rewrite the commit message or commit
ID.

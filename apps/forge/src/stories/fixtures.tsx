/** Stub APIs and sample data that let stories render real pages without a Forge server. */
import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { useState, type ReactNode } from "react";
import { MemoryRouter, Route, Routes } from "react-router";
import type { ChangeApi } from "@/api/changes";
import type { RepositoryEventSource } from "@/api/repository-events";
import { AppShell } from "@/components/app-shell";
import {
  ChangeIssueRelation,
  ChangeReviewDecision,
  ChangeSchema,
  ChangeState,
  ListChangeReviewsResponseSchema,
  ListChangesResponseSchema,
  type Change,
} from "@/gen/cluster/forge/v1/change_pb";
import { ListBranchesResponseSchema, RepositoryPermission, RepositorySchema, type Repository } from "@/gen/cluster/forge/v1/repository_pb";
import { CompareCommitsResponseSchema, PathChangeKind, TreeEntryKind } from "@/gen/cluster/forge/v1/source_pb";
import { displayBytes } from "@/lib/source-path";
import { RepositoryLayout } from "@/routes/repository-layout";

const encode = (text: string) => new TextEncoder().encode(text);
const ago = (minutes: number) => BigInt(Math.floor(Date.now() / 1000) - minutes * 60);

export const repository = create(RepositorySchema, {
  repositoryId: "repo-forge",
  owner: "acme",
  name: "forge",
  defaultRefName: "refs/heads/main",
  permission: RepositoryPermission.WRITE,
});

export const readOnlyRepository = create(RepositorySchema, { ...fields(repository), permission: RepositoryPermission.READ });

function fields(value: Repository) {
  return { repositoryId: value.repositoryId, owner: value.owner, name: value.name, defaultRefName: value.defaultRefName };
}

export const RETRY_BEFORE = `import { sleep } from "./time";

export interface RetryOptions {
  attempts: number;
  delayMs: number;
}

const DEFAULTS: RetryOptions = { attempts: 3, delayMs: 200 };

/** Runs \`task\` until it succeeds or the attempts run out. */
export async function retry<T>(task: () => Promise<T>, options: Partial<RetryOptions> = {}): Promise<T> {
  const { attempts, delayMs } = { ...DEFAULTS, ...options };
  let failure: unknown;
  for (let attempt = 0; attempt < attempts; attempt++) {
    try {
      return await task();
    } catch (error) {
      failure = error;
      await sleep(delayMs);
    }
  }
  throw failure;
}

export function isTransient(error: unknown) {
  return error instanceof Error && /timeout|reset/i.test(error.message);
}

export function describe(error: unknown) {
  return error instanceof Error ? error.message : String(error);
}
`;

export const RETRY_AFTER = RETRY_BEFORE.replace(
  "  attempts: number;\n  delayMs: number;\n",
  "  attempts: number;\n  delayMs: number;\n  /** Multiplier applied to the delay after each failure. */\n  backoff: number;\n",
)
  .replace("{ attempts: 3, delayMs: 200 }", "{ attempts: 5, delayMs: 200, backoff: 2 }")
  .replace("const { attempts, delayMs } =", "const { attempts, delayMs, backoff } =")
  .replace("      await sleep(delayMs);", "      if (!isTransient(error)) throw error;\n      await sleep(delayMs * backoff ** attempt);")
  .replace("/timeout|reset/i", "/timeout|reset|unavailable/i");

const FILES: Record<string, { before?: string | Uint8Array; after?: string | Uint8Array; oldMode?: number; newMode?: number }> = {
  "README.md": {
    before: "# Forge\n\nGit hosting for people and agents.\n",
    after: "# Forge\n\nGit hosting for people and agents.\n\n## Retries\n\nTransient failures back off exponentially.\n",
  },
  "scripts/deploy.sh": { before: "#!/bin/sh\nset -eu\n./build\n", after: "#!/bin/sh\nset -eu\n./build\n./verify\n", oldMode: 0o100644, newMode: 0o100755 },
  "src/assets/logo.png": { before: new Uint8Array([137, 80, 78, 71, 0, 1]), after: new Uint8Array([137, 80, 78, 71, 0, 2]) },
  "src/legacy/backoff.js": { before: "module.exports = function backoff(attempt) {\n  return 200 * attempt;\n};\n" },
  "src/retry.test.ts": {
    after: `import { expect, test } from "vitest";\nimport { retry } from "./retry";\n\ntest("gives up on permanent failures", async () => {\n  await expect(retry(() => Promise.reject(new Error("denied")))).rejects.toThrow("denied");\n});\n`,
  },
  "src/retry.ts": { before: RETRY_BEFORE, after: RETRY_AFTER },
};

const bytes = (value: string | Uint8Array | undefined) => (value === undefined ? new Uint8Array() : typeof value === "string" ? encode(value) : value);

type ChangeOverrides = Partial<Pick<Change, "state" | "body" | "title" | "dependencyNumbers">> & { issueLinks?: [] };

export function change(overrides: ChangeOverrides = {}): Change {
  return create(ChangeSchema, {
    changeId: "change-42",
    repositoryId: repository.repositoryId,
    number: 42n,
    author: "mira",
    title: "Back off exponentially on transient failures",
    body: "Retries hammered the object store at a fixed interval.\n\n- Adds a `backoff` multiplier to `RetryOptions`\n- Stops retrying errors that are not transient\n- Removes the unused legacy helper\n\nSee the [design note](https://example.com/retries).",
    state: ChangeState.OPEN,
    createdAtUnixSeconds: ago(190),
    revision: {
      number: 3n,
      baseRefName: "refs/heads/main",
      baseCommitId: "4f9c2e7a1b3d5f60718293a4b5c6d7e8f9a0b1c2",
      baseGeneration: 12n,
      headRefName: "refs/heads/retry-backoff",
      headCommitId: "a81d03c5e7f9b2d4c6e8f0a1b3c5d7e9f1a2b3c4",
      headGeneration: 15n,
    },
    issueLinks: [{ issueNumber: 17n, relation: ChangeIssueRelation.CLOSES }],
    dependencyNumbers: [40n],
    ...overrides,
  });
}

const reviews = [
  { reviewId: "r3", revisionNumber: 3n, reviewer: "jonas", decision: ChangeReviewDecision.APPROVE, body: "Backoff maths checks out. Ship it.", createdAtUnixSeconds: ago(12) },
  { reviewId: "r2", revisionNumber: 3n, reviewer: "priya.n", decision: ChangeReviewDecision.COMMENT, body: "Should `unavailable` be matched case-sensitively?", createdAtUnixSeconds: ago(45) },
  { reviewId: "r1", revisionNumber: 2n, reviewer: "jonas", decision: ChangeReviewDecision.REQUEST_CHANGES, body: "Permanent errors still retry five times.", createdAtUnixSeconds: ago(150) },
];

const pending = <T,>() => new Promise<T>(() => undefined);

/** A working in-memory `ChangeApi`; pass overrides to stage loading, empty, and failure states. */
export function changeApi(overrides: Partial<ChangeApi> = {}, shown = change()): ChangeApi {
  return {
    setState: async (_owner, _repository, draft) => ({ changeNumber: draft.changeNumber, state: draft.state }) as never,
    merge: async (_owner, _repository, draft) =>
      ({ number: draft.changeNumber, revisionNumber: draft.revisionNumber, headCommitId: draft.headCommitId, generation: 16n }) as never,
    branches: async () => create(ListBranchesResponseSchema, { branches: [{ refName: "refs/heads/main" }, { refName: "refs/heads/retry-backoff" }] }),
    create: async () => shown,
    review: async (_owner, _repository, draft) => ({ revisionNumber: draft.revisionNumber }) as never,
    list: async () =>
      create(ListChangesResponseSchema, {
        changes: [
          { number: shown.number, title: shown.title, author: shown.author, createdAtUnixSeconds: shown.createdAtUnixSeconds },
          { number: 40n, title: "Extract the sleep helper", author: "jonas", createdAtUnixSeconds: ago(2900) },
        ],
      }),
    get: async () => shown,
    reviews: async () => create(ListChangeReviewsResponseSchema, { currentRevisionNumber: shown.revision!.number, reviews }),
    compare: async () =>
      create(CompareCommitsResponseSchema, {
        baseCommitId: shown.revision!.baseCommitId,
        headCommitId: shown.revision!.headCommitId,
        changes: Object.entries(FILES).map(([path, file]) => ({
          path: encode(path),
          kind: file.before === undefined ? PathChangeKind.ADDED : file.after === undefined ? PathChangeKind.DELETED : PathChangeKind.MODIFIED,
          oldEntry: file.before === undefined ? undefined : { kind: TreeEntryKind.BLOB, mode: file.oldMode ?? 0o100644 },
          newEntry: file.after === undefined ? undefined : { kind: TreeEntryKind.BLOB, mode: file.newMode ?? 0o100644 },
        })),
      }),
    file: async (_change, path) => {
      const file = FILES[displayBytes(path.path)];
      return { oldBytes: bytes(file?.before), newBytes: bytes(file?.after) };
    },
    ...overrides,
  };
}

/** Wraps every read in a random delay, to show how a page settles on a slow connection. */
export function slow(api: ChangeApi, maxMs = 1500): ChangeApi {
  const wait = <A extends unknown[], R>(call: (...args: A) => Promise<R>) => async (...args: A) => {
    await new Promise((resolve) => setTimeout(resolve, 200 + Math.random() * maxMs));
    return call(...args);
  };
  return { ...api, get: wait(api.get), reviews: wait(api.reviews), compare: wait(api.compare), file: wait(api.file), list: wait(api.list) };
}

export const never = { pending, unavailable: async () => Promise.reject(new ConnectError("Forge is unavailable", Code.Unavailable)) };

/** A repository event stream that stays open and silent until the page leaves. */
const quietEvents: RepositoryEventSource = (_owner, _name, _cursor, signal) => ({
  async *[Symbol.asyncIterator]() {
    await new Promise<void>((resolve) => signal.addEventListener("abort", () => resolve(), { once: true }));
  },
});

/** The signed-in shell around `children` routes, at `route`. */
export function AppFrame({ route, children }: { route: string; children: ReactNode }) {
  const [client] = useState(() => new QueryClient({ defaultOptions: { queries: { retry: false } } }));
  return (
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[route]}>
        <AppShell onSignOut={() => undefined}>
          <Routes>{children}</Routes>
        </AppShell>
      </MemoryRouter>
    </QueryClientProvider>
  );
}

/** Routes nested under a loaded repository, with its section tabs. */
export function repositoryRoutes(children: ReactNode, loaded = repository) {
  return (
    <Route
      path="/:owner/:repository"
      element={<RepositoryLayout load={async () => loaded} events={quietEvents} refreshEvents={async () => undefined} claim={pending} />}
    >
      {children}
    </Route>
  );
}

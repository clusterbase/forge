import { create } from "@bufbuild/protobuf";
import { Code } from "@connectrpc/connect";
import { beforeEach, expect, test, vi } from "vitest";
import {
  ChangeSchema,
  ChangeReviewDecision,
  ChangeState,
  SetChangeStateResponseSchema,
  CreateChangeResponseSchema,
  CreateChangeReviewResponseSchema,
  GetChangeResponseSchema,
  MergeChangeResponseSchema,
  ListChangeReviewsResponseSchema,
} from "../gen/cluster/forge/v1/change_pb";
import {
  CompareCommitsResponseSchema,
  PathChangeSchema,
  TreeEntryKind,
} from "../gen/cluster/forge/v1/source_pb";
import { createChangeApi, INLINE_DIFF_BYTES } from "./changes";

const clients = vi.hoisted(() => ({
  create: vi.fn(),
  changes: {
    createChange: vi.fn(),
    setChangeState: vi.fn(),
    mergeChange: vi.fn(),
    createChangeReview: vi.fn(),
    listChanges: vi.fn(),
    getChange: vi.fn(),
    listChangeReviews: vi.fn(),
  },
  repositories: { listBranches: vi.fn() },
  source: { compareCommits: vi.fn(), getBlob: vi.fn() },
}));
vi.mock("@connectrpc/connect", async (original) => ({
  ...(await original<typeof import("@connectrpc/connect")>()),
  createClient: clients.create,
}));
beforeEach(() => {
  vi.resetAllMocks();
  clients.create
    .mockReturnValueOnce(clients.changes)
    .mockReturnValueOnce(clients.source)
    .mockReturnValueOnce(clients.repositories);
});
const change = create(ChangeSchema, {
  repositoryId: "repo-id",
  number: 1n,
  revision: {
    number: 2n,
    baseRefName: "refs/heads/main",
    baseCommitId: "a".repeat(40),
    baseGeneration: 3n,
    headRefName: "refs/heads/topic",
    headCommitId: "b".repeat(40),
    headGeneration: 7n,
  },
});
const path = create(PathChangeSchema, {
  path: new TextEncoder().encode("file.txt"),
  oldEntry: { kind: TreeEntryKind.BLOB },
  newEntry: { kind: TreeEntryKind.BLOB },
});
const signal = new AbortController().signal;

test("compares the exact revision rather than resolving moving refs", async () => {
  clients.source.compareCommits.mockResolvedValue(
    create(CompareCommitsResponseSchema, {
      baseCommitId: change.revision!.baseCommitId,
      baseGeneration: 3n,
      headCommitId: change.revision!.headCommitId,
      headGeneration: 7n,
    }),
  );
  await createChangeApi({} as never).compare(change, signal);
  expect(clients.source.compareCommits).toHaveBeenCalledWith(
    {
      repositoryId: "repo-id",
      baseRefName: "refs/heads/main",
      baseCommitId: "a".repeat(40),
      baseGeneration: 3n,
      headRefName: "refs/heads/topic",
      headCommitId: "b".repeat(40),
      headGeneration: 7n,
    },
    { signal },
  );
});

test("rejects review history from a revision that moved during loading", async () => {
  clients.changes.listChangeReviews.mockResolvedValue(
    create(ListChangeReviewsResponseSchema, { currentRevisionNumber: 3n }),
  );
  await expect(
    createChangeApi({} as never).reviews(
      "alice",
      "project",
      change,
      "",
      signal,
    ),
  ).rejects.toMatchObject({ code: Code.FailedPrecondition });
});

test("bounds blob reads and closes the oversized stream", async () => {
  const closed = vi.fn();
  clients.source.getBlob.mockImplementation(async function* () {
    try {
      yield { data: new Uint8Array(INLINE_DIFF_BYTES + 1) };
    } finally {
      closed();
    }
  });
  await expect(
    createChangeApi({} as never).file(change, path, signal),
  ).rejects.toMatchObject({ code: Code.ResourceExhausted });
  expect(closed).toHaveBeenCalled();
});

test("reads added files only at the pinned head", async () => {
  clients.source.getBlob.mockImplementation(async function* () {
    yield { data: new TextEncoder().encode("new\n") };
  });
  const api = createChangeApi({} as never);
  const result = await api.file(
    change,
    create(PathChangeSchema, { path: path.path, newEntry: path.newEntry }),
    signal,
  );
  expect(result.oldBytes).toHaveLength(0);
  expect(new TextDecoder().decode(result.newBytes)).toBe("new\n");
  expect(clients.source.getBlob).toHaveBeenCalledTimes(1);
  expect(clients.source.getBlob).toHaveBeenCalledWith(
    {
      repositoryId: "repo-id",
      refName: "refs/heads/topic",
      commitId: "b".repeat(40),
      generation: 7n,
      path: path.path,
    },
    { signal },
  );
});

test("a detail lookup rejects a response for another pull request", async () => {
  clients.changes.getChange.mockResolvedValue(
    create(GetChangeResponseSchema, { change: { ...change, number: 2n } }),
  );
  await expect(
    createChangeApi({} as never).get("alice", "project", 1n, signal),
  ).rejects.toThrow("different pull request");
});

test("does not fetch submodule IDs through the blob API", async () => {
  await expect(
    createChangeApi({} as never).file(
      change,
      create(PathChangeSchema, {
        path: path.path,
        newEntry: { kind: TreeEntryKind.COMMIT },
      }),
      signal,
    ),
  ).rejects.toMatchObject({ code: Code.InvalidArgument });
  expect(clients.source.getBlob).not.toHaveBeenCalled();
});

test("rejects a comparison response with a different generation", async () => {
  clients.source.compareCommits.mockResolvedValue(
    create(CompareCommitsResponseSchema, {
      baseCommitId: change.revision!.baseCommitId,
      baseGeneration: 3n,
      headCommitId: change.revision!.headCommitId,
      headGeneration: 8n,
    }),
  );
  await expect(
    createChangeApi({} as never).compare(change, signal),
  ).rejects.toThrow("different revision");
});

test("creation forwards selected published refs and caller retry identity", async () => {
  clients.changes.createChange.mockResolvedValue(
    create(CreateChangeResponseSchema, { change }),
  );
  const draft = {
    idempotencyKey: "create-key",
    title: "Startup",
    body: "Details",
    baseRefName: "refs/heads/main",
    headRefName: "refs/heads/topic",
  };
  expect(
    await createChangeApi({} as never).create("alice", "project", draft),
  ).toEqual(change);
  expect(clients.changes.createChange).toHaveBeenCalledWith({
    owner: "alice",
    repository: "project",
    ...draft,
  });
});

test("review submission pins the displayed revision and caller retry identity", async () => {
  clients.changes.createChangeReview.mockResolvedValue(
    create(CreateChangeReviewResponseSchema, {
      review: { revisionNumber: 2n },
    }),
  );
  const draft = {
    idempotencyKey: "review-key",
    changeNumber: 1n,
    revisionNumber: 2n,
    decision: ChangeReviewDecision.REQUEST_CHANGES,
    body: "Fix timeout",
  };
  await createChangeApi({} as never).review("alice", "project", draft);
  expect(clients.changes.createChangeReview).toHaveBeenCalledWith({
    owner: "alice",
    repository: "project",
    ...draft,
  });
});

test("branch selection forwards the bounded pagination cursor", async () => {
  clients.repositories.listBranches.mockResolvedValue({
    branches: [],
    nextPageToken: "next",
  });
  await expect(
    createChangeApi({} as never).branches("alice", "project", "page-2", signal),
  ).resolves.toMatchObject({ nextPageToken: "next" });
  expect(clients.repositories.listBranches).toHaveBeenCalledWith(
    { owner: "alice", name: "project", pageToken: "page-2", pageSize: 50 },
    { signal },
  );
});

test("merges only the caller-selected revision with the same retry key", async () => {
  clients.changes.mergeChange.mockResolvedValue(
    create(MergeChangeResponseSchema, {
      number: 1n,
      revisionNumber: 2n,
      headCommitId: "b".repeat(40),
      generation: 8n,
    }),
  );
  await createChangeApi({} as never).merge("alice", "project", {
    idempotencyKey: "merge-key",
    changeNumber: 1n,
    revisionNumber: 2n,
    headCommitId: "b".repeat(40),
  });
  expect(clients.changes.mergeChange).toHaveBeenCalledWith({
    owner: "alice",
    repository: "project",
    number: 1n,
    expectedRevisionNumber: 2n,
    idempotencyKey: "merge-key",
  });
});

test.each([
  { number: 2n },
  { revisionNumber: 3n },
  { headCommitId: "c".repeat(40) },
  { generation: 0n },
])(
  "rejects merge metadata that does not prove the selected landing %o",
  async (invalid) => {
    clients.changes.mergeChange.mockResolvedValue(
      create(MergeChangeResponseSchema, {
        number: 1n,
        revisionNumber: 2n,
        headCommitId: "b".repeat(40),
        generation: 8n,
        ...invalid,
      }),
    );
    await expect(
      createChangeApi({} as never).merge("alice", "project", {
        idempotencyKey: "merge-key",
        changeNumber: 1n,
        revisionNumber: 2n,
        headCommitId: "b".repeat(40),
      }),
    ).rejects.toThrow("Forge returned invalid merge metadata");
  },
);

test("sends an explicit PR lifecycle state and validates its receipt", async () => {
  const draft = { idempotencyKey: "retry-close", changeNumber: 1n, state: ChangeState.CLOSED };
  clients.changes.setChangeState.mockResolvedValue(create(SetChangeStateResponseSchema, { changeNumber: 1n, state: ChangeState.CLOSED }));
  const api = createChangeApi({} as never);
  await api.setState("alice", "project", draft);
  expect(clients.changes.setChangeState).toHaveBeenCalledWith({ owner: "alice", repository: "project", ...draft });
  for (const receipt of [
    { changeNumber: 2n, state: ChangeState.CLOSED },
    { changeNumber: 1n, state: ChangeState.LANDED },
  ]) {
    clients.changes.setChangeState.mockResolvedValue(create(SetChangeStateResponseSchema, receipt));
    await expect(api.setState("alice", "project", draft)).rejects.toThrow("invalid pull request state metadata");
  }
});

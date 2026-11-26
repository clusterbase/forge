import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { beforeEach, expect, test, vi } from "vitest";
import {
  GetRepositoryResponseSchema,
  ListBranchesResponseSchema,
  RepositorySchema,
} from "../gen/cluster/forge/v1/repository_pb";
import {
  GetCommitResponseSchema,
  GetTreeResponseSchema,
} from "../gen/cluster/forge/v1/source_pb";
import { createSourceBrowser, createSourceLoader } from "./source";

const clients = vi.hoisted(() => ({
  create: vi.fn(),
  repositories: { getRepository: vi.fn(), listBranches: vi.fn() },
  source: { getCommit: vi.fn(), getTree: vi.fn(), getBlob: vi.fn() },
}));

vi.mock("@connectrpc/connect", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@connectrpc/connect")>()),
  createClient: clients.create,
}));

beforeEach(() => {
  clients.create.mockReset();
  clients.create.mockReturnValueOnce(clients.repositories).mockReturnValueOnce(clients.source);
  clients.repositories.getRepository.mockReset();
  clients.repositories.listBranches.mockReset();
  clients.source.getCommit.mockReset();
  clients.source.getTree.mockReset();
  clients.source.getBlob.mockReset();
});

test("pins tree loads to the requested branch head across pages", async () => {
  clients.repositories.getRepository.mockResolvedValue(
    create(GetRepositoryResponseSchema, { repository: repositoryAt("11".repeat(20), 1n) }),
  );
  clients.repositories.listBranches
    .mockResolvedValueOnce(create(ListBranchesResponseSchema, {
      branches: [{ refName: "refs/heads/main", headCommitId: "11".repeat(20), generation: 1n, isDefault: true }],
      nextPageToken: "page-2",
    }))
    .mockResolvedValueOnce(create(ListBranchesResponseSchema, {
      branches: [{ refName: "refs/heads/topic", headCommitId: "33".repeat(20), generation: 3n }],
    }));
  clients.source.getCommit.mockResolvedValue(create(GetCommitResponseSchema, {
    commitId: "33".repeat(20),
    refName: "refs/heads/topic",
    generation: 3n,
  }));
  clients.source.getTree.mockResolvedValue(create(GetTreeResponseSchema, {
    commitId: "33".repeat(20),
    refName: "refs/heads/topic",
    generation: 3n,
  }));

  const load = createSourceLoader({} as never);
  const view = await load("alice", "project", "refs/heads/topic", new Uint8Array(), new AbortController().signal);

  expect(view.kind).toBe("tree");
  expect(view.kind === "tree" ? view.commit.refName : "").toBe("refs/heads/topic");
  expect(view.kind === "tree" ? view.branches : []).toHaveLength(2);
  expect(clients.source.getCommit).toHaveBeenCalledWith(
    { repositoryId: "repository-id", refName: "refs/heads/topic", commitId: "33".repeat(20), generation: 3n },
    expect.anything(),
  );
  expect(clients.repositories.listBranches).toHaveBeenNthCalledWith(
    2,
    { owner: "alice", name: "project", pageSize: 100, pageToken: "page-2" },
    expect.anything(),
  );
});

test("falls back to a published branch when the default branch was never pushed", async () => {
  clients.repositories.getRepository.mockResolvedValue(
    create(GetRepositoryResponseSchema, { repository: repositoryAt("11".repeat(20), 1n) }),
  );
  clients.repositories.listBranches.mockResolvedValue(create(ListBranchesResponseSchema, {
    branches: [{ refName: "refs/heads/develop", headCommitId: "44".repeat(20), generation: 4n }],
  }));
  clients.source.getCommit.mockResolvedValue(create(GetCommitResponseSchema, {
    commitId: "44".repeat(20),
    refName: "refs/heads/develop",
    generation: 4n,
  }));
  clients.source.getTree.mockResolvedValue(create(GetTreeResponseSchema, {
    commitId: "44".repeat(20),
    refName: "refs/heads/develop",
    generation: 4n,
  }));

  const load = createSourceLoader({} as never);
  const view = await load("alice", "project", undefined, new Uint8Array(), new AbortController().signal);

  expect(view.kind).toBe("tree");
  expect(clients.source.getCommit).toHaveBeenCalledWith(
    { repositoryId: "repository-id", refName: "refs/heads/develop", commitId: "44".repeat(20), generation: 4n },
    expect.anything(),
  );
});

test("rejects an unpublished branch after one refresh instead of falling back", async () => {
  clients.repositories.getRepository.mockResolvedValue(
    create(GetRepositoryResponseSchema, { repository: repositoryAt("11".repeat(20), 1n) }),
  );
  clients.repositories.listBranches.mockResolvedValue(create(ListBranchesResponseSchema, {
    branches: [{ refName: "refs/heads/main", headCommitId: "11".repeat(20), generation: 1n, isDefault: true }],
  }));

  const load = createSourceLoader({} as never);
  await expect(
    load("alice", "project", "refs/heads/missing", new Uint8Array(), new AbortController().signal),
  ).rejects.toMatchObject({ code: Code.NotFound });

  expect(clients.repositories.listBranches).toHaveBeenCalledTimes(2);
  expect(clients.source.getCommit).not.toHaveBeenCalled();
});

test("reloads the branch pin once when a concurrent push displaces it", async () => {
  clients.repositories.getRepository.mockResolvedValue(
    create(GetRepositoryResponseSchema, { repository: repositoryAt("22".repeat(20), 2n) }),
  );
  clients.repositories.listBranches
    .mockResolvedValueOnce(create(ListBranchesResponseSchema, {
      branches: [{ refName: "refs/heads/main", headCommitId: "11".repeat(20), generation: 1n, isDefault: true }],
    }))
    .mockResolvedValueOnce(create(ListBranchesResponseSchema, {
      branches: [{ refName: "refs/heads/main", headCommitId: "22".repeat(20), generation: 2n, isDefault: true }],
    }));
  clients.source.getCommit
    .mockRejectedValueOnce(new ConnectError("old head is no longer published", Code.NotFound))
    .mockResolvedValueOnce(create(GetCommitResponseSchema, {
      commitId: "22".repeat(20),
      refName: "refs/heads/main",
      generation: 2n,
    }));
  clients.source.getTree.mockResolvedValue(create(GetTreeResponseSchema, {
    commitId: "22".repeat(20),
    refName: "refs/heads/main",
    generation: 2n,
  }));

  const load = createSourceLoader({} as never);
  const view = await load("alice", "project", undefined, new Uint8Array(), new AbortController().signal);

  expect(view.kind).toBe("tree");
  expect(view.kind === "tree" ? view.commit.commitId : "").toBe("22".repeat(20));
  expect(clients.repositories.listBranches).toHaveBeenCalledTimes(2);
});

test("preserves the second pinned-load failure after one refresh", async () => {
  clients.repositories.getRepository.mockResolvedValue(
    create(GetRepositoryResponseSchema, { repository: repositoryAt("11".repeat(20), 1n) }),
  );
  clients.repositories.listBranches.mockResolvedValue(create(ListBranchesResponseSchema, {
    branches: [{ refName: "refs/heads/main", headCommitId: "11".repeat(20), generation: 1n, isDefault: true }],
  }));
  clients.source.getCommit.mockRejectedValue(
    new ConnectError("published commit is unavailable", Code.NotFound),
  );

  const load = createSourceLoader({} as never);
  await expect(
    load("alice", "project", undefined, new Uint8Array(), new AbortController().signal),
  ).rejects.toMatchObject({ code: Code.NotFound });

  expect(clients.repositories.getRepository).toHaveBeenCalledTimes(2);
  expect(clients.source.getCommit).toHaveBeenCalledTimes(2);
});

test("treats a repository with no published branches as empty", async () => {
  clients.repositories.getRepository.mockResolvedValue(
    create(GetRepositoryResponseSchema, { repository: create(RepositorySchema, { repositoryId: "repository-id", owner: "alice", name: "project", defaultRefName: "refs/heads/main" }) }),
  );
  clients.repositories.listBranches.mockResolvedValue(create(ListBranchesResponseSchema, {}));

  const load = createSourceLoader({} as never);
  const view = await load("alice", "project", undefined, new Uint8Array(), new AbortController().signal);

  expect(view.kind).toBe("empty");
  expect(clients.source.getCommit).not.toHaveBeenCalled();
});

function repositoryAt(commitId: string, generation: bigint) {
  return create(RepositorySchema, {
    repositoryId: "repository-id",
    owner: "alice",
    name: "project",
    defaultRefName: "refs/heads/main",
    defaultHead: { commitId, generation },
  });
}

test("a capped blob read cancels the stream instead of leaving it open", async () => {
  clients.create.mockReset();
  clients.create.mockReturnValue(clients.source);
  let requestSignal: AbortSignal | undefined;
  clients.source.getBlob.mockImplementation(async function* (_request: unknown, options: { signal: AbortSignal }) {
    requestSignal = options.signal;
    yield { data: new Uint8Array(4) };
    yield { data: new Uint8Array(4) };
    yield { data: new Uint8Array(4) };
  });
  const browse = createSourceBrowser({} as never);
  const pin = { repositoryId: "id", refName: "refs/heads/main", commitId: "11".repeat(20), generation: 1n };

  expect(await browse.blob(pin, new Uint8Array(), 6, new AbortController().signal)).toBeUndefined();
  expect(requestSignal?.aborted).toBe(true);

  const whole = await browse.blob(pin, new Uint8Array(), 12, new AbortController().signal);
  expect(whole).toHaveLength(12);
  expect(requestSignal?.aborted).toBe(false);
});

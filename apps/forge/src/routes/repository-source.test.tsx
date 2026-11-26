import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router";
import { expect, test, vi } from "vitest";
import { BranchSchema, RepositorySchema } from "../gen/cluster/forge/v1/repository_pb";
import { GetCommitResponseSchema, GetTreeResponseSchema, ListCommitsResponseSchema, TreeEntryKind, TreeEntrySchema } from "../gen/cluster/forge/v1/source_pb";
import type { SourceBrowser, SourceLoader, SourceView } from "../api/source";
import { displayBytes, encodePath } from "../lib/source-path";
import { RepositorySource } from "./repository-source";

const repository = create(RepositorySchema, {
  repositoryId: "repository-id",
  owner: "alice",
  name: "project",
  defaultRefName: "refs/heads/main",
  defaultHead: { commitId: "ab".repeat(20), generation: 7n },
});
const branches = [
  create(BranchSchema, { refName: "refs/heads/feature", headCommitId: "cd".repeat(20), generation: 6n }),
  create(BranchSchema, { refName: "refs/heads/main", headCommitId: "ab".repeat(20), generation: 7n, isDefault: true }),
];
const commit = create(GetCommitResponseSchema, {
  commitId: "ab".repeat(20),
  refName: "refs/heads/main",
  generation: 7n,
  message: new TextEncoder().encode("Ship source browsing\n"),
});

function treeView(refName: string, entries: MessageInitShape<typeof GetTreeResponseSchema>["entries"] = [], path = new Uint8Array()): SourceView {
  return {
    kind: "tree",
    repository,
    branches,
    commit: create(GetCommitResponseSchema, { ...commit, refName }),
    tree: create(GetTreeResponseSchema, {
      commitId: commit.commitId,
      refName,
      generation: commit.generation,
      path,
      entries,
    }),
  };
}

const idleBrowse: SourceBrowser = {
  tree: async () => [],
  blob: async () => undefined,
  history: async () => { throw new Error("history is not exercised"); },
};

function renderSource(load: SourceLoader, route = "/alice/project", browse = idleBrowse) {
  return render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <MemoryRouter initialEntries={[route]}>
        <Routes><Route path="/:owner/:repository" element={<RepositorySource load={load} browse={browse} />} /></Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

test("browses byte-preserving nested tree paths without document navigation", async () => {
  const load = vi.fn<SourceLoader>().mockResolvedValue(
    treeView("refs/heads/main", [{ name: new Uint8Array([0x64, 0x6f, 0x63, 0x73, 0xff]), objectId: "cd".repeat(20), kind: TreeEntryKind.TREE, mode: 0o40000 }]),
  );
  renderSource(load);

  fireEvent.click(await screen.findByRole("link", { name: "docs\\xff" }));
  await vi.waitFor(() => expect(load).toHaveBeenCalledTimes(2));
  expect(load.mock.calls[1][3]).toEqual(new Uint8Array([0x64, 0x6f, 0x63, 0x73, 0xff]));
  expect(await screen.findByText("Ship source browsing")).toBeVisible();
});

async function openPicker(name: RegExp) {
  fireEvent.keyDown(await screen.findByRole("button", { name }), { key: "Enter" });
}

test("marks the default branch and lists all published branches in the picker", async () => {
  renderSource(vi.fn<SourceLoader>().mockResolvedValue(treeView("refs/heads/main")));

  await openPicker(/main/);
  const items = await screen.findAllByRole("menuitem");
  expect(items.map((item) => item.textContent)).toEqual(["feature", "maindefault"]);
});

test("switching branches keeps the current path and reloads pinned to the selection", async () => {
  const docsPath = new TextEncoder().encode("docs");
  const load = vi.fn<SourceLoader>()
    .mockResolvedValueOnce(treeView("refs/heads/main", [], docsPath))
    .mockResolvedValueOnce(treeView("refs/heads/feature", [], docsPath));
  const docs = encodePath(docsPath);
  renderSource(load, `/alice/project?ref=${encodeURIComponent("refs/heads/main")}&path=${docs}`);

  await openPicker(/main/);
  fireEvent.click(await screen.findByRole("menuitem", { name: "feature" }));

  await vi.waitFor(() => expect(load).toHaveBeenCalledTimes(2));
  expect(load.mock.calls[1][2]).toBe("refs/heads/feature");
  expect([...load.mock.calls[1][3]]).toEqual([...docsPath]);
  expect(await screen.findByRole("button", { name: /feature/ })).toBeVisible();
});

test("restores the branch selection from the URL and keeps it on tree links", async () => {
  const load = vi.fn<SourceLoader>().mockResolvedValue(
    treeView("refs/heads/feature", [{ name: new TextEncoder().encode("docs"), objectId: "cd".repeat(20), kind: TreeEntryKind.TREE, mode: 0o40000 }]),
  );
  renderSource(load, `/alice/project?ref=${encodeURIComponent("refs/heads/feature")}`);

  expect(await screen.findByRole("button", { name: /feature/ })).toBeVisible();
  expect(load.mock.calls[0][2]).toBe("refs/heads/feature");
  expect(screen.getByRole("link", { name: "docs" }).getAttribute("href")).toContain(encodeURIComponent("refs/heads/feature"));
});

test("renders binary blobs without interpreting their contents", async () => {
  renderSource(async () => ({ kind: "blob", repository, branches, commit, path: new TextEncoder().encode("image.png"), bytes: new Uint8Array([0x89, 0x50, 0x00, 0x47]) }));
  expect(await screen.findByText("Binary file · 4 bytes")).toBeVisible();
});

test("shows the canonical clone URL for an empty repository", async () => {
  renderSource(async () => ({ kind: "empty", repository }));
  expect(await screen.findByText(`${window.location.origin}/alice/project.git`)).toBeVisible();
});

test("renders the directory README and resolves its relative links into source URLs", async () => {
  const readme = new TextEncoder().encode("# Project\n\nSee [the guide](docs/guide.md). ![build status](https://tracker.example/pixel.png)");
  const browse: SourceBrowser = { ...idleBrowse, blob: vi.fn().mockResolvedValue(readme) };
  renderSource(
    async () => treeView("refs/heads/main", [{ name: new TextEncoder().encode("README.md"), objectId: "ef".repeat(20), kind: TreeEntryKind.BLOB, mode: 0o100644 }]),
    "/alice/project",
    browse,
  );

  expect(await screen.findByRole("heading", { name: "Project" })).toBeVisible();
  expect(screen.getByText(/build status/)).toBeVisible();
  expect(document.querySelector("img")).toBeNull();
  const href = screen.getByRole("link", { name: "the guide" }).getAttribute("href");
  expect(href).toContain(`path=${encodePath(new TextEncoder().encode("docs/guide.md"))}`);
  const [pin, path, maxBytes] = vi.mocked(browse.blob).mock.calls[0];
  expect(pin).toMatchObject({ commitId: commit.commitId, generation: 7n });
  expect(displayBytes(path)).toBe("README.md");
  expect(maxBytes).toBe(512 * 1024);
});

test("the file tree expands directories pinned to the loaded commit", async () => {
  const tree = vi.fn<SourceBrowser["tree"]>(async (_pin, path) =>
    path.length === 0
      ? [create(TreeEntrySchema, { name: new TextEncoder().encode("src"), objectId: "aa".repeat(20), kind: TreeEntryKind.TREE, mode: 0o40000 })]
      : [create(TreeEntrySchema, { name: new TextEncoder().encode("main.rs"), objectId: "bb".repeat(20), kind: TreeEntryKind.BLOB, mode: 0o100644 })],
  );
  renderSource(async () => treeView("refs/heads/main"), "/alice/project", { ...idleBrowse, tree });

  const files = within(await screen.findByRole("navigation", { name: "Files" }));
  fireEvent.click(await files.findByRole("link", { name: "src" }));
  expect(await files.findByRole("link", { name: "main.rs" })).toBeVisible();
  const [pin, path] = tree.mock.calls.at(-1)!;
  expect(pin).toMatchObject({ commitId: commit.commitId, generation: 7n });
  expect(displayBytes(path)).toBe("src");
});

test("summarises a text blob and lists first-parent history on demand", async () => {
  const history = vi.fn<SourceBrowser["history"]>().mockResolvedValue(
    create(ListCommitsResponseSchema, { commits: [{ commitId: "12".repeat(20), message: new TextEncoder().encode("Earlier work\n\nbody") }] }),
  );
  renderSource(
    async () => ({ kind: "blob", repository, branches, commit, path: new TextEncoder().encode("notes.txt"), bytes: new TextEncoder().encode("one\n\nthree\n") }),
    "/alice/project",
    { ...idleBrowse, history },
  );

  expect(await screen.findByText("3 lines (2 loc) · 11 B")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "History" }));
  expect(await screen.findByText("Earlier work")).toBeVisible();
  expect(history).toHaveBeenCalledWith("alice", "project", "refs/heads/main", "", expect.any(AbortSignal));
});

test("offers the canonical HTTPS clone URL without a /git/ prefix", async () => {
  renderSource(async () => treeView("refs/heads/main"));

  fireEvent.click(await screen.findByRole("button", { name: "Clone" }));
  expect(await screen.findByRole("textbox", { name: "Clone URL" })).toHaveValue(`${window.location.origin}/alice/project.git`);
});

test("an oversized README is announced instead of being downloaded and rendered", async () => {
  renderSource(
    async () => treeView("refs/heads/main", [{ name: new TextEncoder().encode("README.md"), objectId: "ef".repeat(20), kind: TreeEntryKind.BLOB, mode: 0o100644 }]),
    "/alice/project",
    { ...idleBrowse, blob: async () => undefined },
  );
  expect(await screen.findByText(/too large to preview/)).toBeVisible();
});

test("a commit time outside the representable range does not break the page", async () => {
  const hostile = create(GetCommitResponseSchema, {
    commitId: commit.commitId,
    refName: commit.refName,
    generation: commit.generation,
    message: commit.message,
    committer: { name: new TextEncoder().encode("x"), timestampSeconds: 99_999_999_999_999n },
  });
  renderSource(async () => ({ ...treeView("refs/heads/main"), commit: hostile } as SourceView));
  expect(await screen.findByText("unknown date")).toBeVisible();
});

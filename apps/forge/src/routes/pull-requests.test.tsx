import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter, Outlet, Route, Routes, useLocation } from "react-router";
import { expect, test, vi } from "vitest";
import type { ChangeApi } from "../api/changes";
import {
  ChangeSchema,
  ChangeState,
  ChangeReviewDecision,
  ListChangesResponseSchema,
  ListChangeReviewsResponseSchema,
} from "../gen/cluster/forge/v1/change_pb";
import {
  RepositoryPermission,
  ListBranchesResponseSchema,
  RepositorySchema,
} from "../gen/cluster/forge/v1/repository_pb";
import {
  CompareCommitsResponseSchema,
  PathChangeKind,
  TreeEntryKind,
} from "../gen/cluster/forge/v1/source_pb";
import { RepositoryPullRequests } from "./repository-pull-requests";
import { PullRequest } from "./pull-request";

const repository = create(RepositorySchema, {
  repositoryId: "repo-id",
  owner: "alice",
  name: "project",
  defaultRefName: "refs/heads/main",
  permission: RepositoryPermission.WRITE,
});
const change = create(ChangeSchema, {
  repositoryId: "repo-id",
  number: 1n,
  title: "Improve startup",
  body: "Handle cold starts.",
  author: "alice",
  state: ChangeState.OPEN,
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
function api(overrides: Partial<ChangeApi> = {}): ChangeApi {
  return {
    merge: vi.fn(),
    setState: vi.fn(),
    branches: vi.fn().mockResolvedValue(
      create(ListBranchesResponseSchema, {
        branches: [
          { refName: "refs/heads/main" },
          { refName: "refs/heads/topic" },
        ],
      }),
    ),
    create: vi.fn().mockResolvedValue(change),
    review: vi.fn().mockResolvedValue({ revisionNumber: 2n }),
    list: vi.fn().mockResolvedValue(
      create(ListChangesResponseSchema, {
        changes: [{ number: 1n, title: change.title, author: "alice" }],
      }),
    ),
    get: vi.fn().mockResolvedValue(change),
    reviews: vi.fn().mockResolvedValue(
      create(ListChangeReviewsResponseSchema, {
        currentRevisionNumber: 2n,
        reviews: [
          {
            reviewId: "old",
            revisionNumber: 1n,
            reviewer: "bob",
            decision: ChangeReviewDecision.APPROVE,
            body: "Old approval",
          },
          {
            reviewId: "current",
            revisionNumber: 2n,
            reviewer: "carol",
            decision: ChangeReviewDecision.REQUEST_CHANGES,
            body: "Fix timeout",
            isCurrent: true,
          },
        ],
      }),
    ),
    compare: vi.fn().mockResolvedValue(
      create(CompareCommitsResponseSchema, {
        changes: [
          {
            path: new TextEncoder().encode("startup.ts"),
            kind: PathChangeKind.MODIFIED,
            oldEntry: { kind: TreeEntryKind.BLOB, mode: 0o100644 },
            newEntry: { kind: TreeEntryKind.BLOB, mode: 0o100755 },
          },
        ],
      }),
    ),
    file: vi.fn().mockResolvedValue({
      oldBytes: new TextEncoder().encode("old\n"),
      newBytes: new TextEncoder().encode("new\n"),
    }),
    ...overrides,
  };
}
function LocationProbe() {
  return <output data-testid="location">{useLocation().pathname}</output>;
}

function mount(
  source: ChangeApi,
  route = "/alice/project/pulls",
  access = repository,
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[route]}>
        <LocationProbe />
        <Routes>
          <Route
            path="/:owner/:repository"
            element={<Outlet context={access} />}
          >
            <Route
              path="pulls"
              element={<RepositoryPullRequests api={source} />}
            />
            <Route
              path="pulls/:number"
              element={<PullRequest api={source} />}
            />
          </Route>
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
  return client;
}

test("lists pull requests and opens the exact revision with stale reviews distinguished", async () => {
  const source = api();
  mount(source);
  fireEvent.click(await screen.findByRole("link", { name: "Improve startup" }));
  expect(
    await screen.findByRole("heading", { name: "Improve startup #1" }),
  ).toBeVisible();
  expect(screen.getByText("Revision 2")).toBeVisible();
  expect(await screen.findByText("Old approval")).toBeVisible();
  expect(screen.getByText(/Stale · revision 1/)).toBeVisible();
  expect(screen.getByText(/Current · revision 2/)).toBeVisible();
  expect(screen.getByText("Fix timeout")).toBeVisible();
  expect(source.get).toHaveBeenCalledWith(
    "alice",
    "project",
    1n,
    expect.any(AbortSignal),
  );
});

test("loads more pull requests using the returned page token", async () => {
  const list = vi
    .fn<ChangeApi["list"]>()
    .mockResolvedValueOnce(
      create(ListChangesResponseSchema, {
        changes: [{ number: 2n, title: "Second" }],
        nextPageToken: "older",
      }),
    )
    .mockResolvedValueOnce(
      create(ListChangesResponseSchema, {
        changes: [{ number: 1n, title: "First" }],
      }),
    );
  mount(api({ list }));
  fireEvent.click(
    await screen.findByRole("button", { name: "Load more pull requests" }),
  );
  expect(await screen.findByRole("link", { name: "First" })).toBeVisible();
  expect(screen.getByRole("link", { name: "Second" })).toBeVisible();
  expect(list).toHaveBeenLastCalledWith(
    "alice",
    "project",
    "older",
    expect.any(AbortSignal),
  );
});

test("shows text diffs with mode changes and line counts in either layout", async () => {
  mount(api(), "/alice/project/pulls/1?tab=files");
  const file = await screen.findByRole("article", { name: "startup.ts" });
  const diff = () => file.querySelector("diffs-container")?.shadowRoot?.querySelector("pre");
  await waitFor(() => expect(diff()?.querySelector('[data-line-type="change-deletion"][data-line]')).toHaveTextContent("old"));
  expect(diff()?.querySelector('[data-line-type="change-addition"][data-line]')).toHaveTextContent("new");
  expect(within(file).getByText("100644 → 100755")).toBeVisible();
  expect(within(file).getByText("+1")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Split" }));
  await waitFor(() => expect(diff()).toHaveAttribute("data-diff-type", "split"));
});

test("only the first files load eagerly; the rest wait until opened", async () => {
  const source = api({
    compare: vi.fn().mockResolvedValue(
      create(CompareCommitsResponseSchema, {
        changes: Array.from({ length: 12 }, (_, index) => ({
          path: new TextEncoder().encode(`src/file-${index}.ts`),
          kind: PathChangeKind.MODIFIED,
          oldEntry: { kind: TreeEntryKind.BLOB, mode: 0o100644 },
          newEntry: { kind: TreeEntryKind.BLOB, mode: 0o100644 },
        })),
      }),
    ),
  });
  mount(source, "/alice/project/pulls/1?tab=files");
  expect(await screen.findByText("12 files changed")).toBeVisible();
  await waitFor(() => expect(source.file).toHaveBeenCalledTimes(10));
  const last = screen.getByRole("article", { name: "src/file-11.ts" });
  fireEvent.click(within(last).getByRole("button", { name: "src/file-11.ts" }));
  await waitFor(() => expect(source.file).toHaveBeenCalledTimes(11));
});

test("the conversation appears once its reviews have loaded, so the forms never move", async () => {
  let deliver!: (value: Awaited<ReturnType<ChangeApi["reviews"]>>) => void;
  const reviews = vi.fn<ChangeApi["reviews"]>().mockReturnValue(new Promise((resolve) => (deliver = resolve)));
  mount(api({ reviews }), "/alice/project/pulls/1");
  expect(await screen.findByRole("heading", { name: "Improve startup #1" })).toBeVisible();
  expect(screen.queryByRole("form", { name: "Review pull request" })).toBeNull();
  await act(async () => deliver(create(ListChangeReviewsResponseSchema, { currentRevisionNumber: 2n })));
  expect(await screen.findByRole("form", { name: "Review pull request" })).toBeVisible();
  expect(screen.getByText("No reviews yet.")).toBeVisible();
  expect(reviews).toHaveBeenCalledTimes(1);
});

test("a review draft survives a look at the files tab", async () => {
  mount(api(), "/alice/project/pulls/1");
  fireEvent.change(await screen.findByLabelText("Review comment"), { target: { value: "Half-written" } });
  fireEvent.click(screen.getByRole("tab", { name: /Files changed/ }));
  expect(await screen.findByRole("article", { name: "startup.ts" })).toBeVisible();
  fireEvent.click(screen.getByRole("tab", { name: /Conversation/ }));
  expect(screen.getByLabelText("Review comment")).toHaveValue("Half-written");
});

test("choosing a later file in the list opens it and loads its diff", async () => {
  const source = api({
    compare: vi.fn().mockResolvedValue(
      create(CompareCommitsResponseSchema, {
        changes: Array.from({ length: 12 }, (_, index) => ({
          path: new TextEncoder().encode(`src/file-${index}.ts`),
          kind: PathChangeKind.MODIFIED,
          oldEntry: { kind: TreeEntryKind.BLOB, mode: 0o100644 },
          newEntry: { kind: TreeEntryKind.BLOB, mode: 0o100644 },
        })),
      }),
    ),
  });
  mount(source, "/alice/project/pulls/1?tab=files");
  const list = await screen.findByRole("navigation", { name: "Changed files" });
  await waitFor(() => expect(source.file).toHaveBeenCalledTimes(10));
  fireEvent.click(within(list).getByRole("button", { name: /file-11\.ts/ }));
  const last = screen.getByRole("article", { name: "src/file-11.ts" });
  expect(within(last).getByRole("button", { name: "src/file-11.ts" })).toHaveAttribute("aria-expanded", "true");
  await waitFor(() => expect(source.file).toHaveBeenCalledTimes(11));
});

test("marking a file viewed collapses it and the file filter narrows the list", async () => {
  mount(api(), "/alice/project/pulls/1?tab=files");
  const file = await screen.findByRole("article", { name: "startup.ts" });
  fireEvent.click(within(file).getByRole("checkbox", { name: "Viewed" }));
  expect(screen.getByText(/1 of 1 viewed/)).toBeVisible();
  expect(within(file).getByRole("button", { name: "startup.ts" })).toHaveAttribute("aria-expanded", "false");
  fireEvent.change(screen.getByRole("textbox", { name: "Filter changed files" }), { target: { value: "nothing" } });
  expect(screen.queryByRole("article", { name: "startup.ts" })).toBeNull();
});

test("a stale comparison does not hide the recorded pull request or reviews", async () => {
  mount(
    api({
      compare: vi
        .fn()
        .mockRejectedValue(
          new ConnectError("ref moved", Code.FailedPrecondition),
        ),
    }),
    "/alice/project/pulls/1?tab=files",
  );
  expect(
    await screen.findByRole("heading", { name: "Improve startup #1" }),
  ).toBeVisible();
  expect(
    await screen.findByText(/The pinned source is no longer available/),
  ).toBeVisible();
  expect(screen.queryByRole("article", { name: "startup.ts" })).toBeNull();
  fireEvent.click(screen.getByRole("tab", { name: /Conversation/ }));
  expect(await screen.findByText("Old approval")).toBeVisible();
});

test("invalid pull request numbers never reach the API", async () => {
  const source = api();
  mount(source, "/alice/project/pulls/18446744073709551616");
  expect(await screen.findByText("Pull request not found")).toBeVisible();
  expect(source.get).not.toHaveBeenCalled();
});

test("retries an unavailable list and shows the empty state", async () => {
  const list = vi
    .fn<ChangeApi["list"]>()
    .mockRejectedValueOnce(new ConnectError("down", Code.Unavailable))
    .mockResolvedValueOnce(create(ListChangesResponseSchema));
  mount(api({ list }));
  fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
  expect(await screen.findByText("No pull requests yet")).toBeVisible();
});

test("binary file content is not rendered as text", async () => {
  mount(
    api({
      file: vi.fn().mockResolvedValue({
        oldBytes: new Uint8Array(),
        newBytes: new Uint8Array([0, 255]),
      }),
    }),
    "/alice/project/pulls/1?tab=files",
  );
  expect(
    await screen.findByText("Binary or non-UTF-8 file; no inline text diff."),
  ).toBeVisible();
});

test("loads more reviews without changing the displayed revision", async () => {
  const reviews = vi
    .fn<ChangeApi["reviews"]>()
    .mockResolvedValueOnce(
      create(ListChangeReviewsResponseSchema, {
        currentRevisionNumber: 2n,
        nextPageToken: "older-reviews",
        reviews: [
          {
            reviewId: "r2",
            reviewer: "bob",
            revisionNumber: 2n,
            body: "Latest",
          },
        ],
      }),
    )
    .mockResolvedValueOnce(
      create(ListChangeReviewsResponseSchema, {
        currentRevisionNumber: 2n,
        reviews: [
          {
            reviewId: "r1",
            reviewer: "alice",
            revisionNumber: 1n,
            body: "Older",
          },
        ],
      }),
    );
  mount(api({ reviews }), "/alice/project/pulls/1");
  fireEvent.click(
    await screen.findByRole("button", { name: "Load more reviews" }),
  );
  expect(await screen.findByText("Older")).toBeVisible();
  expect(screen.getByText("Latest")).toBeVisible();
  expect(reviews).toHaveBeenLastCalledWith(
    "alice",
    "project",
    change,
    "older-reviews",
    expect.any(AbortSignal),
  );
});

test("oversized diffs report the limit while preserving file metadata", async () => {
  mount(
    api({
      file: vi
        .fn()
        .mockRejectedValue(
          new ConnectError(
            "File exceeds the 128 KiB inline diff limit",
            Code.ResourceExhausted,
          ),
        ),
    }),
    "/alice/project/pulls/1?tab=files",
  );
  expect(
    await screen.findByText("File exceeds the 128 KiB inline diff limit"),
  ).toBeVisible();
  expect(screen.getByText("100644 → 100755")).toBeVisible();
});

test("creates a PR from published branches and opens the returned revision", async () => {
  const source = api();
  mount(source);
  fireEvent.click(
    await screen.findByRole("button", { name: "New pull request" }),
  );
  fireEvent.change(await screen.findByLabelText("Head branch"), {
    target: { value: "refs/heads/topic" },
  });
  fireEvent.change(screen.getByLabelText("Title"), {
    target: { value: "  Startup  " },
  });
  fireEvent.click(screen.getByRole("button", { name: "Create pull request" }));
  await waitFor(() =>
    expect(source.create).toHaveBeenCalledWith(
      "alice",
      "project",
      expect.objectContaining({
        title: "Startup",
        headRefName: "refs/heads/topic",
        baseRefName: "",
        idempotencyKey: expect.any(String),
      }),
    ),
  );
  expect(
    await screen.findByRole("heading", { name: "Improve startup #1" }),
  ).toBeVisible();
});

test("a failed review keeps its body and retry identity pinned to the displayed revision", async () => {
  const review = vi
    .fn()
    .mockRejectedValueOnce(
      new ConnectError("Temporary failure", Code.Unavailable),
    )
    .mockResolvedValue({ revisionNumber: 2n });
  const source = api({ review });
  mount(source, "/alice/project/pulls/1");
  fireEvent.change(await screen.findByLabelText("Review comment"), {
    target: { value: "Review text" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Submit review" }));
  expect(await screen.findByText("Temporary failure")).toBeVisible();
  expect(screen.getByLabelText("Review comment")).toHaveValue("Review text");
  fireEvent.click(screen.getByRole("button", { name: "Submit review" }));
  await waitFor(() => expect(review).toHaveBeenCalledTimes(2));
  expect(review.mock.calls[1]).toEqual(review.mock.calls[0]);
  expect(review.mock.calls[0][2]).toMatchObject({
    changeNumber: 1n,
    revisionNumber: 2n,
    decision: ChangeReviewDecision.COMMENT,
    body: "Review text",
  });
});

test("a pushed revision does not silently retarget an unfinished review", async () => {
  const get = vi
    .fn()
    .mockResolvedValueOnce(change)
    .mockResolvedValue({
      ...change,
      revision: { ...change.revision!, number: 3n },
    });
  const source = api({ get });
  mount(source, "/alice/project/pulls/1");
  fireEvent.change(await screen.findByLabelText("Review comment"), {
    target: { value: "Draft for old revision" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Refresh pull request" }));
  expect(
    await screen.findByText(/Your draft targets revision 2/),
  ).toBeVisible();
  expect(screen.getByRole("button", { name: "Submit review" })).toBeDisabled();
  fireEvent.click(screen.getByRole("button", { name: "Review revision 3" }));
  fireEvent.click(screen.getByRole("button", { name: "Submit review" }));
  await waitFor(() =>
    expect(source.review).toHaveBeenCalledWith(
      "alice",
      "project",
      expect.objectContaining({
        revisionNumber: 3n,
        body: "Draft for old revision",
      }),
    ),
  );
});

test("creation retries keep identity until the draft changes", async () => {
  const create = vi
    .fn()
    .mockRejectedValue(
      new ConnectError("Creation unavailable", Code.Unavailable),
    );
  const source = api({ create });
  mount(source);
  fireEvent.click(
    await screen.findByRole("button", { name: "New pull request" }),
  );
  fireEvent.change(await screen.findByLabelText("Head branch"), {
    target: { value: "refs/heads/topic" },
  });
  fireEvent.change(screen.getByLabelText("Title"), {
    target: { value: "Startup" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Create pull request" }));
  expect(await screen.findByText("Creation unavailable")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Create pull request" }));
  await waitFor(() => expect(create).toHaveBeenCalledTimes(2));
  expect(create.mock.calls[1]).toEqual(create.mock.calls[0]);
  await waitFor(() =>
    expect(
      screen.getByRole("button", { name: "Create pull request" }),
    ).toBeEnabled(),
  );
  fireEvent.change(screen.getByLabelText("Title"), {
    target: { value: "Different PR" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Create pull request" }));
  await waitFor(() => expect(create).toHaveBeenCalledTimes(3));
  expect(create.mock.calls[2][2].idempotencyKey).not.toBe(
    create.mock.calls[0][2].idempotencyKey,
  );
});

test("published branch selection follows pagination", async () => {
  const branches = vi
    .fn()
    .mockResolvedValueOnce(
      create(ListBranchesResponseSchema, {
        branches: [{ refName: "refs/heads/main" }],
        nextPageToken: "next",
      }),
    )
    .mockResolvedValue(
      create(ListBranchesResponseSchema, {
        branches: [{ refName: "refs/heads/topic" }],
      }),
    );
  mount(api({ branches }));
  fireEvent.click(
    await screen.findByRole("button", { name: "New pull request" }),
  );
  fireEvent.click(
    await screen.findByRole("button", { name: "Load more branches" }),
  );
  expect(
    await within(screen.getByLabelText("Head branch")).findByRole("option", {
      name: "topic",
    }),
  ).toBeInTheDocument();
  expect(branches).toHaveBeenLastCalledWith(
    "alice",
    "project",
    "next",
    expect.any(AbortSignal),
  );
});

test("read access permits reviews but hides creation", async () => {
  const source = api();
  mount(source, "/alice/project/pulls", {
    ...repository,
    permission: RepositoryPermission.READ,
  });
  await screen.findByRole("link", { name: "Improve startup" });
  expect(
    screen.queryByRole("button", { name: "New pull request" }),
  ).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("link", { name: "Improve startup" }));
  expect(await screen.findByLabelText("Review comment")).toBeVisible();
});

test("approval permits an empty body while request-changes requires feedback", async () => {
  const review = vi
    .fn()
    .mockRejectedValue(
      new ConnectError(
        "A change author cannot approve their own change",
        Code.FailedPrecondition,
      ),
    );
  mount(api({ review }), "/alice/project/pulls/1");
  const submit = await screen.findByRole("button", { name: "Submit review" });
  expect(submit).toBeDisabled();
  fireEvent.change(screen.getByLabelText("Review decision"), {
    target: { value: ChangeReviewDecision.REQUEST_CHANGES },
  });
  expect(submit).toBeDisabled();
  fireEvent.change(screen.getByLabelText("Review decision"), {
    target: { value: ChangeReviewDecision.APPROVE },
  });
  expect(submit).toBeEnabled();
  fireEvent.click(submit);
  expect(
    await screen.findByText("A change author cannot approve their own change"),
  ).toBeVisible();
  expect(review).toHaveBeenCalledWith(
    "alice",
    "project",
    expect.objectContaining({
      decision: ChangeReviewDecision.APPROVE,
      body: "",
      revisionNumber: 2n,
    }),
  );
});

test("merged PRs do not offer review mutations", async () => {
  mount(
    api({
      get: vi.fn().mockResolvedValue({ ...change, state: ChangeState.LANDED }),
    }),
    "/alice/project/pulls/1",
  );
  await screen.findByRole("heading", { name: "Improve startup #1" });
  expect(screen.queryByLabelText("Review comment")).not.toBeInTheDocument();
  expect(
    screen.queryByRole("button", { name: "Merge pull request" }),
  ).not.toBeInTheDocument();
});

test("a creation reply does not pull the user back after leaving the form", async () => {
  let complete!: (value: typeof change) => void;
  const pending = new Promise<typeof change>((resolve) => {
    complete = resolve;
  });
  const source = api({ create: vi.fn().mockReturnValue(pending) });
  const client = mount(source);
  fireEvent.click(
    await screen.findByRole("button", { name: "New pull request" }),
  );
  fireEvent.change(await screen.findByLabelText("Head branch"), {
    target: { value: "refs/heads/topic" },
  });
  fireEvent.change(screen.getByLabelText("Title"), {
    target: { value: "Newly created" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Create pull request" }));
  fireEvent.click(screen.getByRole("link", { name: "Improve startup" }));
  expect(
    await screen.findByRole("heading", { name: "Improve startup #1" }),
  ).toBeVisible();
  await act(async () => {
    complete({ ...change, number: 2n, title: "Newly created" });
  });
  await waitFor(() =>
    expect(client.getMutationCache().getAll()[0].state.status).toBe("success"),
  );
  expect(
    screen.getByRole("heading", { name: "Improve startup #1" }),
  ).toBeVisible();
  expect(screen.getByTestId("location")).toHaveTextContent(
    "/alice/project/pulls/1",
  );
  expect(
    screen.queryByRole("heading", { name: "Newly created #2" }),
  ).not.toBeInTheDocument();
});

test("failed refresh preserves the review draft, retry identity and pinned revision", async () => {
  const get = vi.fn().mockResolvedValue(change);
  const review = vi
    .fn()
    .mockRejectedValue(
      new ConnectError("Review unavailable", Code.Unavailable),
    );
  const source = api({ get, review });
  mount(source, "/alice/project/pulls/1");
  fireEvent.change(await screen.findByLabelText("Review comment"), {
    target: { value: "Keep my revision 2 draft" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Submit review" }));
  await screen.findByText("Review unavailable");
  get.mockRejectedValue(
    new ConnectError("Refresh unavailable", Code.Unavailable),
  );
  fireEvent.click(screen.getByRole("button", { name: "Refresh pull request" }));
  await screen.findByText(/Refresh unavailable/);
  expect(screen.getByLabelText("Review comment")).toHaveValue(
    "Keep my revision 2 draft",
  );
  expect(screen.getByRole("button", { name: "Submit review" })).toBeDisabled();
  get.mockResolvedValue(change);
  fireEvent.click(screen.getByRole("button", { name: "Refresh pull request" }));
  await waitFor(() =>
    expect(screen.getByRole("button", { name: "Submit review" })).toBeEnabled(),
  );
  fireEvent.click(screen.getByRole("button", { name: "Submit review" }));
  await waitFor(() => expect(review).toHaveBeenCalledTimes(2));
  expect(review.mock.calls[1]).toEqual(review.mock.calls[0]);
  await waitFor(() =>
    expect(
      screen.getByRole("button", { name: "Refresh pull request" }),
    ).toBeEnabled(),
  );
  get.mockResolvedValue({
    ...change,
    revision: { ...change.revision!, number: 3n },
  });
  fireEvent.click(screen.getByRole("button", { name: "Refresh pull request" }));
  await screen.findByText(/Your draft targets revision 2/);
  expect(screen.getByLabelText("Review comment")).toHaveValue(
    "Keep my revision 2 draft",
  );
  expect(screen.getByRole("button", { name: "Submit review" })).toBeDisabled();
});

test.each([Code.PermissionDenied, Code.Unauthenticated, Code.NotFound])(
  "definitive refresh failure %s hides cached PR and review form",
  async (code) => {
    const get = vi.fn().mockResolvedValue(change);
    mount(api({ get }), "/alice/project/pulls/1");
    await screen.findByLabelText("Review comment");
    get.mockRejectedValue(new ConnectError("Access unavailable", code));
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh pull request" }),
    );
    await screen.findByText("Access unavailable");
    expect(screen.queryByLabelText("Review comment")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Improve startup #1" }),
    ).not.toBeInTheDocument();
  },
);

test("browser merge requires confirmation of the displayed revision and refreshes landed state", async () => {
  const merge = vi.fn().mockResolvedValue({ number: 1n, revisionNumber: 2n });
  const get = vi.fn().mockResolvedValue(change);
  mount(api({ merge, get }), "/alice/project/pulls/1");
  fireEvent.click(
    await screen.findByRole("button", { name: "Merge pull request" }),
  );
  expect(merge).not.toHaveBeenCalled();
  expect(screen.getByText(/Creates a merge commit when branches diverge/)).toBeVisible();
  get.mockResolvedValue({ ...change, state: ChangeState.LANDED });
  fireEvent.click(screen.getByRole("button", { name: "Merge revision 2" }));
  await waitFor(() =>
    expect(merge).toHaveBeenCalledWith(
      "alice",
      "project",
      expect.objectContaining({
        changeNumber: 1n,
        revisionNumber: 2n,
        headCommitId: "b".repeat(40),
      }),
    ),
  );
  await screen.findByText("Merged");
  expect(
    screen.queryByRole("button", { name: "Merge pull request" }),
  ).not.toBeInTheDocument();
});

test("an open merge confirmation never silently targets a pushed revision", async () => {
  const get = vi.fn().mockResolvedValue(change);
  const merge = vi.fn();
  mount(api({ get, merge }), "/alice/project/pulls/1");
  fireEvent.click(
    await screen.findByRole("button", { name: "Merge pull request" }),
  );
  get.mockResolvedValue({
    ...change,
    revision: { ...change.revision!, number: 3n },
  });
  fireEvent.click(screen.getByRole("button", { name: "Refresh pull request" }));
  await screen.findByText(/Merge confirmation targets revision 2/);
  expect(
    screen.getByRole("button", { name: "Merge revision 2" }),
  ).toBeDisabled();
  expect(merge).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Use revision 3" }));
  expect(
    screen.getByRole("button", { name: "Merge revision 3" }),
  ).toBeEnabled();
});

test("failed merges keep their retry identity and display safe failure text", async () => {
  const merge = vi
    .fn()
    .mockRejectedValue(
      new ConnectError("change revision is stale", Code.FailedPrecondition),
    );
  mount(api({ merge }), "/alice/project/pulls/1");
  fireEvent.click(
    await screen.findByRole("button", { name: "Merge pull request" }),
  );
  fireEvent.click(screen.getByRole("button", { name: "Merge revision 2" }));
  await screen.findByText(/This revision is stale/);
  fireEvent.click(screen.getByRole("button", { name: "Merge revision 2" }));
  await waitFor(() => expect(merge).toHaveBeenCalledTimes(2));
  expect(merge.mock.calls[1]).toEqual(merge.mock.calls[0]);
});

test("readers never offer browser landing", async () => {
  mount(api(), "/alice/project/pulls/1", {
    ...repository,
    permission: RepositoryPermission.READ,
  });
  await screen.findByLabelText("Review comment");
  expect(
    screen.queryByRole("button", { name: "Merge pull request" }),
  ).not.toBeInTheDocument();
});

test("merge and review controls exclude concurrent mutations", async () => {
  let finish!: () => void;
  const merge = vi.fn().mockReturnValue(
    new Promise((resolve) => {
      finish = () => resolve({ revisionNumber: 2n });
    }),
  );
  mount(api({ merge }), "/alice/project/pulls/1");
  fireEvent.change(await screen.findByLabelText("Review comment"), {
    target: { value: "Pending draft" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Merge pull request" }));
  fireEvent.click(screen.getByRole("button", { name: "Merge revision 2" }));
  await waitFor(() => expect(merge).toHaveBeenCalledTimes(1));
  expect(screen.getByRole("button", { name: "Submit review" })).toBeDisabled();
  expect(screen.getByLabelText("Review comment")).toBeDisabled();
  expect(
    screen.getByRole("button", { name: "Refresh pull request" }),
  ).toBeDisabled();
  await act(async () => finish());
});

test("failed detail refresh blocks an already-open merge confirmation until recovery", async () => {
  const get = vi.fn().mockResolvedValue(change);
  const merge = vi.fn();
  mount(api({ get, merge }), "/alice/project/pulls/1");
  fireEvent.click(
    await screen.findByRole("button", { name: "Merge pull request" }),
  );
  get.mockRejectedValue(
    new ConnectError("Refresh unavailable", Code.Unavailable),
  );
  fireEvent.click(screen.getByRole("button", { name: "Refresh pull request" }));
  await screen.findByText(/Refresh unavailable/);
  expect(
    screen.getByRole("button", { name: "Merge revision 2" }),
  ).toBeDisabled();
  expect(merge).not.toHaveBeenCalled();
  get.mockResolvedValue(change);
  fireEvent.click(screen.getByRole("button", { name: "Refresh pull request" }));
  await waitFor(() =>
    expect(
      screen.getByRole("button", { name: "Merge revision 2" }),
    ).toBeEnabled(),
  );
});

test("closes and reopens a PR while preserving its review history", async () => {
  let current = change;
  const setState = vi.fn().mockImplementation(async (_owner, _repo, draft) => {
    current = { ...current, state: draft.state };
    return { changeNumber: change.number, state: draft.state };
  });
  mount(api({ get: vi.fn().mockImplementation(async () => current), setState }), "/alice/project/pulls/1");
  fireEvent.click(await screen.findByRole("button", { name: "Close pull request" }));
  await screen.findByRole("button", { name: "Reopen pull request" });
  expect(screen.queryByRole("button", { name: "Merge pull request" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Submit review" })).not.toBeInTheDocument();
  expect(await screen.findByText("Old approval")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Reopen pull request" }));
  await screen.findByRole("button", { name: "Close pull request" });
  expect(setState.mock.calls.map((call) => call[2].state)).toEqual([ChangeState.CLOSED, ChangeState.OPEN]);
});

test("retries an uncertain close with the same key and safe error copy", async () => {
  const setState = vi.fn().mockRejectedValue(new ConnectError("<html>private upstream details</html>", Code.Unavailable));
  mount(api({ setState }), "/alice/project/pulls/1");
  fireEvent.click(await screen.findByRole("button", { name: "Close pull request" }));
  await screen.findByText("The result could not be confirmed. Refresh, or retry the same action.");
  await waitFor(() => expect(screen.getByRole("button", { name: "Close pull request" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Close pull request" }));
  await waitFor(() => expect(setState).toHaveBeenCalledTimes(2));
  expect(setState.mock.calls[0][2]).toEqual(setState.mock.calls[1][2]);
  expect(screen.queryByText(/private upstream details/)).not.toBeInTheDocument();
});

test("a close accepted before a lost reply recovers from authoritative detail", async () => {
  let current = change;
  const setState = vi.fn().mockImplementation(async () => {
    current = { ...change, state: ChangeState.CLOSED };
    throw new ConnectError("reply lost", Code.Unavailable);
  });
  mount(api({ setState, get: vi.fn().mockImplementation(async () => current) }), "/alice/project/pulls/1");
  fireEvent.click(await screen.findByRole("button", { name: "Close pull request" }));
  await screen.findByRole("button", { name: "Reopen pull request" });
  expect(screen.queryByText(/result could not be confirmed/)).not.toBeInTheDocument();
});

test("lifecycle mutations block review and merge until settled", async () => {
  let resolve!: (value: unknown) => void;
  const setState = vi.fn().mockImplementation(() => new Promise((done) => { resolve = done; }));
  mount(api({ setState }), "/alice/project/pulls/1");
  fireEvent.click(await screen.findByRole("button", { name: "Close pull request" }));
  await waitFor(() => expect(setState).toHaveBeenCalledOnce());
  expect(screen.getByRole("button", { name: "Merge pull request" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Refresh pull request" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Submit review" })).toBeDisabled();
  await act(async () => resolve({ changeNumber: 1n, state: ChangeState.CLOSED }));
});

test.each([
  ["merged", ChangeState.LANDED, RepositoryPermission.WRITE],
  ["read-only", ChangeState.OPEN, RepositoryPermission.READ],
])("hides lifecycle actions for %s PR access", async (_name, state, permission) => {
  mount(api({ get: vi.fn().mockResolvedValue({ ...change, state }) }), "/alice/project/pulls/1", { ...repository, permission });
  await screen.findByRole("heading", { name: "Improve startup #1" });
  expect(screen.queryByRole("button", { name: "Close pull request" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Reopen pull request" })).not.toBeInTheDocument();
});

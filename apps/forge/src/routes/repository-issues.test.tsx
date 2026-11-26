import { create } from "@bufbuild/protobuf";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, Outlet, Route, Routes } from "react-router";
import { Code, ConnectError } from "@connectrpc/connect";
import { expect, test, vi } from "vitest";
import type { IssueApi } from "../api/issues";
import { IssueSchema, IssueSummarySchema } from "../gen/cluster/forge/v1/issue_pb";
import { RepositoryPermission, RepositorySchema, type Repository } from "../gen/cluster/forge/v1/repository_pb";
import { RepositoryIssues } from "./repository-issues";

const repository = create(RepositorySchema, {
  repositoryId: "repository-id",
  owner: "alice",
  name: "project",
  defaultRefName: "refs/heads/main",
  permission: RepositoryPermission.WRITE,
});

function renderIssues(api: IssueApi, context: Repository = repository) {
  return render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <MemoryRouter initialEntries={["/alice/project/issues"]}>
        <Routes>
          <Route path="/:owner/:repository" element={<Outlet context={context} />}>
            <Route path="issues" element={<RepositoryIssues api={api} />} />
          </Route>
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

test("lists newest issues with number and author", async () => {
  renderIssues({
    list: async () => [
      create(IssueSummarySchema, { issueId: "i2", number: 2n, author: "bob", title: "Second", createdAtUnixSeconds: 1_700_000_000n }),
      create(IssueSummarySchema, { issueId: "i1", number: 1n, author: "alice", title: "First", createdAtUnixSeconds: 1_600_000_000n }),
    ],
    create: vi.fn(),
  });

  const second = await screen.findByRole("heading", { name: "Second" });
  expect(second).toBeVisible();
  expect(second.closest("article")).toHaveTextContent(/#2 opened .* by bob/);
});

test("creates an issue and refreshes the list", async () => {
  const list = vi
    .fn<IssueApi["list"]>()
    .mockResolvedValueOnce([])
    .mockResolvedValueOnce([create(IssueSummarySchema, { issueId: "i1", number: 1n, author: "alice", title: "Broken build", createdAtUnixSeconds: 1n })]);
  const createIssue = vi.fn<IssueApi["create"]>().mockResolvedValue(create(IssueSchema, { issueId: "i1", number: 1n, title: "Broken build" }));
  renderIssues({ list, create: createIssue });

  fireEvent.click(await screen.findByRole("button", { name: "New issue" }));
  fireEvent.change(screen.getByLabelText("Title"), { target: { value: "Broken build" } });
  fireEvent.change(screen.getByLabelText("Description"), { target: { value: "make check fails" } });
  fireEvent.click(screen.getByRole("button", { name: "Create issue" }));

  expect(await screen.findByRole("heading", { name: "Broken build" })).toBeVisible();
  expect(createIssue).toHaveBeenCalledWith("alice", "project", { title: "Broken build", body: "make check fails" });
});

test("hides issue creation for read-only repositories", async () => {
  renderIssues({ list: async () => [], create: vi.fn() }, create(RepositorySchema, { ...repository, permission: RepositoryPermission.READ }));
  expect(await screen.findByText("No issues yet")).toBeVisible();
  expect(screen.queryByRole("button", { name: "New issue" })).toBeNull();
});

test("shows why an issue was rejected and keeps the dialog open", async () => {
  const createIssue = vi.fn<IssueApi["create"]>().mockRejectedValue(new ConnectError("title is too long", Code.InvalidArgument));
  renderIssues({ list: async () => [], create: createIssue });

  fireEvent.click(await screen.findByRole("button", { name: "New issue" }));
  fireEvent.change(screen.getByLabelText("Title"), { target: { value: "x" } });
  fireEvent.click(screen.getByRole("button", { name: "Create issue" }));

  expect(await screen.findByRole("alert")).toHaveTextContent("title is too long");
  expect(screen.getByLabelText("Title")).toHaveValue("x");
});

test("offers retry when the issue list fails", async () => {
  const list = vi.fn<IssueApi["list"]>().mockRejectedValueOnce(new ConnectError("down", Code.Unavailable)).mockResolvedValueOnce([]);
  renderIssues({ list, create: vi.fn() });

  fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
  expect(await screen.findByText("No issues yet")).toBeVisible();
});

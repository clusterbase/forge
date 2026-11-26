import { create } from "@bufbuild/protobuf";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, Outlet, Route, Routes } from "react-router";
import { expect, test } from "vitest";
import { BranchSchema, RepositorySchema } from "../gen/cluster/forge/v1/repository_pb";
import { RepositoryBranches } from "./repository-branches";

const repository = create(RepositorySchema, { repositoryId: "id", owner: "alice", name: "project", defaultRefName: "refs/heads/main" });
const branches = [
  create(BranchSchema, { refName: "refs/heads/main", headCommitId: "ab".repeat(20), generation: 2n, isDefault: true, requiredApprovals: 2 }),
  create(BranchSchema, { refName: "refs/heads/topic", headCommitId: "cd".repeat(20), generation: 1n }),
];

function renderBranches() {
  return render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <MemoryRouter initialEntries={["/alice/project/branches"]}>
        <Routes>
          <Route path="/:owner/:repository" element={<Outlet context={repository} />}>
            <Route
              path="branches"
              element={<RepositoryBranches api={{ page: async () => ({ branches, nextPageToken: "" }), defaultBranch: async () => branches[0], protect: async () => undefined }} />}
            />
          </Route>
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

test("lists the default branch apart from the others and filters by name", async () => {
  renderBranches();

  expect(await screen.findByRole("link", { name: "main" })).toBeVisible();
  expect(screen.getByText("2 approvals required")).toBeVisible();
  expect(screen.getByRole("link", { name: "topic" }).getAttribute("href")).toContain(encodeURIComponent("refs/heads/topic"));

  fireEvent.change(screen.getByRole("textbox", { name: "Search branches" }), { target: { value: "top" } });
  expect(screen.queryByRole("link", { name: "main" })).toBeNull();
  expect(screen.getByRole("link", { name: "topic" })).toBeVisible();
});

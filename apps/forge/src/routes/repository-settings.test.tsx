import { create } from "@bufbuild/protobuf";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, Outlet, Route, Routes } from "react-router";
import { expect, test, vi } from "vitest";
import type { BranchApi } from "../api/repositories";
import { BranchSchema, RepositoryPermission, RepositorySchema } from "../gen/cluster/forge/v1/repository_pb";
import { RepositorySettings } from "./repository-settings";

const repository = (permission: RepositoryPermission) =>
  create(RepositorySchema, { repositoryId: "id", owner: "alice", name: "project", defaultRefName: "refs/heads/main", permission });
const main = (requiredApprovals?: number) =>
  create(BranchSchema, { refName: "refs/heads/main", headCommitId: "ab".repeat(20), generation: 2n, isDefault: true, requiredApprovals });

function api(overrides: Partial<BranchApi> = {}): BranchApi {
  return {
    page: vi.fn().mockResolvedValue({ branches: [], nextPageToken: "" }),
    defaultBranch: vi.fn().mockResolvedValue(main()),
    protect: vi.fn().mockResolvedValue(undefined),
    ...overrides,
  };
}

function renderAt(route: string, branchApi: BranchApi, permission = RepositoryPermission.WRITE) {
  return render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <MemoryRouter initialEntries={[route]}>
        <Routes>
          <Route path="/:owner/:repository" element={<Outlet context={repository(permission)} />}>
            <Route path="settings" element={<RepositorySettings api={branchApi} />} />
          </Route>
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

test("general settings describe the repository and its clone URL", async () => {
  renderAt("/alice/project/settings", api());
  expect(screen.getByRole("tab", { name: "General" })).toHaveAttribute("aria-selected", "true");
  expect(screen.getByText("Read and write")).toBeVisible();
  expect(screen.getByText(`${window.location.origin}/alice/project.git`)).toBeVisible();
});

test("protects the default branch with the chosen approvals", async () => {
  const defaultBranch = vi.fn<BranchApi["defaultBranch"]>().mockResolvedValueOnce(main()).mockResolvedValue(main(2));
  const branchApi = api({ defaultBranch });
  renderAt("/alice/project/settings?tab=rules", branchApi);

  fireEvent.change(await screen.findByLabelText(/Required approvals on/), { target: { value: "2" } });
  fireEvent.click(screen.getByRole("button", { name: "Protect branch" }));

  expect(await screen.findByRole("button", { name: "Remove protection" })).toBeVisible();
  expect(branchApi.protect).toHaveBeenCalledWith("alice", "project", "refs/heads/main", 2, expect.any(String));
});

test("removes protection from a protected default branch", async () => {
  const branchApi = api({ defaultBranch: vi.fn().mockResolvedValue(main(1)) });
  renderAt("/alice/project/settings?tab=rules", branchApi);

  fireEvent.click(await screen.findByRole("button", { name: "Remove protection" }));
  await vi.waitFor(() => expect(branchApi.protect).toHaveBeenCalledWith("alice", "project", "refs/heads/main", undefined, expect.any(String)));
});

test("readers see protection but cannot change it", async () => {
  renderAt("/alice/project/settings?tab=rules", api({ defaultBranch: vi.fn().mockResolvedValue(main(1)) }), RepositoryPermission.READ);
  expect(await screen.findByLabelText(/Required approvals on/)).toBeDisabled();
  expect(screen.queryByRole("button", { name: "Remove protection" })).toBeNull();
});

test("an empty repository has no default branch to protect", async () => {
  renderAt("/alice/project/settings?tab=rules", api({ defaultBranch: vi.fn().mockResolvedValue(undefined) }));
  expect(await screen.findByText(/before protecting it/)).toBeVisible();
});

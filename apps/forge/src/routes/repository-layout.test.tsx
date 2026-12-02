import { create } from "@bufbuild/protobuf";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router";
import { Code, ConnectError } from "@connectrpc/connect";
import { expect, test, vi } from "vitest";
import type { RepositoryLoader } from "../api/repositories";
import { RepositoryPermission, RepositorySchema } from "../gen/cluster/forge/v1/repository_pb";
import { RepositoryLayout } from "./repository-layout";

const repository = create(RepositorySchema, {
  repositoryId: "repository-id",
  owner: "alice",
  name: "project",
  defaultRefName: "refs/heads/main",
  permission: RepositoryPermission.READ,
});

function renderLayout(load: RepositoryLoader, route = "/alice/project") {
  return render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <MemoryRouter initialEntries={[route]}>
        <Routes>
          <Route path="/:owner/:repository" element={<RepositoryLayout load={load} events={emptyEvents} refreshEvents={vi.fn()} claim={vi.fn()} />}>
            <Route index element={<p>source body</p>} />
            <Route path="issues" element={<p>issues body</p>} />
            <Route path="pulls" element={<p>pull requests body</p>} />
          </Route>
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

async function* emptyEvents() {}

test("navigates to pull requests from the repository header", async () => {
  renderLayout(async () => repository);
  fireEvent.click(await screen.findByRole("link", { name: "Pull requests" }));
  expect(await screen.findByText("pull requests body")).toBeVisible();
  expect(screen.getByRole("link", { name: "Pull requests" })).toHaveAttribute("aria-current", "page");
});

test("marks the active repository section", async () => {
  renderLayout(async () => repository, "/alice/project/issues");

  expect(await screen.findByText("issues body")).toBeVisible();
  expect(screen.getByRole("link", { name: "Issues" })).toHaveAttribute("aria-current", "page");
  expect(screen.getByRole("link", { name: "Code" })).not.toHaveAttribute("aria-current");
});

test("distinguishes a missing repository from an unavailable one", async () => {
  renderLayout(async () => { throw new ConnectError("missing", Code.NotFound); });
  expect(await screen.findByText("Repository not found")).toBeVisible();

  renderLayout(async () => { throw new ConnectError("down", Code.Unavailable); });
  expect(await screen.findByText("Repository is unavailable")).toBeVisible();
});

test("asks an unprovisioned identity to claim a handle on a deep link", async () => {
  renderLayout(async () => { throw new ConnectError("Sign in to Forge and claim a handle before continuing", Code.FailedPrecondition); });
  expect(await screen.findByLabelText("Handle")).toBeVisible();
});

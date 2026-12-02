import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router";
import { Code, ConnectError } from "@connectrpc/connect";
import { expect, test, vi } from "vitest";
import { RepositoryPermission, type Repository } from "../gen/cluster/forge/v1/repository_pb";
import type { CreateRepository, RepositoryPageSource } from "../api/repositories";
import { Dashboard } from "./dashboard";

const repository = (owner: string, name: string, commitId?: string): Repository => ({
  $typeName: "forge.v1.Repository",
  repositoryId: `${owner}-${name}`,
  owner,
  name,
  defaultRefName: "refs/heads/main",
  permission: RepositoryPermission.WRITE,
  defaultHead: commitId
    ? { $typeName: "forge.v1.RepositoryDefaultHead", commitId, generation: 3n }
    : undefined,
});

function renderDashboard(source: RepositoryPageSource, claim = vi.fn(), create: CreateRepository = vi.fn()) {
  return render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <MemoryRouter>
        <Dashboard source={source} claim={claim} create={create} />
        <RouteProbe />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

function RouteProbe() {
  const location = useLocation();
  return <output aria-label="current route">{location.pathname}</output>;
}

test("renders readable repositories and their empty/default-head states", async () => {
  renderDashboard(async () => ({
    repositories: [repository("alice", "empty"), repository("team", "published", "0123456789abcdef")],
    nextPageToken: "",
  }));

  expect(await screen.findByRole("link", { name: "empty" })).toBeVisible();
  expect(screen.getByText("Empty repository")).toBeVisible();
  expect(screen.getByRole("link", { name: "published" })).toBeVisible();
  expect(screen.getByText("0123456")).toBeVisible();
});

test("filters repositories by name without refetching", async () => {
  const source = vi.fn<RepositoryPageSource>().mockResolvedValue({
    repositories: [repository("alice", "api"), repository("bob", "web")],
    nextPageToken: "",
  });
  renderDashboard(source);
  await screen.findByRole("link", { name: "api" });

  fireEvent.change(screen.getByRole("textbox", { name: "Find a repository" }), { target: { value: "web" } });
  expect(screen.queryByRole("link", { name: "api" })).toBeNull();
  expect(screen.getByRole("link", { name: "web" })).toBeVisible();
  expect(source).toHaveBeenCalledTimes(1);
});

test("navigates to a repository without reloading the authenticated app", async () => {
  renderDashboard(async () => ({
    repositories: [repository("alice", "project")],
    nextPageToken: "",
  }));

  fireEvent.click(await screen.findByRole("link", { name: "project" }));
  expect(screen.getByRole("status", { name: "current route" })).toHaveTextContent("/alice/project");
});

test("renders an explicit empty index", async () => {
  renderDashboard(async () => ({ repositories: [], nextPageToken: "" }));
  expect(await screen.findByText("No repositories yet")).toBeVisible();
});

test("loads the next stable page", async () => {
  const source = vi
    .fn<RepositoryPageSource>()
    .mockResolvedValueOnce({ repositories: [repository("alice", "one")], nextPageToken: "next" })
    .mockResolvedValueOnce({ repositories: [repository("alice", "two")], nextPageToken: "" });
  renderDashboard(source);

  fireEvent.click(await screen.findByRole("button", { name: "Load more" }));
  expect(await screen.findByRole("link", { name: "two" })).toBeVisible();
  expect(source).toHaveBeenLastCalledWith("next", expect.any(AbortSignal));
});

test("offers retry after a temporary failure", async () => {
  const source = vi.fn<RepositoryPageSource>().mockRejectedValueOnce(new Error("unavailable")).mockResolvedValueOnce({
    repositories: [repository("alice", "recovered")],
    nextPageToken: "",
  });
  renderDashboard(source);

  fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
  expect(await screen.findByRole("link", { name: "recovered" })).toBeVisible();
});

test("asks a new identity to claim a handle, then shows its repositories", async () => {
  const source = vi
    .fn<RepositoryPageSource>()
    .mockRejectedValueOnce(new ConnectError("Sign in to Forge and claim a handle before continuing", Code.FailedPrecondition))
    .mockResolvedValueOnce({ repositories: [repository("newbie", "first")], nextPageToken: "" });
  const claim = vi.fn().mockResolvedValue({ actorId: "actor", handle: "newbie" });
  renderDashboard(source, claim);

  fireEvent.change(await screen.findByLabelText("Handle"), { target: { value: "newbie" } });
  fireEvent.click(screen.getByRole("button", { name: "Claim handle" }));

  expect(await screen.findByRole("link", { name: "first" })).toBeVisible();
  expect(claim).toHaveBeenCalledWith("newbie");
});

test("shows why a handle claim was rejected", async () => {
  const source = vi
    .fn<RepositoryPageSource>()
    .mockRejectedValue(new ConnectError("Sign in to Forge and claim a handle before continuing", Code.FailedPrecondition));
  const claim = vi.fn().mockRejectedValue(new ConnectError("handle is already taken", Code.AlreadyExists));
  renderDashboard(source, claim);

  fireEvent.change(await screen.findByLabelText("Handle"), { target: { value: "taken" } });
  fireEvent.click(screen.getByRole("button", { name: "Claim handle" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("handle is already taken");
});

test("creates a repository and opens it", async () => {
  const create = vi.fn<CreateRepository>().mockResolvedValue({ owner: "alice", name: "fresh" });
  renderDashboard(async () => ({ repositories: [], nextPageToken: "" }), vi.fn(), create);

  fireEvent.click(await screen.findByRole("button", { name: "New" }));
  fireEvent.change(screen.getByLabelText("Repository name"), { target: { value: " fresh " } });
  fireEvent.click(screen.getByRole("button", { name: "Create repository" }));

  await vi.waitFor(() => expect(screen.getByRole("status", { name: "current route" })).toHaveTextContent("/alice/fresh"));
  expect(create).toHaveBeenCalledWith("fresh", expect.any(String));
});

test("keeps the name and explains a rejected repository", async () => {
  const create = vi.fn<CreateRepository>().mockRejectedValue(new ConnectError("repository already exists", Code.AlreadyExists));
  renderDashboard(async () => ({ repositories: [], nextPageToken: "" }), vi.fn(), create);

  fireEvent.click(await screen.findByRole("button", { name: "New" }));
  fireEvent.change(screen.getByLabelText("Repository name"), { target: { value: "taken" } });
  fireEvent.click(screen.getByRole("button", { name: "Create repository" }));

  expect(await screen.findByRole("alert")).toHaveTextContent("repository already exists");
  expect(screen.getByLabelText("Repository name")).toHaveValue("taken");
});

test("offers repositories viewed recently on this device", async () => {
  window.localStorage.setItem("forge.recent-repositories", JSON.stringify([{ owner: "alice", name: "recent" }, "corrupt"]));
  renderDashboard(async () => ({ repositories: [], nextPageToken: "" }));

  expect(await screen.findByRole("link", { name: "Recently viewed alice/recent" })).toHaveAttribute("href", "/alice/recent");
  window.localStorage.clear();
});

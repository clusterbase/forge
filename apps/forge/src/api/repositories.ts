import { createClient } from "@connectrpc/connect";
import { RepositoryService, type Branch, type Repository } from "../gen/cluster/forge/v1/repository_pb";
import type { AuthenticatedTransport } from "./transport";

interface RepositoryPage {
  repositories: Repository[];
  nextPageToken: string;
}

export type RepositoryPageSource = (pageToken: string, signal: AbortSignal) => Promise<RepositoryPage>;

export type RepositoryLoader = (owner: string, name: string, signal: AbortSignal) => Promise<Repository>;

export function createRepositoryPageSource(transport: AuthenticatedTransport): RepositoryPageSource {
  const client = createClient(RepositoryService, transport);

  return async (pageToken, signal) => {
    const page = await client.listRepositories({ pageSize: 50, pageToken }, { signal });
    return { repositories: page.repositories, nextPageToken: page.nextPageToken };
  };
}

export function createRepositoryLoader(transport: AuthenticatedTransport): RepositoryLoader {
  const client = createClient(RepositoryService, transport);

  return async (owner, name, signal) => {
    const repository = (await client.getRepository({ owner, name }, { signal })).repository;
    if (!repository) throw new Error("Forge returned no repository");
    return repository;
  };
}

export type CreateRepository = (name: string, idempotencyKey: string) => Promise<{ owner: string; name: string }>;

export function createRepositoryCreator(transport: AuthenticatedTransport): CreateRepository {
  const client = createClient(RepositoryService, transport);

  return async (name, idempotencyKey) => {
    const created = await client.createRepository({ name, idempotencyKey, defaultRefName: "refs/heads/main" });
    return { owner: created.owner, name: created.name };
  };
}

export interface BranchApi {
  /** One ordered page of published branches. */
  page(owner: string, name: string, pageToken: string, signal: AbortSignal): Promise<{ branches: Branch[]; nextPageToken: string }>;
  /** The published default branch, or undefined while the repository is empty. */
  defaultBranch(owner: string, name: string, signal: AbortSignal): Promise<Branch | undefined>;
  /** Sets the default branch's required approvals; undefined removes protection. */
  protect(owner: string, name: string, refName: string, requiredApprovals: number | undefined, idempotencyKey: string): Promise<void>;
}

export function createBranchApi(transport: AuthenticatedTransport): BranchApi {
  const client = createClient(RepositoryService, transport);
  const page: BranchApi["page"] = async (owner, name, pageToken, signal) => {
    const response = await client.listBranches({ owner, name, pageSize: 100, pageToken }, { signal });
    return { branches: response.branches, nextPageToken: response.nextPageToken };
  };

  return {
    page,
    defaultBranch: async (owner, name, signal) => {
      let pageToken = "";
      for (let index = 0; index < 50; index += 1) {
        const response = await page(owner, name, pageToken, signal);
        const found = response.branches.find((branch) => branch.isDefault);
        if (found || response.nextPageToken === "") return found;
        pageToken = response.nextPageToken;
      }
      return undefined;
    },
    protect: async (owner, name, refName, requiredApprovals, idempotencyKey) => {
      await client.setProtectedRef({ owner, name, refName, requiredApprovals, idempotencyKey });
    },
  };
}

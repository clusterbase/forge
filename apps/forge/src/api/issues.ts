import { createClient } from "@connectrpc/connect";
import { IssueService, IssueStateFilter, type Issue, type IssueSummary } from "../gen/cluster/forge/v1/issue_pb";
import type { AuthenticatedTransport } from "./transport";

/** Server maximum; the list RPC has no cursor yet, so longer lists are truncated. */
export const ISSUE_LIST_LIMIT = 100;

export interface IssueApi {
  list(owner: string, repository: string, signal: AbortSignal): Promise<IssueSummary[]>;
  create(owner: string, repository: string, draft: { title: string; body: string }): Promise<Issue>;
}

export function createIssueApi(transport: AuthenticatedTransport): IssueApi {
  const client = createClient(IssueService, transport);

  return {
    async list(owner, repository, signal) {
      return (await client.listIssues({ owner, repository, limit: ISSUE_LIST_LIMIT, state: IssueStateFilter.OPEN }, { signal })).issues;
    },
    async create(owner, repository, draft) {
      const response = await client.createIssue({
        idempotencyKey: crypto.randomUUID(),
        owner,
        repository,
        title: draft.title,
        body: draft.body,
      });
      if (!response.issue) throw new Error("Forge returned no issue");
      return response.issue;
    },
  };
}

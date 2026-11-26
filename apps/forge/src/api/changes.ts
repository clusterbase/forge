import { joinByteChunks } from "./bytes";
import { Code, ConnectError, createClient } from "@connectrpc/connect";
import {
  ChangeService,
  type Change,
  type ChangeReview,
  type ChangeReviewDecision,
  type ChangeState,
  type SetChangeStateResponse,
  type MergeChangeResponse,
  type ListChangesResponse,
  type ListChangeReviewsResponse,
} from "../gen/cluster/forge/v1/change_pb";
import {
  SourceService,
  TreeEntryKind,
  type CompareCommitsResponse,
  type PathChange,
} from "../gen/cluster/forge/v1/source_pb";
import {
  RepositoryService,
  type ListBranchesResponse,
} from "../gen/cluster/forge/v1/repository_pb";
import type { AuthenticatedTransport } from "./transport";

export const INLINE_DIFF_BYTES = 128 * 1024;

export interface ChangeDraft {
  idempotencyKey: string;
  title: string;
  body: string;
  baseRefName: string;
  headRefName: string;
}

export interface ReviewDraft {
  idempotencyKey: string;
  changeNumber: bigint;
  revisionNumber: bigint;
  decision: ChangeReviewDecision;
  body: string;
}

export interface MergeDraft {
  idempotencyKey: string;
  changeNumber: bigint;
  revisionNumber: bigint;
  headCommitId: string;
}

export interface StateDraft {
  idempotencyKey: string;
  changeNumber: bigint;
  state: ChangeState;
}

export interface ChangeApi {
  setState(owner: string, repository: string, draft: StateDraft): Promise<SetChangeStateResponse>;
  merge(
    owner: string,
    repository: string,
    draft: MergeDraft,
  ): Promise<MergeChangeResponse>;
  branches(
    owner: string,
    repository: string,
    pageToken: string,
    signal: AbortSignal,
  ): Promise<ListBranchesResponse>;
  create(
    owner: string,
    repository: string,
    draft: ChangeDraft,
  ): Promise<Change>;
  review(
    owner: string,
    repository: string,
    draft: ReviewDraft,
  ): Promise<ChangeReview>;
  list(
    owner: string,
    repository: string,
    pageToken: string,
    signal: AbortSignal,
  ): Promise<ListChangesResponse>;
  get(
    owner: string,
    repository: string,
    number: bigint,
    signal: AbortSignal,
  ): Promise<Change>;
  reviews(
    owner: string,
    repository: string,
    change: Change,
    pageToken: string,
    signal: AbortSignal,
  ): Promise<ListChangeReviewsResponse>;
  compare(change: Change, signal: AbortSignal): Promise<CompareCommitsResponse>;
  file(
    change: Change,
    path: PathChange,
    signal: AbortSignal,
  ): Promise<{ oldBytes: Uint8Array; newBytes: Uint8Array }>;
}

export function createChangeApi(transport: AuthenticatedTransport): ChangeApi {
  const changes = createClient(ChangeService, transport);
  const source = createClient(SourceService, transport);
  const repositories = createClient(RepositoryService, transport);
  return {
    async setState(owner, repository, draft) {
      const response = await changes.setChangeState({ owner, repository, ...draft });
      if (response.changeNumber !== draft.changeNumber || response.state !== draft.state)
        throw new Error("Forge returned invalid pull request state metadata");
      return response;
    },
    async merge(owner, repository, draft) {
      const response = await changes.mergeChange({
        owner,
        repository,
        idempotencyKey: draft.idempotencyKey,
        number: draft.changeNumber,
        expectedRevisionNumber: draft.revisionNumber,
      });
      if (
        response.number !== draft.changeNumber ||
        response.revisionNumber !== draft.revisionNumber ||
        response.headCommitId !== draft.headCommitId ||
        response.generation <= 0n
      ) {
        throw new Error("Forge returned invalid merge metadata");
      }
      return response;
    },
    branches: (owner, repository, pageToken, signal) =>
      repositories.listBranches(
        { owner, name: repository, pageToken, pageSize: 50 },
        { signal },
      ),
    async create(owner, repository, draft) {
      const response = await changes.createChange({
        owner,
        repository,
        ...draft,
      });
      if (!response.change || response.change.number <= 0n)
        throw new Error("Forge returned no pull request");
      revisionOf(response.change);
      return response.change;
    },
    async review(owner, repository, draft) {
      const response = await changes.createChangeReview({
        owner,
        repository,
        ...draft,
      });
      if (!response.review) throw new Error("Forge returned no review");
      if (response.review.revisionNumber !== draft.revisionNumber)
        throw new Error("Forge returned a review for a different revision");
      return response.review;
    },
    list: (owner, repository, pageToken, signal) =>
      changes.listChanges(
        { owner, repository, pageSize: 50, pageToken },
        { signal },
      ),
    async get(owner, repository, number, signal) {
      const response = await changes.getChange(
        { owner, repository, number },
        { signal },
      );
      if (!response.change) throw new Error("Forge returned no pull request");
      if (response.change.number !== number)
        throw new Error("Forge returned a different pull request");
      revisionOf(response.change);
      return response.change;
    },
    async reviews(owner, repository, change, pageToken, signal) {
      const response = await changes.listChangeReviews(
        {
          owner,
          repository,
          changeNumber: change.number,
          pageSize: 50,
          pageToken,
        },
        { signal },
      );
      if (response.currentRevisionNumber !== revisionOf(change).number) {
        throw new ConnectError(
          "This pull request changed. Refresh to view its current revision.",
          Code.FailedPrecondition,
        );
      }
      return response;
    },
    async compare(change, signal) {
      const revision = revisionOf(change);
      const response = await source.compareCommits(
        {
          repositoryId: change.repositoryId,
          baseRefName: revision.baseRefName,
          baseCommitId: revision.baseCommitId,
          baseGeneration: revision.baseGeneration,
          headRefName: revision.headRefName,
          headCommitId: revision.headCommitId,
          headGeneration: revision.headGeneration,
        },
        { signal },
      );
      if (
        response.baseCommitId !== revision.baseCommitId ||
        response.headCommitId !== revision.headCommitId ||
        response.baseGeneration !== revision.baseGeneration ||
        response.headGeneration !== revision.headGeneration
      ) {
        throw new Error("Forge returned a comparison for a different revision");
      }
      return response;
    },
    async file(change, path, signal) {
      const revision = revisionOf(change);
      const read = async (side: "old" | "new") => {
        const entry = side === "old" ? path.oldEntry : path.newEntry;
        if (!entry) return new Uint8Array();
        if (entry.kind !== TreeEntryKind.BLOB)
          throw new ConnectError(
            "Submodule changes have no inline text diff",
            Code.InvalidArgument,
          );
        const chunks: Uint8Array[] = [];
        let length = 0;
        for await (const chunk of source.getBlob(
          {
            repositoryId: change.repositoryId,
            path: path.path,
            refName:
              side === "old" ? revision.baseRefName : revision.headRefName,
            commitId:
              side === "old" ? revision.baseCommitId : revision.headCommitId,
            generation:
              side === "old"
                ? revision.baseGeneration
                : revision.headGeneration,
          },
          { signal },
        )) {
          length += chunk.data.length;
          if (length > INLINE_DIFF_BYTES)
            throw new ConnectError(
              "File exceeds the 128 KiB inline diff limit",
              Code.ResourceExhausted,
            );
          chunks.push(chunk.data);
        }
        const bytes = joinByteChunks(chunks, length);
        return bytes;
      };
      // Read sequentially so a rejected side does not leave a sibling stream running.
      const oldBytes = await read("old");
      const newBytes = await read("new");
      return { oldBytes, newBytes };
    },
  };
}

export function revisionOf(change: Change) {
  if (!change.revision || change.revision.number <= 0n)
    throw new Error("Forge returned no pull request revision");
  return change.revision;
}

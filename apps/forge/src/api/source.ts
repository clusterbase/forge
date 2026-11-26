import { joinByteChunks } from "./bytes";
import { Code, ConnectError, createClient } from "@connectrpc/connect";
import type { Branch, Repository } from "../gen/cluster/forge/v1/repository_pb";
import { RepositoryService } from "../gen/cluster/forge/v1/repository_pb";
import type { GetCommitResponse, GetTreeResponse, ListCommitsResponse, TreeEntry } from "../gen/cluster/forge/v1/source_pb";
import { SourceService } from "../gen/cluster/forge/v1/source_pb";
import type { AuthenticatedTransport } from "./transport";

export type SourceView =
  | { kind: "empty"; repository: Repository }
  | { kind: "tree"; repository: Repository; branches: Branch[]; commit: GetCommitResponse; tree: GetTreeResponse }
  | { kind: "blob"; repository: Repository; branches: Branch[]; commit: GetCommitResponse; path: Uint8Array; bytes: Uint8Array };

export type SourceLoader = (
  owner: string,
  repository: string,
  refName: string | undefined,
  path: Uint8Array,
  signal: AbortSignal,
) => Promise<SourceView>;

/** One exact published generation; reads against it never mix revisions. */
export interface SourcePin {
  repositoryId: string;
  refName: string;
  commitId: string;
  generation: bigint;
}

/** Follow-up reads made while browsing one loaded source view. */
export interface SourceBrowser {
  tree(pin: SourcePin, path: Uint8Array, signal: AbortSignal): Promise<TreeEntry[]>;
  /** Reads a blob for preview; resolves undefined, without buffering the rest, once it exceeds `maxBytes`. */
  blob(pin: SourcePin, path: Uint8Array, maxBytes: number, signal: AbortSignal): Promise<Uint8Array | undefined>;
  history(owner: string, repository: string, refName: string, pageToken: string, signal: AbortSignal): Promise<ListCommitsResponse>;
}

export function pinOf(view: Exclude<SourceView, { kind: "empty" }>): SourcePin {
  return {
    repositoryId: view.repository.repositoryId,
    refName: view.commit.refName,
    commitId: view.commit.commitId,
    generation: view.commit.generation,
  };
}

export function createSourceBrowser(transport: AuthenticatedTransport): SourceBrowser {
  const source = createClient(SourceService, transport);
  return {
    tree: async (pin, path, signal) => (await source.getTree({ ...pin, path }, { signal })).entries,
    blob: async (pin, path, maxBytes, signal) => {
      // Leaving the loop does not cancel a Connect stream; only its signal does.
      const overflow = new AbortController();
      const chunks: Uint8Array[] = [];
      let length = 0;
      for await (const chunk of source.getBlob({ ...pin, path }, { signal: AbortSignal.any([signal, overflow.signal]) })) {
        length += chunk.data.length;
        if (length > maxBytes) {
          overflow.abort();
          return undefined;
        }
        chunks.push(chunk.data);
      }
      return joinByteChunks(chunks, length);
    },
    history: (owner, repository, refName, pageToken, signal) =>
      source.listCommits({ owner, repository, refName, pageToken, pageSize: 30 }, { signal }),
  };
}

export function createSourceLoader(transport: AuthenticatedTransport): SourceLoader {
  const repositories = createClient(RepositoryService, transport);
  const source = createClient(SourceService, transport);

  return async (owner: string, name: string, requestedRef: string | undefined, path: Uint8Array, signal: AbortSignal) => {
    const loadRepository = async () => {
      const repository = (await repositories.getRepository({ owner, name }, { signal })).repository;
      if (!repository) throw new Error("Forge returned no repository");
      return repository;
    };
    const loadBranches = async () => {
      const branches: Branch[] = [];
      let pageToken = "";
      for (let page = 0; page < 50; page += 1) {
        const response = await repositories.listBranches({ owner, name, pageSize: 100, pageToken }, { signal });
        branches.push(...response.branches);
        pageToken = response.nextPageToken;
        if (pageToken === "") return branches;
      }
      throw new ConnectError("Repository publishes too many branches to list", Code.ResourceExhausted);
    };
    const loadPinned = async (repository: Repository, branches: Branch[]): Promise<SourceView> => {
      if (branches.length === 0) return { kind: "empty", repository };
      const branch = requestedRef === undefined
        ? branches.find((candidate) => candidate.refName === repository.defaultRefName) ?? branches[0]
        : branches.find((candidate) => candidate.refName === requestedRef);
      if (!branch) throw new ConnectError(`Branch ${requestedRef} is not published`, Code.NotFound);
      const pin = {
        repositoryId: repository.repositoryId,
        refName: branch.refName,
        commitId: branch.headCommitId,
        generation: branch.generation,
      };
      const commit = await source.getCommit(pin, { signal });
      try {
        const tree = await source.getTree({ ...pin, path }, { signal });
        return { kind: "tree", repository, branches, commit, tree };
      } catch (error) {
        if (ConnectError.from(error).code !== Code.InvalidArgument || path.length === 0) throw error;
      }
      const chunks: Uint8Array[] = [];
      let length = 0;
      for await (const chunk of source.getBlob({ ...pin, path }, { signal })) {
        chunks.push(chunk.data);
        length += chunk.data.length;
      }
      const bytes = joinByteChunks(chunks, length);
      return { kind: "blob", repository, branches, commit, path, bytes };
    };

    const load = async () => Promise.all([loadRepository(), loadBranches()]);
    const [repository, branches] = await load();
    try {
      return await loadPinned(repository, branches);
    } catch (error) {
      const code = ConnectError.from(error).code;
      if (code !== Code.FailedPrecondition && code !== Code.NotFound) throw error;
      const [refreshedRepository, refreshedBranches] = await load();
      return loadPinned(refreshedRepository, refreshedBranches);
    }
  };
}

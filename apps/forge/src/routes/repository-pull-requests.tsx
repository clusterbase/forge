import { ConnectError } from "@connectrpc/connect";
import { useInfiniteQuery } from "@tanstack/react-query";
import { GitPullRequest } from "lucide-react";
import { Link } from "react-router";
import type { ChangeApi } from "@/api/changes";
import { ListSkeleton, PageState } from "@/components/page-state";
import { pageClass, Panel, TimeAgo } from "@/components/surface";
import { Button } from "@/components/ui/button";
import { branchName, repositoryPath } from "@/lib/repository";
import { RepositoryPermission } from "@/gen/cluster/forge/v1/repository_pb";
import { NewPullRequest } from "./new-pull-request";
import { useRepository } from "./repository-layout";

export function RepositoryPullRequests({ api }: { api: ChangeApi }) {
  const repository = useRepository();
  const query = useInfiniteQuery({
    queryKey: ["pulls", repository.owner, repository.name],
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) =>
      api.list(repository.owner, repository.name, pageParam, signal),
    getNextPageParam: (page) => page.nextPageToken || undefined,
    retry: false,
  });
  const changes = query.data?.pages.flatMap((page) => page.changes) ?? [];
  return (
    <section aria-labelledby="pulls-heading" className={pageClass("space-y-5")}>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h2 id="pulls-heading" className="text-xl font-medium tracking-tight">
          Pull requests
        </h2>
        {repository.permission === RepositoryPermission.WRITE ? (
          <NewPullRequest api={api} />
        ) : null}
      </div>
      {query.isPending ? (
        <ListSkeleton rows={4} />
      ) : query.isError && !query.data ? (
        <PageState
          title="Pull requests are unavailable"
          detail={ConnectError.from(query.error).rawMessage}
        >
          <Button variant="outline" onClick={() => void query.refetch()}>
            Try again
          </Button>
        </PageState>
      ) : changes.length === 0 ? (
        <PageState
          title="No pull requests yet"
          detail="Push a branch and open a pull request to start a review."
        />
      ) : (
        <Panel className="divide-y">
          {changes.map((change) => (
            <article
              key={change.changeId || change.number.toString()}
              className="relative flex gap-3 px-4 py-3 transition-colors hover:bg-accent/40"
            >
              <GitPullRequest
                aria-hidden="true"
                className="mt-0.5 size-4 shrink-0 text-success"
              />
              <div className="min-w-0 space-y-1">
                <Link
                  className="text-sm font-medium after:absolute after:inset-0"
                  to={`${repositoryPath(repository.owner, repository.name)}/pulls/${change.number}`}
                >
                  {change.title}
                </Link>
                <p className="text-xs text-muted-foreground">
                  #{change.number.toString()} · {branchName(change.headRefName)}{" "}
                  → {branchName(change.baseRefName)} · opened{" "}
                  <TimeAgo seconds={change.createdAtUnixSeconds} /> by{" "}
                  {change.author}
                </p>
              </div>
            </article>
          ))}
        </Panel>
      )}
      {query.isError && query.data ? (
        <p role="alert" className="text-sm text-muted-foreground">
          {ConnectError.from(query.error).rawMessage}
        </p>
      ) : null}
      {query.hasNextPage ? (
        <Button
          variant="outline"
          disabled={query.isFetchingNextPage}
          onClick={() => void query.fetchNextPage()}
        >
          {query.isFetchingNextPage ? "Loading…" : "Load more pull requests"}
        </Button>
      ) : null}
    </section>
  );
}

import { useInfiniteQuery } from "@tanstack/react-query";
import { History } from "lucide-react";
import { useState } from "react";
import type { SourceBrowser } from "@/api/source";
import { Avatar, CopyButton, TimeAgo } from "@/components/surface";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle, DialogTrigger } from "@/components/ui/dialog";
import { Skeleton } from "@/components/ui/skeleton";
import type { CommitSummary } from "@/gen/cluster/forge/v1/source_pb";
import { branchName, dateFromUnixSeconds, shortCommit } from "@/lib/repository";
import { displayBytes } from "@/lib/source-path";

/** Side sheet listing a branch's first-parent history, newest first. */
export function CommitHistory({ browse, owner, repository, refName }: { browse: SourceBrowser; owner: string; repository: string; refName: string }) {
  const [open, setOpen] = useState(false);
  const query = useInfiniteQuery({
    queryKey: ["history", owner, repository, refName],
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) => browse.history(owner, repository, refName, pageParam, signal),
    getNextPageParam: (page) => page.nextPageToken || undefined,
    enabled: open,
    retry: false,
  });
  const days = groupByDay(query.data?.pages.flatMap((page) => page.commits) ?? []);

  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogTrigger asChild>
        <Button variant="outline" size="sm">
          <History data-icon="inline-start" />
          History
        </Button>
      </DialogTrigger>
      <DialogContent className="top-2 right-2 bottom-2 left-auto flex w-[calc(100%-1rem)] translate-x-0 translate-y-0 flex-col gap-0 p-0 sm:max-w-sm">
        <div className="border-b px-5 py-4">
          <DialogTitle>History</DialogTitle>
          <DialogDescription className="mt-1 font-mono text-xs">{branchName(refName)}</DialogDescription>
        </div>
        <div className="flex-1 space-y-5 overflow-y-auto px-5 py-4">
          {query.isPending ? (
            <div aria-busy="true" className="space-y-4">
              {[0, 1, 2].map((row) => <Skeleton key={row} className="h-9 w-full" />)}
            </div>
          ) : query.isError && days.length === 0 ? (
            <div className="space-y-3 text-sm text-muted-foreground">
              <p>History is unavailable.</p>
              <Button variant="outline" size="sm" onClick={() => void query.refetch()}>Try again</Button>
            </div>
          ) : (
            days.map(([day, commits]) => (
              <section key={day} className="space-y-1">
                <h3 className="border-b pb-2 text-xs text-muted-foreground">{day}</h3>
                <ul>
                  {commits.map((commit) => <CommitRow key={commit.commitId} commit={commit} />)}
                </ul>
              </section>
            ))
          )}
          {query.hasNextPage ? (
            <Button variant="ghost" size="sm" className="w-full" disabled={query.isFetchingNextPage} onClick={() => void query.fetchNextPage()}>
              {query.isFetchingNextPage ? "Loading…" : "Load older commits"}
            </Button>
          ) : null}
        </div>
      </DialogContent>
    </Dialog>
  );
}

function CommitRow({ commit }: { commit: CommitSummary }) {
  const author = commit.author ? displayBytes(commit.author.name) : "Unknown author";
  return (
    <li className="group flex items-start gap-2.5 py-2.5">
      <Avatar name={author} className="mt-0.5" />
      <div className="min-w-0 flex-1 space-y-0.5">
        <p className="truncate text-sm">{displayBytes(commit.message).split("\n")[0]}</p>
        <p className="truncate text-xs text-muted-foreground">
          {author}
          {commit.committer ? <> · <TimeAgo seconds={commit.committer.timestampSeconds} /></> : null}
          {" · "}
          <code className="font-mono">{shortCommit(commit.commitId)}</code>
        </p>
      </div>
      <CopyButton value={commit.commitId} label="Copy commit ID" className="opacity-0 group-hover:opacity-100 focus-visible:opacity-100" />
    </li>
  );
}

function groupByDay(commits: CommitSummary[]) {
  const format = new Intl.DateTimeFormat(undefined, { dateStyle: "long" });
  const days = new Map<string, CommitSummary[]>();
  for (const commit of commits) {
    const date = commit.committer ? dateFromUnixSeconds(commit.committer.timestampSeconds) : undefined;
    const day = date ? format.format(date) : "Unknown date";
    days.set(day, [...(days.get(day) ?? []), commit]);
  }
  return [...days];
}

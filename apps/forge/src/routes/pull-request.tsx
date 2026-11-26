import { Code, ConnectError } from "@connectrpc/connect";
import { useInfiniteQuery, useIsMutating, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ArrowLeft,
  Check,
  ChevronLeft,
  FileDiff,
  GitMerge,
  GitPullRequest,
  GitPullRequestClosed,
  MessageSquare,
  MessagesSquare,
  RefreshCw,
  TriangleAlert,
} from "lucide-react";
import { useState, type ReactNode } from "react";
import { Link, useParams, useSearchParams } from "react-router";
import type { ChangeApi } from "@/api/changes";
import { revisionOf } from "@/api/changes";
import { Markdown } from "@/components/markdown";
import { ListSkeleton, PageState } from "@/components/page-state";
import { Avatar, Notice, pageClass, Panel, pillClass, TimeAgo } from "@/components/surface";
import { Button } from "@/components/ui/button";
import {
  ChangeIssueRelation,
  ChangeReviewDecision,
  ChangeSliceKind,
  ChangeState,
  type Change,
  type ChangeReview,
} from "@/gen/cluster/forge/v1/change_pb";
import { RepositoryPermission } from "@/gen/cluster/forge/v1/repository_pb";
import { changeStateLabel, parseChangeNumber, reviewDecisionLabel } from "@/lib/pull-request";
import { branchName, repositoryPath, shortCommit } from "@/lib/repository";
import { cn } from "@/lib/utils";
import { PullRequestFiles, useComparison } from "./pull-request-files";
import { PullRequestMerge } from "./pull-request-merge";
import { PullRequestReview } from "./pull-request-review";
import { PullRequestState } from "./pull-request-state";
import { useRepository } from "./repository-layout";

/** Wider than other pages, so side-by-side diffs have room. */
const WIDE_PAGE = pageClass("max-w-7xl");

export function PullRequest({ api }: { api: ChangeApi }) {
  const repository = useRepository();
  const number = parseChangeNumber(useParams().number);
  const client = useQueryClient();
  const [search, setSearch] = useSearchParams();
  const key = ["pull", repository.owner, repository.name, number?.toString()];
  const mutationPending = useIsMutating({ mutationKey: key }) > 0;
  const query = useQuery({
    queryKey: key,
    queryFn: ({ signal }) => api.get(repository.owner, repository.name, number!, signal),
    enabled: number !== undefined,
    retry: false,
  });
  if (number === undefined) return <div className={WIDE_PAGE}><PageState title="Pull request not found" /></div>;
  if (query.isPending) return <div className={WIDE_PAGE}><ListSkeleton rows={4} /></div>;
  const refreshError = query.isError ? ConnectError.from(query.error) : undefined;
  const accessLost =
    refreshError && [Code.NotFound, Code.PermissionDenied, Code.Unauthenticated].includes(refreshError.code);
  if (!query.data || accessLost)
    return (
      <div className={WIDE_PAGE}>
        <PageState
          title={refreshError?.code === Code.NotFound ? "Pull request not found" : "Pull request is unavailable"}
          detail={refreshError?.rawMessage}
        >
          <Button variant="outline" onClick={() => void query.refetch()}>
            Try again
          </Button>
        </PageState>
      </div>
    );
  const change = query.data;
  const revision = revisionOf(change);
  const root = `${repositoryPath(repository.owner, repository.name)}/pulls`;
  const pinnedKey = [...key, revision.number.toString()];
  const filesKey = [...pinnedKey, "files"];
  const reviewsKey = [...pinnedKey, "reviews"];
  const files = search.get("tab") === "files";
  const open = change.state === ChangeState.OPEN;
  const writer = repository.permission === RepositoryPermission.WRITE;
  return (
    <section className={cn(WIDE_PAGE, "space-y-5")}>
      <Link className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground" to={root}>
        <ChevronLeft aria-hidden="true" className="size-4" />
        All pull requests
      </Link>
      {refreshError ? (
        <Notice role="alert">{refreshError.rawMessage}. Refresh the pull request before submitting an action.</Notice>
      ) : null}
      <header className="space-y-3">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <h2 className="min-w-0 text-2xl font-medium tracking-tight break-words">
            {change.title} <span className="font-normal text-muted-foreground">#{change.number.toString()}</span>
          </h2>
          <Button variant="outline" size="sm" disabled={query.isFetching || mutationPending} onClick={() => void client.invalidateQueries({ queryKey: key })}>
            <RefreshCw data-icon="inline-start" />
            Refresh pull request
          </Button>
        </div>
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1.5 text-sm text-muted-foreground">
          <StateBadge state={change.state} />
          <span>
            <span className="font-medium text-foreground">{change.author}</span> opened <TimeAgo seconds={change.createdAtUnixSeconds} />
          </span>
          <span aria-hidden="true">·</span>
          <RefChip refName={revision.baseRefName} commit={revision.baseCommitId} />
          <ArrowLeft aria-label="from" className="size-3.5" />
          <RefChip refName={revision.headRefName} commit={revision.headCommitId} />
          <span aria-hidden="true">·</span>
          <span>Revision {revision.number.toString()}</span>
        </div>
      </header>
      <div role="tablist" aria-label="Pull request sections" className="flex gap-1 border-b pb-2">
        <Tab active={!files} icon={<MessagesSquare />} onClick={() => setSearch({}, { replace: true })}>
          Conversation
        </Tab>
        <Tab active={files} icon={<FileDiff />} onClick={() => setSearch({ tab: "files" }, { replace: true })}>
          Files changed
          <FileCount api={api} change={change} queryKey={filesKey} />
        </Tab>
      </div>
      {files ? (
        <PullRequestFiles
          key={revision.number.toString()}
          api={api}
          change={change}
          queryKey={filesKey}
          reviewHref={open ? `${root}/${change.number}` : undefined}
        />
      ) : null}
      {/* Stays mounted behind the files tab so a review draft survives a look at the diff. */}
      <div hidden={files}>
        <Conversation api={api} change={change} reviewsKey={reviewsKey}>
          <div className="grid gap-6 lg:grid-cols-[minmax(0,1fr)_17rem]">
            <div className="min-w-0 space-y-6">
              <Panel>
                <p className="flex items-center gap-2 border-b bg-muted/30 px-4 py-2.5 text-sm text-muted-foreground">
                  <Avatar name={change.author} />
                  <span className="font-medium text-foreground">{change.author}</span>
                  described this change
                </p>
                <div className="p-5 text-sm">
                  {change.body ? <Markdown text={change.body} resolve={() => undefined} /> : <p className="text-muted-foreground">No description provided.</p>}
                </div>
              </Panel>
              <Reviews api={api} change={change} queryKey={reviewsKey} />
              {open ? (
                <PullRequestReview
                  key={`review-${change.changeId || change.number}`}
                  api={api}
                  change={change}
                  queryKey={key}
                  refreshFailed={query.isError}
                  mutationPending={mutationPending}
                />
              ) : null}
              {open && writer ? (
                <PullRequestMerge
                  key={`merge-${change.changeId || change.number}`}
                  api={api}
                  change={change}
                  queryKey={key}
                  blocked={query.isError || mutationPending}
                />
              ) : null}
              {(open || change.state === ChangeState.CLOSED) && writer ? (
                <PullRequestState
                  key={`state-${change.changeId || change.number}-${change.state}`}
                  api={api}
                  change={change}
                  queryKey={key}
                  blocked={query.isError || mutationPending}
                />
              ) : null}
            </div>
            <Details api={api} change={change} root={root} reviewsKey={reviewsKey} />
          </div>
        </Conversation>
      </div>
    </section>
  );
}

/** Holds the conversation until its reviews first settle, so the forms below them do not move. */
function Conversation({ api, change, reviewsKey, children }: { api: ChangeApi; change: Change; reviewsKey: readonly unknown[]; children: ReactNode }) {
  const reviews = useReviews(api, change, reviewsKey, false);
  // Once shown it stays: a pushed revision reloads reviews, and must not discard a review draft.
  const [shown, setShown] = useState(false);
  if (!shown && !reviews.isPending) setShown(true);
  return shown || !reviews.isPending ? children : <ListSkeleton rows={4} />;
}

function Tab({ active, icon, onClick, children }: { active: boolean; icon: ReactNode; onClick: () => void; children: ReactNode }) {
  return (
    <button type="button" role="tab" aria-selected={active} className={pillClass(active)} onClick={onClick}>
      {icon}
      {children}
    </button>
  );
}

function FileCount({ api, change, queryKey }: { api: ChangeApi; change: Change; queryKey: readonly unknown[] }) {
  const query = useComparison(api, change, queryKey);
  if (!query.data) return null;
  return <span className="rounded-full bg-muted px-1.5 text-xs text-muted-foreground">{query.data.changes.length}</span>;
}

function RefChip({ refName, commit }: { refName: string; commit: string }) {
  return (
    <code className="rounded-md bg-muted px-1.5 py-0.5 font-mono text-xs text-foreground" title={commit}>
      {branchName(refName)} @ {shortCommit(commit)}
    </code>
  );
}

/** `Conversation` loads the reviews; the sections inside it read the same pages without refetching. */
function useReviews(api: ChangeApi, change: Change, queryKey: readonly unknown[], reader = true) {
  const repository = useRepository();
  return useInfiniteQuery({
    queryKey,
    refetchOnMount: !reader,
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) => api.reviews(repository.owner, repository.name, change, pageParam, signal),
    getNextPageParam: (page) => page.nextPageToken || undefined,
    retry: false,
  });
}

const DECISION = {
  [ChangeReviewDecision.APPROVE]: { icon: Check, tone: "text-success" },
  [ChangeReviewDecision.REQUEST_CHANGES]: { icon: TriangleAlert, tone: "text-amber-500" },
} as Partial<Record<ChangeReviewDecision, { icon: typeof Check; tone: string }>>;

function Decision({ decision, className }: { decision: ChangeReviewDecision; className?: string }) {
  const { icon: Icon, tone } = DECISION[decision] ?? { icon: MessageSquare, tone: "text-muted-foreground" };
  return <Icon aria-hidden="true" className={cn("size-4 shrink-0", tone, className)} />;
}

function Reviews({ api, change, queryKey }: { api: ChangeApi; change: Change; queryKey: readonly unknown[] }) {
  const query = useReviews(api, change, queryKey);
  const reviews = query.data?.pages.flatMap((page) => page.reviews) ?? [];
  const current = revisionOf(change).number;
  let content: ReactNode;
  if (query.isPending) {
    content = <ListSkeleton rows={2} />;
  } else if (query.isError) {
    content = (
      <p role="alert" className="text-sm text-muted-foreground">
        {ConnectError.from(query.error).rawMessage}
      </p>
    );
  } else if (reviews.length === 0) {
    content = <p className="text-sm text-muted-foreground">No reviews yet.</p>;
  } else {
    content = (
      <div className="space-y-3">
        {reviews.map((review) => (
          <Panel key={review.reviewId} role="article" className={cn("text-sm", review.revisionNumber !== current && "opacity-70")}>
            <div className="flex flex-wrap items-center gap-2 px-4 py-2.5">
              <Avatar name={review.reviewer} />
              <span className="font-medium">{review.reviewer}</span>
              <Decision decision={review.decision} />
              <span className="text-muted-foreground">
                {reviewDecisionLabel(review.decision)} · <TimeAgo seconds={review.createdAtUnixSeconds} />
              </span>
              <span className="ml-auto rounded-full border px-2 py-0.5 text-xs text-muted-foreground">
                {review.revisionNumber === current ? "Current" : "Stale"} · revision {review.revisionNumber.toString()}
              </span>
            </div>
            {review.body ? <p className="border-t px-4 py-3 break-words whitespace-pre-wrap">{review.body}</p> : null}
          </Panel>
        ))}
      </div>
    );
  }

  return (
    <section aria-labelledby="reviews-heading" className="space-y-3">
      <h3 id="reviews-heading" className="text-sm font-medium">
        Reviews
      </h3>
      {content}
      {query.hasNextPage ? (
        <Button variant="outline" disabled={query.isFetchingNextPage} onClick={() => void query.fetchNextPage()}>
          Load more reviews
        </Button>
      ) : null}
    </section>
  );
}

/** Each reviewer's most recent decision on the current revision, among the reviews loaded so far. */
function currentDecisions(reviews: ChangeReview[], revision: bigint) {
  const latest = new Map<string, ChangeReview>();
  for (const review of reviews) {
    if (review.revisionNumber !== revision || review.decision === ChangeReviewDecision.COMMENT) continue;
    const seen = latest.get(review.reviewer);
    if (!seen || review.createdAtUnixSeconds > seen.createdAtUnixSeconds) latest.set(review.reviewer, review);
  }
  return [...latest.values()];
}

function Details({ api, change, root, reviewsKey }: { api: ChangeApi; change: Change; root: string; reviewsKey: readonly unknown[] }) {
  const repository = useRepository();
  const reviews = useReviews(api, change, reviewsKey);
  const decisions = currentDecisions(reviews.data?.pages.flatMap((page) => page.reviews) ?? [], revisionOf(change).number);
  const issues = `${repositoryPath(repository.owner, repository.name)}/issues`;
  return (
    <aside className="space-y-5 text-sm">
      <Detail title="Reviewers">
        {decisions.length === 0 ? (
          <p className="text-muted-foreground">No decisions on this revision.</p>
        ) : (
          decisions.map((review) => (
            <p key={review.reviewer} className="flex items-center gap-2">
              <Avatar name={review.reviewer} />
              <span className="min-w-0 flex-1 truncate">{review.reviewer}</span>
              <Decision decision={review.decision} />
            </p>
          ))
        )}
      </Detail>
      {change.issueLinks.length > 0 ? (
        <Detail title="Linked issues">
          {change.issueLinks.map((link) => (
            <p key={link.issueNumber.toString()}>
              <Link className="hover:underline" to={issues}>
                {link.relation === ChangeIssueRelation.CLOSES ? "Closes" : "Related to"} issue #{link.issueNumber.toString()}
              </Link>
            </p>
          ))}
        </Detail>
      ) : null}
      {change.dependencyNumbers.length > 0 ? (
        <Detail title="Depends on">
          <p className="flex flex-wrap gap-2">
            {change.dependencyNumbers.map((dependency) => (
              <Link key={dependency.toString()} className="underline" to={`${root}/${dependency}`}>
                #{dependency.toString()}
              </Link>
            ))}
          </p>
        </Detail>
      ) : null}
      {change.slices.length > 0 ? (
        <Detail title="Review slices">
          {change.slices.map((slice) => (
            <p key={slice.number.toString()}>
              <Link className="underline" to={`${root}/${slice.number}`}>
                #{slice.number.toString()} ({slice.kind === ChangeSliceKind.REQUIRED ? "required" : "informational"})
              </Link>
            </p>
          ))}
        </Detail>
      ) : null}
      {change.sliceParent ? (
        <Detail title="Slice of">
          <Link className="underline" to={`${root}/${change.sliceParent.number}`}>
            #{change.sliceParent.number.toString()}
          </Link>
        </Detail>
      ) : null}
    </aside>
  );
}

function Detail({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="space-y-2 border-b pb-5 last:border-b-0">
      <h3 className="text-xs font-medium text-muted-foreground">{title}</h3>
      {children}
    </section>
  );
}

function StateBadge({ state }: { state: ChangeState }) {
  const [Icon, tone] =
    state === ChangeState.OPEN
      ? [GitPullRequest, "bg-success/15 text-success"]
      : state === ChangeState.LANDED
        ? [GitMerge, "bg-merged/15 text-merged"]
        : [GitPullRequestClosed, "bg-muted text-muted-foreground"];
  return (
    <span className={`inline-flex h-6 items-center gap-1.5 rounded-full px-2.5 text-xs font-medium ${tone}`}>
      <Icon aria-hidden="true" className="size-3.5" />
      {changeStateLabel(state)}
    </span>
  );
}

import { Code, ConnectError } from "@connectrpc/connect";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { ChangeApi, StateDraft } from "@/api/changes";
import { invalidateRepositoryQueries } from "@/api/repository-events";
import { Button } from "@/components/ui/button";
import { ChangeState, type Change } from "@/gen/cluster/forge/v1/change_pb";
import { useRetryKey } from "@/lib/use-retry-key";
import { useRepository } from "./repository-layout";

export function PullRequestState({
  api, change, queryKey, blocked,
}: {
  api: ChangeApi;
  change: Change;
  queryKey: readonly unknown[];
  blocked: boolean;
}) {
  const repository = useRepository();
  const client = useQueryClient();
  const retryKey = useRetryKey();
  const closed = change.state === ChangeState.CLOSED;
  const state = closed ? ChangeState.OPEN : ChangeState.CLOSED;
  const mutation = useMutation({
    mutationKey: queryKey,
    mutationFn: (draft: StateDraft) => api.setState(repository.owner, repository.name, draft),
    retry: false,
    onSuccess: () => retryKey.reset(),
    onSettled: () => invalidateRepositoryQueries(client, repository.owner, repository.name),
  });
  const label = closed ? "Reopen pull request" : "Close pull request";
  return (
    <section aria-label="Pull request state" className="flex flex-wrap items-center justify-between gap-4 rounded-xl border bg-card p-5">
      <div className="min-w-0 flex-1 basis-64 space-y-2">
      <p className="text-sm text-muted-foreground">
        {closed ? "Reopening keeps review history and captures the current branches as a revision." : "Closing keeps review history and does not merge commits or close linked issues."}
      </p>
      {mutation.isError ? <p role="status" className="text-sm text-muted-foreground">{stateFailure(mutation.error)}</p> : null}
      </div>
      <Button variant="outline" disabled={blocked || mutation.isPending}
        onClick={() => {
          if (blocked || mutation.isPending) return;
          mutation.mutate({
            idempotencyKey: retryKey.get(JSON.stringify([change.number.toString(), state])),
            changeNumber: change.number, state,
          });
        }}>
        {mutation.isPending ? "Updating pull request…" : label}
      </Button>
    </section>
  );
}

function stateFailure(error: unknown) {
  const failure = ConnectError.from(error);
  switch (failure.code) {
    case Code.NotFound:
    case Code.PermissionDenied:
      return "Repository write access is required. Refresh the pull request before trying again.";
    case Code.Unauthenticated:
      return "Sign in again before updating this pull request.";
    case Code.FailedPrecondition:
      if (failure.rawMessage === "landed changes cannot be closed or reopened")
        return "This pull request has already merged. Refresh to see its current state.";
      if (failure.rawMessage === "change source branches are unavailable")
        return "Restore the source branches before reopening this pull request.";
      return "The pull request could not be updated. Refresh before trying again.";
    default:
      return "The result could not be confirmed. Refresh, or retry the same action.";
  }
}

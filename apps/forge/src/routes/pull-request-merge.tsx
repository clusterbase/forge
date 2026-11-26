import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { revisionOf, type ChangeApi, type MergeDraft } from "@/api/changes";
import { invalidateRepositoryQueries } from "@/api/repository-events";
import { Button } from "@/components/ui/button";
import type { Change, ChangeRevision } from "@/gen/cluster/forge/v1/change_pb";
import { branchName, shortCommit } from "@/lib/repository";
import { useRetryKey } from "@/lib/use-retry-key";
import { mergeFailure } from "@/lib/pull-request";
import { useRepository } from "./repository-layout";

export function PullRequestMerge({
  api,
  change,
  queryKey,
  blocked,
}: {
  api: ChangeApi;
  change: Change;
  queryKey: readonly unknown[];
  blocked: boolean;
}) {
  const repository = useRepository();
  const client = useQueryClient();
  const retryKey = useRetryKey();
  const [pinned, setPinned] = useState<ChangeRevision>();
  const current = revisionOf(change);
  const stale = pinned !== undefined && pinned.number !== current.number;
  const mutation = useMutation({
    mutationKey: queryKey,
    mutationFn: (draft: MergeDraft) =>
      api.merge(repository.owner, repository.name, draft),
    retry: false,
    onSettled: () =>
      invalidateRepositoryQueries(client, repository.owner, repository.name),
  });
  const unavailable = blocked || mutation.isPending || mutation.isSuccess;
  const merge = () => {
    if (!pinned || stale || unavailable) return;
    const input = [
      change.number.toString(),
      pinned.number.toString(),
      pinned.headCommitId,
    ];
    mutation.mutate({
      idempotencyKey: retryKey.get(JSON.stringify(input)),
      changeNumber: change.number,
      revisionNumber: pinned.number,
      headCommitId: pinned.headCommitId,
    });
  };
  return (
    <section
      aria-label="Merge pull request"
      className="space-y-3 rounded-xl border bg-card p-5"
    >
      {pinned ? (
        <>
          <h3 className="text-sm font-medium">Confirm merge</h3>
          <p className="text-sm">
            Merge revision {pinned.number.toString()} at{" "}
            <code className="font-mono">{shortCommit(pinned.headCommitId)}</code> into{" "}
            {branchName(repository.defaultRefName)}.
          </p>
          <p className="text-sm text-muted-foreground">
            Creates a merge commit when branches diverge. Conflicts must be resolved locally.
          </p>
          {stale ? (
            <div role="status" className="space-y-2 rounded-lg border bg-muted/40 p-3 text-sm text-muted-foreground">
              <p>
                Merge confirmation targets revision {pinned.number.toString()}.
                Review the updated diff before merging revision{" "}
                {current.number.toString()}.
              </p>
              <Button
                variant="outline"
                disabled={unavailable}
                onClick={() => {
                  setPinned(current);
                  mutation.reset();
                }}
              >
                Use revision {current.number.toString()}
              </Button>
            </div>
          ) : null}
          {mutation.isError ? (
            <p role="status" className="text-sm text-muted-foreground">
              {mergeFailure(mutation.error)}
            </p>
          ) : null}
          {mutation.isSuccess ? (
            <p role="status" className="text-sm text-muted-foreground">
              Merged revision {mutation.data.revisionNumber.toString()}.
            </p>
          ) : null}
          <div className="flex gap-2">
            <Button variant="success" disabled={unavailable || stale} onClick={merge}>
              {mutation.isPending
                ? "Merging…"
                : `Merge revision ${pinned.number}`}
            </Button>
            <Button
              variant="outline"
              disabled={mutation.isPending}
              onClick={() => {
                setPinned(undefined);
                mutation.reset();
              }}
            >
              Cancel
            </Button>
          </div>
        </>
      ) : (
        <div className="flex flex-wrap items-center justify-between gap-4">
          <p className="text-sm text-muted-foreground">
            Merge the current revision into its base branch.
          </p>
          <Button variant="success" disabled={unavailable} onClick={() => setPinned(current)}>
            Merge pull request
          </Button>
        </div>
      )}
    </section>
  );
}

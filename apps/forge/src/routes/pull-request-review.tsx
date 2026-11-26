import { ConnectError } from "@connectrpc/connect";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { revisionOf, type ChangeApi, type ReviewDraft } from "@/api/changes";
import { selectClass } from "@/components/surface";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import {
  ChangeReviewDecision,
  type Change,
} from "@/gen/cluster/forge/v1/change_pb";
import { shortCommit } from "@/lib/repository";
import { useRetryKey } from "@/lib/use-retry-key";
import { useRepository } from "./repository-layout";

export function PullRequestReview({
  api,
  change,
  queryKey,
  refreshFailed,
  mutationPending,
}: {
  api: ChangeApi;
  change: Change;
  queryKey: readonly unknown[];
  refreshFailed: boolean;
  mutationPending: boolean;
}) {
  const repository = useRepository();
  const client = useQueryClient();
  const [pinned, setPinned] = useState(() => revisionOf(change));
  const [body, setBody] = useState("");
  const [decision, setDecision] = useState(ChangeReviewDecision.COMMENT);
  const retryKey = useRetryKey();
  const current = revisionOf(change);
  const stale = pinned.number !== current.number;
  const canSubmit =
    !stale &&
    !refreshFailed &&
    !mutationPending &&
    (decision === ChangeReviewDecision.APPROVE || body.trim().length > 0);
  const mutation = useMutation({
    mutationKey: queryKey,
    mutationFn: (draft: ReviewDraft) =>
      api.review(repository.owner, repository.name, draft),
    retry: false,
    onSuccess: async () => {
      setBody("");
      retryKey.reset();
      await client.invalidateQueries({ queryKey });
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!canSubmit || mutation.isPending) return;
    const input = JSON.stringify([
      change.number.toString(),
      pinned.number.toString(),
      decision,
      body.trim(),
    ]);
    mutation.mutate({
      idempotencyKey: retryKey.get(input),
      changeNumber: change.number,
      revisionNumber: pinned.number,
      decision,
      body: body.trim(),
    });
  };
  return (
    <form
      aria-label="Review pull request"
      onSubmit={submit}
      className="space-y-4 rounded-xl border bg-card p-5"
    >
      <h3 className="text-sm font-medium">Submit a review</h3>
      <p className="text-sm text-muted-foreground">
        Reviewing revision {pinned.number.toString()} ·{" "}
        <code className="font-mono" title={pinned.headCommitId}>
          {shortCommit(pinned.headCommitId)}
        </code>
      </p>
      {stale ? (
        <div role="alert" className="space-y-2 rounded-lg border bg-muted/40 p-3 text-sm text-muted-foreground">
          <p>
            Your draft targets revision {pinned.number.toString()}. Review the
            updated diff before submitting on revision{" "}
            {current.number.toString()}.
          </p>
          <Button
            type="button"
            variant="outline"
            disabled={mutation.isPending || mutationPending}
            onClick={() => {
              setPinned(current);
              retryKey.reset();
              mutation.reset();
            }}
          >
            Review revision {current.number.toString()}
          </Button>
        </div>
      ) : null}
      <fieldset
        disabled={mutation.isPending || mutationPending}
        className="space-y-3"
      >
        <div className="space-y-2">
          <Label htmlFor="review-decision">Review decision</Label>
          <select
            id="review-decision"
            className={selectClass}
            value={decision}
            onChange={(event) => setDecision(Number(event.target.value))}
          >
            <option value={ChangeReviewDecision.COMMENT}>Comment</option>
            <option value={ChangeReviewDecision.APPROVE}>Approve</option>
            <option value={ChangeReviewDecision.REQUEST_CHANGES}>
              Request changes
            </option>
          </select>
        </div>
        <div className="space-y-2">
          <Label htmlFor="review-body">Review comment</Label>
          <Textarea
            id="review-body"
            rows={4}
            required={decision !== ChangeReviewDecision.APPROVE}
            value={body}
            onChange={(event) => setBody(event.target.value)}
          />
        </div>
      </fieldset>
      {mutation.isError ? (
        <div role="alert" className="space-y-2 rounded-lg border bg-muted/40 p-3 text-sm text-muted-foreground">
          <p>{ConnectError.from(mutation.error).rawMessage}</p>
          <Button
            type="button"
            variant="outline"
            onClick={() => void client.invalidateQueries({ queryKey })}
          >
            Refresh revision
          </Button>
        </div>
      ) : null}
      {mutation.isSuccess ? (
        <p role="status" className="text-sm text-muted-foreground">
          Review submitted for revision{" "}
          {mutation.data.revisionNumber.toString()}.
        </p>
      ) : null}
      <Button type="submit" disabled={!canSubmit || mutation.isPending}>
        {mutation.isPending ? "Submitting…" : "Submit review"}
      </Button>
    </form>
  );
}

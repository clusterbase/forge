import { ConnectError } from "@connectrpc/connect";
import {
  useInfiniteQuery,
  useMutation,
  useQueryClient,
} from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { useNavigate } from "react-router";
import type { ChangeApi, ChangeDraft } from "@/api/changes";
import { selectClass } from "@/components/surface";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { branchName, repositoryPath } from "@/lib/repository";
import { useRetryKey } from "@/lib/use-retry-key";
import { useRepository } from "./repository-layout";

export function NewPullRequest({ api }: { api: ChangeApi }) {
  const repository = useRepository();
  const [open, setOpen] = useState(false);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [baseRefName, setBaseRefName] = useState("");
  const [headRefName, setHeadRefName] = useState("");
  const retryKey = useRetryKey();
  const client = useQueryClient();
  const navigate = useNavigate();
  const branches = useInfiniteQuery({
    queryKey: ["branches", repository.owner, repository.name],
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) =>
      api.branches(repository.owner, repository.name, pageParam, signal),
    getNextPageParam: (page) => page.nextPageToken || undefined,
    enabled: open,
    retry: false,
  });
  const choices = branches.data?.pages.flatMap((page) => page.branches) ?? [];
  const base = baseRefName || repository.defaultRefName;
  const canCreate =
    title.trim().length > 0 &&
    headRefName !== base &&
    choices.some((branch) => branch.refName === headRefName) &&
    (!baseRefName ||
      choices.some((branch) => branch.refName === baseRefName)) &&
    !branches.isError;
  const mutation = useMutation({
    mutationFn: (draft: ChangeDraft) =>
      api.create(repository.owner, repository.name, draft),
    retry: false,
    onSuccess: async (change) => {
      client.setQueryData(
        ["pull", repository.owner, repository.name, change.number.toString()],
        change,
      );
      await client.invalidateQueries({
        queryKey: ["pulls", repository.owner, repository.name],
      });
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!canCreate || mutation.isPending) return;
    const draft = { title: title.trim(), body, baseRefName, headRefName };
    mutation.mutate(
      {
        ...draft,
        idempotencyKey: retryKey.get(JSON.stringify(draft)),
      },
      {
        onSuccess: (change) => {
          setOpen(false);
          navigate(
            `${repositoryPath(repository.owner, repository.name)}/pulls/${change.number}`,
          );
        },
      },
    );
  };
  return (
    <div className="contents">
      <Button
        disabled={mutation.isPending}
        aria-expanded={open}
        aria-controls="new-pr-form"
        onClick={() => {
          setOpen(!open);
          mutation.reset();
        }}
      >
        New pull request
      </Button>
      {open ? (
        <section
          id="new-pr-form"
          aria-labelledby="new-pr-heading"
          className="basis-full rounded-xl border bg-card p-5"
        >
          <form onSubmit={submit} className="space-y-4">
            <header className="space-y-2">
              <h3 id="new-pr-heading" className="text-base font-medium">
                New pull request
              </h3>
              <p className="text-sm text-muted-foreground">
                Choose branches already pushed to {repository.owner}/
                {repository.name}. Creation records their current commits.
              </p>
            </header>
            <fieldset disabled={mutation.isPending} className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-2">
                <Label htmlFor="pr-base">Base branch</Label>
                <select
                  id="pr-base"
                  className={selectClass}
                  value={baseRefName}
                  onChange={(event) => setBaseRefName(event.target.value)}
                >
                  <option value="">
                    Default ({branchName(repository.defaultRefName)})
                  </option>
                  {choices
                    .filter(
                      (branch) => branch.refName !== repository.defaultRefName,
                    )
                    .map((branch) => (
                      <option key={branch.refName} value={branch.refName}>
                        {branchName(branch.refName)}
                      </option>
                    ))}
                </select>
              </div>
              <div className="space-y-2">
                <Label htmlFor="pr-head">Head branch</Label>
                <select
                  id="pr-head"
                  className={selectClass}
                  value={headRefName}
                  onChange={(event) => setHeadRefName(event.target.value)}
                >
                  <option value="">Select a head branch</option>
                  {choices.map((branch) => (
                    <option
                      key={branch.refName}
                      value={branch.refName}
                      disabled={branch.refName === base}
                    >
                      {branchName(branch.refName)}
                    </option>
                  ))}
                </select>
              </div>
              <div className="space-y-2 sm:col-span-2">
                <Label htmlFor="pr-title">Title</Label>
                <Input
                  autoFocus
                  id="pr-title"
                  required
                  value={title}
                  onChange={(event) => setTitle(event.target.value)}
                />
              </div>
              <div className="space-y-2 sm:col-span-2">
                <Label htmlFor="pr-body">Description</Label>
                <Textarea
                  id="pr-body"
                  rows={4}
                  value={body}
                  onChange={(event) => setBody(event.target.value)}
                />
              </div>
            </fieldset>
            {branches.isPending ? (
              <p className="text-sm text-muted-foreground">Loading branches…</p>
            ) : null}
            {!branches.isPending &&
            choices.length === 0 &&
            !branches.isError ? (
              <p className="text-sm text-muted-foreground">
                Push a branch with Git before creating a pull request.
              </p>
            ) : null}
            {branches.isError ? (
              <div role="alert" className="space-y-2 text-sm text-muted-foreground">
                <p>{ConnectError.from(branches.error).rawMessage}</p>
                <Button
                  type="button"
                  variant="outline"
                  disabled={mutation.isPending}
                  onClick={() => void branches.refetch()}
                >
                  Retry branches
                </Button>
              </div>
            ) : null}
            {branches.hasNextPage ? (
              <Button
                type="button"
                variant="outline"
                disabled={branches.isFetchingNextPage || mutation.isPending}
                onClick={() => void branches.fetchNextPage()}
              >
                Load more branches
              </Button>
            ) : null}
            {mutation.isError ? (
              <p role="alert" className="text-sm text-muted-foreground">
                {ConnectError.from(mutation.error).rawMessage}
              </p>
            ) : null}
            <div className="flex justify-end gap-2">
              <Button
                type="button"
                variant="outline"
                disabled={mutation.isPending}
                onClick={() => {
                  setOpen(false);
                  mutation.reset();
                }}
              >
                Cancel
              </Button>
              <Button type="submit" disabled={!canCreate || mutation.isPending}>
                {mutation.isPending ? "Creating…" : "Create pull request"}
              </Button>
            </div>
          </form>
        </section>
      ) : null}
    </div>
  );
}

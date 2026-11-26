import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ConnectError } from "@connectrpc/connect";
import { CircleDot, Plus } from "lucide-react";
import { useState, type FormEvent } from "react";
import { ISSUE_LIST_LIMIT, type IssueApi } from "@/api/issues";
import { ListSkeleton, PageState } from "@/components/page-state";
import { pageClass, Panel, TimeAgo } from "@/components/surface";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { type IssueSummary } from "@/gen/cluster/forge/v1/issue_pb";
import { RepositoryPermission } from "@/gen/cluster/forge/v1/repository_pb";
import { useRepository } from "./repository-layout";

export function RepositoryIssues({ api }: { api: IssueApi }) {
  const repository = useRepository();
  const key = ["issues", repository.owner, repository.name];
  const query = useQuery({
    queryKey: key,
    queryFn: ({ signal }) => api.list(repository.owner, repository.name, signal),
  });
  const canWrite = repository.permission === RepositoryPermission.WRITE;

  return (
    <section aria-labelledby="issues-heading" className={pageClass("space-y-5")}>
      <div className="flex items-center justify-between gap-3">
        <h2 id="issues-heading" className="text-xl font-medium tracking-tight">
          Issues
          {query.data ? <span className="ml-2 text-sm font-normal tracking-normal tabular-nums text-muted-foreground">{query.data.length >= ISSUE_LIST_LIMIT ? `${ISSUE_LIST_LIMIT}+` : query.data.length}</span> : null}
        </h2>
        {canWrite ? <NewIssueDialog api={api} owner={repository.owner} name={repository.name} queryKey={key} /> : null}
      </div>
      {query.isPending ? (
        <ListSkeleton rows={4} />
      ) : query.isError ? (
        <PageState title="Issues are unavailable" detail={ConnectError.from(query.error).rawMessage}>
          <Button variant="outline" onClick={() => void query.refetch()}>
            Try again
          </Button>
        </PageState>
      ) : query.data.length === 0 ? (
        <PageState title="No issues yet" detail="Open the first issue to start tracking work in this repository." />
      ) : (
        <Panel className="divide-y">
          {query.data.map((issue) => (
            <IssueRow key={issue.issueId} issue={issue} />
          ))}
        </Panel>
      )}
    </section>
  );
}

function IssueRow({ issue }: { issue: IssueSummary }) {
  return (
    <article className="flex items-start gap-3 px-4 py-3">
      <CircleDot aria-hidden="true" className="mt-0.5 size-4 shrink-0 text-success" />
      <div className="min-w-0 space-y-0.5">
        <h3 className="truncate text-sm font-medium">{issue.title}</h3>
        <p className="text-xs text-muted-foreground">
          #{issue.number.toString()} opened <TimeAgo seconds={issue.createdAtUnixSeconds} /> by {issue.author}
        </p>
      </div>
    </article>
  );
}

function NewIssueDialog({ api, owner, name, queryKey }: { api: IssueApi; owner: string; name: string; queryKey: string[] }) {
  const [open, setOpen] = useState(false);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const queryClient = useQueryClient();
  const mutation = useMutation({
    mutationFn: () => api.create(owner, name, { title: title.trim(), body }),
    onSuccess: async () => {
      setOpen(false);
      setTitle("");
      setBody("");
      await queryClient.invalidateQueries({ queryKey });
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (title.trim()) mutation.mutate();
  };

  return (
    <Dialog open={open} onOpenChange={(next) => { setOpen(next); mutation.reset(); }}>
      <DialogTrigger asChild>
        <Button>
          <Plus data-icon="inline-start" />
          New issue
        </Button>
      </DialogTrigger>
      <DialogContent className="sm:max-w-lg">
        <form onSubmit={submit} className="space-y-5">
          <DialogHeader>
            <DialogTitle>New issue</DialogTitle>
            <DialogDescription>Describe the work for {owner}/{name}.</DialogDescription>
          </DialogHeader>
          <div className="space-y-2">
            <Label htmlFor="issue-title">Title</Label>
            <Input id="issue-title" autoFocus required value={title} onChange={(event) => setTitle(event.target.value)} />
          </div>
          <div className="space-y-2">
            <Label htmlFor="issue-body">Description</Label>
            <Textarea id="issue-body" rows={6} value={body} onChange={(event) => setBody(event.target.value)} />
          </div>
          {mutation.isError ? (
            <p role="alert" className="text-sm text-muted-foreground">{ConnectError.from(mutation.error).rawMessage}</p>
          ) : null}
          <DialogFooter>
            <Button type="submit" disabled={mutation.isPending || !title.trim()}>
              {mutation.isPending ? "Creating…" : "Create issue"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

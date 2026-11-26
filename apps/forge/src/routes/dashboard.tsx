import { ConnectError } from "@connectrpc/connect";
import { useInfiniteQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { GitBranch, Plus } from "lucide-react";
import { useState, type FormEvent } from "react";
import { Link, useNavigate } from "react-router";
import { isUnprovisioned, type ClaimHandle } from "@/api/actors";
import type { CreateRepository, RepositoryPageSource } from "@/api/repositories";
import { ClaimHandleCard } from "@/components/claim-handle";
import { ForgeGlyph } from "@/components/logo";
import { ListSkeleton, PageState } from "@/components/page-state";
import { InlineCode, Page, Panel, SearchInput, SectionTitle } from "@/components/surface";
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
import type { Repository } from "@/gen/cluster/forge/v1/repository_pb";
import { recentRepositories } from "@/lib/recent-repositories";
import { branchName, repositoryPath, shortCommit } from "@/lib/repository";
import { useRetryKey } from "@/lib/use-retry-key";

export function Dashboard({ source, claim, create }: { source: RepositoryPageSource; claim: ClaimHandle; create: CreateRepository }) {
  const [filter, setFilter] = useState("");
  const [recent] = useState(recentRepositories);
  const query = useInfiniteQuery({
    queryKey: ["repositories"],
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) => source(pageParam, signal),
    getNextPageParam: (page) => page.nextPageToken || undefined,
  });

  if (query.isError && isUnprovisioned(query.error)) {
    return <div className="px-6 py-16"><ClaimHandleCard claim={claim} /></div>;
  }

  const repositories = query.data?.pages.flatMap((page) => page.repositories) ?? [];
  const needle = filter.trim().toLowerCase();
  const visible = needle
    ? repositories.filter((repository) => repository.name.toLowerCase().includes(needle))
    : repositories;

  return (
    <Page className="space-y-10 py-12">
      <header className="space-y-1.5">
        <h1 className="text-2xl font-medium tracking-tight">Repositories</h1>
        <p className="text-sm text-muted-foreground">Create and browse your Forge repositories.</p>
      </header>

      {recent.length > 0 ? (
        <section aria-labelledby="recent-heading" className="space-y-3">
          <SectionTitle id="recent-heading">Recently viewed</SectionTitle>
          <div className="grid gap-3 sm:grid-cols-3">
            {recent.map((entry) => (
              <Link
                key={`${entry.owner}/${entry.name}`}
                to={repositoryPath(entry.owner, entry.name)}
                aria-label={`Recently viewed ${entry.owner}/${entry.name}`}
                className="flex items-center gap-3 rounded-xl border bg-card p-2.5 transition-colors hover:bg-accent/60"
              >
                <RepositoryIcon />
                <span className="min-w-0 truncate text-sm">{entry.name}</span>
              </Link>
            ))}
          </div>
        </section>
      ) : null}

      <section aria-labelledby="repository-heading" className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <SectionTitle id="repository-heading" className="flex items-baseline gap-2">
            All repositories
            {query.data && !query.hasNextPage ? (
              <span className="font-normal tabular-nums text-muted-foreground">{repositories.length}</span>
            ) : null}
          </SectionTitle>
          <div className="flex w-full items-center gap-2 sm:w-auto">
            <SearchInput
              label="Find a repository"
              placeholder="Find repository…"
              className="flex-1 sm:w-64 sm:flex-none"
              value={filter}
              onChange={(event) => setFilter(event.target.value)}
            />
            <NewRepositoryDialog create={create} />
          </div>
        </div>

        {query.isPending ? (
          <ListSkeleton />
        ) : query.isError ? (
          <PageState title="Repositories are unavailable" detail="Forge could not load your repositories.">
            <Button variant="outline" onClick={() => void query.refetch()}>
              Try again
            </Button>
          </PageState>
        ) : repositories.length === 0 ? (
          <PageState
            title="No repositories yet"
            detail={
              <>
                Create one here, or run <InlineCode>forge repo create &lt;name&gt;</InlineCode> inside any Git checkout.
              </>
            }
          />
        ) : visible.length === 0 ? (
          <PageState title="No matching repositories" detail={`Nothing matches “${filter.trim()}”.`} />
        ) : (
          <Panel>
            <div className="grid grid-cols-[minmax(0,1fr)_auto] gap-4 border-b px-4 py-2.5 text-xs text-muted-foreground sm:grid-cols-[minmax(0,1fr)_10rem_8rem]">
              <span>Name</span>
              <span className="hidden sm:block">Default branch</span>
              <span className="text-right">Head</span>
            </div>
            <div className="divide-y">
              {visible.map((repository) => (
                <RepositoryRow key={repository.repositoryId} repository={repository} />
              ))}
            </div>
            {query.hasNextPage ? (
              <div className="flex justify-center border-t p-2">
                <Button variant="ghost" size="sm" disabled={query.isFetchingNextPage} onClick={() => void query.fetchNextPage()}>
                  {query.isFetchingNextPage ? "Loading…" : "Load more"}
                </Button>
              </div>
            ) : null}
          </Panel>
        )}
      </section>
    </Page>
  );
}

function RepositoryIcon() {
  return (
    <span aria-hidden="true" className="grid size-9 shrink-0 place-items-center rounded-lg bg-muted text-foreground/80">
      <ForgeGlyph className="size-5" />
    </span>
  );
}

function RepositoryRow({ repository }: { repository: Repository }) {
  return (
    <article className="relative grid grid-cols-[minmax(0,1fr)_auto] items-center gap-4 px-4 py-2 transition-colors hover:bg-accent/40 sm:grid-cols-[minmax(0,1fr)_10rem_8rem]">
      <div className="flex min-w-0 items-center gap-3">
        <RepositoryIcon />
        <Link
          to={repositoryPath(repository.owner, repository.name)}
          className="truncate text-sm after:absolute after:inset-0"
        >
          {repository.name}
        </Link>
      </div>
      <p className="hidden items-center gap-1.5 truncate font-mono text-xs text-muted-foreground sm:flex">
        <GitBranch aria-hidden="true" className="size-3.5 shrink-0" />
        {branchName(repository.defaultRefName)}
      </p>
      <div className="flex items-center justify-end gap-2 text-xs text-muted-foreground">
        {repository.defaultHead ? (
          <>
            <span aria-hidden="true" className="size-1.5 rounded-full bg-success" />
            <code className="font-mono">{shortCommit(repository.defaultHead.commitId)}</code>
          </>
        ) : (
          <span>Empty repository</span>
        )}
      </div>
    </article>
  );
}

function NewRepositoryDialog({ create }: { create: CreateRepository }) {
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const retryKey = useRetryKey();
  const navigate = useNavigate();
  const client = useQueryClient();
  const mutation = useMutation({
    mutationFn: (repositoryName: string) => create(repositoryName, retryKey.get(repositoryName)),
    retry: false,
    onSuccess: (repository) => {
      retryKey.reset();
      setOpen(false);
      setName("");
      void client.invalidateQueries({ queryKey: ["repositories"] });
      navigate(repositoryPath(repository.owner, repository.name));
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (name.trim() && !mutation.isPending) mutation.mutate(name.trim());
  };

  return (
    <Dialog open={open} onOpenChange={(next) => { if (mutation.isPending) return; setOpen(next); mutation.reset(); }}>
      <DialogTrigger asChild>
        <Button>
          <Plus data-icon="inline-start" />
          New
        </Button>
      </DialogTrigger>
      <DialogContent>
        <form onSubmit={submit} className="space-y-5">
          <DialogHeader>
            <DialogTitle>New repository</DialogTitle>
            <DialogDescription>Creates an empty private repository with <InlineCode>main</InlineCode> as its default branch.</DialogDescription>
          </DialogHeader>
          <div className="space-y-2">
            <Label htmlFor="repository-name">Repository name</Label>
            <Input
              id="repository-name"
              autoFocus
              required
              spellCheck={false}
              autoComplete="off"
              placeholder="repository-name"
              value={name}
              onChange={(event) => setName(event.target.value)}
            />
          </div>
          {mutation.isError ? (
            <p role="alert" className="text-sm text-muted-foreground">{ConnectError.from(mutation.error).rawMessage}</p>
          ) : null}
          <DialogFooter>
            <Button type="button" variant="outline" disabled={mutation.isPending} onClick={() => setOpen(false)}>
              Cancel
            </Button>
            <Button type="submit" disabled={mutation.isPending || !name.trim()}>
              {mutation.isPending ? "Creating…" : "Create repository"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

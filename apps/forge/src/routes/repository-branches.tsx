import { useInfiniteQuery } from "@tanstack/react-query";
import { ChevronLeft, ShieldCheck } from "lucide-react";
import { useState } from "react";
import { Link } from "react-router";
import type { BranchApi } from "@/api/repositories";
import { ListSkeleton, PageState } from "@/components/page-state";
import { CopyButton, Page, Panel, SearchInput, SectionTitle } from "@/components/surface";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import type { Branch } from "@/gen/cluster/forge/v1/repository_pb";
import { branchName, repositoryPath, shortCommit } from "@/lib/repository";
import { sourceUrl } from "@/lib/source-path";
import { useRepository } from "./repository-layout";

export function RepositoryBranches({ api }: { api: BranchApi }) {
  const repository = useRepository();
  const root = repositoryPath(repository.owner, repository.name);
  const [filter, setFilter] = useState("");
  const query = useInfiniteQuery({
    queryKey: ["branches", repository.owner, repository.name, "all"],
    initialPageParam: "",
    queryFn: ({ pageParam, signal }) => api.page(repository.owner, repository.name, pageParam, signal),
    getNextPageParam: (page) => page.nextPageToken || undefined,
    retry: false,
  });
  const branches = query.data?.pages.flatMap((page) => page.branches) ?? [];
  const needle = filter.trim().toLowerCase();
  const visible = needle ? branches.filter((branch) => branchName(branch.refName).toLowerCase().includes(needle)) : branches;
  const defaults = visible.filter((branch) => branch.isDefault);
  const others = visible.filter((branch) => !branch.isDefault);

  return (
    <Page className="space-y-6">
      <header className="space-y-2">
        <Link to={root} className="inline-flex items-center gap-1 text-sm text-muted-foreground hover:text-foreground">
          <ChevronLeft aria-hidden="true" className="size-4" />
          Code
        </Link>
        <h1 className="text-xl font-medium tracking-tight">Branches</h1>
      </header>
      <SearchInput label="Search branches" placeholder="Search branches…" value={filter} onChange={(event) => setFilter(event.target.value)} />
      {query.isPending ? (
        <ListSkeleton rows={3} />
      ) : query.isError && branches.length === 0 ? (
        <PageState title="Branches are unavailable">
          <Button variant="outline" onClick={() => void query.refetch()}>Try again</Button>
        </PageState>
      ) : branches.length === 0 ? (
        <PageState title="No branches yet" detail="Push a branch to publish it here." />
      ) : visible.length === 0 ? (
        <PageState title="No matching branches" detail={`Nothing matches “${filter.trim()}”.`} />
      ) : (
        <>
          {defaults.length > 0 ? <BranchTable title="Default branch" branches={defaults} root={root} /> : null}
          {others.length > 0 ? <BranchTable title="Other branches" count={query.hasNextPage ? undefined : others.length} branches={others} root={root} /> : null}
          {query.hasNextPage ? (
            <div className="flex justify-center">
              <Button variant="outline" disabled={query.isFetchingNextPage} onClick={() => void query.fetchNextPage()}>
                {query.isFetchingNextPage ? "Loading…" : "Load more branches"}
              </Button>
            </div>
          ) : null}
        </>
      )}
    </Page>
  );
}

const COLUMNS = "grid grid-cols-[minmax(0,1fr)_6rem] items-center gap-4 px-4 sm:grid-cols-[minmax(0,1fr)_12rem_6rem]";

function BranchTable({ title, count, branches, root }: { title: string; count?: number; branches: Branch[]; root: string }) {
  return (
    <section className="space-y-3">
      <div className="flex items-center justify-between">
        <SectionTitle>{title}</SectionTitle>
        {count !== undefined ? <Badge variant="secondary" className="tabular-nums">{count}</Badge> : null}
      </div>
      <Panel>
        <div className={`${COLUMNS} border-b py-2.5 text-xs text-muted-foreground`}>
          <span>Branch</span>
          <span className="hidden sm:block">Protection</span>
          <span className="text-right">Head</span>
        </div>
        <ul className="divide-y">
          {branches.map((branch) => {
            const name = branchName(branch.refName);
            return (
              <li key={branch.refName} className={`${COLUMNS} py-2 text-sm transition-colors hover:bg-accent/40`}>
                <span className="flex min-w-0 items-center gap-1.5">
                  <Link to={sourceUrl(root, branch.refName, new Uint8Array())} className="truncate font-mono text-[13px] hover:underline">
                    {name}
                  </Link>
                  <CopyButton value={name} label={`Copy branch name ${name}`} />
                  {branch.isDefault ? <Badge variant="outline" className="font-normal text-muted-foreground">default</Badge> : null}
                </span>
                <span className="hidden items-center gap-1.5 text-xs text-muted-foreground sm:flex">
                  {branch.requiredApprovals !== undefined ? (
                    <>
                      <ShieldCheck aria-hidden="true" className="size-3.5 text-success" />
                      {branch.requiredApprovals} {branch.requiredApprovals === 1 ? "approval" : "approvals"} required
                    </>
                  ) : (
                    "—"
                  )}
                </span>
                <code className="text-right font-mono text-xs text-muted-foreground" title={branch.headCommitId}>{shortCommit(branch.headCommitId)}</code>
              </li>
            );
          })}
        </ul>
      </Panel>
    </section>
  );
}

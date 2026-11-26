import { useQuery } from "@tanstack/react-query";
import { Code, ConnectError } from "@connectrpc/connect";
import { CircleDot, Code2, GitPullRequest, Settings2 } from "lucide-react";
import { useEffect } from "react";
import { Outlet, useOutletContext, useParams } from "react-router";
import { isUnprovisioned, type ClaimHandle } from "@/api/actors";
import type { RepositoryEventSource } from "@/api/repository-events";
import type { RepositoryLoader } from "@/api/repositories";
import { ClaimHandleCard } from "@/components/claim-handle";
import { ListSkeleton, PageState } from "@/components/page-state";
import { RepositoryEvents } from "@/components/repository-events";
import { Page, PillTab } from "@/components/surface";
import type { Repository } from "@/gen/cluster/forge/v1/repository_pb";
import { rememberRepository } from "@/lib/recent-repositories";
import { repositoryPath } from "@/lib/repository";

export function useRepositoryParams() {
  const { owner = "", repository = "" } = useParams();
  return { owner, repository };
}

export function useRepository() {
  return useOutletContext<Repository>();
}

export function RepositoryLayout({
  load,
  events,
  refreshEvents,
  claim,
}: {
  load: RepositoryLoader;
  events: RepositoryEventSource;
  refreshEvents: () => Promise<void>;
  claim: ClaimHandle;
}) {
  const { owner, repository: name } = useRepositoryParams();
  const query = useQuery({
    queryKey: ["repository", owner, name],
    queryFn: ({ signal }) => load(owner, name, signal),
    enabled: owner.length > 0,
    retry: false,
  });
  const loaded = query.data;
  useEffect(() => {
    if (loaded) rememberRepository(loaded.owner, loaded.name);
  }, [loaded]);

  if (!owner) return <Page><PageState title="Repository not found" /></Page>;
  if (query.isPending) return <Page><ListSkeleton rows={4} /></Page>;
  if (query.isError) {
    if (isUnprovisioned(query.error)) return <div className="px-6 py-16"><ClaimHandleCard claim={claim} /></div>;
    const code = ConnectError.from(query.error).code;
    return <Page><PageState title={code === Code.NotFound ? "Repository not found" : "Repository is unavailable"} /></Page>;
  }
  const repository = query.data;
  const root = repositoryPath(repository.owner, repository.name);

  return (
    <>
      <RepositoryEvents
        source={events}
        owner={repository.owner}
        name={repository.name}
        refreshAuthentication={refreshEvents}
      />
      <div className="sticky top-12 z-10 flex h-11 shrink-0 items-center overflow-x-auto border-b bg-background/85 px-3 backdrop-blur">
        <nav aria-label="Repository sections" className="flex items-center gap-1">
          <PillTab to={root} end icon={<Code2 />}>Code</PillTab>
          <PillTab to={`${root}/pulls`} icon={<GitPullRequest />}>Pull requests</PillTab>
          <PillTab to={`${root}/issues`} icon={<CircleDot />}>Issues</PillTab>
          <PillTab to={`${root}/settings`} icon={<Settings2 />}>Settings</PillTab>
        </nav>
      </div>
      <Outlet context={repository} />
    </>
  );
}

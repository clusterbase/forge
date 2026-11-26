import { useQueryClient } from "@tanstack/react-query";
import { useEffect } from "react";
import {
  followRepositoryEvents,
  invalidateRepositoryQueries,
  type RepositoryEventSource,
} from "@/api/repository-events";

export function RepositoryEvents({
  source,
  owner,
  name,
  refreshAuthentication,
}: {
  source: RepositoryEventSource;
  owner: string;
  name: string;
  refreshAuthentication: () => Promise<void>;
}) {
  const queryClient = useQueryClient();

  useEffect(() => {
    const controller = new AbortController();
    const invalidate = () => void invalidateRepositoryQueries(queryClient, owner, name);
    void followRepositoryEvents({
      source,
      owner,
      name,
      signal: controller.signal,
      onCheckpoint: invalidate,
      onEvent: invalidate,
      refreshAuthentication,
    }).catch(invalidate);
    return () => controller.abort();
  }, [name, owner, queryClient, refreshAuthentication, source]);

  return null;
}

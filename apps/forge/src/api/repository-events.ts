import { Code, ConnectError, createClient } from "@connectrpc/connect";
import type { QueryClient } from "@tanstack/react-query";
import {
  RepositoryService,
  type RepositoryAuditEvent,
  type WatchRepositoryEventsResponse,
} from "../gen/cluster/forge/v1/repository_pb";
import type { AuthenticatedTransport } from "./transport";

export type RepositoryEventSource = (
  owner: string,
  name: string,
  cursor: string,
  signal: AbortSignal,
) => AsyncIterable<WatchRepositoryEventsResponse>;

export function createRepositoryEventSource(transport: AuthenticatedTransport): RepositoryEventSource {
  const client = createClient(RepositoryService, transport);
  return (owner, name, cursor, signal) =>
    client.watchRepositoryEvents({ owner, name, cursor }, { signal, timeoutMs: 0 });
}

interface FollowRepositoryEventsOptions {
  owner: string;
  name: string;
  source: RepositoryEventSource;
  signal: AbortSignal;
  onCheckpoint: () => void;
  onEvent: (event: RepositoryAuditEvent) => void;
  refreshAuthentication: () => Promise<void>;
  waitToReconnect?: (delayMs: number, signal: AbortSignal) => Promise<void>;
  now?: () => number;
  random?: () => number;
}

export async function followRepositoryEvents({
  owner,
  name,
  source,
  signal,
  onCheckpoint,
  onEvent,
  refreshAuthentication,
  waitToReconnect = waitForReconnect,
  now = Date.now,
  random = Math.random,
}: FollowRepositoryEventsOptions) {
  let cursor = "";
  let consecutiveFailures = 0;
  let authenticationRefreshAttempted = false;
  while (!signal.aborted) {
    const connectedAt = now();
    let eventDelivered = false;
    try {
      let checkpointPending = true;
      for await (const item of source(owner, name, cursor, signal)) {
        if (signal.aborted) return;
        if (!item.cursor) throw new InvalidEventStreamError("Forge returned an empty event cursor");
        if (checkpointPending) {
          if (item.event || (cursor && item.cursor !== cursor)) {
            throw new InvalidEventStreamError("Forge returned an invalid event checkpoint");
          }
          cursor = item.cursor;
          checkpointPending = false;
          authenticationRefreshAttempted = false;
          onCheckpoint();
          continue;
        }
        if (!item.event || item.cursor === cursor) {
          throw new InvalidEventStreamError("Forge returned an invalid repository event");
        }
        if (item.event.outcome !== "accepted" && item.event.outcome !== "rejected") {
          throw new InvalidEventStreamError("Forge returned an invalid audit outcome");
        }
        cursor = item.cursor;
        eventDelivered = true;
        if (item.event.outcome === "accepted") onEvent(item.event);
      }
    } catch (error) {
      if (signal.aborted) return;
      if (ConnectError.from(error).code === Code.Unauthenticated) {
        if (authenticationRefreshAttempted) throw error;
        authenticationRefreshAttempted = true;
        await refreshAuthentication();
      } else if (error instanceof InvalidEventStreamError || !isReconnectable(error)) {
        throw error;
      }
    }
    if (signal.aborted) return;
    if (eventDelivered || now() - connectedAt >= HEALTHY_STREAM_MILLISECONDS) {
      consecutiveFailures = 0;
    }
    const delay = reconnectDelay(consecutiveFailures, random);
    consecutiveFailures = Math.min(consecutiveFailures + 1, 31);
    await waitToReconnect(delay, signal);
  }
}

export async function invalidateRepositoryQueries(client: QueryClient, owner: string, name: string) {
  const predicate = ({ queryKey }: { queryKey: readonly unknown[] }) =>
    queryKey[0] === "repositories" || (queryKey[1] === owner && queryKey[2] === name);
  await client.cancelQueries({ predicate });
  await client.invalidateQueries({ predicate });
}

class InvalidEventStreamError extends Error {}

const HEALTHY_STREAM_MILLISECONDS = 30_000;
const BASE_RECONNECT_MILLISECONDS = 1_000;
const MAX_RECONNECT_MILLISECONDS = 30_000;

function isReconnectable(error: unknown) {
  return [
    Code.Canceled,
    Code.Unknown,
    Code.DeadlineExceeded,
    Code.ResourceExhausted,
    Code.Internal,
    Code.Unavailable,
  ].includes(ConnectError.from(error).code);
}

function reconnectDelay(consecutiveFailures: number, random: () => number) {
  const ceiling = Math.min(
    MAX_RECONNECT_MILLISECONDS,
    BASE_RECONNECT_MILLISECONDS * 2 ** consecutiveFailures,
  );
  return Math.round(ceiling * (0.5 + random() * 0.5));
}

function waitForReconnect(delayMs: number, signal: AbortSignal) {
  if (signal.aborted) return Promise.resolve();
  return new Promise<void>((resolve) => {
    const timer = window.setTimeout(finish, delayMs);
    signal.addEventListener("abort", finish, { once: true });
    function finish() {
      window.clearTimeout(timer);
      signal.removeEventListener("abort", finish);
      resolve();
    }
  });
}

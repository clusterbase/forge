import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { beforeEach, expect, test, vi } from "vitest";
import {
  RepositoryAuditEventSchema,
  WatchRepositoryEventsResponseSchema,
} from "../gen/cluster/forge/v1/repository_pb";
import {
  createRepositoryEventSource,
  followRepositoryEvents,
  invalidateRepositoryQueries,
} from "./repository-events";

const clients = vi.hoisted(() => ({ create: vi.fn(), watch: vi.fn() }));

vi.mock("@connectrpc/connect", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@connectrpc/connect")>()),
  createClient: clients.create,
}));

beforeEach(() => {
  clients.create.mockReset();
  clients.create.mockReturnValue({ watchRepositoryEvents: clients.watch });
  clients.watch.mockReset();
});

test("opens a deadline-free cancellable gRPC-Web event stream", async () => {
  const controller = new AbortController();
  clients.watch.mockReturnValue(stream([checkpoint("cursor-a")]));

  const source = createRepositoryEventSource({} as never);
  const received = [];
  for await (const item of source("alice", "project", "resume-cursor", controller.signal)) {
    received.push(item.cursor);
  }

  expect(received).toEqual(["cursor-a"]);
  expect(clients.watch).toHaveBeenCalledWith(
    { owner: "alice", name: "project", cursor: "resume-cursor" },
    { signal: controller.signal, timeoutMs: 0 },
  );
});

test("resumes from the last delivered cursor after a disconnect", async () => {
  const controller = new AbortController();
  const source = vi
    .fn()
    .mockReturnValueOnce(disconnectedStream("cursor-a"))
    .mockReturnValueOnce(stream([checkpoint("cursor-a"), event("cursor-b")]));
  const events = vi.fn(() => controller.abort());
  const checkpoints = vi.fn();

  await followRepositoryEvents({
    owner: "alice",
    name: "project",
    source,
    signal: controller.signal,
    onCheckpoint: checkpoints,
    onEvent: events,
    refreshAuthentication: vi.fn(),
    waitToReconnect: async () => undefined,
  });

  expect(source).toHaveBeenNthCalledWith(1, "alice", "project", "", controller.signal);
  expect(source).toHaveBeenNthCalledWith(2, "alice", "project", "cursor-a", controller.signal);
  expect(checkpoints).toHaveBeenCalledTimes(2);
  expect(events).toHaveBeenCalledOnce();
});

test("reconnects from a checkpoint when a stream ends cleanly", async () => {
  const controller = new AbortController();
  const source = vi
    .fn()
    .mockReturnValueOnce(stream([checkpoint("cursor-a")]))
    .mockReturnValueOnce(stream([checkpoint("cursor-a"), event("cursor-b")]));

  await followRepositoryEvents({
    owner: "alice",
    name: "project",
    source,
    signal: controller.signal,
    onCheckpoint: vi.fn(),
    onEvent: () => controller.abort(),
    refreshAuthentication: vi.fn(),
    waitToReconnect: async () => undefined,
  });

  expect(source).toHaveBeenNthCalledWith(2, "alice", "project", "cursor-a", controller.signal);
});

test("does not retry a permanent authorization failure", async () => {
  const source = vi.fn(() => deniedStream());

  await expect(
    followRepositoryEvents({
      owner: "alice",
      name: "project",
      source,
      signal: new AbortController().signal,
      onCheckpoint: vi.fn(),
      onEvent: vi.fn(),
      refreshAuthentication: vi.fn(),
      waitToReconnect: async () => undefined,
    }),
  ).rejects.toMatchObject({ code: Code.PermissionDenied });
  expect(source).toHaveBeenCalledOnce();
});

test("invalidates at the initial checkpoint to close the snapshot race", async () => {
  const controller = new AbortController();
  const checkpoints = vi.fn();

  await followRepositoryEvents({
    owner: "alice",
    name: "project",
    source: () => stream([checkpoint("cursor-a")]),
    signal: controller.signal,
    onCheckpoint: checkpoints,
    onEvent: vi.fn(),
    refreshAuthentication: vi.fn(),
    waitToReconnect: async () => controller.abort(),
  });

  expect(checkpoints).toHaveBeenCalledOnce();
});

test("refreshes once and resumes after an unauthenticated response", async () => {
  const controller = new AbortController();
  const source = vi
    .fn()
    .mockReturnValueOnce(failedStream(Code.Unauthenticated))
    .mockReturnValueOnce(stream([checkpoint("cursor-a"), event("cursor-b")]));
  const refreshAuthentication = vi.fn().mockResolvedValue(undefined);

  await followRepositoryEvents({
    owner: "alice",
    name: "project",
    source,
    signal: controller.signal,
    onCheckpoint: vi.fn(),
    onEvent: () => controller.abort(),
    refreshAuthentication,
    waitToReconnect: async () => undefined,
  });

  expect(refreshAuthentication).toHaveBeenCalledOnce();
  expect(source).toHaveBeenNthCalledWith(2, "alice", "project", "", controller.signal);
});

test("stops after authentication remains rejected following refresh", async () => {
  const refreshAuthentication = vi.fn().mockResolvedValue(undefined);
  const source = vi.fn(() => failedStream(Code.Unauthenticated));

  await expect(
    followRepositoryEvents({
      owner: "alice",
      name: "project",
      source,
      signal: new AbortController().signal,
      onCheckpoint: vi.fn(),
      onEvent: vi.fn(),
      refreshAuthentication,
      waitToReconnect: async () => undefined,
    }),
  ).rejects.toMatchObject({ code: Code.Unauthenticated });
  expect(refreshAuthentication).toHaveBeenCalledOnce();
  expect(source).toHaveBeenCalledTimes(2);
});

test("backs off reconnects with bounded jitter and exponential growth", async () => {
  const controller = new AbortController();
  const delays: number[] = [];
  const random = vi.fn().mockReturnValueOnce(0).mockReturnValueOnce(1).mockReturnValue(0);

  await followRepositoryEvents({
    owner: "alice",
    name: "project",
    source: () => failedStream(Code.Unavailable),
    signal: controller.signal,
    onCheckpoint: vi.fn(),
    onEvent: vi.fn(),
    refreshAuthentication: vi.fn(),
    random,
    waitToReconnect: async (delay) => {
      delays.push(delay);
      if (delays.length === 3) controller.abort();
    },
  });

  expect(delays).toEqual([500, 2_000, 2_000]);
});

test("resets reconnect backoff after a delivered event", async () => {
  const controller = new AbortController();
  const delays: number[] = [];
  const source = vi
    .fn()
    .mockReturnValueOnce(failedStream(Code.Unavailable))
    .mockReturnValueOnce(disconnectedEventStream());

  await followRepositoryEvents({
    owner: "alice",
    name: "project",
    source,
    signal: controller.signal,
    onCheckpoint: vi.fn(),
    onEvent: vi.fn(),
    refreshAuthentication: vi.fn(),
    random: () => 0,
    waitToReconnect: async (delay) => {
      delays.push(delay);
      if (delays.length === 2) controller.abort();
    },
  });

  expect(delays).toEqual([500, 500]);
});

test("advances past rejected events without invalidating views", async () => {
  const controller = new AbortController();
  const events = vi.fn();

  await followRepositoryEvents({
    owner: "alice",
    name: "project",
    source: () => stream([checkpoint("cursor-a"), event("cursor-b", "rejected")]),
    signal: controller.signal,
    onCheckpoint: vi.fn(),
    onEvent: events,
    refreshAuthentication: vi.fn(),
    waitToReconnect: async () => controller.abort(),
  });

  expect(events).not.toHaveBeenCalled();
});

test("rejects an unknown audit outcome before accepting its cursor", async () => {
  await expect(
    followRepositoryEvents({
      owner: "alice",
      name: "project",
      source: () => stream([checkpoint("cursor-a"), event("cursor-b", "unknown")]),
      signal: new AbortController().signal,
      onCheckpoint: vi.fn(),
      onEvent: vi.fn(),
      refreshAuthentication: vi.fn(),
      waitToReconnect: async () => undefined,
    }),
  ).rejects.toThrow("Forge returned an invalid audit outcome");
});

test("invalidates every authoritative view for the repository", async () => {
  const client = new QueryClient();
  for (const key of [
    ["repositories"],
    ["repository", "alice", "project"],
    ["issues", "alice", "project"],
    ["source", "alice", "project", "refs/heads/main", ""],
    ["issues", "alice", "other"],
  ]) {
    client.setQueryData(key, "cached");
  }

  await invalidateRepositoryQueries(client, "alice", "project");

  expect(client.getQueryState(["repositories"])?.isInvalidated).toBe(true);
  expect(client.getQueryState(["repository", "alice", "project"])?.isInvalidated).toBe(true);
  expect(client.getQueryState(["issues", "alice", "project"])?.isInvalidated).toBe(true);
  expect(client.getQueryState(["source", "alice", "project", "refs/heads/main", ""])?.isInvalidated).toBe(true);
  expect(client.getQueryState(["issues", "alice", "other"])?.isInvalidated).toBe(false);
});

test("cancels a pre-checkpoint query before refetching it", async () => {
  const client = new QueryClient();
  let resolveStale: (value: string) => void = () => undefined;
  const load = vi
    .fn<() => Promise<string>>()
    .mockImplementationOnce(
      () => new Promise((resolve) => {
        resolveStale = resolve;
      }),
    )
    .mockResolvedValue("current");
  const observer = new QueryObserver(client, {
    queryKey: ["issues", "alice", "project"],
    queryFn: load,
  });
  const unsubscribe = observer.subscribe(() => undefined);
  await vi.waitFor(() => expect(load).toHaveBeenCalledOnce());

  await invalidateRepositoryQueries(client, "alice", "project");
  resolveStale("stale");
  await Promise.resolve();

  expect(load).toHaveBeenCalledTimes(2);
  expect(client.getQueryData(["issues", "alice", "project"])).toBe("current");
  unsubscribe();
});

async function* stream(items: ReturnType<typeof checkpoint>[]) {
  yield* items;
}

async function* disconnectedStream(cursor: string) {
  yield checkpoint(cursor);
  throw new ConnectError("disconnected", Code.Unavailable);
}

async function* deniedStream() {
  throw new ConnectError("denied", Code.PermissionDenied);
}

async function* failedStream(code: Code) {
  throw new ConnectError("stream failed", code);
}

async function* disconnectedEventStream() {
  yield checkpoint("cursor-a");
  yield event("cursor-b");
  throw new ConnectError("disconnected", Code.Unavailable);
}

function checkpoint(cursor: string) {
  return create(WatchRepositoryEventsResponseSchema, { cursor });
}

function event(cursor: string, outcome = "accepted") {
  return create(WatchRepositoryEventsResponseSchema, {
    cursor,
    event: create(RepositoryAuditEventSchema, {
      sequence: 1n,
      repositoryId: "repository-id",
      actorId: "actor-id",
      actor: "alice",
      operation: "issue.create",
      outcome,
      target: "#1",
      createdAtUnixSeconds: 1n,
    }),
  });
}

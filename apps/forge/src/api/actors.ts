import { createClient } from "@connectrpc/connect";
import { ActorService, type Actor } from "../gen/cluster/forge/v1/actor_pb";
import type { AuthenticatedTransport } from "./transport";

export { isUnprovisioned } from "./transport";

export type ClaimHandle = (handle: string) => Promise<Actor>;

export function createClaimHandle(transport: AuthenticatedTransport): ClaimHandle {
  const client = createClient(ActorService, transport);
  return async (handle) => {
    const actor = (await client.setHandle({ handle })).actor;
    if (!actor) throw new Error("Forge returned no actor");
    return actor;
  };
}


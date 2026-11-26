import { Code, ConnectError, type Interceptor } from "@connectrpc/connect";
import { createGrpcWebTransport } from "@connectrpc/connect-web";
import type { BrowserAuth } from "../auth/browser-auth";

/** True when the signed-in Cluster identity has not claimed a Forge handle yet. */
export function isUnprovisioned(error: unknown) {
  const connectError = ConnectError.from(error);
  return connectError.code === Code.Unauthenticated && connectError.rawMessage.includes("not provisioned");
}

export type AuthenticatedTransport = ReturnType<typeof createAuthenticatedTransport>;

export function createAuthenticatedTransport(auth: BrowserAuth) {
  const authorize: Interceptor = (next) => async (request) => {
    request.header.set("authorization", `Bearer ${await auth.accessToken()}`);
    try {
      return await next(request);
    } catch (error) {
      if (request.stream || ConnectError.from(error).code !== Code.Unauthenticated) throw error;
      // The token is valid but the identity has no Forge actor yet; a refresh cannot change that.
      if (isUnprovisioned(error)) throw error;
      await auth.refresh();
      request.header.set("authorization", `Bearer ${await auth.accessToken()}`);
      return next(request);
    }
  };
  return createGrpcWebTransport({
    baseUrl: window.location.origin,
    interceptors: [authorize],
    defaultTimeoutMs: 15_000,
  });
}

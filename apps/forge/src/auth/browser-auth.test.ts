import { beforeEach, expect, test, vi } from "vitest";
import { BrowserAuth } from "./browser-auth";

const config = { oauthIssuer: "https://accounts.example.test", oauthClientId: "cluster-forge-web", oauthAudience: "agent-api", clusterLogoutUrl: "https://accounts.example.test/logout" };
const metadata = {
  issuer: "https://accounts.example.test",
  authorization_endpoint: "https://accounts.example.test/oauth2/auth",
  token_endpoint: "https://accounts.example.test/oauth2/token",
  revocation_endpoint: "https://accounts.example.test/oauth2/revoke",
};

const digest = crypto.subtle.digest.bind(crypto.subtle);

beforeEach(() => {
  sessionStorage.clear();
  localStorage.clear();
  vi.spyOn(crypto.subtle, "digest").mockImplementation(async (...arguments_) =>
    new Uint8Array(await digest(...arguments_)) as unknown as ArrayBuffer,
  );
});

function tokenResponse(name: string, expiresIn = 3600) {
  return new Response(
    JSON.stringify({
      access_token: `${name}-access-token`,
      refresh_token: `${name}-refresh-token`,
      token_type: "Bearer",
      expires_in: expiresIn,
    }),
    { status: 200, headers: { "content-type": "application/json", "cache-control": "no-store" } },
  );
}

function rejectedGrant() {
  return new Response(JSON.stringify({ error: "invalid_grant" }), {
    status: 400,
    headers: { "content-type": "application/json" },
  });
}

/** A BrowserAuth whose discovery is already done, as after any earlier request. */
function discoveredAuth(fetcher: typeof fetch, navigate = vi.fn()) {
  const auth = new BrowserAuth(config, navigate, fetcher);
  Object.assign(auth, { metadata });
  return auth;
}

function saveSession(name: string, expiresAt: number) {
  localStorage.setItem(
    "forge.session",
    JSON.stringify({ accessToken: `${name}-access-token`, refreshToken: `${name}-refresh-token`, expiresAt }),
  );
}

function stageCallback() {
  sessionStorage.setItem("forge.oauth.state", "expected-state");
  sessionStorage.setItem("forge.oauth.code-verifier", "verifier-verifier-verifier-verifier-verifier-verifier");
  sessionStorage.setItem("forge.oauth.return-to", "/acme/widgets");
  return new URL("/auth/callback?code=grant-code&state=expected-state", window.location.origin);
}

test("login stores only short-lived PKCE transaction state", async () => {
  const navigate = vi.fn();
  const auth = new BrowserAuth(
    config,
    navigate,
    async () => new Response(JSON.stringify(metadata), { headers: { "content-type": "application/json" } }),
  );

  await auth.login("/repositories?from=test");

  const keys = Object.keys(sessionStorage).sort();
  expect(keys).toEqual([
    "forge.oauth.code-verifier",
    "forge.oauth.return-to",
    "forge.oauth.state",
  ]);
  expect([...keys, ...Object.values(sessionStorage)].join(" ")).not.toMatch(/access|refresh|bearer/i);
  expect(localStorage).toHaveLength(0);
  const destination = new URL(navigate.mock.calls[0][0]);
  expect(destination.searchParams.get("audience")).toBe("agent-api");
  expect(destination.searchParams.get("code_challenge_method")).toBe("S256");
  expect(destination.searchParams.get("redirect_uri")).toBe(
    `${window.location.origin}/auth/callback`,
  );
});

test("login rejects a return route outside Forge", async () => {
  const auth = new BrowserAuth(config, vi.fn(), vi.fn());
  await expect(auth.login("https://evil.example/")).rejects.toThrow("return route");
  expect(sessionStorage).toHaveLength(0);
});

test("a completed callback survives a reload without another sign-in", async () => {
  const fetcher = vi.fn<typeof fetch>().mockResolvedValueOnce(tokenResponse("first"));
  const auth = discoveredAuth(fetcher);

  await expect(auth.completeCallback(stageCallback())).resolves.toBe("/acme/widgets");
  expect(Object.keys(localStorage)).toEqual(["forge.session"]);
  expect(sessionStorage).toHaveLength(0);

  // A reload creates a fresh instance that only shares the origin's storage.
  const reloaded = discoveredAuth(fetcher);
  expect(reloaded.getSnapshot()).toEqual({ status: "signed-out" });
  const restoring = reloaded.restore();
  expect(reloaded.getSnapshot()).toEqual({ status: "signed-in" });
  await restoring;
  await expect(reloaded.accessToken()).resolves.toBe("first-access-token");
  expect(fetcher).toHaveBeenCalledTimes(1);
});

test("startup shows a loading state and refreshes a nearly expired saved session", async () => {
  saveSession("stale", Date.now() + 10_000);
  const fetcher = vi.fn<typeof fetch>().mockResolvedValueOnce(tokenResponse("rotated"));
  const auth = discoveredAuth(fetcher);

  const restoring = auth.restore();
  expect(auth.getSnapshot()).toEqual({ status: "loading" });
  await restoring;

  expect(auth.getSnapshot()).toEqual({ status: "signed-in" });
  await expect(auth.accessToken()).resolves.toBe("rotated-access-token");
  const body = String(fetcher.mock.calls[0][1]?.body);
  expect(body).toContain("grant_type=refresh_token");
  expect(body).toContain("refresh_token=stale-refresh-token");
  expect(JSON.parse(localStorage.getItem("forge.session") ?? "")).toMatchObject({
    accessToken: "rotated-access-token",
    refreshToken: "rotated-refresh-token",
  });
});

test.each([
  ["missing", () => undefined],
  ["malformed JSON", () => localStorage.setItem("forge.session", "{not json")],
  ["wrong shape", () => localStorage.setItem("forge.session", JSON.stringify({ accessToken: 42 }))],
  ["expired without a refresh token", () =>
    localStorage.setItem("forge.session", JSON.stringify({ accessToken: "old", expiresAt: 1 }))],
])("%s saved state restores to a stable signed-out state", async (_, arrange) => {
  arrange();
  const fetcher = vi.fn<typeof fetch>();
  const navigate = vi.fn();
  const auth = discoveredAuth(fetcher, navigate);

  await auth.restore();

  expect(auth.getSnapshot()).toEqual({ status: "signed-out" });
  expect(localStorage).toHaveLength(0);
  expect(fetcher).not.toHaveBeenCalled();
  expect(navigate).not.toHaveBeenCalled();
});

test("a revoked saved session is cleared without a redirect or refresh loop", async () => {
  saveSession("revoked", Date.now() - 1);
  const fetcher = vi.fn<typeof fetch>().mockResolvedValue(rejectedGrant());
  const navigate = vi.fn();
  const auth = discoveredAuth(fetcher, navigate);

  await auth.restore();

  expect(auth.getSnapshot()).toEqual({ status: "signed-out" });
  expect(localStorage).toHaveLength(0);
  expect(fetcher).toHaveBeenCalledTimes(1);
  expect(navigate).not.toHaveBeenCalled();
  await expect(auth.accessToken()).rejects.toThrow("not signed in");
  expect(fetcher).toHaveBeenCalledTimes(1);
});

test("a refresh that fails before reaching the authorization server keeps the saved session", async () => {
  saveSession("offline", Date.now() - 1);
  const fetcher = vi.fn<typeof fetch>().mockRejectedValue(new TypeError("fetch failed"));
  const auth = discoveredAuth(fetcher);

  const restoring = auth.restore();
  expect(auth.getSnapshot()).toEqual({ status: "loading" });
  await restoring;

  expect(auth.getSnapshot()).toEqual({ status: "error", message: expect.stringContaining("Reload") });
  expect(JSON.parse(localStorage.getItem("forge.session") ?? "")).toMatchObject({
    refreshToken: "offline-refresh-token",
  });
  await expect(auth.accessToken()).rejects.toThrow("session refresh failed");
  expect(fetcher).toHaveBeenCalledTimes(2);
});

test("a session removed by another tab signs this tab out without a network call", async () => {
  saveSession("shared", Date.now() + 3600_000);
  const fetcher = vi.fn<typeof fetch>();
  const auth = discoveredAuth(fetcher);
  await auth.restore();
  expect(auth.getSnapshot()).toEqual({ status: "signed-in" });

  localStorage.removeItem("forge.session");
  window.dispatchEvent(new StorageEvent("storage", { key: "forge.session", newValue: null, storageArea: localStorage }));

  expect(auth.getSnapshot()).toEqual({ status: "signed-out" });
  await expect(auth.accessToken()).rejects.toThrow("not signed in");
  expect(fetcher).not.toHaveBeenCalled();
});

test("logout clears the saved session even when revocation fails", async () => {
  saveSession("current", Date.now() + 3600_000);
  const fetcher = vi.fn<typeof fetch>().mockRejectedValue(new Error("network down"));
  const navigate = vi.fn();
  const auth = discoveredAuth(fetcher, navigate);
  await auth.restore();

  await auth.logout();

  expect(auth.getSnapshot()).toEqual({ status: "signed-out" });
  expect(localStorage).toHaveLength(0);
  expect(navigate).toHaveBeenCalledWith(
    `https://accounts.example.test/logout?return_to=${encodeURIComponent(window.location.origin)}`,
  );
});

test("logout cannot be undone by an in-flight token refresh", async () => {
  let finishRefresh: (response: Response) => void = () => undefined;
  const refreshResponse = new Promise<Response>((resolve) => {
    finishRefresh = resolve;
  });
  const fetcher = vi
    .fn<typeof fetch>()
    .mockImplementationOnce(() => refreshResponse)
    .mockResolvedValueOnce(new Response(null, { status: 200 }));
  const navigate = vi.fn();
  saveSession("expiring", Date.now() + 3600_000);
  const auth = discoveredAuth(fetcher, navigate);
  await auth.restore();

  const refresh = auth.refresh();
  await vi.waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
  const logout = auth.logout();
  await vi.waitFor(() => expect(fetcher).toHaveBeenCalledTimes(2));
  finishRefresh(tokenResponse("resurrected"));

  await expect(refresh).rejects.toThrow("session refresh failed");
  await logout;
  expect(auth.getSnapshot()).toEqual({ status: "signed-out" });
  expect(localStorage).toHaveLength(0);
  await expect(auth.accessToken()).rejects.toThrow("not signed in");
  expect(navigate).toHaveBeenCalledWith(
    `https://accounts.example.test/logout?return_to=${encodeURIComponent(window.location.origin)}`,
  );
});

test("a stale refresh that completes after a new sign-in cannot overwrite it", async () => {
  let finishRefresh: (response: Response) => void = () => undefined;
  const refreshResponse = new Promise<Response>((resolve) => {
    finishRefresh = resolve;
  });
  const fetcher = vi
    .fn<typeof fetch>()
    .mockImplementationOnce(() => refreshResponse)
    .mockResolvedValueOnce(tokenResponse("newer"));
  saveSession("older", Date.now() + 3600_000);
  const auth = discoveredAuth(fetcher);
  await auth.restore();

  const staleRefresh = auth.refresh();
  await vi.waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
  await auth.completeCallback(stageCallback());
  finishRefresh(tokenResponse("stale"));

  await expect(staleRefresh).rejects.toThrow("session refresh failed");
  await expect(auth.accessToken()).resolves.toBe("newer-access-token");
  expect(JSON.parse(localStorage.getItem("forge.session") ?? "")).toMatchObject({
    accessToken: "newer-access-token",
    refreshToken: "newer-refresh-token",
  });
});

test("a refresh uses the session another tab already rotated instead of the old token", async () => {
  saveSession("older", Date.now() + 3600_000);
  const fetcher = vi.fn<typeof fetch>();
  const auth = discoveredAuth(fetcher);
  await auth.restore();

  saveSession("rotated", Date.now() + 3600_000);

  await auth.refresh();
  await expect(auth.accessToken()).resolves.toBe("rotated-access-token");
  expect(auth.getSnapshot()).toEqual({ status: "signed-in" });
  expect(fetcher).not.toHaveBeenCalled();
});

test("a refresh rejected because another tab rotated first keeps that tab's session", async () => {
  saveSession("shared", Date.now());
  const fetcher = vi.fn<typeof fetch>().mockImplementationOnce(async () => {
    // The other tab wins the race and saves the rotated session before we fail.
    saveSession("other-tab", Date.now() + 3600_000);
    return rejectedGrant();
  });
  const auth = discoveredAuth(fetcher);
  await auth.restore();

  await expect(auth.accessToken()).resolves.toBe("other-tab-access-token");
  expect(auth.getSnapshot()).toEqual({ status: "signed-in" });
  expect(fetcher).toHaveBeenCalledTimes(1);
  expect(JSON.parse(localStorage.getItem("forge.session") ?? "")).toMatchObject({
    refreshToken: "other-tab-refresh-token",
  });
});

test("a loopback realm uses the configured API audience and OIDC logout", async () => {
  const navigate = vi.fn();
  const issuer = "http://localhost:8081/realms/forge";
  const auth = new BrowserAuth(
    { oauthIssuer: issuer, oauthClientId: "forge-web", oauthAudience: "forge-api" },
    navigate,
    async () => Response.json({
      issuer,
      authorization_endpoint: issuer + "/protocol/openid-connect/auth",
      end_session_endpoint: issuer + "/protocol/openid-connect/logout",
    }),
  );
  await auth.login();
  expect(new URL(navigate.mock.calls[0][0]).searchParams.get("audience")).toBe("forge-api");
  await auth.logout();
  const url = new URL(navigate.mock.calls[1][0]);
  expect(url.pathname).toBe("/realms/forge/protocol/openid-connect/logout");
  expect(url.searchParams.get("client_id")).toBe("forge-web");
});

test("plaintext login is unavailable outside loopback", async () => {
  const auth = new BrowserAuth({ ...config, oauthIssuer: "http://example.org" }, vi.fn(), vi.fn());
  await expect(auth.login()).rejects.toThrow("HTTPS");
});

test("logout discovers the provider after restoring a session without a refresh token", async () => {
  localStorage.setItem("forge.session", JSON.stringify({
    accessToken: "restored", expiresAt: Date.now() + 3600_000,
  }));
  const navigate = vi.fn();
  const auth = new BrowserAuth({ ...config, clusterLogoutUrl: null }, navigate,
    async () => Response.json({ ...metadata, end_session_endpoint: metadata.issuer + "/end" }));
  await auth.restore();
  expect(auth.getSnapshot().status).toBe("signed-in");
  await auth.logout();
  expect(localStorage).toHaveLength(0);
  expect(navigate).toHaveBeenCalledWith(expect.stringContaining(metadata.issuer + "/end?"));
});

import * as oauth from "oauth4webapi";

const STATE_KEY = "forge.oauth.state";
const VERIFIER_KEY = "forge.oauth.code-verifier";
const RETURN_TO_KEY = "forge.oauth.return-to";
const SESSION_KEY = "forge.session";
const REFRESH_MARGIN_MS = 30_000;

export interface ForgeWebConfig {
  oauthIssuer: string;
  oauthClientId: string;
  oauthAudience: string;
  clusterLogoutUrl?: string | null;
}

export function localIssuer(issuer: URL) {
  return issuer.protocol === "http:" &&
    ["localhost", "127.0.0.1", "[::1]"].includes(issuer.hostname) &&
    ["localhost", "127.0.0.1", "[::1]"].includes(window.location.hostname);
}

type AuthSnapshot =
  | { status: "signed-out" }
  | { status: "loading" }
  | { status: "signed-in" }
  | { status: "error"; message: string };

interface Credentials {
  accessToken: string;
  refreshToken?: string;
  expiresAt: number;
}

type Navigate = (url: string) => void;

export class BrowserAuth {
  private readonly client: oauth.Client;
  private metadata?: oauth.AuthorizationServer;
  private credentials?: Credentials;
  private refreshOperation?: { generation: number; promise: Promise<void> };
  private sessionGeneration = 0;
  private snapshot: AuthSnapshot = { status: "signed-out" };
  private readonly listeners = new Set<() => void>();

  constructor(
    private readonly config: ForgeWebConfig,
    private readonly navigate: Navigate = (url) => window.location.assign(url),
    private readonly fetcher: typeof fetch = globalThis.fetch,
    private readonly storage: Storage = globalThis.localStorage,
  ) {
    this.client = { client_id: config.oauthClientId };
    window.addEventListener("storage", (event) => {
      if (event.storageArea !== this.storage || event.newValue !== null) return;
      if ((event.key === null || event.key === SESSION_KEY) && this.credentials) this.clearCredentials();
    });
  }

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  getSnapshot = () => this.snapshot;

  /**
   * Restores the session saved by an earlier login in this browser profile.
   *
   * The snapshot leaves `signed-out` synchronously when saved state exists, so a
   * caller that renders right after calling this never shows the sign-in screen
   * while the saved session is being evaluated.
   */
  async restore(): Promise<void> {
    const saved = this.readSavedSession();
    if (!saved) {
      this.storage.removeItem(SESSION_KEY);
      return;
    }
    this.credentials = saved;
    if (isFresh(saved)) {
      this.setSnapshot({ status: "signed-in" });
      return;
    }
    this.setSnapshot({ status: "loading" });
    try {
      await this.refresh();
    } catch {
      if (this.credentials) {
        this.setSnapshot({ status: "error", message: "Forge could not reach the sign-in service. Reload to try again." });
      }
    }
  }

  async login(returnTo = "/"): Promise<void> {
    if (!isLocalRoute(returnTo)) {
      throw new Error("invalid Forge return route");
    }
    this.invalidateTransitions();
    const metadata = await this.authorizationServer();
    if (!metadata.authorization_endpoint) {
      throw new Error("authorization endpoint is unavailable");
    }
    const verifier = oauth.generateRandomCodeVerifier();
    const state = oauth.generateRandomState();
    const challenge = await oauth.calculatePKCECodeChallenge(verifier);
    sessionStorage.setItem(STATE_KEY, state);
    sessionStorage.setItem(VERIFIER_KEY, verifier);
    sessionStorage.setItem(RETURN_TO_KEY, returnTo);

    const authorizationUrl = new URL(metadata.authorization_endpoint);
    authorizationUrl.searchParams.set("client_id", this.client.client_id);
    authorizationUrl.searchParams.set("redirect_uri", callbackUrl());
    authorizationUrl.searchParams.set("response_type", "code");
    authorizationUrl.searchParams.set("scope", "openid offline_access");
    authorizationUrl.searchParams.set("audience", this.config.oauthAudience);
    authorizationUrl.searchParams.set("state", state);
    authorizationUrl.searchParams.set("code_challenge", challenge);
    authorizationUrl.searchParams.set("code_challenge_method", "S256");
    this.navigate(authorizationUrl.href);
  }

  async completeCallback(url = new URL(window.location.href)): Promise<string> {
    const generation = this.invalidateTransitions();
    this.setSnapshot({ status: "loading" });
    const state = sessionStorage.getItem(STATE_KEY);
    const verifier = sessionStorage.getItem(VERIFIER_KEY);
    const returnTo = sessionStorage.getItem(RETURN_TO_KEY);
    clearTransaction();
    if (!state || !verifier || !returnTo || !isLocalRoute(returnTo)) {
      this.setSnapshot({ status: "error", message: "The sign-in request expired. Please try again." });
      throw new Error("OAuth transaction is missing or invalid");
    }

    try {
      const metadata = await this.authorizationServer();
      const parameters = oauth.validateAuthResponse(metadata, this.client, url, state);
      const response = await oauth.authorizationCodeGrantRequest(
        metadata,
        this.client,
        oauth.None(),
        parameters,
        callbackUrl(),
        verifier,
        this.requestOptions(),
      );
      const tokens = await oauth.processAuthorizationCodeResponse(metadata, this.client, response);
      this.acceptTokens(tokens, undefined, generation);
      return returnTo;
    } catch {
      if (generation === this.sessionGeneration) {
        this.credentials = undefined;
        this.setSnapshot({ status: "error", message: "Forge could not complete sign-in. Please try again." });
      }
      throw new Error("Forge OAuth callback failed");
    }
  }

  async accessToken(): Promise<string> {
    if (!this.credentials) {
      throw new Error("Forge is not signed in");
    }
    if (!isFresh(this.credentials)) {
      await this.refresh();
    }
    if (!this.credentials) {
      throw new Error("Forge is not signed in");
    }
    return this.credentials.accessToken;
  }

  async refresh(): Promise<void> {
    const generation = this.sessionGeneration;
    if (this.refreshOperation?.generation === generation) {
      return this.refreshOperation.promise;
    }
    const operation = {
      generation,
      promise: this.performRefresh(generation),
    };
    this.refreshOperation = operation;
    return operation.promise.finally(() => {
      if (this.refreshOperation === operation) this.refreshOperation = undefined;
    });
  }

  private async performRefresh(generation: number): Promise<void> {
    // Storage is the shared source of truth. Another tab may already have
    // rotated this session; spending its old refresh token would count as
    // reuse and revoke the whole chain.
    if (this.adoptRotatedSession() && this.credentials && isFresh(this.credentials)) return;
    const refreshToken = this.credentials?.refreshToken;
    if (!refreshToken) {
      this.clearCredentials();
      throw new Error("Forge session cannot be refreshed");
    }
    try {
      const metadata = await this.authorizationServer();
      const response = await oauth.refreshTokenGrantRequest(
        metadata,
        this.client,
        oauth.None(),
        refreshToken,
        this.requestOptions(),
      );
      const tokens = await oauth.processRefreshTokenResponse(metadata, this.client, response);
      this.acceptTokens(tokens, refreshToken, generation);
    } catch (error) {
      if (generation !== this.sessionGeneration) {
        throw new Error("Forge session refresh failed");
      }
      // A rejected refresh token may mean another tab rotated it first; keep
      // that tab's session rather than signing the whole browser out.
      if (this.adoptRotatedSession()) return;
      // Only a rejection from the authorization server proves the session is
      // invalid; a network or server outage keeps the saved session for retry.
      if (error instanceof oauth.ResponseBodyError && error.status < 500) this.clearCredentials();
      throw new Error("Forge session refresh failed");
    }
  }

  async logout(): Promise<void> {
    const refreshToken = this.credentials?.refreshToken;
    this.clearCredentials();
    if (refreshToken || !this.config.clusterLogoutUrl) {
      try {
        const metadata = await this.authorizationServer();
        if (refreshToken && metadata.revocation_endpoint) {
          const response = await oauth.revocationRequest(
            metadata,
            this.client,
            oauth.None(),
            refreshToken,
            this.requestOptions(),
          );
          await oauth.processRevocationResponse(response);
        }
      } catch {
        // Local logout still completes when remote revocation is unavailable.
      }
    }
    if (this.config.clusterLogoutUrl) {
      const logout = new URL(this.config.clusterLogoutUrl);
      logout.searchParams.set("return_to", window.location.origin);
      this.navigate(logout.href);
    } else if (this.metadata?.end_session_endpoint) {
      const logout = new URL(this.metadata.end_session_endpoint);
      logout.searchParams.set("client_id", this.client.client_id);
      logout.searchParams.set("post_logout_redirect_uri", window.location.origin + "/");
      this.navigate(logout.href);
    }
  }

  private async authorizationServer(): Promise<oauth.AuthorizationServer> {
    if (this.metadata) return this.metadata;
    const issuer = new URL(this.config.oauthIssuer);
    if (issuer.protocol !== "https:" && !localIssuer(issuer)) {
      throw new Error("Forge OAuth issuer must use HTTPS");
    }
    const response = await oauth.discoveryRequest(issuer, this.requestOptions());
    const metadata = await oauth.processDiscoveryResponse(issuer, response);
    if (localIssuer(issuer)) {
      for (const endpoint of [metadata.authorization_endpoint, metadata.token_endpoint,
        metadata.revocation_endpoint, metadata.end_session_endpoint]) {
        if (endpoint && new URL(endpoint).origin !== issuer.origin) {
          throw new Error("Local OAuth endpoints must share the issuer origin");
        }
      }
    }
    this.metadata = metadata;
    return metadata;
  }

  private acceptTokens(
    tokens: oauth.TokenEndpointResponse,
    retainedRefreshToken: string | undefined,
    generation: number,
  ) {
    if (generation !== this.sessionGeneration) {
      throw new Error("Forge session changed during authentication");
    }
    if (tokens.expires_in === undefined) {
      throw new Error("Forge token response is missing expires_in");
    }
    const credentials: Credentials = {
      accessToken: tokens.access_token,
      refreshToken: tokens.refresh_token ?? retainedRefreshToken,
      expiresAt: Date.now() + tokens.expires_in * 1000,
    };
    this.storage.setItem(SESSION_KEY, JSON.stringify(credentials));
    this.credentials = credentials;
    this.setSnapshot({ status: "signed-in" });
  }

  /** Adopts a saved session whose refresh token differs from the one in memory. */
  private adoptRotatedSession(): boolean {
    const saved = this.readSavedSession();
    if (!saved?.refreshToken || saved.refreshToken === this.credentials?.refreshToken) return false;
    this.credentials = saved;
    if (isFresh(saved)) this.setSnapshot({ status: "signed-in" });
    return true;
  }

  private readSavedSession(): Credentials | undefined {
    const raw = this.storage.getItem(SESSION_KEY);
    if (!raw) return undefined;
    try {
      return parseCredentials(JSON.parse(raw));
    } catch {
      return undefined;
    }
  }

  private clearCredentials() {
    this.invalidateTransitions();
    this.credentials = undefined;
    this.storage.removeItem(SESSION_KEY);
    clearTransaction();
    this.setSnapshot({ status: "signed-out" });
  }

  private invalidateTransitions() {
    this.sessionGeneration += 1;
    this.refreshOperation = undefined;
    return this.sessionGeneration;
  }

  private requestOptions() {
    return {
      [oauth.customFetch]: this.fetcher,
      [oauth.allowInsecureRequests]: localIssuer(new URL(this.config.oauthIssuer)),
    };
  }

  private setSnapshot(snapshot: AuthSnapshot) {
    this.snapshot = snapshot;
    for (const listener of this.listeners) listener();
  }
}

function parseCredentials(value: unknown): Credentials | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  const { accessToken, refreshToken, expiresAt } = value as Record<string, unknown>;
  if (typeof accessToken !== "string" || !accessToken) return undefined;
  if (refreshToken !== undefined && (typeof refreshToken !== "string" || !refreshToken)) return undefined;
  if (typeof expiresAt !== "number" || !Number.isFinite(expiresAt)) return undefined;
  const credentials: Credentials = { accessToken, expiresAt };
  if (refreshToken) credentials.refreshToken = refreshToken;
  return credentials;
}

function isFresh(credentials: Credentials) {
  return credentials.expiresAt - Date.now() >= REFRESH_MARGIN_MS;
}

function callbackUrl() {
  return `${window.location.origin}/auth/callback`;
}

function clearTransaction() {
  sessionStorage.removeItem(STATE_KEY);
  sessionStorage.removeItem(VERIFIER_KEY);
  sessionStorage.removeItem(RETURN_TO_KEY);
}

function isLocalRoute(route: string) {
  return route.startsWith("/") && !route.startsWith("//") && !route.includes("\\");
}

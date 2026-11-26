import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { useEffect, useMemo, useRef, useSyncExternalStore } from "react";
import { BrowserRouter, Route, Routes, useLocation, useNavigate } from "react-router";
import type { BrowserAuth } from "./auth/browser-auth";
import { createClaimHandle } from "./api/actors";
import { createIssueApi } from "./api/issues";
import { createChangeApi } from "./api/changes";
import { createRepositoryEventSource } from "./api/repository-events";
import { createBranchApi, createRepositoryCreator, createRepositoryLoader, createRepositoryPageSource } from "./api/repositories";
import { createSourceBrowser, createSourceLoader } from "./api/source";
import { createAuthenticatedTransport } from "./api/transport";
import { AppShell, FullPageMessage, SignIn } from "./components/app-shell";
import { PageState } from "./components/page-state";
import { forgetRecentRepositories } from "./lib/recent-repositories";
import { Page } from "./components/surface";
import { Dashboard } from "./routes/dashboard";
import { RepositoryBranches } from "./routes/repository-branches";
import { RepositoryIssues } from "./routes/repository-issues";
import { RepositoryLayout } from "./routes/repository-layout";
import { RepositorySettings } from "./routes/repository-settings";
import { RepositorySource } from "./routes/repository-source";
import { RepositoryPullRequests } from "./routes/repository-pull-requests";
import { PullRequest } from "./routes/pull-request";

const queryClient = new QueryClient({
  defaultOptions: { queries: { retry: 1, staleTime: 15_000 } },
});

export function App({ auth }: { auth: BrowserAuth }) {
  return (
    <QueryClientProvider client={queryClient}>
      <BrowserRouter>
        <Routes>
          <Route path="/auth/callback" element={<AuthCallback auth={auth} />} />
          <Route path="*" element={<AuthenticatedApp auth={auth} />} />
        </Routes>
      </BrowserRouter>
    </QueryClientProvider>
  );
}

function AuthenticatedApp({ auth }: { auth: BrowserAuth }) {
  const snapshot = useSyncExternalStore(auth.subscribe, auth.getSnapshot);
  const api = useMemo(() => {
    const transport = createAuthenticatedTransport(auth);
    return {
      claim: createClaimHandle(transport),
      pages: createRepositoryPageSource(transport),
      repository: createRepositoryLoader(transport),
      create: createRepositoryCreator(transport),
      branches: createBranchApi(transport),
      source: createSourceLoader(transport),
      browse: createSourceBrowser(transport),
      issues: createIssueApi(transport),
      changes: createChangeApi(transport),
      events: createRepositoryEventSource(transport),
      refreshEvents: () => auth.refresh(),
    };
  }, [auth]);

  // Covers every way a session ends: sign-out, a rejected refresh, or cleared storage.
  const signedOut = snapshot.status === "signed-out";
  useEffect(() => {
    if (signedOut) forgetRecentRepositories();
  }, [signedOut]);

  if (signedOut) {
    return <SignIn onSignIn={() => void auth.login(window.location.pathname + window.location.search)} />;
  }
  if (snapshot.status === "loading") return <FullPageMessage title="Restoring your session…" />;
  if (snapshot.status === "error") {
    return <SignIn message={snapshot.message} onSignIn={() => void auth.login("/")} />;
  }

  return (
    <AppShell onSignOut={() => void auth.logout()}>
      <Routes>
        <Route path="/" element={<Dashboard source={api.pages} claim={api.claim} create={api.create} />} />
        <Route path="/:owner/:repository" element={<RepositoryLayout load={api.repository} events={api.events} refreshEvents={api.refreshEvents} claim={api.claim} />}>
          <Route index element={<RepositorySource load={api.source} browse={api.browse} />} />
          <Route path="branches" element={<RepositoryBranches api={api.branches} />} />
          <Route path="settings" element={<RepositorySettings api={api.branches} />} />
          <Route path="issues" element={<RepositoryIssues api={api.issues} />} />
          <Route path="pulls" element={<RepositoryPullRequests api={api.changes} />} />
          <Route path="pulls/:number" element={<PullRequest api={api.changes} />} />
        </Route>
        <Route path="*" element={<Page><PageState title="Page not found" /></Page>} />
      </Routes>
    </AppShell>
  );
}

function AuthCallback({ auth }: { auth: BrowserAuth }) {
  const navigate = useNavigate();
  const location = useLocation();
  const snapshot = useSyncExternalStore(auth.subscribe, auth.getSnapshot);
  const callback = location.pathname + location.search;
  const started = useRef(false);

  useEffect(() => {
    if (started.current) return;
    started.current = true;
    void auth
      .completeCallback(new URL(callback, window.location.origin))
      .then((returnTo) => navigate(returnTo, { replace: true }))
      .catch(() => undefined);
  }, [auth, callback, navigate]);

  return snapshot.status === "error" ? (
    <SignIn message={snapshot.message} onSignIn={() => void auth.login("/")} />
  ) : (
    <FullPageMessage title="Completing sign-in…" />
  );
}

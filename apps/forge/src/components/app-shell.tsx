import { Check, CircleDot, CircleUserRound, GitCommitVertical, GitPullRequest, LogOut, MessageSquare, TriangleAlert } from "lucide-react";
import type { ReactNode } from "react";
import { Link, useMatch } from "react-router";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Mark } from "@/components/logo";
import { Notice } from "@/components/surface";
import { repositoryPath } from "@/lib/repository";

export function AppShell({ onSignOut, children }: { onSignOut: () => void; children: ReactNode }) {
  const repository = useMatch("/:owner/:repository/*")?.params;
  return (
    <div className="flex min-h-svh flex-col">
      <header className="sticky top-0 z-20 flex h-12 shrink-0 items-center justify-between gap-4 border-b bg-background/85 px-4 backdrop-blur">
        <nav aria-label="Breadcrumb" className="flex min-w-0 items-center gap-2.5 text-sm">
          <Link to="/" aria-label="Forge home" className="flex items-center gap-2.5 font-medium">
            <Mark />
            {repository ? null : <span>Forge</span>}
          </Link>
          {repository?.owner && repository.repository ? (
            <>
              <Link to="/" className="truncate text-muted-foreground hover:text-foreground">
                {repository.owner}
              </Link>
              <span aria-hidden="true" className="text-muted-foreground/60">/</span>
              <Link to={repositoryPath(repository.owner, repository.repository)} className="truncate font-medium">
                {repository.repository}
              </Link>
            </>
          ) : null}
        </nav>
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button variant="ghost" size="icon-sm" aria-label="Account menu" className="rounded-full text-muted-foreground">
              <CircleUserRound className="size-4.5" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="w-40">
            <DropdownMenuItem onSelect={onSignOut}>
              <LogOut />
              Sign out
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </header>
      <main className="flex flex-1 flex-col">{children}</main>
    </div>
  );
}

export function SignIn({ onSignIn, message }: { onSignIn: () => void; message?: string }) {
  return (
    <main className="grid min-h-svh place-items-center p-6">
      <div className="grid w-full max-w-5xl overflow-hidden rounded-2xl border bg-card lg:grid-cols-2">
        <SignInHero />
        <div className="flex flex-col justify-center gap-6 px-8 py-10 lg:px-12">
          <div className="space-y-1">
            <h1 className="text-2xl font-semibold tracking-tight">Sign in to Forge</h1>
            <p className="text-sm text-muted-foreground">Git hosting for human and AI development.</p>
          </div>
          <ul className="space-y-2.5 text-sm">
            {[
              "Create new repositories or import full history from Git",
              "Push and clone with the Git tools you already use",
              "Browse your repos and track issues on Forge",
            ].map((line) => (
              <li key={line} className="flex items-center gap-2.5">
                <Check aria-hidden="true" className="size-4 shrink-0 text-success" />
                {line}
              </li>
            ))}
          </ul>
          {message ? (
            <Notice role="alert">{message}</Notice>
          ) : null}
          <Button size="lg" className="h-10" onClick={onSignIn}>
            Sign in with Cluster
          </Button>
          <p className="text-xs text-muted-foreground">Repositories stay close to the people and agents doing the work.</p>
        </div>
      </div>
    </main>
  );
}

function SignInHero() {
  return (
    <div
      aria-hidden="true"
      className="relative hidden min-h-96 overflow-hidden bg-[linear-gradient(135deg,oklch(0.62_0.09_250),oklch(0.72_0.06_230)_45%,oklch(0.85_0.09_60)_75%,oklch(0.45_0.08_150))] lg:block"
    >
      <div className="absolute top-10 right-0 left-12 space-y-4 rounded-l-2xl bg-neutral-900/90 p-6 text-neutral-100 shadow-2xl backdrop-blur">
        <span className="inline-flex items-center gap-1.5 rounded-full bg-emerald-700/70 px-3 py-1 text-sm font-medium text-emerald-50">
          <GitPullRequest className="size-3.5" />
          Open
        </span>
        <p className="text-xl leading-snug font-medium">feat(forge): Faster clones, atomic imports, and issues #1</p>
        <div className="flex items-center gap-2 text-sm text-neutral-300">
          <code className="rounded bg-neutral-700/60 px-2 py-0.5">main</code>
          <span>←</span>
          <code className="rounded bg-neutral-700/60 px-2 py-0.5">forge/get-started</code>
        </div>
        <div className="flex gap-2">
          <span className="rounded-lg bg-neutral-700/60 px-3 py-2 text-sm">···</span>
          <span className="rounded-lg bg-neutral-700/60 px-8 py-2 text-sm">Approve</span>
          <span className="rounded-lg bg-emerald-600 px-8 py-2 text-sm text-white">Merge</span>
        </div>
        <div className="flex flex-wrap gap-4 pt-2 text-sm text-neutral-300">
          <span className="flex items-center gap-1.5"><MessageSquare className="size-3.5" />Activity <span className="text-neutral-400">6</span></span>
          <span className="flex items-center gap-1.5"><GitCommitVertical className="size-3.5" />Commits <span className="text-neutral-400">2</span></span>
          <span className="flex items-center gap-1.5 text-amber-400"><TriangleAlert className="size-3.5" />Checks <span className="text-amber-500">26/27</span></span>
          <span className="flex items-center gap-1.5"><CircleDot className="size-3.5" />Changes <span className="text-neutral-400">1</span></span>
        </div>
      </div>
    </div>
  );
}

export function FullPageMessage({ title }: { title: string }) {
  return (
    <main aria-live="polite" className="grid min-h-svh place-items-center p-6 text-center">
      <div className="space-y-4">
        <Mark className="mx-auto size-9 animate-pulse" />
        <h1 className="text-sm text-muted-foreground">{title}</h1>
      </div>
    </main>
  );
}

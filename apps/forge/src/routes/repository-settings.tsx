import { ConnectError } from "@connectrpc/connect";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent, type ReactNode } from "react";
import { useSearchParams } from "react-router";
import type { BranchApi } from "@/api/repositories";
import { CopyField, InlineCode, Notice, Page, Panel, pillClass, SectionTitle } from "@/components/surface";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Skeleton } from "@/components/ui/skeleton";
import { RepositoryPermission, type Branch } from "@/gen/cluster/forge/v1/repository_pb";
import { branchName, cloneUrl } from "@/lib/repository";
import { useRetryKey } from "@/lib/use-retry-key";
import { useRepository } from "./repository-layout";

const TABS = [
  { id: "general", label: "General" },
  { id: "rules", label: "Rules and Protections" },
] as const;

export function RepositorySettings({ api }: { api: BranchApi }) {
  const [search, setSearch] = useSearchParams();
  const active = search.get("tab") === "rules" ? "rules" : "general";

  return (
    <Page className="space-y-6">
      <h1 className="text-xl font-medium tracking-tight">Settings</h1>
      <div role="tablist" aria-label="Settings sections" className="flex gap-1">
        {TABS.map((tab) => (
          <button
            key={tab.id}
            role="tab"
            aria-selected={active === tab.id}
            className={pillClass(active === tab.id)}
            onClick={() => setSearch(tab.id === "general" ? {} : { tab: tab.id }, { replace: true })}
          >
            {tab.label}
          </button>
        ))}
      </div>
      {active === "general" ? <General /> : <Rules api={api} />}
    </Page>
  );
}

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex items-center justify-between gap-6 px-5 py-3.5 text-sm">
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="min-w-0 truncate text-right">{children}</dd>
    </div>
  );
}

function General() {
  const repository = useRepository();
  const url = cloneUrl(repository);
  return (
    <div className="space-y-8">
      <section className="space-y-3">
        <SectionTitle>Repository</SectionTitle>
        <Panel>
          <dl className="divide-y">
            <Field label="Name">{repository.name}</Field>
            <Field label="Owner">{repository.owner}</Field>
            <Field label="Visibility">Private</Field>
            <Field label="Default branch"><code className="font-mono text-[13px]">{branchName(repository.defaultRefName)}</code></Field>
            <Field label="Your access">{repository.permission === RepositoryPermission.WRITE ? "Read and write" : "Read"}</Field>
          </dl>
        </Panel>
      </section>
      <section className="space-y-3">
        <SectionTitle>Clone</SectionTitle>
        <Panel className="space-y-3 p-5">
          <p className="text-sm text-muted-foreground">
            For authenticated clones, run <InlineCode>forge auth login</InlineCode> and <InlineCode>forge auth setup-git</InlineCode> once per machine.
          </p>
          <CopyField value={url} label="Copy clone URL" />
        </Panel>
      </section>
    </div>
  );
}

function Rules({ api }: { api: BranchApi }) {
  const repository = useRepository();
  const key = ["branches", repository.owner, repository.name, "default"];
  const query = useQuery({
    queryKey: key,
    queryFn: async ({ signal }) => (await api.defaultBranch(repository.owner, repository.name, signal)) ?? null,
    retry: false,
  });

  return (
    <section className="space-y-3">
      <div className="space-y-1">
        <SectionTitle>Default branch protection</SectionTitle>
        <p className="text-sm text-muted-foreground">
          A protected default branch only moves by merging a pull request that has the required approvals on its current revision.
        </p>
      </div>
      {query.isPending ? (
        <Skeleton className="h-28 w-full rounded-xl" />
      ) : query.isError ? (
        <Panel className="flex items-center justify-between gap-4 p-5 text-sm text-muted-foreground">
          Protection settings are unavailable.
          <Button variant="outline" onClick={() => void query.refetch()}>Try again</Button>
        </Panel>
      ) : query.data === null ? (
        <Panel className="p-5 text-sm text-muted-foreground">
          Push <InlineCode>{branchName(repository.defaultRefName)}</InlineCode> before protecting it.
        </Panel>
      ) : (
        <Protection key={`${query.data.refName}-${query.data.requiredApprovals}`} api={api} branch={query.data} />
      )}
    </section>
  );
}

function Protection({ api, branch }: { api: BranchApi; branch: Branch }) {
  const repository = useRepository();
  const client = useQueryClient();
  const retryKey = useRetryKey();
  const canWrite = repository.permission === RepositoryPermission.WRITE;
  const current = branch.requiredApprovals;
  const [approvals, setApprovals] = useState(String(current ?? 1));
  const parsed = Number(approvals);
  const valid = Number.isInteger(parsed) && parsed >= 1 && parsed <= 100;
  const mutation = useMutation({
    mutationFn: (required: number | undefined) =>
      api.protect(repository.owner, repository.name, branch.refName, required, retryKey.get(JSON.stringify([branch.refName, required ?? null]))),
    retry: false,
    onSuccess: async () => {
      retryKey.reset();
      await client.invalidateQueries({ queryKey: ["branches", repository.owner, repository.name] });
    },
  });
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (valid && canWrite && !mutation.isPending) mutation.mutate(parsed);
  };

  return (
    <Panel>
      <form onSubmit={submit} className="flex flex-wrap items-end justify-between gap-4 p-5">
        <div className="space-y-2">
          <Label htmlFor="required-approvals">
            Required approvals on <code className="font-mono text-[13px]">{branchName(branch.refName)}</code>
          </Label>
          <Input
            id="required-approvals"
            type="number"
            min={1}
            max={100}
            inputMode="numeric"
            className="w-28"
            disabled={!canWrite || mutation.isPending}
            value={approvals}
            onChange={(event) => setApprovals(event.target.value)}
          />
        </div>
        <Button type="submit" disabled={!canWrite || !valid || mutation.isPending || parsed === current}>
          {mutation.isPending ? "Saving…" : current === undefined ? "Protect branch" : "Save"}
        </Button>
      </form>
      {mutation.isError ? (
        <Notice role="alert" className="mx-5 mb-5">{ConnectError.from(mutation.error).rawMessage}</Notice>
      ) : null}
      {!canWrite ? (
        <p className="border-t px-5 py-3.5 text-sm text-muted-foreground">Write access is required to change protection.</p>
      ) : current !== undefined ? (
        <div className="flex flex-wrap items-center justify-between gap-4 border-t px-5 py-4">
          <div className="space-y-0.5">
            <p className="text-sm">Remove protection</p>
            <p className="text-sm text-muted-foreground">Allow direct pushes to {branchName(branch.refName)} again.</p>
          </div>
          <Button type="button" variant="destructive" disabled={mutation.isPending} onClick={() => mutation.mutate(undefined)}>
            Remove protection
          </Button>
        </div>
      ) : (
        <p className="border-t px-5 py-3.5 text-sm text-muted-foreground">
          {branchName(branch.refName)} is not protected. Anyone with write access can push to it directly.
        </p>
      )}
    </Panel>
  );
}

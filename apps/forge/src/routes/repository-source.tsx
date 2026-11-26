import { useQuery } from "@tanstack/react-query";
import { Code, ConnectError } from "@connectrpc/connect";
import { BookOpen, Check, ChevronsUpDown, CornerLeftUp, Download, GitBranch } from "lucide-react";
import { Link, useSearchParams } from "react-router";
import { pinOf, type SourceBrowser, type SourceLoader, type SourcePin } from "@/api/source";
import { CloneDialog } from "@/components/clone-dialog";
import { CodeView, EditorThemePicker, useEditorTheme } from "@/components/code-view";
import { CommitHistory } from "@/components/commit-history";
import { entryIcon, entryTone, FileTree, sortEntries } from "@/components/file-tree";
import { Markdown } from "@/components/markdown";
import { ListSkeleton, PageState } from "@/components/page-state";
import { Avatar, CopyButton, CopyField, Page, Panel, TimeAgo } from "@/components/surface";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import type { Branch, Repository } from "@/gen/cluster/forge/v1/repository_pb";
import { TreeEntryKind, type GetCommitResponse, type TreeEntry } from "@/gen/cluster/forge/v1/source_pb";
import { branchName, cloneUrl, formatBytes, repositoryPath, shortCommit } from "@/lib/repository";
import { decodePath, displayBytes, encodePath, joinPath, parentPath, resolveRelative, sourceUrl, splitPath } from "@/lib/source-path";
import { useRepositoryParams } from "./repository-layout";

export function RepositorySource({ load, browse }: { load: SourceLoader; browse: SourceBrowser }) {
  const { owner, repository } = useRepositoryParams();
  const [search] = useSearchParams();
  const refName = search.get("ref") ?? undefined;
  const decoded = tryDecodePath(search.get("path"));
  const path = decoded.path;
  const pathKey = encodePath(path);
  const query = useQuery({
    queryKey: ["source", owner, repository, refName, pathKey],
    queryFn: ({ signal }) => load(owner, repository, refName, path, signal),
    enabled: decoded.valid,
    retry: false,
    placeholderData: (previous) => previous,
  });

  if (!decoded.valid) return <Page><PageState title="Invalid source path" /></Page>;
  if (query.isPending) return <Page><ListSkeleton /></Page>;
  if (query.isError) {
    const code = ConnectError.from(query.error).code;
    return <Page><PageState title={code === Code.NotFound ? "Repository, branch, or source not found" : "Source is unavailable"} /></Page>;
  }
  const view = query.data;
  const root = repositoryPath(view.repository.owner, view.repository.name);
  if (view.kind === "empty") return <Page><EmptyRepository repository={view.repository} /></Page>;

  const pin = pinOf(view);
  const currentPath = view.kind === "tree" ? view.tree.path : view.path;

  return (
    <div className="flex flex-1 flex-col lg:flex-row">
      <aside className="shrink-0 space-y-3 border-b p-3 lg:sticky lg:top-23 lg:h-[calc(100svh-5.75rem)] lg:w-72 lg:self-start lg:overflow-y-auto lg:border-r lg:border-b-0">
        <p className="hidden px-1 text-xs font-medium text-muted-foreground lg:block">Files</p>
        <BranchPicker branches={view.branches} refName={pin.refName} root={root} path={currentPath} />
        <div className="hidden lg:block">
          <FileTree browse={browse} pin={pin} root={root} current={currentPath} />
        </div>
      </aside>
      <section className="min-w-0 flex-1 space-y-4 p-4 lg:px-6 lg:py-5">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <Breadcrumbs root={root} refName={pin.refName} name={view.repository.name} path={currentPath} />
          <div className="flex items-center gap-4">
            <Link to={`${root}/branches`} className="flex items-center gap-1.5 text-sm text-muted-foreground hover:text-foreground">
              <GitBranch aria-hidden="true" className="size-3.5" />
              <span>
                <span className="text-foreground tabular-nums">{view.branches.length}</span>{" "}
                {view.branches.length === 1 ? "branch" : "branches"}
              </span>
            </Link>
            <CloneDialog repository={view.repository} />
          </div>
        </div>
        <Panel>
          <CommitBar commit={view.commit}>
            <CommitHistory browse={browse} owner={view.repository.owner} repository={view.repository.name} refName={pin.refName} />
          </CommitBar>
          {view.kind === "tree" ? (
            <Tree entries={view.tree.entries} root={root} refName={pin.refName} parent={view.tree.path} />
          ) : (
            <BlobView name={displayBytes(splitPath(view.path).at(-1) ?? new Uint8Array())} bytes={view.bytes} />
          )}
        </Panel>
        {view.kind === "tree" ? (
          <Readme browse={browse} pin={pin} root={root} parent={view.tree.path} entries={view.tree.entries} />
        ) : null}
      </section>
    </div>
  );
}

function EmptyRepository({ repository }: { repository: Repository }) {
  const url = cloneUrl(repository);
  const push = `git remote add origin ${url}\ngit push -u origin main`;
  return (
    <Panel className="mx-auto max-w-2xl space-y-5 p-6">
      <div className="space-y-1">
        <h1 className="text-base font-medium">Empty repository</h1>
        <p className="text-sm text-muted-foreground">Push a branch to publish source here.</p>
      </div>
      <CopyField value={url} label="Copy clone URL" />
      <div className="space-y-2">
        <p className="text-xs text-muted-foreground">From an existing checkout</p>
        <CopyField multiline value={push} label="Copy push commands" />
      </div>
    </Panel>
  );
}

function BranchPicker({ branches, refName, root, path }: { branches: Branch[]; refName: string; root: string; path: Uint8Array }) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="outline" className="w-full justify-start gap-2 font-normal">
          <GitBranch aria-hidden="true" className="size-3.5 text-muted-foreground" />
          <span className="min-w-0 flex-1 truncate text-left">{branchName(refName)}</span>
          <ChevronsUpDown aria-hidden="true" className="size-3.5 text-muted-foreground" />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="min-w-56">
        {branches.map((branch) => (
          <DropdownMenuItem key={branch.refName} asChild>
            <Link to={sourceUrl(root, branch.refName, path)} className="flex w-full items-center gap-2">
              <GitBranch aria-hidden="true" className="size-3.5 text-muted-foreground" />
              <span className="min-w-0 flex-1 truncate">{branchName(branch.refName)}</span>
              {branch.isDefault ? <Badge variant="outline" className="font-normal text-muted-foreground">default</Badge> : null}
              <Check aria-hidden="true" className={branch.refName === refName ? "size-4" : "size-4 opacity-0"} />
            </Link>
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

function CommitBar({ commit, children }: { commit: GetCommitResponse; children: React.ReactNode }) {
  const subject = displayBytes(commit.message).split("\n")[0];
  const author = commit.author ? displayBytes(commit.author.name) : undefined;
  return (
    <div className="flex items-center justify-between gap-4 border-b px-4 py-2.5 text-sm">
      <div className="flex min-w-0 items-center gap-2.5">
        {author ? (
          <>
            <Avatar name={author} />
            <span className="shrink-0 font-medium">{author}</span>
          </>
        ) : null}
        <span className="truncate text-muted-foreground">{subject}</span>
      </div>
      <div className="flex shrink-0 items-center gap-3 text-xs text-muted-foreground">
        <code className="hidden font-mono sm:inline" title={commit.commitId}>{shortCommit(commit.commitId)}</code>
        {commit.committer ? <TimeAgo seconds={commit.committer.timestampSeconds} className="hidden sm:inline" /> : null}
        {children}
      </div>
    </div>
  );
}

function Breadcrumbs({ root, refName, name, path }: { root: string; refName: string; name: string; path: Uint8Array }) {
  const components = splitPath(path);
  return (
    <nav aria-label="Source path" className="flex min-w-0 flex-wrap items-center gap-1.5 text-sm">
      <Link to={sourceUrl(root, refName, new Uint8Array())} className={components.length === 0 ? "font-medium" : "text-muted-foreground hover:text-foreground"}>
        {name}
      </Link>
      {components.map((component, index) => {
        const prefix = joinPath(components.slice(0, index + 1));
        const last = index === components.length - 1;
        return (
          <span key={encodePath(prefix)} className="flex items-center gap-1.5">
            <span aria-hidden="true" className="text-muted-foreground/60">/</span>
            {last ? (
              <span className="font-medium">{displayBytes(component)}</span>
            ) : (
              <Link to={sourceUrl(root, refName, prefix)} className="text-muted-foreground hover:text-foreground">
                {displayBytes(component)}
              </Link>
            )}
          </span>
        );
      })}
      {components.length > 0 ? <CopyButton value={displayBytes(path)} label="Copy path" /> : null}
    </nav>
  );
}

const ROW = "relative flex h-9 items-center justify-between gap-4 px-4 text-sm transition-colors hover:bg-accent/40";

function Tree({ entries, root, refName, parent }: { entries: TreeEntry[]; root: string; refName: string; parent: Uint8Array }) {
  return (
    <div className="divide-y">
      {parent.length > 0 ? (
        <Link to={sourceUrl(root, refName, parentPath(parent))} aria-label="Parent directory" className={`${ROW} justify-start gap-2.5 text-muted-foreground`}>
          <CornerLeftUp aria-hidden="true" className="size-4" />
          ..
        </Link>
      ) : null}
      {entries.length === 0 ? <p className="px-4 py-8 text-center text-sm text-muted-foreground">This directory is empty.</p> : null}
      {sortEntries(entries).map((entry) => {
        const path = joinPath([...splitPath(parent), entry.name]);
        const label = displayBytes(entry.name);
        const Icon = entryIcon(entry);
        const note = entryNote(entry);
        return (
          <div key={`${entry.objectId}-${encodePath(entry.name)}`} className={ROW}>
            <span className="flex min-w-0 items-center gap-2.5">
              <Icon aria-hidden="true" className={`size-4 shrink-0 ${entryTone(entry)}`} />
              {entry.kind === TreeEntryKind.COMMIT ? (
                <span className="truncate">{label}</span>
              ) : (
                <Link to={sourceUrl(root, refName, path)} className="truncate after:absolute after:inset-0">
                  {label}
                </Link>
              )}
            </span>
            {note ? <span className="shrink-0 text-xs text-muted-foreground">{note}</span> : null}
          </div>
        );
      })}
    </div>
  );
}

function entryNote(entry: TreeEntry) {
  if (entry.kind === TreeEntryKind.COMMIT) return "Submodule";
  if (entry.mode === 0o100755) return "Executable";
  if (entry.mode === 0o120000) return "Symbolic link";
  return undefined;
}

function decodeText(bytes: Uint8Array) {
  if (bytes.includes(0)) return undefined;
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return undefined;
  }
}

function BlobView({ name, bytes }: { name: string; bytes: Uint8Array }) {
  const text = decodeText(bytes);
  const [theme, setTheme] = useEditorTheme();
  const lines = text?.replace(/\n$/, "").split("\n");
  const download = () => {
    const url = URL.createObjectURL(new Blob([bytes as BlobPart]));
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = name;
    anchor.click();
    URL.revokeObjectURL(url);
  };
  return (
    <>
      <div className="flex items-center justify-between gap-4 border-b px-4 py-1.5 text-xs text-muted-foreground">
        <span>
          {lines ? `${lines.length} lines (${lines.filter((line) => line.trim()).length} loc) · ` : ""}
          {formatBytes(bytes.length)}
        </span>
        <span className="flex items-center gap-0.5">
          {text !== undefined ? (
            <>
              <EditorThemePicker theme={theme} onChange={setTheme} />
              <CopyButton value={text} label="Copy file contents" />
            </>
          ) : null}
          <Button variant="ghost" size="icon-sm" aria-label="Download file" title="Download file" className="text-muted-foreground" onClick={download}>
            <Download />
          </Button>
        </span>
      </div>
      {text !== undefined ? (
        <CodeView name={name} text={text} theme={theme} />
      ) : (
        <div className="px-6 py-16 text-center text-sm text-muted-foreground">
          {bytes.includes(0) ? "Binary file" : "Binary or non-UTF-8 file"} · {bytes.length} bytes
        </div>
      )}
    </>
  );
}

/** A README is fetched unasked, so its preview is capped. */
const README_PREVIEW_BYTES = 512 * 1024;
const README = /^readme(\.(md|markdown|txt))?$/i;

function Readme({ browse, pin, root, parent, entries }: { browse: SourceBrowser; pin: SourcePin; root: string; parent: Uint8Array; entries: TreeEntry[] }) {
  const entry = entries.find((candidate) => candidate.kind === TreeEntryKind.BLOB && README.test(displayBytes(candidate.name)));
  const query = useQuery({
    queryKey: ["readme", pin.repositoryId, entry?.objectId],
    queryFn: async ({ signal }) => (await browse.blob(pin, joinPath([...splitPath(parent), entry!.name]), README_PREVIEW_BYTES, signal)) ?? null,
    enabled: entry !== undefined,
    staleTime: Infinity,
    retry: false,
  });
  if (!entry || query.data === undefined) return null;
  const name = displayBytes(entry.name);
  const text = query.data ? decodeText(query.data) : undefined;
  if (query.data && text === undefined) return null;
  const directory = splitPath(parent).map(displayBytes);
  const resolve = (relativePath: string) => {
    const parts = resolveRelative(directory, relativePath);
    return parts ? sourceUrl(root, pin.refName, new TextEncoder().encode(parts.join("/"))) : undefined;
  };
  return (
    <Panel>
      <div className="flex items-center gap-2 border-b px-4 py-2.5 text-sm text-muted-foreground">
        <BookOpen aria-hidden="true" className="size-4" />
        {name}
      </div>
      <div className="mx-auto max-w-3xl px-6 py-8">
        {text === undefined ? (
          <p className="text-sm text-muted-foreground">This README is too large to preview. Open the file to read it.</p>
        ) : /\.txt$/i.test(name) || !name.includes(".") ? (
          <pre className="font-mono text-[13px] leading-6 whitespace-pre-wrap">{text}</pre>
        ) : (
          <Markdown text={text} resolve={resolve} />
        )}
      </div>
    </Panel>
  );
}

function tryDecodePath(encoded: string | null) {
  try {
    return { valid: true as const, path: decodePath(encoded) };
  } catch {
    return { valid: false as const, path: new Uint8Array() };
  }
}

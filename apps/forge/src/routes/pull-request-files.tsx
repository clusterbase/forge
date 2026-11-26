import { Code, ConnectError } from "@connectrpc/connect";
import { useQueries, useQuery } from "@tanstack/react-query";
import { ChevronRight, Columns2, FileCode2, Rows3 } from "lucide-react";
import { useMemo, useState, type ReactNode } from "react";
import { Link } from "react-router";
import { revisionOf, type ChangeApi } from "@/api/changes";
import { EditorThemePicker, useEditorTheme } from "@/components/code-view";
import { DiffView, useThemeSurface } from "@/components/diff-view";
import { ListSkeleton } from "@/components/page-state";
import { CopyButton, Panel, SearchInput } from "@/components/surface";
import { Button } from "@/components/ui/button";
import type { Change } from "@/gen/cluster/forge/v1/change_pb";
import { PathChangeKind, TreeEntryKind, type PathChange } from "@/gen/cluster/forge/v1/source_pb";
import { saveDiffLayout, savedDiffLayout, type DiffLayout, type EditorTheme } from "@/lib/highlight";
import { countChanges, textPatch } from "@/lib/pull-request";
import { repositoryPath } from "@/lib/repository";
import { displayBytes, encodePath, sourceUrl } from "@/lib/source-path";
import { cn } from "@/lib/utils";
import { useRepository } from "./repository-layout";

/** Files past this many stay collapsed until opened, so a huge change cannot start a flood of reads. */
const AUTO_EXPAND_FILES = 10;

const KIND = {
  [PathChangeKind.ADDED]: { label: "Added", letter: "A", tone: "text-success" },
  [PathChangeKind.DELETED]: { label: "Deleted", letter: "D", tone: "text-destructive" },
} as Partial<Record<PathChangeKind, { label: string; letter: string; tone: string }>>;
const MODIFIED = { label: "Modified", letter: "M", tone: "text-muted-foreground" };

/** The pinned comparison of a pull request's revision; shared by the tab count and the file list. */
export function useComparison(api: ChangeApi, change: Change, queryKey: readonly unknown[]) {
  return useQuery({
    queryKey,
    queryFn: ({ signal }) => api.compare(change, signal),
    retry: false,
  });
}

function isSubmodule(path: PathChange) {
  return path.oldEntry?.kind === TreeEntryKind.COMMIT || path.newEntry?.kind === TreeEntryKind.COMMIT;
}

/** One file's two sides; the page and each file card share it so the card never refetches. */
function fileQuery(api: ChangeApi, change: Change, path: PathChange, queryKey: readonly unknown[]) {
  return {
    queryKey,
    queryFn: ({ signal }: { signal: AbortSignal }) => api.file(change, path, signal),
    retry: false,
    // Both sides are pinned to commits, so a loaded or failed read stands until asked again.
    staleTime: Infinity,
    retryOnMount: false,
  };
}

export function PullRequestFiles({
  api,
  change,
  queryKey,
  reviewHref,
}: {
  api: ChangeApi;
  change: Change;
  queryKey: readonly unknown[];
  reviewHref?: string;
}) {
  const query = useComparison(api, change, queryKey);
  const [theme, setTheme] = useEditorTheme();
  const [layout, setLayout] = useState(savedDiffLayout);
  const [filter, setFilter] = useState("");
  // A Map, because the keys come from repository paths and must not meet Object.prototype.
  const [open, setOpen] = useState<ReadonlyMap<string, boolean>>(new Map());
  const setOpenFor = (id: string, value: boolean) => setOpen((current) => new Map(current).set(id, value));
  const [viewed, setViewed] = useState<ReadonlySet<string>>(new Set());
  const files = useMemo(
    () => (query.data?.changes ?? []).map((path, index) => ({ path, index, id: encodePath(path.path), name: displayBytes(path.path) })),
    [query.data],
  );

  // The first files arrive in any order; holding the list until they have all
  // settled reveals it once instead of growing card by card.
  const eager = useQueries({
    queries: files
      .filter((file) => file.index < AUTO_EXPAND_FILES && !isSubmodule(file.path))
      .map((file) => fileQuery(api, change, file.path, [...queryKey, file.id])),
  });
  const surface = useThemeSurface(theme);

  if (query.isPending) return <ListSkeleton rows={3} />;
  if (query.isError) {
    const code = ConnectError.from(query.error).code;
    return (
      <Panel role="alert" className="space-y-3 p-5 text-sm text-muted-foreground">
        <p>
          {code === Code.FailedPrecondition || code === Code.NotFound
            ? "The pinned source is no longer available at its recorded refs. Refresh the pull request to load its current revision. Merged or deleted refs may no longer expose this diff."
            : ConnectError.from(query.error).rawMessage}
        </p>
        <Button variant="outline" onClick={() => void query.refetch()}>
          Retry files
        </Button>
      </Panel>
    );
  }
  if (files.length === 0) return <p className="text-sm text-muted-foreground">No changed files.</p>;
  if (!surface || eager.some((file) => file.isPending)) return <ListSkeleton rows={3} />;

  const needle = filter.trim().toLowerCase();
  const shown = needle ? files.filter((file) => file.name.toLowerCase().includes(needle)) : files;
  const isOpen = (file: (typeof files)[number]) => open.get(file.id) ?? file.index < AUTO_EXPAND_FILES;
  const chooseLayout = (next: DiffLayout) => {
    saveDiffLayout(next);
    setLayout(next);
  };
  const jump = (file: (typeof files)[number]) => {
    setOpenFor(file.id, true);
    document.getElementById(anchor(file.index))?.scrollIntoView({ block: "start" });
  };
  const markViewed = (id: string, done: boolean) => {
    const next = new Set(viewed);
    if (done) next.add(id);
    else next.delete(id);
    setViewed(next);
    setOpenFor(id, !done);
  };

  return (
    <div className="lg:grid lg:grid-cols-[16rem_minmax(0,1fr)] lg:gap-6">
      <aside className="hidden space-y-2 self-start lg:sticky lg:top-27 lg:block lg:max-h-[calc(100svh-8rem)] lg:overflow-y-auto">
        <SearchInput label="Filter changed files" placeholder="Filter files" value={filter} onChange={(event) => setFilter(event.target.value)} />
        <nav aria-label="Changed files">
          {shown.map((file) => {
            const parts = file.name.split("/");
            const kind = KIND[file.path.kind] ?? MODIFIED;
            return (
              <button
                key={file.id}
                type="button"
                title={file.name}
                className={cn("flex h-7 w-full items-center gap-2 rounded-md px-2 text-left text-[13px] hover:bg-accent/60", viewed.has(file.id) && "opacity-50")}
                onClick={() => jump(file)}
              >
                <span aria-hidden="true" className={cn("w-3 shrink-0 font-mono text-[11px] font-medium", kind.tone)}>{kind.letter}</span>
                <span className="flex min-w-0 flex-1">
                  {parts.length > 1 ? <span className="min-w-0 shrink-[100] truncate text-muted-foreground">{parts.slice(0, -1).join("/")}/</span> : null}
                  <span className="min-w-0 truncate">{parts.at(-1)}</span>
                </span>
              </button>
            );
          })}
          {shown.length === 0 ? <p className="px-2 py-1.5 text-[13px] text-muted-foreground">No matching files.</p> : null}
        </nav>
      </aside>
      <div className="min-w-0 space-y-3">
        <div className="flex flex-wrap items-center gap-2">
          <p className="mr-auto text-sm text-muted-foreground">
            <span className="font-medium text-foreground">
              {files.length} {files.length === 1 ? "file" : "files"} changed
            </span>
            {" · "}
            {viewed.size} of {files.length} viewed
          </p>
          <div role="group" aria-label="Diff layout" className="flex rounded-lg border p-0.5">
            <LayoutButton active={layout === "unified"} label="Unified" icon={<Rows3 />} onClick={() => chooseLayout("unified")} />
            <LayoutButton active={layout === "split"} label="Split" icon={<Columns2 />} onClick={() => chooseLayout("split")} />
          </div>
          <EditorThemePicker theme={theme} onChange={setTheme} />
          {reviewHref ? (
            <Button asChild variant="success" size="sm">
              <Link to={reviewHref}>Review changes</Link>
            </Button>
          ) : null}
        </div>
        {shown.map((file) => (
          <FileDiff
            key={file.id}
            api={api}
            change={change}
            path={file.path}
            name={file.name}
            anchor={anchor(file.index)}
            queryKey={[...queryKey, file.id]}
            expanded={isOpen(file)}
            onToggle={() => setOpenFor(file.id, !isOpen(file))}
            viewed={viewed.has(file.id)}
            onViewed={(done) => markViewed(file.id, done)}
            layout={layout}
            theme={theme}
          />
        ))}
      </div>
    </div>
  );
}

function anchor(index: number) {
  return `file-${index}`;
}

function LayoutButton({ active, label, icon, onClick }: { active: boolean; label: string; icon: ReactNode; onClick: () => void }) {
  return (
    <button
      type="button"
      aria-pressed={active}
      className={cn(
        "flex h-6 items-center gap-1.5 rounded-md px-2 text-xs transition-colors [&_svg]:size-3.5",
        active ? "bg-accent font-medium text-accent-foreground" : "text-muted-foreground hover:text-foreground",
      )}
      onClick={onClick}
    >
      {icon}
      {label}
    </button>
  );
}

function FileDiff({
  api,
  change,
  path,
  name,
  anchor,
  queryKey,
  expanded,
  onToggle,
  viewed,
  onViewed,
  layout,
  theme,
}: {
  api: ChangeApi;
  change: Change;
  path: PathChange;
  name: string;
  anchor: string;
  queryKey: readonly unknown[];
  expanded: boolean;
  onToggle: () => void;
  viewed: boolean;
  onViewed: (viewed: boolean) => void;
  layout: DiffLayout;
  theme: EditorTheme;
}) {
  const repository = useRepository();
  const submodule = isSubmodule(path);
  const query = useQuery({ ...fileQuery(api, change, path, queryKey), enabled: expanded && !submodule });
  const patch = useMemo(() => (query.data ? textPatch(query.data.oldBytes, query.data.newBytes) : undefined), [query.data]);
  const counts = patch?.kind === "text" ? countChanges(patch.patch) : undefined;
  const kind = KIND[path.kind] ?? MODIFIED;

  let content: ReactNode = null;
  if (!expanded) {
    // Collapsed: the header alone.
  } else if (submodule) {
    content = (
      <p className="border-t px-4 py-3 font-mono text-xs break-all text-muted-foreground">
        Submodule {path.oldEntry?.objectId || "absent"} → {path.newEntry?.objectId || "absent"}
      </p>
    );
  } else if (query.isPending) {
    content = <p className="border-t p-4 text-sm text-muted-foreground">Loading diff…</p>;
  } else if (query.isError) {
    content = (
      <div role="alert" className="space-y-2 border-t p-4 text-sm text-muted-foreground">
        <p>{ConnectError.from(query.error).rawMessage}</p>
        <Button variant="outline" onClick={() => void query.refetch()}>
          Retry diff
        </Button>
      </div>
    );
  } else if (patch?.kind === "binary") {
    content = <p className="border-t p-4 text-sm text-muted-foreground">Binary or non-UTF-8 file; no inline text diff.</p>;
  } else if (patch?.kind === "complex") {
    content = (
      <p className="border-t p-4 text-sm text-muted-foreground">
        Diff exceeds the inline complexity limit. Review this file with Git locally.
      </p>
    );
  } else if (patch?.kind === "text" && patch.patch.hunks.length === 0) {
    content = <p className="border-t p-4 text-sm text-muted-foreground">No text changes.</p>;
  } else if (patch?.kind === "text") {
    content = <DiffView name={name} oldText={patch.oldText} newText={patch.newText} layout={layout} theme={theme} />;
  }

  return (
    <article id={anchor} aria-label={name} className="scroll-mt-28 overflow-hidden rounded-xl border bg-card">
      <div className="flex items-center gap-2 pr-2">
        <button
          type="button"
          className="flex min-w-0 flex-1 items-center gap-2 py-2.5 pl-4 text-left text-sm"
          aria-expanded={expanded}
          onClick={onToggle}
        >
          <ChevronRight aria-hidden="true" className={cn("size-4 shrink-0 text-muted-foreground transition-transform", expanded && "rotate-90")} />
          <span className={cn("min-w-0 font-mono text-[13px] break-all", viewed && "text-muted-foreground")}>{name}</span>
        </button>
        {path.oldEntry && path.newEntry && path.oldEntry.mode !== path.newEntry.mode ? (
          <span className="shrink-0 font-mono text-xs text-muted-foreground">
            {path.oldEntry.mode.toString(8)} → {path.newEntry.mode.toString(8)}
          </span>
        ) : null}
        {counts ? (
          <span className="shrink-0 font-mono text-xs">
            <span className="text-success">+{counts.additions}</span> <span className="text-destructive">−{counts.deletions}</span>
          </span>
        ) : null}
        <span className={cn("shrink-0 text-xs", kind.tone)}>{kind.label}</span>
        <CopyButton value={name} label={`Copy path ${name}`} />
        {path.newEntry && !submodule ? (
          <Button asChild variant="ghost" size="icon-sm" className="text-muted-foreground">
            <Link
              to={sourceUrl(repositoryPath(repository.owner, repository.name), revisionOf(change).headRefName, path.path)}
              aria-label={`View ${name}`}
              title="View file"
            >
              <FileCode2 />
            </Link>
          </Button>
        ) : null}
        <label className="flex h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-md border px-2 text-xs text-muted-foreground has-checked:bg-accent has-checked:text-accent-foreground">
          <input type="checkbox" className="accent-current" checked={viewed} onChange={(event) => onViewed(event.target.checked)} />
          Viewed
        </label>
      </div>
      {content}
    </article>
  );
}

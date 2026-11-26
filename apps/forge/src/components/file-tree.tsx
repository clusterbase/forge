import { useQuery } from "@tanstack/react-query";
import { ChevronRight, File, FileSymlink, FileTerminal, Folder, FolderGit2, FolderOpen } from "lucide-react";
import { useEffect, useState } from "react";
import { Link } from "react-router";
import type { SourceBrowser, SourcePin } from "@/api/source";
import { TreeEntryKind, type TreeEntry } from "@/gen/cluster/forge/v1/source_pb";
import { displayBytes, encodePath, joinPath, sourceUrl, splitPath } from "@/lib/source-path";
import { cn } from "@/lib/utils";

export function entryIcon(entry: TreeEntry, open = false) {
  if (entry.kind === TreeEntryKind.TREE) return open ? FolderOpen : Folder;
  if (entry.kind === TreeEntryKind.COMMIT) return FolderGit2;
  if (entry.mode === 0o120000) return FileSymlink;
  if (entry.mode === 0o100755) return FileTerminal;
  return File;
}

const TONES: [pattern: RegExp, tone: string][] = [
  [/\.(tsx?|mts|cts)$/i, "text-sky-500"],
  [/\.(jsx?|mjs|cjs)$/i, "text-amber-500"],
  [/\.(rs|toml)$/i, "text-orange-500"],
  [/\.(json|ya?ml|lock)$/i, "text-rose-400"],
  [/\.(md|mdx|markdown|txt)$/i, "text-muted-foreground"],
  [/\.(css|scss|html?)$/i, "text-violet-400"],
  [/\.(py|go|sh|proto)$/i, "text-emerald-500"],
  [/^\.git/i, "text-orange-500"],
];

/** A quiet per-language icon tint so a long listing is scannable. */
export function entryTone(entry: TreeEntry) {
  if (entry.kind !== TreeEntryKind.BLOB) return "text-muted-foreground";
  const name = displayBytes(entry.name);
  return TONES.find(([pattern]) => pattern.test(name))?.[1] ?? "text-muted-foreground";
}

export function sortEntries(entries: TreeEntry[]) {
  return [...entries].sort((a, b) => Number(b.kind === TreeEntryKind.TREE) - Number(a.kind === TreeEntryKind.TREE));
}

function ancestorKeys(path: Uint8Array) {
  const parts = splitPath(path);
  return parts.map((_, index) => encodePath(joinPath(parts.slice(0, index + 1))));
}

/** Lazily expanding directory tree pinned to one published commit. */
export function FileTree({ browse, pin, root, current }: { browse: SourceBrowser; pin: SourcePin; root: string; current: Uint8Array }) {
  const currentKey = encodePath(current);
  const [expanded, setExpanded] = useState(() => new Set(ancestorKeys(current)));
  useEffect(() => {
    setExpanded((previous) => new Set([...previous, ...ancestorKeys(current)]));
    // Only a navigation should reveal ancestors; `current` is a fresh array each render.
  }, [currentKey]);
  const toggle = (key: string) =>
    setExpanded((previous) => {
      const next = new Set(previous);
      if (!next.delete(key)) next.add(key);
      return next;
    });

  return (
    <nav aria-label="Files" className="text-sm">
      <Level browse={browse} pin={pin} root={root} parent={new Uint8Array()} depth={0} currentKey={currentKey} expanded={expanded} toggle={toggle} />
    </nav>
  );
}

function Level({
  browse,
  pin,
  root,
  parent,
  depth,
  currentKey,
  expanded,
  toggle,
}: {
  browse: SourceBrowser;
  pin: SourcePin;
  root: string;
  parent: Uint8Array;
  depth: number;
  currentKey: string;
  expanded: Set<string>;
  toggle: (key: string) => void;
}) {
  const query = useQuery({
    queryKey: ["tree", pin.repositoryId, pin.commitId, encodePath(parent)],
    queryFn: ({ signal }) => browse.tree(pin, parent, signal),
    staleTime: Infinity,
    retry: false,
  });
  const indent = { paddingLeft: `${depth * 12 + 8}px` };
  if (query.isPending) return depth > 0 ? <p style={indent} className="py-1 text-xs text-muted-foreground">Loading…</p> : null;
  if (query.isError) return <p style={indent} className="py-1 text-xs text-muted-foreground">Files are unavailable.</p>;

  return (
    <ul>
      {sortEntries(query.data).map((entry) => {
        const path = joinPath([...splitPath(parent), entry.name]);
        const key = encodePath(path);
        const directory = entry.kind === TreeEntryKind.TREE;
        const open = directory && expanded.has(key);
        const Icon = entryIcon(entry, open);
        const label = displayBytes(entry.name);
        const row = cn(
          "flex h-7 w-full items-center gap-1.5 rounded-md pr-2 text-left text-muted-foreground transition-colors hover:bg-accent/60 hover:text-foreground",
          key === currentKey && "bg-accent text-accent-foreground",
        );
        const content = (
          <>
            <ChevronRight aria-hidden="true" className={cn("size-3.5 shrink-0 transition-transform", open && "rotate-90", !directory && "invisible")} />
            <Icon aria-hidden="true" className={cn("size-4 shrink-0", entryTone(entry))} />
            <span className="truncate">{label}</span>
          </>
        );
        return (
          <li key={key}>
            {entry.kind === TreeEntryKind.COMMIT ? (
              <span style={indent} className={row}>{content}</span>
            ) : (
              <Link
                to={sourceUrl(root, pin.refName, path)}
                style={indent}
                className={row}
                aria-expanded={directory ? open : undefined}
                onClick={directory ? () => toggle(key) : undefined}
              >
                {content}
              </Link>
            )}
            {open ? (
              <Level browse={browse} pin={pin} root={root} parent={path} depth={depth + 1} currentKey={currentKey} expanded={expanded} toggle={toggle} />
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}

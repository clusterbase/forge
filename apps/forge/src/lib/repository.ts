import type { Repository } from "@/gen/cluster/forge/v1/repository_pb";

export function repositoryPath(owner: string, name: string) {
  return `/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`;
}

export function branchName(refName: string) {
  return refName.replace(/^refs\/heads\//, "");
}

export function cloneUrl(repository: Pick<Repository, "owner" | "name">) {
  return `${window.location.origin}/${repository.owner}/${repository.name}.git`;
}

export function shortCommit(commitId: string) {
  return commitId.slice(0, 7);
}

/** Git timestamps are attacker-chosen and can fall outside the representable Date range. */
export function dateFromUnixSeconds(seconds: bigint | number) {
  const date = new Date(Number(seconds) * 1000);
  return Number.isFinite(date.getTime()) ? date : undefined;
}

export function formatUnixSeconds(seconds: bigint | number) {
  const date = dateFromUnixSeconds(seconds);
  return date ? new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" }).format(date) : "Unknown date";
}

const AGE_UNITS: [limit: number, seconds: number, suffix: string][] = [
  [3_600, 60, "m"],
  [86_400, 3_600, "h"],
  [2_592_000, 86_400, "d"],
  [31_536_000, 2_592_000, "mo"],
  [Infinity, 31_536_000, "y"],
];

/** Compact age such as "3d ago"; the exact time belongs in a tooltip. */
export function timeAgo(seconds: bigint | number, now = Date.now()) {
  const elapsed = Math.floor(now / 1000) - Number(seconds);
  if (elapsed < 60) return "just now";
  const [, unit, suffix] = AGE_UNITS.find(([limit]) => elapsed < limit)!;
  return `${Math.floor(elapsed / unit)}${suffix} ago`;
}

export function formatBytes(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

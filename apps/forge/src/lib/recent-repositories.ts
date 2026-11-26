const KEY = "forge.recent-repositories";
const LIMIT = 3;

interface RecentRepository {
  owner: string;
  name: string;
}

export function recentRepositories(): RecentRepository[] {
  try {
    const value: unknown = JSON.parse(window.localStorage.getItem(KEY) ?? "[]");
    if (!Array.isArray(value)) return [];
    return value
      .filter((entry): entry is RecentRepository => typeof entry?.owner === "string" && typeof entry?.name === "string")
      .slice(0, LIMIT);
  } catch {
    return [];
  }
}

/** Recently viewed names belong to the signed-in account; drop them when it signs out. */
export function forgetRecentRepositories() {
  try {
    window.localStorage.removeItem(KEY);
  } catch {
    // Nothing was stored.
  }
}

export function rememberRepository(owner: string, name: string) {
  const rest = recentRepositories().filter((entry) => entry.owner !== owner || entry.name !== name);
  try {
    window.localStorage.setItem(KEY, JSON.stringify([{ owner, name }, ...rest].slice(0, LIMIT)));
  } catch {
    // Storage is a convenience; browsing works without it.
  }
}

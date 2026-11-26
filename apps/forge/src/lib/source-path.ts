/** Byte-preserving Git path helpers shared by source browsing and diffs. */

export function displayBytes(bytes: Uint8Array) {
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return [...bytes].map((byte) => byte >= 0x20 && byte <= 0x7e ? String.fromCharCode(byte) : `\\x${byte.toString(16).padStart(2, "0")}`).join("");
  }
}

export function encodePath(path: Uint8Array) {
  if (path.length === 0) return "";
  let binary = "";
  for (const byte of path) binary += String.fromCharCode(byte);
  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

export function decodePath(encoded: string | null) {
  if (!encoded) return new Uint8Array();
  if (!/^[A-Za-z0-9_-]+$/.test(encoded)) throw new Error("invalid base64url path");
  const binary = atob(encoded.replaceAll("-", "+").replaceAll("_", "/"));
  return Uint8Array.from(binary, (character) => character.charCodeAt(0));
}

export function splitPath(path: Uint8Array) {
  if (path.length === 0) return [];
  const parts: Uint8Array[] = [];
  let start = 0;
  path.forEach((byte, index) => {
    if (byte === 0x2f) { parts.push(path.slice(start, index)); start = index + 1; }
  });
  parts.push(path.slice(start));
  return parts;
}

export function joinPath(parts: Uint8Array[]) {
  const length = parts.reduce((sum, part) => sum + part.length, Math.max(0, parts.length - 1));
  const path = new Uint8Array(length);
  let offset = 0;
  parts.forEach((part, index) => { if (index > 0) path[offset++] = 0x2f; path.set(part, offset); offset += part.length; });
  return path;
}

export function parentPath(path: Uint8Array) {
  return joinPath(splitPath(path).slice(0, -1));
}

export function sourceUrl(root: string, refName: string, path: Uint8Array) {
  const query = new URLSearchParams({ ref: refName });
  if (path.length > 0) query.set("path", encodePath(path));
  return `${root}?${query}`;
}

/** Resolves a README-relative link against its directory; undefined when it escapes the repository. */
export function resolveRelative(directory: string[], relativePath: string) {
  const parts = relativePath.startsWith("/") ? [] : [...directory];
  for (const segment of relativePath.split("/")) {
    if (segment === "" || segment === ".") continue;
    if (segment === "..") {
      if (parts.length === 0) return undefined;
      parts.pop();
    } else {
      parts.push(decodeURIComponentSafe(segment));
    }
  }
  return parts;
}

function decodeURIComponentSafe(value: string) {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

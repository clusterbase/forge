import { expect, test } from "vitest";
import { decodePath, displayBytes, encodePath, resolveRelative } from "./source-path";

test("source URL paths round-trip arbitrary Git bytes", () => {
  const path = new Uint8Array([0x64, 0x6f, 0x63, 0x73, 0x2f, 0xff]);
  expect(decodePath(encodePath(path))).toEqual(path);
  expect(displayBytes(path)).toBe("docs/\\xff");
});

test("README links resolve inside the repository or not at all", () => {
  expect(resolveRelative(["docs"], "./guide.md")).toEqual(["docs", "guide.md"]);
  expect(resolveRelative(["docs"], "../src/a%20b.rs")).toEqual(["src", "a b.rs"]);
  expect(resolveRelative(["docs"], "/LICENSE")).toEqual(["LICENSE"]);
  expect(resolveRelative([], "../outside")).toBeUndefined();
});

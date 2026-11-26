import { expect, test } from "vitest";
import { Code, ConnectError } from "@connectrpc/connect";
import { mergeFailure, textPatch } from "./pull-request";

const encoder = new TextEncoder();
test.each([
  ["a\n", "\uFEFFa\n", "+\uFEFFa"],
  ["\uFEFFa\n", "a\n", "-\uFEFFa"],
])("BOM-only edits produce a diff", (oldText, newText, changedLine) => {
  const result = textPatch(encoder.encode(oldText), encoder.encode(newText));
  expect(result.kind).toBe("text");
  if (result.kind !== "text") throw new Error("expected a text diff");
  expect(result.patch.hunks.flatMap((hunk) => hunk.lines)).toContain(
    changedLine,
  );
});

test.each([
  [Code.PermissionDenied, "internal details", "You need write access"],
  [
    Code.FailedPrecondition,
    "protected ref requires more current unblocked approvals",
    "protected branch needs more current approvals",
  ],
  [
    Code.FailedPrecondition,
    "change dependencies must land first",
    "dependencies first",
  ],
  [
    Code.FailedPrecondition,
    "change revision is stale",
    "This revision is stale",
  ],
  [
    Code.FailedPrecondition,
    "branches conflict or have no common ancestor; resolve locally and push a new revision",
    "Resolve conflicts locally",
  ],
  [Code.Unavailable, "<html>proxy failure</html>", "could not be confirmed"],
])("landing failure %s/%s is a safe human sentence", (code, message, copy) => {
  const text = mergeFailure(new ConnectError(message, code));
  expect(text).toContain(copy);
  expect(text).not.toContain("<html>");
  expect(text).not.toContain("internal details");
});

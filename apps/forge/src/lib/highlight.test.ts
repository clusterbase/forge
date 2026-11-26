import { expect, test } from "vitest";
import { HIGHLIGHT_LIMIT_CHARS, highlight, languageFor, savedEditorTheme, saveEditorTheme } from "./highlight";

test("maps file names to grammars and leaves unknown files plain", async () => {
  expect(await languageFor("page.tsx")).toBe("tsx");
  expect(await languageFor("eslint.config.mjs")).toBe("javascript");
  expect(await languageFor("Dockerfile")).toBe("docker");
  expect(await languageFor("lib.rs")).toBe("rust");
  expect(await languageFor("LICENSE")).toBeUndefined();
  expect(await languageFor("notes.unknownext")).toBeUndefined();
});

test("colours tokens line by line and carries the chosen theme's surface", async () => {
  const result = await highlight("const a = 1;\n// note\n", "a.ts", "dracula", true);
  expect(result?.background).toBe("#282A36");
  expect(result?.lines[0].map((token) => token.content).join("")).toBe("const a = 1;");
  expect(result?.lines[0][0]).toMatchObject({ content: "const", color: "#FF79C6" });
  expect(result?.lines[1][0].italic).toBe(false);
});

test("auto follows the app surface instead of a theme background", async () => {
  const result = await highlight("x = 1\n", "a.py", "auto", false);
  expect(result?.background).toBeUndefined();
  expect(result?.lines[0][0].color).toBeDefined();
});

test("oversized files are not highlighted", async () => {
  expect(await highlight("a".repeat(HIGHLIGHT_LIMIT_CHARS + 1), "a.ts", "auto", true)).toBeUndefined();
});

test("remembers a valid theme choice and ignores a corrupt one", () => {
  saveEditorTheme("nord");
  expect(savedEditorTheme()).toBe("nord");
  window.localStorage.setItem("forge.editor-theme", "not-a-theme");
  expect(savedEditorTheme()).toBe("auto");
  window.localStorage.clear();
});

/** Syntax highlighting for the file and diff viewers. Shiki and its grammars load on demand. */

export const EDITOR_THEMES = [
  { id: "auto", label: "Auto" },
  { id: "github-dark-default", label: "GitHub Dark" },
  { id: "github-light-default", label: "GitHub Light" },
  { id: "one-dark-pro", label: "One Dark Pro" },
  { id: "tokyo-night", label: "Tokyo Night" },
  { id: "dracula", label: "Dracula" },
  { id: "nord", label: "Nord" },
  { id: "catppuccin-mocha", label: "Catppuccin Mocha" },
  { id: "rose-pine", label: "Rosé Pine" },
  { id: "vitesse-dark", label: "Vitesse Dark" },
  { id: "catppuccin-latte", label: "Catppuccin Latte" },
  { id: "solarized-light", label: "Solarized Light" },
] as const;

export type EditorTheme = (typeof EDITOR_THEMES)[number]["id"];

const THEME_KEY = "forge.editor-theme";

export function savedEditorTheme(): EditorTheme {
  try {
    const saved = window.localStorage.getItem(THEME_KEY);
    return EDITOR_THEMES.find((theme) => theme.id === saved)?.id ?? "auto";
  } catch {
    return "auto";
  }
}

export function saveEditorTheme(theme: EditorTheme) {
  try {
    window.localStorage.setItem(THEME_KEY, theme);
  } catch {
    // The choice still applies for this visit.
  }
}

const LAYOUT_KEY = "forge.diff-layout";

export type DiffLayout = "unified" | "split";

export function savedDiffLayout(): DiffLayout {
  try {
    return window.localStorage.getItem(LAYOUT_KEY) === "split" ? "split" : "unified";
  } catch {
    return "unified";
  }
}

export function saveDiffLayout(layout: DiffLayout) {
  try {
    window.localStorage.setItem(LAYOUT_KEY, layout);
  } catch {
    // The choice still applies for this visit.
  }
}

/** Larger files render as plain text so the page stays responsive. */
export const HIGHLIGHT_LIMIT_CHARS = 256 * 1024;

const FILENAMES: Record<string, string> = {
  dockerfile: "docker",
  makefile: "make",
  "cargo.lock": "toml",
  ".gitignore": "shellscript",
  ".gitattributes": "shellscript",
  ".env": "dotenv",
};

const EXTENSIONS: Record<string, string> = {
  mjs: "javascript",
  cjs: "javascript",
  h: "c",
  hpp: "cpp",
  htm: "html",
  yml: "yaml",
  tf: "terraform",
  lock: "json",
};

export interface HighlightedToken {
  content: string;
  color?: string;
  italic: boolean;
  bold: boolean;
}

export interface Highlighted {
  lines: HighlightedToken[][];
  /** Theme colours; absent for "auto", which sits on the app surface. */
  background?: string;
  foreground?: string;
}

/** One highlighter for the session; the JavaScript regex engine avoids shipping a WASM runtime. */
async function createShared() {
  const { createHighlighter, createJavaScriptRegexEngine } = await import("shiki");
  return createHighlighter({ themes: [], langs: [], engine: createJavaScriptRegexEngine({ forgiving: true }) });
}

let shared: ReturnType<typeof createShared> | undefined;

/** Shiki language id for a file name, or undefined when it should stay plain. */
export async function languageFor(name: string) {
  const lower = name.toLowerCase();
  const extension = lower.includes(".") ? lower.slice(lower.lastIndexOf(".") + 1) : "";
  const candidate = FILENAMES[lower] ?? EXTENSIONS[extension] ?? extension;
  if (!candidate) return undefined;
  const { bundledLanguagesInfo } = await import("shiki");
  return bundledLanguagesInfo.find((language) => language.id === candidate || language.aliases?.includes(candidate))?.id;
}

function resolveTheme(theme: EditorTheme, dark: boolean) {
  return theme === "auto" ? (dark ? "github-dark-default" : "github-light-default") : theme;
}

export interface ThemeSurface {
  /** The concrete Shiki theme; "auto" resolves to GitHub's for the app's mode. */
  name: string;
  type: "dark" | "light";
  /** Theme colours; absent for "auto", which sits on the app surface. */
  background?: string;
  foreground?: string;
}

/** The colours a viewer needs to paint its own surface to match `theme`. */
export async function themeSurface(theme: EditorTheme, dark: boolean): Promise<ThemeSurface> {
  const name = resolveTheme(theme, dark);
  if (theme === "auto") return { name, type: dark ? "dark" : "light" };
  const highlighter = await (shared ??= createShared());
  await highlighter.loadTheme(name as never);
  const loaded = highlighter.getTheme(name);
  return { name, type: loaded.type === "light" ? "light" : "dark", background: loaded.bg, foreground: loaded.fg };
}

export async function highlight(text: string, name: string, theme: EditorTheme, dark: boolean): Promise<Highlighted | undefined> {
  if (text.length > HIGHLIGHT_LIMIT_CHARS) return undefined;
  const lang = await languageFor(name);
  if (!lang) return undefined;
  const resolved = resolveTheme(theme, dark);
  const highlighter = await (shared ??= createShared());
  await Promise.all([highlighter.loadLanguage(lang as never), highlighter.loadTheme(resolved)]);
  const result = highlighter.codeToTokens(text, { lang: lang as never, theme: resolved });
  return {
    lines: result.tokens.map((line) =>
      line.map((token) => ({
        content: token.content,
        color: token.color,
        italic: ((token.fontStyle ?? 0) & 1) !== 0,
        bold: ((token.fontStyle ?? 0) & 2) !== 0,
      })),
    ),
    background: theme === "auto" ? undefined : result.bg,
    foreground: theme === "auto" ? undefined : result.fg,
  };
}

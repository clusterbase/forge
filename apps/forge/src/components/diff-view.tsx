import { MultiFileDiff } from "@pierre/diffs/react";
import { useEffect, useMemo, useState, type CSSProperties } from "react";
import { useDarkMode } from "@/components/code-view";
import { themeSurface, type DiffLayout, type EditorTheme, type ThemeSurface } from "@/lib/highlight";

const surfaces = new Map<string, ThemeSurface>();

/**
 * The surface colours for `theme`, undefined while its theme loads. Results are
 * kept, so a page that waits for one before showing diffs paints them all at once.
 */
export function useThemeSurface(theme: EditorTheme) {
  const dark = useDarkMode();
  const key = `${theme}:${dark}`;
  const [, setLoaded] = useState(0);
  // A theme that cannot load falls back to the built-in pair for this mount only, so a later visit retries it.
  const [fallback, setFallback] = useState<{ key: string; surface: ThemeSurface }>();
  useEffect(() => {
    if (surfaces.has(key)) return;
    let current = true;
    void themeSurface(theme, dark)
      .then((surface) => {
        surfaces.set(key, surface);
        if (current) setLoaded((count) => count + 1);
      })
      .catch(() => themeSurface("auto", dark).then((surface) => { if (current) setFallback({ key, surface }); }));
    return () => { current = false; };
  }, [dark, key, theme]);
  return surfaces.get(key) ?? (fallback?.key === key ? fallback.surface : undefined);
}

/** A text diff of two versions of one file, rendered by Pierre's diff component. */
export function DiffView({
  name,
  oldText,
  newText,
  layout,
  theme,
}: {
  name: string;
  oldText: string;
  newText: string;
  layout: DiffLayout;
  theme: EditorTheme;
}) {
  const surface = useThemeSurface(theme);
  const oldFile = useMemo(() => ({ name, contents: oldText }), [name, oldText]);
  const newFile = useMemo(() => ({ name, contents: newText }), [name, newText]);
  const options = useMemo(
    () => ({
      theme: surface?.name,
      themeType: surface?.type,
      diffStyle: layout,
      disableFileHeader: true,
      overflow: layout === "split" ? ("wrap" as const) : ("scroll" as const),
    }),
    [layout, surface],
  );
  // The component would set these from a style element, which Forge's content
  // security policy does not allow; style properties set from script are.
  const style = useMemo(() => {
    const background = surface?.background ?? "var(--card)";
    const foreground = surface?.foreground ?? "var(--foreground)";
    return {
      colorScheme: surface?.type,
      backgroundColor: background,
      color: foreground,
      "--diffs-bg": background,
      "--diffs-fg": foreground,
      "--diffs-font-family": "var(--font-mono)",
      "--diffs-font-size": "12px",
      "--diffs-line-height": "20px",
    } as CSSProperties;
  }, [surface]);
  if (!surface) return null;
  return <MultiFileDiff className="block border-t" style={style} oldFile={oldFile} newFile={newFile} options={options} disableWorkerPool />;
}

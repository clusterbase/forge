import { Check, Palette } from "lucide-react";
import { useEffect, useState, useSyncExternalStore } from "react";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { EDITOR_THEMES, highlight, saveEditorTheme, savedEditorTheme, type EditorTheme, type Highlighted, type HighlightedToken } from "@/lib/highlight";

/** Tracks the app's own light/dark class, which follows the system setting. */
export function useDarkMode() {
  return useSyncExternalStore(
    (notify) => {
      const observer = new MutationObserver(notify);
      observer.observe(document.documentElement, { attributes: true, attributeFilter: ["class"] });
      return () => observer.disconnect();
    },
    () => document.documentElement.classList.contains("dark"),
  );
}

export function useEditorTheme() {
  const [theme, setTheme] = useState(savedEditorTheme);
  return [theme, (next: EditorTheme) => { saveEditorTheme(next); setTheme(next); }] as const;
}

export function EditorThemePicker({ theme, onChange }: { theme: EditorTheme; onChange: (theme: EditorTheme) => void }) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="ghost" size="icon-sm" aria-label="Editor theme" title="Editor theme" className="text-muted-foreground">
          <Palette />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-52">
        {EDITOR_THEMES.map((option) => (
          <DropdownMenuItem key={option.id} onSelect={() => onChange(option.id)}>
            <span className="flex-1">{option.label}</span>
            {option.id === theme ? <Check aria-hidden="true" /> : null}
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** Highlights `text` as the file `name`; undefined until ready, and for plain or oversized files. */
function useHighlight(text: string, name: string, theme: EditorTheme) {
  const dark = useDarkMode();
  const [state, setState] = useState<{ input: unknown[]; result?: Highlighted }>();
  useEffect(() => {
    let current = true;
    const input = [text, name, theme, dark];
    void highlight(text, name, theme, dark)
      .then((result) => { if (current) setState({ input, result }); })
      .catch(() => undefined);
    return () => { current = false; };
  }, [dark, name, text, theme]);
  // A result is only ever painted for the exact file and theme it was computed from.
  const fresh = state?.input.every((value, index) => value === [text, name, theme, dark][index]);
  return fresh ? state?.result : undefined;
}

/** One source line: coloured tokens when highlighted, otherwise the plain text. */
function CodeLine({ tokens, text }: { tokens?: HighlightedToken[]; text: string }) {
  if (!tokens) return text;
  return tokens.map((token, position) => (
    <span key={position} style={{ color: token.color, fontStyle: token.italic ? "italic" : undefined, fontWeight: token.bold ? 600 : undefined }}>
      {token.content}
    </span>
  ));
}

/** Numbered source lines; plain immediately, coloured once the grammar has loaded. */
export function CodeView({ name, text, theme }: { name: string; text: string; theme: EditorTheme }) {
  const highlighted = useHighlight(text, name, theme);
  const plain = text.replace(/\n$/, "").split("\n");
  const lines = highlighted && highlighted.lines.length >= plain.length ? highlighted.lines : undefined;
  return (
    <pre
      className="overflow-x-auto py-3 font-mono text-[13px] leading-6 [tab-size:4]"
      style={{ backgroundColor: highlighted?.background, color: highlighted?.foreground }}
    >
      <code>
        {plain.map((line, index) => (
          <span
            key={index}
            data-line={index + 1}
            className="grid grid-cols-[4rem_minmax(0,1fr)] before:pr-5 before:text-right before:opacity-45 before:select-none before:content-[attr(data-line)]"
          >
            <span className="col-start-2 whitespace-pre pr-4">
              <CodeLine tokens={lines?.[index]} text={line} />
            </span>
          </span>
        ))}
      </code>
    </pre>
  );
}

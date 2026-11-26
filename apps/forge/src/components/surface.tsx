import { Check, Copy, Search } from "lucide-react";
import { useState, type ComponentProps, type ReactNode } from "react";
import { NavLink } from "react-router";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { dateFromUnixSeconds, formatUnixSeconds, timeAgo } from "@/lib/repository";
import { cn } from "@/lib/utils";

/** The raised card every list, table, and form sits on. */
export function Panel({ className, ...props }: ComponentProps<"div">) {
  return <div className={cn("overflow-hidden rounded-xl border bg-card", className)} {...props} />;
}

/** The centred column every non-code page sits in. */
export function pageClass(className?: string) {
  return cn("mx-auto w-full max-w-5xl px-6 py-8", className);
}

export function Page({ className, ...props }: ComponentProps<"div">) {
  return <div className={pageClass(className)} {...props} />;
}

export function SectionTitle({ className, ...props }: ComponentProps<"h2">) {
  return <h2 className={cn("text-sm font-medium", className)} {...props} />;
}

export const selectClass =
  "select-chevron h-9 w-full appearance-none rounded-lg border border-input bg-background pr-9 pl-3 text-sm outline-none focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50 disabled:opacity-50";

export function pillClass(active: boolean) {
  return cn(
    "flex h-7 items-center gap-1.5 rounded-lg px-2.5 text-sm transition-colors [&_svg]:size-3.5",
    active ? "bg-accent font-medium text-accent-foreground" : "text-muted-foreground hover:bg-accent/60 hover:text-foreground",
  );
}

export function PillTab({ to, end = false, icon, children }: { to: string; end?: boolean; icon?: ReactNode; children: ReactNode }) {
  return (
    <NavLink
      to={to}
      end={end}
      className={({ isActive }) =>
        pillClass(isActive)
      }
    >
      {icon}
      {children}
    </NavLink>
  );
}

export function CopyButton({ value, label, className }: { value: string; label: string; className?: string }) {
  const [copied, setCopied] = useState(false);
  const copy = () => {
    void navigator.clipboard?.writeText(value).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    });
  };
  return (
    <Button variant="ghost" size="icon-sm" aria-label={label} title={label} className={cn("text-muted-foreground", className)} onClick={copy}>
      {copied ? <Check className="text-success" /> : <Copy />}
    </Button>
  );
}

/** A read-only value (URL, command) with a copy button; `multiline` keeps line breaks. */
export function CopyField({ value, label, multiline = false }: { value: string; label: string; multiline?: boolean }) {
  return (
    <div className={cn("flex gap-1.5 rounded-lg border bg-background py-1 pr-1 pl-3", multiline ? "items-start" : "items-center")}>
      {multiline ? (
        <pre className="min-w-0 flex-1 overflow-x-auto py-1.5 font-mono text-xs leading-5">{value}</pre>
      ) : (
        <code className="min-w-0 flex-1 truncate font-mono text-xs">{value}</code>
      )}
      <CopyButton value={value} label={label} />
    </div>
  );
}

export function SearchInput({ label, className, ...props }: { label: string } & Omit<ComponentProps<typeof Input>, "aria-label">) {
  return (
    <div className={cn("relative", className)}>
      <Search aria-hidden="true" className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
      <Input aria-label={label} className="pl-8" {...props} />
    </div>
  );
}

export function Avatar({ name, className }: { name: string; className?: string }) {
  const initials = name
    .split(/[\s._-]+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((part) => part[0]!.toUpperCase())
    .join("");
  return (
    <span
      aria-hidden="true"
      className={cn("inline-grid size-6 shrink-0 place-items-center rounded-full bg-muted text-[10px] font-medium text-muted-foreground", className)}
    >
      {initials || "?"}
    </span>
  );
}

export function TimeAgo({ seconds, className }: { seconds: bigint | number; className?: string }) {
  const date = dateFromUnixSeconds(seconds);
  if (!date) return <span className={className}>unknown date</span>;
  return (
    <time dateTime={date.toISOString()} title={formatUnixSeconds(seconds)} className={className}>
      {timeAgo(seconds)}
    </time>
  );
}

/** Quiet, neutral request feedback; red is reserved for destructive actions. */
export function Notice({ className, ...props }: ComponentProps<"div">) {
  return <div className={cn("rounded-lg border bg-muted/40 px-3 py-2 text-sm text-muted-foreground", className)} {...props} />;
}

export function InlineCode({ children }: { children: ReactNode }) {
  return <code className="rounded-md bg-muted px-1.5 py-0.5 font-mono text-xs">{children}</code>;
}

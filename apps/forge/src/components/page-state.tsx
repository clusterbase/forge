import type { ReactNode } from "react";
import { Panel } from "@/components/surface";
import { Skeleton } from "@/components/ui/skeleton";

export function PageState({
  title,
  detail,
  children,
}: {
  title: string;
  detail?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <Panel aria-live="polite" className="flex flex-col items-center justify-center gap-1.5 px-6 py-16 text-center">
      <h1 className="text-sm font-medium">{title}</h1>
      {detail ? <div className="max-w-md text-sm text-muted-foreground">{detail}</div> : null}
      {children ? <div className="mt-3">{children}</div> : null}
    </Panel>
  );
}

export function ListSkeleton({ rows = 6 }: { rows?: number }) {
  return (
    <Panel aria-busy="true" className="divide-y">
      {Array.from({ length: rows }, (_, index) => (
        <div key={index} className="flex items-center justify-between px-4 py-3.5">
          <Skeleton className="h-4 w-48" />
          <Skeleton className="h-4 w-16" />
        </div>
      ))}
    </Panel>
  );
}

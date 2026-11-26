const ANVIL = "M1.5 5.5H22V9.5H19.5C17 9.5 15.5 11 15.5 13V14C15.5 15.2 16.5 16 18 16.5L19.5 17V19.5H5.5V17L7 16.5C8.5 16 9.5 15.2 9.5 14V13C9.5 10.5 6 8.5 1.5 7.5Z";

/** The Forge anvil on its own, drawn in the current text colour. */
export function ForgeGlyph({ className = "size-4" }: { className?: string }) {
  return (
    <svg aria-hidden="true" viewBox="0 0 24 24" fill="currentColor" className={className}>
      <path d={ANVIL} />
    </svg>
  );
}

/** The Forge logo: the anvil on a solid rounded tile. */
export function Mark({ className = "size-6" }: { className?: string }) {
  return (
    <span aria-hidden="true" className={`inline-grid shrink-0 place-items-center rounded-[28%] bg-foreground text-background ${className}`}>
      <ForgeGlyph className="size-[72%]" />
    </span>
  );
}

import { cn } from "cn"

/**
 * The console's one decorative mark: a 6px status LED.
 * `on` = graphite solid (healthy), `bad` = red (disabled/denied),
 * `off` = hollow hairline (not enabled / neutral event).
 */
export function Led({
  tone = "off",
  className,
}: {
  tone?: "on" | "bad" | "off" | "muted"
  className?: string
}) {
  return (
    <span
      aria-hidden
      data-slot="led"
      className={cn(
        "inline-block size-1.5 shrink-0 rounded-full",
        tone === "on" && "bg-foreground",
        tone === "bad" && "bg-destructive",
        tone === "off" && "ring-1 ring-border",
        tone === "muted" && "bg-muted-foreground/40",
        className,
      )}
    />
  )
}

/** Flat patch-panel mark. Monochrome, 20px, no tile, no gradient. */
export function Mark({ className }: { className?: string }) {
  return (
    <svg
      aria-hidden
      viewBox="0 0 20 20"
      fill="none"
      className={cn("size-5 shrink-0 text-foreground", className)}
    >
      <rect x="1.5" y="4.5" width="17" height="11" rx="1.5" stroke="currentColor" strokeOpacity="0.4" />
      <path d="M5.5 4.5v11M10 4.5v11M14.5 4.5v11" stroke="currentColor" strokeOpacity="0.14" />
      <circle cx="3.5" cy="10" r="0.9" fill="currentColor" fillOpacity="0.55" />
      <circle cx="7.75" cy="10" r="0.9" fill="currentColor" fillOpacity="0.55" />
      <circle cx="12.25" cy="10" r="0.9" fill="currentColor" fillOpacity="0.55" />
      <circle cx="16.5" cy="10" r="0.9" fill="currentColor" fillOpacity="0.55" />
    </svg>
  )
}

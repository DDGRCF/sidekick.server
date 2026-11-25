"use client"

import { useMemo, useState } from "react"

import { cn } from "cn"
import { formatDay, formatDayLabel } from "@/lib/format"

export type AuditDay = {
  day_start: number
  total: number
  negative: number
}

const HEIGHT = 136

/**
 * 14-day activity column chart. One series split in two: total events
 * (graphite) with the refusal subset stacked on top (red). This is the audit
 * page's single visual moment, so the bars own the full panel width and the
 * numbers stay quiet above them.
 */
export function ActivityChart({
  days,
  className,
}: {
  days: AuditDay[] | null
  className?: string
}) {
  const [active, setActive] = useState<number | null>(null)

  const { peak, total, negative } = useMemo(() => {
    const list = days ?? []
    return {
      peak: list.reduce((max, d) => Math.max(max, d.total), 0),
      total: list.reduce((sum, d) => sum + d.total, 0),
      negative: list.reduce((sum, d) => sum + d.negative, 0),
    }
  }, [days])

  const hovered = active !== null ? days?.[active] : undefined
  const share = total ? Math.round((negative / total) * 100) : 0
  const bars =
    days ??
    Array.from({ length: 14 }, (_, i) => ({
      day_start: i,
      total: 0,
      negative: 0,
    }))

  return (
    <div className={cn("space-y-3", className)}>
      <div className="flex flex-wrap items-baseline justify-between gap-x-6 gap-y-1 font-mono text-xs text-muted-foreground tabular-nums">
        <div className="flex items-baseline gap-5">
          <span>
            <span className="text-base text-foreground">{total}</span> 事件
          </span>
          <span>
            <span className="text-base text-foreground">{negative}</span> 拒绝 ·{" "}
            {share}%
          </span>
          <span className="hidden sm:inline">峰值 {peak}/天</span>
        </div>
        <span>{hovered ? formatDayLabel(hovered.day_start) : "近 14 天"}</span>
      </div>

      <div
        className="flex items-end gap-1.5 border-b border-border"
        style={{ height: HEIGHT }}
        role="img"
        aria-label="近 14 天审计事件数量"
      >
        {bars.map((day, index) => {
          const scale = peak || 1
          const totalH = day.total
            ? Math.max(4, Math.round((day.total / scale) * (HEIGHT - 6)))
            : 2
          const negativeH = day.negative
            ? Math.max(3, Math.round((day.negative / scale) * (HEIGHT - 6)))
            : 0
          const isActive = active === index
          return (
            <div
              key={day.day_start}
              className={cn(
                "group relative h-full flex-1 transition-colors",
                isActive ? "bg-secondary/70" : "bg-transparent",
              )}
              onMouseEnter={() => setActive(index)}
              onMouseLeave={() => setActive(null)}
              title={`${formatDay(day.day_start)} · ${day.total} 事件 / ${day.negative} 拒绝`}
            >
              <div className="absolute inset-x-0 bottom-0 flex flex-col justify-end">
                <div
                  className={cn(
                    "w-full rounded-t-sm transition-colors",
                    isActive ? "bg-foreground/80" : "bg-foreground/20",
                  )}
                  style={{ height: totalH }}
                >
                  {negativeH > 0 ? (
                    <div
                      className={cn(
                        "w-full rounded-t-sm transition-colors",
                        isActive ? "bg-destructive" : "bg-destructive/60",
                      )}
                      style={{ height: negativeH }}
                    />
                  ) : null}
                </div>
              </div>
            </div>
          )
        })}
      </div>

      <div className="flex justify-between font-mono text-[11px] text-muted-foreground tabular-nums">
        <span>{bars[0] ? formatDay(bars[0].day_start) : ""}</span>
        <span>
          {hovered ? `${hovered.total} 事件 / ${hovered.negative} 拒绝` : "—"}
        </span>
        <span>
          {bars[bars.length - 1]
            ? formatDay(bars[bars.length - 1].day_start)
            : ""}
        </span>
      </div>
    </div>
  )
}

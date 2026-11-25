"use client"

import { useMemo, useState } from "react"

import { cn } from "cn"
import { formatDay, formatDayLabel } from "@/lib/format"

export type AuditDay = {
  day_start: number
  total: number
  negative: number
}

/**
 * 14-day activity histogram. One series split in two: total events (graphite)
 * and the refusal subset (red). Reads as the page's main visual moment.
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

  const height = 56

  return (
    <div className={cn("space-y-2", className)}>
      <div className="flex items-baseline justify-between gap-4">
        <div className="flex items-baseline gap-4 font-mono text-xs text-muted-foreground tabular-nums">
          <span>
            <span className="text-sm text-foreground">{total}</span> 事件
          </span>
          <span>
            <span className="text-sm text-foreground">{negative}</span> 拒绝
          </span>
          <span className="hidden sm:inline">
            <span className="text-sm text-foreground">{peak}</span> 单日峰值
          </span>
        </div>
        <span className="font-mono text-xs text-muted-foreground">
          {active !== null && days?.[active]
            ? `${formatDayLabel(days[active].day_start)} · ${days[active].total} 事件 / ${days[active].negative} 拒绝`
            : "近 14 天"}
        </span>
      </div>

      <div
        className="flex items-end gap-[3px]"
        style={{ height }}
        role="img"
        aria-label="近 14 天审计事件数量"
      >
        {(
          days ??
          Array.from({ length: 14 }, (_, i) => ({
            day_start: i,
            total: 0,
            negative: 0,
          }))
        ).map((day, index) => {
          const scale = peak || 1
          const totalH = day.total
            ? Math.max(2, Math.round((day.total / scale) * height))
            : 1
          const negativeH = day.negative
            ? Math.max(1, Math.round((day.negative / scale) * height))
            : 0
          const isActive = active === index
          return (
            <div
              key={day.day_start}
              className="group relative flex-1"
              onMouseEnter={() => setActive(index)}
              onMouseLeave={() => setActive(null)}
              title={`${formatDay(day.day_start)} · ${day.total} 事件 / ${day.negative} 拒绝`}
            >
              <div
                className={cn(
                  "flex w-full flex-col justify-end overflow-hidden rounded-sm transition-colors",
                  isActive ? "bg-secondary" : "bg-transparent",
                )}
                style={{ height }}
              >
                <div
                  className={cn(
                    "w-full rounded-t-[2px] transition-colors",
                    isActive ? "bg-foreground/70" : "bg-foreground/25",
                  )}
                  style={{ height: totalH }}
                >
                  {negativeH > 0 ? (
                    <div
                      className={cn(
                        "w-full rounded-t-[2px] transition-colors",
                        isActive ? "bg-destructive" : "bg-destructive/70",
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
        <span>{days?.[0] ? formatDay(days[0].day_start) : ""}</span>
        <span>
          {days?.[days.length - 1]
            ? formatDay(days[days.length - 1].day_start)
            : ""}
        </span>
      </div>
    </div>
  )
}

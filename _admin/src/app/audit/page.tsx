"use client"

import { useEffect, useState } from "react"
import { ChevronLeftIcon, ChevronRightIcon, RefreshCwIcon } from "lucide-react"

import { ActivityChart, type AuditDay } from "@/components/activity-chart"
import { AdminShell } from "@/components/admin-shell"
import { Led } from "@/components/led"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Button } from "@/components/ui/button"
import { Skeleton } from "@/components/ui/skeleton"
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table"
import { ApiError, listAudit, listAuditStats, type AuditEvent } from "@/lib/api"
import { dayStart, formatDayLabel, formatStamp, formatTime, shortId } from "@/lib/format"

const PAGE_SIZE = 50

/** Events that end or refuse access. Only these get the red LED. */
const NEGATIVE = new Set([
  "login_denied",
  "account_disabled",
  "device_revoked",
  "device_revoke",
  "refresh_replay",
  "totp_failed",
  "admin_user_patched",
  "device_code_denied",
])

export default function AuditPage() {
  const [events, setEvents] = useState<AuditEvent[] | null>(null)
  const [stats, setStats] = useState<AuditDay[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [page, setPage] = useState(0)
  const [reloadKey, setReloadKey] = useState(0)

  useEffect(() => {
    let alive = true
    listAuditStats(14)
      .then((data) => {
        if (alive) setStats(data)
      })
      .catch(() => {
        // The histogram is supporting detail; a failure must not block the log.
      })
    return () => {
      alive = false
    }
  }, [reloadKey])

  useEffect(() => {
    let alive = true
    listAudit(PAGE_SIZE, page * PAGE_SIZE)
      .then((data) => {
        if (!alive) return
        setEvents(data)
        setError(null)
      })
      .catch((err: unknown) => {
        if (!alive) return
        setEvents([])
        setError(err instanceof ApiError ? err.message : String(err))
      })
    return () => {
      alive = false
    }
  }, [page, reloadKey])

  const hasNext = (events?.length ?? 0) === PAGE_SIZE

  return (
    <AdminShell
      active="/audit/"
      title="审计日志"
      description="登录、配对、设备撤销与管理操作的记录，按时间倒序。每一行是一次已经发生的事实。"
      path="/admin/ui/audit/"
    >
      <section className="rounded-xl bg-card px-5 py-4 ring-1 ring-border">
        <ActivityChart days={stats} />
      </section>

      {error ? (
        <Alert variant="destructive">
          <AlertTitle>无法加载审计日志</AlertTitle>
          <AlertDescription>{error}</AlertDescription>
        </Alert>
      ) : null}

      <div className="overflow-hidden rounded-xl bg-card ring-1 ring-border">
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className="w-32 pl-4 text-xs font-medium text-muted-foreground">
                时间
              </TableHead>
              <TableHead className="w-56 text-xs font-medium text-muted-foreground">
                事件
              </TableHead>
              <TableHead className="text-xs font-medium text-muted-foreground">
                详情
              </TableHead>
              <TableHead className="w-32 text-xs font-medium text-muted-foreground">
                用户
              </TableHead>
              <TableHead className="w-32 pr-4 text-xs font-medium text-muted-foreground">
                IP
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {events === null && !error ? (
              <TableRow className="hover:bg-transparent">
                <TableCell colSpan={5} className="p-4">
                  <div className="flex flex-col gap-2">
                    <Skeleton className="h-4 w-full" />
                    <Skeleton className="h-4 w-full" />
                    <Skeleton className="h-4 w-2/3" />
                  </div>
                </TableCell>
              </TableRow>
            ) : events && events.length === 0 ? (
              <TableRow className="hover:bg-transparent">
                <TableCell
                  colSpan={5}
                  className="h-24 text-center font-mono text-xs text-muted-foreground"
                >
                  这一页没有记录
                </TableCell>
              </TableRow>
            ) : (
              (events ?? []).map((event, index, all) => {
                const day = dayStart(event.ts)
                const prev = index > 0 ? dayStart(all[index - 1].ts) : null
                const dayTotal = all.filter(
                  (e) => dayStart(e.ts) === day,
                ).length
                const showDay = day !== prev && dayTotal > 1
                return [
                  showDay ? (
                    <TableRow
                      key={`day-${day}`}
                      className="hover:bg-transparent"
                    >
                      <TableCell
                        colSpan={5}
                        className="h-9 bg-secondary/60 py-0 pl-4"
                      >
                        <div className="flex items-center gap-3 font-mono text-xs text-muted-foreground tabular-nums">
                          <span className="text-foreground">
                            {formatDayLabel(day)}
                          </span>
                          <span className="h-3 w-px bg-border" />
                          <span>{dayTotal} 条</span>
                        </div>
                      </TableCell>
                    </TableRow>
                  ) : null,
                  <TableRow key={event.id} className="h-10">
                    <TableCell
                      className="pl-4 font-mono text-xs whitespace-nowrap text-muted-foreground tabular-nums"
                      title={formatTime(event.ts)}
                    >
                      {formatStamp(event.ts)}
                    </TableCell>
                    <TableCell>
                      <div className="flex items-center gap-2.5">
                        <Led tone={NEGATIVE.has(event.event) ? "bad" : "off"} />
                        <span className="font-mono text-xs text-foreground">
                          {event.event}
                        </span>
                      </div>
                    </TableCell>
                    <TableCell
                      className="max-w-[36ch] truncate text-sm text-secondary-foreground"
                      title={event.detail}
                    >
                      {event.detail || "—"}
                    </TableCell>
                    <TableCell className="font-mono text-xs text-muted-foreground">
                      {event.user_id ? shortId(event.user_id) : "—"}
                    </TableCell>
                    <TableCell className="pr-4 font-mono text-xs text-muted-foreground tabular-nums">
                      {event.ip || "—"}
                    </TableCell>
                  </TableRow>,
                ]
              })
            )}
          </TableBody>
        </Table>
      </div>

      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2 font-mono text-xs text-muted-foreground tabular-nums">
          <span>第 {page + 1} 页</span>
          <span className="h-3 w-px bg-border" />
          <span>{PAGE_SIZE} 条/页</span>
        </div>
        <div className="flex items-center gap-2">
          <Button
            variant="outline"
            size="sm"
            disabled={page === 0}
            onClick={() => setPage((p) => p - 1)}
          >
            <ChevronLeftIcon className="size-4" strokeWidth={1.5} />
            上一页
          </Button>
          <Button
            variant="outline"
            size="sm"
            disabled={!hasNext}
            onClick={() => setPage((p) => p + 1)}
          >
            下一页
            <ChevronRightIcon className="size-4" strokeWidth={1.5} />
          </Button>
          <Button
            variant="ghost"
            size="icon"
            aria-label="刷新"
            onClick={() => setReloadKey((k) => k + 1)}
          >
            <RefreshCwIcon className="size-4" strokeWidth={1.5} />
          </Button>
        </div>
      </div>
    </AdminShell>
  )
}

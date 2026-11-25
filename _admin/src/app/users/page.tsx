"use client"

import { useEffect, useMemo, useState } from "react"
import { RefreshCwIcon, SearchIcon } from "lucide-react"
import { toast } from "sonner"

import { AdminShell } from "@/components/admin-shell"
import { Led } from "@/components/led"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Skeleton } from "@/components/ui/skeleton"
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table"
import { ApiError, listUsers, setUserDisabled, type AdminUser } from "@/lib/api"
import { formatAge, formatTime, shortId } from "@/lib/format"

export default function UsersPage() {
  const [users, setUsers] = useState<AdminUser[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [query, setQuery] = useState("")
  const [pending, setPending] = useState<AdminUser | null>(null)
  const [busyId, setBusyId] = useState<string | null>(null)
  const [reloadKey, setReloadKey] = useState(0)

  useEffect(() => {
    let alive = true
    listUsers()
      .then((data) => {
        if (!alive) return
        setUsers(data)
        setError(null)
      })
      .catch((err: unknown) => {
        if (!alive) return
        setUsers([])
        setError(err instanceof ApiError ? err.message : String(err))
      })
    return () => {
      alive = false
    }
  }, [reloadKey])

  const filtered = useMemo(() => {
    if (!users) return null
    const q = query.trim().toLowerCase()
    if (!q) return users
    return users.filter(
      (u) =>
        u.login.toLowerCase().includes(q) ||
        u.display_name.toLowerCase().includes(q),
    )
  }, [users, query])

  const maxEvents = useMemo(
    () =>
      (users ?? []).reduce((max, u) => Math.max(max, u.audit_events || 0), 0),
    [users],
  )

  const counts = useMemo(
    () => ({
      total: users?.length ?? 0,
      disabled: users?.filter((u) => u.disabled_at).length ?? 0,
      totp: users?.filter((u) => u.totp_enabled).length ?? 0,
      events: users?.reduce((sum, u) => sum + (u.audit_events || 0), 0) ?? 0,
    }),
    [users],
  )

  const apply = async (user: AdminUser, disabled: boolean) => {
    setBusyId(user.id)
    try {
      await setUserDisabled(user.id, disabled)
      setUsers(
        (prev) =>
          prev?.map((u) =>
            u.id === user.id
              ? { ...u, disabled_at: disabled ? Date.now() : undefined }
              : u,
          ) ?? prev,
      )
      toast.success(disabled ? `已禁用 ${user.login}` : `已恢复 ${user.login}`)
    } catch (err) {
      toast.error(
        err instanceof ApiError ? `${err.code}: ${err.message}` : String(err),
      )
    } finally {
      setBusyId(null)
      setPending(null)
    }
  }

  return (
    <AdminShell
      active="/users/"
      title="用户"
      description="通过 GitHub 登录过这台 relay 的账号。禁用会立即拒绝其登录与 API 访问，已连接的设备同样被拒。"
      path="/admin/ui/users/"
      toolbar={
        <dl className="flex items-center gap-4 font-mono text-xs text-muted-foreground tabular-nums">
          <div className="flex items-baseline gap-1.5">
            <dd className="text-sm text-foreground">{counts.total}</dd>
            <dt>账号</dt>
          </div>
          <span className="h-3 w-px bg-border" />
          <div className="flex items-baseline gap-1.5">
            <dd className="text-sm text-foreground">{counts.disabled}</dd>
            <dt>禁用</dt>
          </div>
          <span className="h-3 w-px bg-border" />
          <div className="flex items-baseline gap-1.5">
            <dd className="text-sm text-foreground">{counts.totp}</dd>
            <dt>2FA</dt>
          </div>
          <span className="h-3 w-px bg-border" />
          <div className="flex items-baseline gap-1.5">
            <dd className="text-sm text-foreground">{counts.events}</dd>
            <dt>审计</dt>
          </div>
        </dl>
      }
    >
      <div className="flex items-center gap-2">
        <div className="relative">
          <SearchIcon
            strokeWidth={1.5}
            className="pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted-foreground"
          />
          <Input
            className="w-64 pl-8"
            placeholder="按 login 或昵称过滤"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
        <Button
          variant="ghost"
          size="icon"
          aria-label="刷新"
          onClick={() => setReloadKey((k) => k + 1)}
        >
          <RefreshCwIcon className="size-4" strokeWidth={1.5} />
        </Button>
      </div>

      {error ? (
        <Alert variant="destructive">
          <AlertTitle>无法加载用户列表</AlertTitle>
          <AlertDescription>{error}</AlertDescription>
        </Alert>
      ) : null}

      <div className="overflow-hidden rounded-xl bg-card ring-1 ring-border">
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className="w-[38%] pl-4 text-xs font-medium text-muted-foreground">
                账号
              </TableHead>
              <TableHead className="w-32 text-xs font-medium text-muted-foreground">
                最近活动
              </TableHead>
              <TableHead className="w-24 text-xs font-medium text-muted-foreground">
                审计条数
              </TableHead>
              <TableHead className="w-28 text-xs font-medium text-muted-foreground">
                状态
              </TableHead>
              <TableHead className="w-36 text-xs font-medium text-muted-foreground">
                注册
              </TableHead>
              <TableHead className="w-24 pr-4 text-right text-xs font-medium text-muted-foreground">
                操作
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {filtered === null ? (
              <TableRow className="hover:bg-transparent">
                <TableCell colSpan={6} className="p-4">
                  <div className="flex flex-col gap-2">
                    <Skeleton className="h-4 w-full" />
                    <Skeleton className="h-4 w-full" />
                    <Skeleton className="h-4 w-3/4" />
                  </div>
                </TableCell>
              </TableRow>
            ) : filtered.length === 0 ? (
              <TableRow className="hover:bg-transparent">
                <TableCell
                  colSpan={6}
                  className="h-24 text-center font-mono text-xs text-muted-foreground"
                >
                  {query ? "没有匹配的账号" : "还没有账号登录过"}
                </TableCell>
              </TableRow>
            ) : (
              filtered.map((user) => (
                <TableRow key={user.id} className="h-11">
                  <TableCell className="pl-4">
                    <div className="flex items-center gap-2.5">
                      <Led tone={user.disabled_at ? "bad" : "on"} />
                      <Avatar user={user} />
                      <span className="text-sm font-medium">@{user.login}</span>
                      <span className="truncate text-xs text-muted-foreground">
                        {user.display_name || shortId(user.id)}
                      </span>
                    </div>
                  </TableCell>
                  <TableCell
                    className="font-mono text-xs text-muted-foreground tabular-nums"
                    title={
                      user.last_seen_at
                        ? formatTime(user.last_seen_at)
                        : undefined
                    }
                  >
                    {user.last_seen_at ? formatAge(user.last_seen_at) : "—"}
                  </TableCell>
                  <TableCell>
                    <div className="flex items-center gap-2">
                      <span className="w-6 shrink-0 font-mono text-xs text-muted-foreground tabular-nums">
                        {user.audit_events || "—"}
                      </span>
                      <span className="h-1 flex-1 rounded-full bg-secondary">
                        <span
                          className="block h-1 rounded-full bg-foreground/25"
                          style={{
                            width: `${maxEvents ? Math.max(4, (user.audit_events / maxEvents) * 100) : 0}%`,
                          }}
                        />
                      </span>
                    </div>
                  </TableCell>
                  <TableCell>
                    <div className="flex items-center gap-2 text-sm">
                      {user.disabled_at ? (
                        <span className="text-destructive">已禁用</span>
                      ) : (
                        <span className="text-secondary-foreground">正常</span>
                      )}
                      <span className="font-mono text-[11px] text-muted-foreground">
                        {user.totp_enabled ? "2fa" : "—"}
                      </span>
                    </div>
                  </TableCell>
                  <TableCell className="font-mono text-xs text-muted-foreground tabular-nums">
                    {formatTime(user.created_at)}
                  </TableCell>
                  <TableCell className="pr-4 text-right">
                    {user.disabled_at ? (
                      <Button
                        variant="ghost"
                        size="sm"
                        disabled={busyId === user.id}
                        onClick={() => void apply(user, false)}
                      >
                        恢复
                      </Button>
                    ) : (
                      <Button
                        variant="ghost"
                        size="sm"
                        className="text-destructive hover:bg-destructive/10 hover:text-destructive"
                        disabled={busyId === user.id}
                        onClick={() => setPending(user)}
                      >
                        禁用
                      </Button>
                    )}
                  </TableCell>
                </TableRow>
              ))
            )}
          </TableBody>
        </Table>
      </div>

      <Dialog
        open={pending !== null}
        onOpenChange={(open) => (open ? null : setPending(null))}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>禁用 @{pending?.login}</DialogTitle>
            <DialogDescription>
              该账号会被立即拒绝登录与 API
              访问，已连接的设备也会被拒绝。可以随时在这里恢复。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter showCloseButton={false}>
            <Button variant="outline" onClick={() => setPending(null)}>
              取消
            </Button>
            <Button
              variant="destructive"
              disabled={busyId !== null}
              onClick={() => {
                if (pending) void apply(pending, true)
              }}
            >
              确认禁用
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </AdminShell>
  )
}

function Avatar({ user }: { user: AdminUser }) {
  const [failed, setFailed] = useState(false)
  const initials = (user.display_name || user.login).slice(0, 2).toUpperCase()

  if (!user.avatar_url || failed) {
    return (
      <span className="grid size-6 shrink-0 place-items-center rounded-full bg-secondary font-mono text-[11px] text-muted-foreground ring-1 ring-border">
        {initials}
      </span>
    )
  }
  return (
    // Plain img: the static export has no next/image optimisation available.
    // eslint-disable-next-line @next/next/no-img-element
    <img
      src={user.avatar_url}
      alt=""
      width={24}
      height={24}
      loading="lazy"
      referrerPolicy="no-referrer"
      onError={() => setFailed(true)}
      className="size-6 shrink-0 rounded-full ring-1 ring-border"
    />
  )
}

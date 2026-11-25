"use client"

import { useEffect, useRef, useState } from "react"
import { Loader2Icon } from "lucide-react"

import { Led, Mark } from "@/components/led"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { ApiError, exchangeCode, verifyTOTP, type LoginResult } from "@/lib/api"
import { saveSession } from "@/lib/session"

export default function CallbackPage() {
  const started = useRef(false)
  const [error, setError] = useState<string | null>(null)
  const [mfaTicket, setMfaTicket] = useState<string | null>(null)
  const [totp, setTotp] = useState("")
  const [busy, setBusy] = useState(false)

  const finish = (result: LoginResult) => {
    if ("mfa_required" in result) {
      setMfaTicket(result.mfa_ticket)
      return
    }
    saveSession(result)
    window.location.replace("/admin/ui/users/")
  }

  useEffect(() => {
    if (started.current) return
    started.current = true

    const code = new URLSearchParams(window.location.search).get("code")
    if (!code) {
      // eslint-disable-next-line react-hooks/set-state-in-effect -- mount-time read of ?code=
      setError("回调缺少 code 参数。")
      return
    }
    exchangeCode(code)
      .then(finish)
      .catch((err: unknown) => {
        setError(err instanceof ApiError ? `${err.code}: ${err.message}` : String(err))
      })
  }, [])

  const submitTOTP = (event: React.FormEvent) => {
    event.preventDefault()
    if (!mfaTicket) return
    setBusy(true)
    setError(null)
    verifyTOTP(mfaTicket, totp.trim())
      .then(finish)
      .catch((err: unknown) => {
        setError(err instanceof ApiError ? `${err.code}: ${err.message}` : String(err))
      })
      .finally(() => setBusy(false))
  }

  const step = mfaTicket ? 2 : 1

  return (
    <div className="min-h-dvh bg-secondary">
      <div className="mx-auto grid min-h-dvh w-full max-w-[1400px] items-center gap-16 px-6 py-16 lg:grid-cols-12">
        <div className="space-y-10 lg:col-span-7">
          <div className="flex items-center gap-2.5">
            <Mark />
            <span className="text-sm font-medium">sidekick relay</span>
          </div>

          <ol className="space-y-3 font-mono text-xs">
            <li className="flex items-center gap-3">
              <Led tone={step > 1 ? "on" : "muted"} />
              <span className={step > 1 ? "text-foreground" : "text-secondary-foreground"}>
                01 &nbsp;github 授权 → 一次性 code
              </span>
            </li>
            <li className="flex items-center gap-3">
              <Led tone={step > 1 ? "on" : "off"} />
              <span className={step > 1 ? "text-foreground" : "text-muted-foreground"}>
                02 &nbsp;totp 动态码 → 会话令牌
              </span>
            </li>
            <li className="flex items-center gap-3">
              <Led tone="off" />
              <span className="text-muted-foreground">03 &nbsp;进入 /admin/ui/users</span>
            </li>
          </ol>

          <p className="max-w-[46ch] text-sm text-secondary-foreground">
            令牌只存在这个标签页的 sessionStorage 里，关掉标签页即失效；接口返回 401 时会用 refresh token 续一次。
          </p>
        </div>

        <div className="w-full max-w-sm lg:col-span-5 lg:justify-self-end">
          <div className="space-y-4 rounded-xl bg-card p-6 ring-1 ring-border">
            <div className="flex items-center justify-between gap-3">
              <p className="text-sm font-medium">{mfaTicket ? "两步验证" : "正在验证授权"}</p>
              {mfaTicket ? null : <Loader2Icon className="size-4 animate-spin text-muted-foreground" strokeWidth={1.5} />}
            </div>

            {error ? (
              <Alert variant="destructive">
                <AlertTitle>登录失败</AlertTitle>
                <AlertDescription>{error}</AlertDescription>
              </Alert>
            ) : null}

            {mfaTicket ? (
              <form className="space-y-4" onSubmit={submitTOTP}>
                <div className="space-y-1.5">
                  <Label htmlFor="totp" className="text-xs text-muted-foreground">
                    验证器动态码或恢复码
                  </Label>
                  <Input
                    id="totp"
                    className="h-11 font-mono text-lg tracking-[0.2em] tabular-nums"
                    inputMode="numeric"
                    autoComplete="one-time-code"
                    autoFocus
                    placeholder="000000"
                    value={totp}
                    onChange={(e) => setTotp(e.target.value)}
                  />
                </div>
                <Button type="submit" className="h-11 w-full" disabled={busy || totp.trim().length < 6}>
                  {busy ? <Loader2Icon className="size-4 animate-spin" strokeWidth={1.5} /> : null}
                  验证并进入
                </Button>
              </form>
            ) : (
              <p className="text-xs leading-relaxed text-muted-foreground">
                正在用 GitHub 授权结果换取会话令牌，这一页会自动继续。
              </p>
            )}

            {error ? (
              <Button
                variant="ghost"
                size="sm"
                className="w-full"
                onClick={() => window.location.replace("/admin/ui/login/")}
              >
                返回登录
              </Button>
            ) : null}
          </div>
        </div>
      </div>
    </div>
  )
}

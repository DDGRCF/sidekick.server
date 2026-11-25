"use client"

import { useEffect, useState } from "react"
import { LogInIcon } from "lucide-react"

import { Mark } from "@/components/led"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Button } from "@/components/ui/button"
import { loginURL } from "@/lib/api"
import { getSession, goTo } from "@/lib/session"

const ERRORS: Record<string, string> = {
  forbidden: "当前 GitHub 账号没有管理员权限（relay.toml 的 admin_logins 未包含）。",
  login_denied: "该 GitHub 账号不在 allowlist 中。",
  account_disabled: "账号已被禁用。",
  invalid_state: "登录状态已过期，请重试。",
  oauth_failed: "GitHub 授权失败，请重试。",
}

const FACTS = [
  ["auth", "github oauth · totp"],
  ["token", "ed25519 jwt"],
  ["transport", "wss · noise"],
  ["allowlist", "relay.toml / admin_logins"],
] as const

export default function LoginPage() {
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  useEffect(() => {
    if (getSession()) goTo("/users/")
    const code = new URLSearchParams(window.location.search).get("error")
    // eslint-disable-next-line react-hooks/set-state-in-effect -- mount-time read of ?error=
    if (code) setError(ERRORS[code] ?? `登录失败：${code}`)
  }, [])

  return (
    <div className="min-h-dvh bg-secondary">
      <div className="mx-auto grid min-h-dvh w-full max-w-[1400px] items-center gap-16 px-6 py-16 lg:grid-cols-12">
        <div className="space-y-10 lg:col-span-7">
          <div className="flex items-center gap-2.5">
            <Mark />
            <span className="text-sm font-medium">sidekick relay</span>
          </div>

          <div className="space-y-4">
            <h1 className="max-w-lg text-3xl leading-tight font-medium">管谁可以进出这台 relay</h1>
            <p className="max-w-[52ch] text-sm text-secondary-foreground">
              管理员在这里做两件事：决定哪些 GitHub 账号能连上来，以及查清发生过什么。手机与本地电脑之间的对话内容不经过这里解密。
            </p>
          </div>

          <dl className="grid max-w-md grid-cols-[auto_1fr] gap-x-8 gap-y-2 font-mono text-xs">
            {FACTS.map(([key, value]) => (
              <div key={key} className="contents">
                <dt className="text-muted-foreground">{key}</dt>
                <dd className="text-secondary-foreground">{value}</dd>
              </div>
            ))}
          </dl>
        </div>

        <div className="w-full max-w-sm lg:col-span-5 lg:justify-self-end">
          <div className="space-y-4 rounded-xl bg-card p-6 ring-1 ring-border">
            <div className="space-y-1">
              <p className="text-sm font-medium">管理员登录</p>
              <p className="text-xs leading-relaxed text-muted-foreground">
                只有 relay.toml 里 admin_logins 列出的账号能通过这一步，其余账号会直接被拒。
              </p>
            </div>

            {error ? (
              <Alert variant="destructive">
                <AlertTitle>无法登录</AlertTitle>
                <AlertDescription>{error}</AlertDescription>
              </Alert>
            ) : null}

            <Button
              className="h-11 w-full"
              disabled={busy}
              onClick={() => {
                setBusy(true)
                window.location.href = loginURL()
              }}
            >
              <LogInIcon className="size-4" strokeWidth={1.5} />
              使用 GitHub 登录
            </Button>

            <p className="font-mono text-xs leading-relaxed text-muted-foreground">
              开启 2FA 的账号会再要一次动态码或恢复码
            </p>
          </div>
        </div>
      </div>
    </div>
  )
}

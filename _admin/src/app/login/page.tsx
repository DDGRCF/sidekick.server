"use client"

import { useEffect, useState } from "react"
import {
  ArrowLeftRightIcon,
  LogInIcon,
  MonitorIcon,
  SmartphoneIcon,
} from "lucide-react"

import { Led, Mark } from "@/components/led"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { ApiError } from "@/lib/api"
import { Button } from "@/components/ui/button"
import { devLogin, loginURL, relayInfo, type RelayInfo } from "@/lib/api"
import { goTo, isSessionUsable, saveSession } from "@/lib/session"

const ERRORS: Record<string, string> = {
  forbidden:
    "当前 GitHub 账号没有管理员权限（relay.toml 的 admin_logins 未包含）。",
  login_denied: "该 GitHub 账号不在 allowlist 中。",
  account_disabled: "账号已被禁用。",
  invalid_state: "登录状态已过期，请重试。",
  oauth_failed: "GitHub 授权失败，请重试。",
  expired: "会话已过期，请重新登录。",
}

export default function LoginPage() {
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [info, setInfo] = useState<RelayInfo | null>(null)

  useEffect(() => {
    const params = new URLSearchParams(window.location.search)
    // Only leave when the stored session can actually be used; a stale access
    // token used to send us to /users/ and straight back here, forever.
    if (!params.has("expired") && isSessionUsable()) {
      goTo("/users/")
      return
    }
    const code = params.get("expired") ? "expired" : params.get("error")
    // eslint-disable-next-line react-hooks/set-state-in-effect -- mount-time read of the query string
    if (code) setError(ERRORS[code] ?? `登录失败：${code}`)
    relayInfo()
      .then(setInfo)
      .catch(() => {
        // The login button works without it; the strip is decoration-free info.
      })
  }, [])

  return (
    <div className="min-h-dvh bg-secondary">
      <div className="mx-auto grid min-h-dvh w-full max-w-[1400px] items-center gap-16 px-6 py-16 lg:grid-cols-12">
        <div className="space-y-10 lg:col-span-7">
          <div className="flex items-center gap-2.5">
            <Mark />
            <span className="text-sm font-medium">sidekick relay</span>
            <span className="h-3 w-px bg-border" />
            <span className="font-mono text-xs text-muted-foreground">
              {info?.public_url ?? "—"}
            </span>
          </div>

          <div className="space-y-4">
            <h1 className="max-w-lg text-3xl leading-tight font-medium">
              管谁可以进出这台 relay
            </h1>
            <p className="max-w-[52ch] text-sm leading-relaxed text-secondary-foreground">
              手机和本地电脑都主动连到这里，对话内容在两端加密，relay
              只转发密文。管理员决定谁可以连上来，以及查清发生过什么。
            </p>
          </div>

          <RelayPath />
        </div>

        <div className="w-full max-w-sm lg:col-span-5 lg:justify-self-end">
          <div className="space-y-4 rounded-xl bg-card p-6 ring-1 ring-border">
            <div className="space-y-1">
              <p className="text-sm font-medium">管理员登录</p>
              <p className="text-xs leading-relaxed text-muted-foreground">
                只有 relay.toml 里 admin_logins
                列出的账号能通过这一步，其余账号会直接被拒。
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

            {info?.dev_login ? (
              <div className="space-y-2 rounded-lg border border-dashed border-border p-3">
                <p className="font-mono text-[11px] text-muted-foreground">
                  调试通路 · 仅本机可用 · dev_login = true
                </p>
                <Button
                  variant="secondary"
                  className="h-9 w-full"
                  disabled={busy}
                  onClick={() => {
                    setBusy(true)
                    setError(null)
                    devLogin()
                      .then((t) => {
                        saveSession(t)
                        goTo("/users/")
                      })
                      .catch((err: unknown) => {
                        setBusy(false)
                        setError(
                          err instanceof ApiError
                            ? `${err.code}: ${err.message}`
                            : String(err),
                        )
                      })
                  }}
                >
                  免登录进入（debug）
                </Button>
              </div>
            ) : null}

            <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5 border-t border-border pt-4 font-mono text-xs">
              <dt className="text-muted-foreground">2fa</dt>
              <dd className="text-secondary-foreground">
                {info
                  ? info.require_totp
                    ? "所有账号强制"
                    : "按账号开启"
                  : "—"}
              </dd>
              <dt className="text-muted-foreground">session</dt>
              <dd className="text-secondary-foreground">
                本标签页 · 关掉即失效
              </dd>
            </dl>
          </div>
        </div>
      </div>
    </div>
  )
}

/**
 * What the product actually is: two clients that dial out to one relay and
 * exchange end-to-end encrypted frames. Drawn in code because a stock photo
 * would say nothing here.
 */
function RelayPath() {
  return (
    <div className="max-w-lg rounded-xl bg-card p-5 ring-1 ring-border">
      <div className="grid grid-cols-[1fr_auto_1fr_auto_1fr] items-center gap-3">
        <PathNode
          icon={<SmartphoneIcon className="size-4" strokeWidth={1.5} />}
          label="phone"
          meta="外连"
        />

        <PathWire label="wss" />

        <div className="flex flex-col items-center gap-2 rounded-lg bg-secondary px-3 py-2.5 ring-1 ring-border">
          <div className="flex items-center gap-1.5">
            <Led tone="on" />
            <span className="font-mono text-xs text-foreground">relay</span>
          </div>
          <span className="font-mono text-[11px] text-muted-foreground">
            不解密
          </span>
        </div>

        <PathWire label="wss" />

        <PathNode
          icon={<MonitorIcon className="size-4" strokeWidth={1.5} />}
          label="bridge"
          meta="外连"
        />
      </div>

      <p className="mt-4 border-t border-border pt-3 font-mono text-[11px] leading-relaxed text-muted-foreground">
        两端都不开端口，靠 relay 会合 · 帧内是 noise 密文 · 密钥只在设备上
      </p>
    </div>
  )
}

function PathNode({
  icon,
  label,
  meta,
}: {
  icon: React.ReactNode
  label: string
  meta: string
}) {
  return (
    <div className="flex flex-col items-center gap-2 rounded-lg px-3 py-2.5 ring-1 ring-border">
      <span className="text-muted-foreground">{icon}</span>
      <span className="font-mono text-xs text-foreground">{label}</span>
      <span className="font-mono text-[11px] text-muted-foreground">
        {meta}
      </span>
    </div>
  )
}

function PathWire({ label }: { label: string }) {
  return (
    <div className="flex flex-col items-center gap-1 text-muted-foreground">
      <span className="font-mono text-[11px] tracking-wide">{label}</span>
      <span className="flex items-center gap-1">
        <span className="h-px w-4 bg-border" />
        <ArrowLeftRightIcon className="size-3" strokeWidth={1.5} />
        <span className="h-px w-4 bg-border" />
      </span>
    </div>
  )
}

import {
  UI_BASE,
  clearSession,
  getSession,
  goTo,
  saveSession,
  type TokenResponse,
} from "./session"

export class ApiError extends Error {
  status: number
  code: string

  constructor(status: number, code: string, message: string) {
    super(message)
    this.name = "ApiError"
    this.status = status
    this.code = code
  }
}

type ErrorBody = { error?: { code?: string; message?: string } }

async function parse<T>(res: Response): Promise<T> {
  const text = await res.text()
  let body: unknown = null
  if (text) {
    try {
      body = JSON.parse(text)
    } catch {
      body = null
    }
  }
  if (!res.ok) {
    const err = (body as ErrorBody | null)?.error
    throw new ApiError(
      res.status,
      err?.code ?? "error",
      err?.message ?? res.statusText,
    )
  }
  return body as T
}

async function plain<T>(path: string, init: RequestInit): Promise<T> {
  return parse<T>(await fetch(path, init))
}

function jsonPost(body: unknown): RequestInit {
  return {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  }
}

export type LoginResult =
  | TokenResponse
  | { mfa_required: true; mfa_ticket: string; totp_enrolled: boolean }

export function exchangeCode(code: string): Promise<LoginResult> {
  return plain<LoginResult>("/auth/token/exchange", jsonPost({ code }))
}

export function verifyTOTP(
  mfaTicket: string,
  code: string,
): Promise<LoginResult> {
  return plain<LoginResult>(
    "/auth/totp/verify",
    jsonPost({ mfa_ticket: mfaTicket, code }),
  )
}

export type RelayInfo = {
  public_url: string
  require_totp: boolean
  dev_login: boolean
}

/** Development shortcut: only the relay host itself can use this. */
export function devLogin(): Promise<TokenResponse> {
  return plain<TokenResponse>("/auth/dev/login", { method: "POST" })
}

export function relayInfo(): Promise<RelayInfo> {
  return plain<RelayInfo>("/auth/relay", { method: "GET" })
}

export function loginURL(): string {
  const redirect = `${window.location.origin}${UI_BASE}/callback/`
  return `/auth/github/start?redirect_uri=${encodeURIComponent(redirect)}`
}

async function refreshSession(): Promise<boolean> {
  const s = getSession()
  if (!s) return false
  try {
    const t = await plain<TokenResponse>(
      "/auth/token/refresh",
      jsonPost({ refresh_token: s.refresh_token }),
    )
    saveSession(t)
    return true
  } catch {
    clearSession()
    return false
  }
}

/** Bearer-authenticated call that refreshes once on 401 and bounces to login when that fails. */
export async function authed<T>(
  path: string,
  init: RequestInit = {},
): Promise<T> {
  const attempt = async (): Promise<Response> => {
    const headers = new Headers(init.headers)
    headers.set("authorization", `Bearer ${getSession()?.access_token ?? ""}`)
    if (init.body && !headers.has("content-type"))
      headers.set("content-type", "application/json")
    return fetch(path, { ...init, headers })
  }

  let res = await attempt()
  if (res.status === 401 && (await refreshSession())) res = await attempt()
  if (res.status === 401) {
    clearSession()
    // `expired=1` tells the login page to stay put and explain, instead of
    // bouncing back into the page that just rejected the token.
    goTo("/login/?expired=1")
    throw new ApiError(401, "unauthorized", "session expired")
  }
  return parse<T>(res)
}

export type AdminUser = {
  id: string
  gh_id: number
  login: string
  display_name: string
  avatar_url?: string
  totp_enabled: boolean
  disabled_at?: number
  created_at: number
  last_seen_at?: number
  audit_events: number
}

export type AuditDay = {
  day_start: number
  total: number
  negative: number
}

export type AuditEvent = {
  id: number
  user_id?: string
  device_id?: string
  event: string
  detail?: string
  ip?: string
  ts: number
}

export async function listUsers(): Promise<AdminUser[]> {
  const data = await authed<{ users: AdminUser[] }>("/admin/users")
  return data.users ?? []
}

export function setUserDisabled(
  id: string,
  disabled: boolean,
): Promise<{ ok: boolean }> {
  return authed<{ ok: boolean }>(`/admin/users/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify({ disabled }),
  })
}

export async function listAuditStats(days = 14): Promise<AuditDay[]> {
  const data = await authed<{ days: AuditDay[] }>(
    `/admin/audit/stats?days=${days}`,
  )
  return data.days ?? []
}

export async function listAudit(
  limit: number,
  offset: number,
): Promise<AuditEvent[]> {
  const data = await authed<{ events: AuditEvent[] }>(
    `/admin/audit?limit=${limit}&offset=${offset}`,
  )
  return data.events ?? []
}

export function logout(): void {
  const s = getSession()
  if (s) {
    void fetch(
      "/auth/logout",
      jsonPost({ refresh_token: s.refresh_token }),
    ).catch(() => {})
  }
  clearSession()
  goTo("/login/")
}

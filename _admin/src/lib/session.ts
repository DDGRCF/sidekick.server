export type TokenResponse = {
  access_token: string
  refresh_token: string
  expires_at_ms: number
  user_id: string
  device_id?: string
}

/** Route prefix of the embedded admin UI; must match next.config.ts basePath. */
export const UI_BASE = "/admin/ui"

const K_ACCESS = "sidekick.admin.access"
const K_REFRESH = "sidekick.admin.refresh"
const K_EXP = "sidekick.admin.exp"
const K_USER = "sidekick.admin.user"

export function getSession(): TokenResponse | null {
  if (typeof window === "undefined") return null
  const access = sessionStorage.getItem(K_ACCESS)
  const refresh = sessionStorage.getItem(K_REFRESH)
  if (!access || !refresh) return null
  return {
    access_token: access,
    refresh_token: refresh,
    expires_at_ms: Number(sessionStorage.getItem(K_EXP) ?? "0"),
    user_id: sessionStorage.getItem(K_USER) ?? "",
  }
}

export function saveSession(t: TokenResponse): void {
  sessionStorage.setItem(K_ACCESS, t.access_token)
  sessionStorage.setItem(K_REFRESH, t.refresh_token)
  sessionStorage.setItem(K_EXP, String(t.expires_at_ms))
  sessionStorage.setItem(K_USER, t.user_id ?? "")
}

export function clearSession(): void {
  for (const k of [K_ACCESS, K_REFRESH, K_EXP, K_USER]) sessionStorage.removeItem(k)
}

export function goTo(path: string): void {
  window.location.replace(UI_BASE + path)
}

export function formatTime(ms: number): string {
  if (!ms) return "—"
  const d = new Date(ms)
  if (Number.isNaN(d.getTime())) return "—"
  const pad = (n: number) => String(n).padStart(2, "0")
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}

/** `02-24 11:05` — date and clock in one column, no year noise. */
export function formatStamp(ms: number): string {
  if (!ms) return "—"
  const d = new Date(ms)
  if (Number.isNaN(d.getTime())) return "—"
  const pad = (n: number) => String(n).padStart(2, "0")
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}

/** `3m`, `2h`, `4d` — compact age, mono-friendly. */
export function formatAge(ms: number, now = Date.now()): string {
  if (!ms) return "—"
  const s = Math.max(0, Math.round((now - ms) / 1000))
  if (s < 60) return `${s}s`
  if (s < 3600) return `${Math.floor(s / 60)}m`
  if (s < 86400) return `${Math.floor(s / 3600)}h`
  if (s < 86400 * 30) return `${Math.floor(s / 86400)}d`
  return `${Math.floor(s / (86400 * 30))}mo`
}

export function shortId(id: string): string {
  return id.length > 12 ? `${id.slice(0, 8)}…` : id
}

/** Start of the local day, `days` days before `now`. */
export function dayStart(ms: number, days = 0): number {
  const d = new Date(ms)
  d.setHours(0, 0, 0, 0)
  d.setDate(d.getDate() - days)
  return d.getTime()
}

export function formatDay(ms: number): string {
  const d = new Date(ms)
  const pad = (n: number) => String(n).padStart(2, "0")
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())}`
}

/** `今天` / `昨天` / `03-14` for a day-start timestamp. */
export function formatDayLabel(ms: number, now = Date.now()): string {
  const today = dayStart(now)
  if (ms === today) return "今天"
  if (ms === dayStart(now, 1)) return "昨天"
  return formatDay(ms)
}

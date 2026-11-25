"use client"

import { useEffect } from "react"

import { getSession, goTo } from "@/lib/session"

export default function HomePage() {
  useEffect(() => {
    goTo(getSession() ? "/users/" : "/login/")
  }, [])

  return <div className="grid min-h-dvh place-items-center bg-secondary font-mono text-xs text-muted-foreground">跳转中…</div>
}

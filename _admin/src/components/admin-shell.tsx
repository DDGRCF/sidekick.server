"use client"

import { useEffect } from "react"
import { LogOutIcon } from "lucide-react"

import { Mark } from "@/components/led"
import { Button } from "@/components/ui/button"
import { cn } from "cn"
import { logout } from "@/lib/api"
import { goTo, isSessionUsable } from "@/lib/session"

const NAV = [
  { href: "/users/", label: "用户" },
  { href: "/audit/", label: "审计" },
] as const

export function AdminShell({
  active,
  title,
  description,
  path,
  toolbar,
  children,
}: {
  active: "/users/" | "/audit/"
  title: string
  description: string
  path: string
  toolbar?: React.ReactNode
  children: React.ReactNode
}) {
  useEffect(() => {
    // Fast path only; authed() also bounces on 401.
    if (!isSessionUsable()) goTo("/login/")
  }, [])

  return (
    <div className="flex min-h-dvh flex-col bg-secondary">
      <header className="sticky top-0 z-10 border-b border-border bg-card">
        <div className="mx-auto flex h-14 w-full max-w-[1400px] items-center gap-8 px-6">
          <a href="/admin/ui/users/" className="flex items-center gap-2.5">
            <Mark />
            <span className="text-sm font-medium">sidekick relay</span>
          </a>

          <nav className="flex items-center gap-5">
            {NAV.map((item) => {
              const isActive = active === item.href
              return (
                <a
                  key={item.href}
                  href={"/admin/ui" + item.href}
                  className={cn(
                    "relative flex h-14 items-center text-sm transition-colors",
                    isActive
                      ? "text-foreground"
                      : "text-muted-foreground hover:text-foreground",
                  )}
                >
                  {item.label}
                  {isActive ? <span className="absolute inset-x-0 -bottom-px h-px bg-foreground" /> : null}
                </a>
              )
            })}
          </nav>

          <div className="ml-auto flex items-center gap-4">
            <span className="hidden font-mono text-xs text-muted-foreground sm:inline">{path}</span>
            <Button variant="ghost" size="sm" onClick={logout}>
              <LogOutIcon className="size-4" strokeWidth={1.5} />
              退出
            </Button>
          </div>
        </div>
      </header>

      <main className="mx-auto w-full max-w-[1400px] flex-1 px-6 py-8">
        <div className="flex flex-wrap items-end justify-between gap-4">
          <div className="space-y-1">
            <h1 className="text-lg font-medium">{title}</h1>
            <p className="max-w-[72ch] text-sm text-secondary-foreground">{description}</p>
          </div>
          {toolbar}
        </div>

        <div className="mt-6 space-y-4">{children}</div>
      </main>
    </div>
  )
}

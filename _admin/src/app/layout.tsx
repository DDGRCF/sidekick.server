import type { Metadata, Viewport } from "next"

import { Toaster } from "@/components/ui/sonner"

import "./globals.css"

export const metadata: Metadata = {
  title: "sidekick relay · admin",
  description: "Admin console for sidekick-relay: users, audit trail, access control.",
  applicationName: "sidekick relay",
  robots: { index: false, follow: false },
  // Explicit paths (not file conventions): basePath is not applied to the
  // convention-generated tags in a static export, so they 404 under /admin/ui.
  icons: {
    icon: [
      { url: "/admin/ui/favicon.ico", sizes: "any" },
      { url: "/admin/ui/icon.svg", type: "image/svg+xml" },
    ],
    apple: [{ url: "/admin/ui/apple-icon.svg", type: "image/svg+xml", sizes: "180x180" }],
  },
  openGraph: {
    title: "sidekick relay · admin",
    siteName: "sidekick relay",
  },
}

export const viewport: Viewport = {
  width: "device-width",
  initialScale: 1,
  // Light-only console: keeps scrollbars and native form controls light when
  // the OS is in dark mode, instead of rendering them against a light page.
  colorScheme: "light",
  themeColor: "#ffffff",
}

export default function RootLayout({
  children,
}: Readonly<{ children: React.ReactNode }>) {
  return (
    <html lang="zh-CN" suppressHydrationWarning>
      <body className="min-h-dvh bg-secondary antialiased">
        {children}
        <Toaster position="top-center" />
      </body>
    </html>
  )
}

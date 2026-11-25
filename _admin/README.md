# sidekick relay · 管理控制台

relay 的管理后台前端。**Next.js 静态导出**，构建产物被 `internal/adminui/adminui.go` 用 `go:embed` 打进 `sidekick-relay` 二进制——运行时不需要 Node.js，也不需要额外的容器或静态服务器。

访问地址：`https://<your-relay>/admin/ui/`

## 结构

```
_admin/                      # 这个 Node 项目（不属于 Go package 树，go list ./... 不会扫到）
├── src/app/                 # App Router 页面（全部 client component）
│   ├── page.tsx             # 按登录态跳转 /users/ 或 /login/
│   ├── login/page.tsx       # GitHub OAuth 入口
│   ├── callback/page.tsx    # 换 token + TOTP 二次验证
│   ├── users/page.tsx       # 用户列表、禁用/恢复
│   └── audit/page.tsx       # 审计日志分页
├── src/components/ui/       # shadcn/ui 组件（base-nova 风格，Base UI 原语，cn 包做类合并）
├── src/lib/api.ts           # relay REST 客户端（Bearer + 401 自动刷新）
├── src/lib/session.ts       # sessionStorage 会话
└── out/                     # next build 产物（gitignored，由 make admin-ui 拷贝）

internal/adminui/            # Go 侧
├── adminui.go               # //go:embed all:dist + SPA handler
└── dist/                    # 从 _admin/out 拷贝来的导出产物（只提交 .gitkeep）
```

## 常用命令

在 `app/server` 下：

```bash
make admin-ui    # npm ci + next build + 拷贝到 internal/adminui/dist
make build       # 依赖 admin-ui，产出内嵌了 UI 的 bin/sidekick-relay
```

本地调 UI（热更新）：

```bash
cd _admin && npm run dev    # http://localhost:3000/admin/ui
```

`next dev` 会因为没有反向代理拿不到 `/auth/*`、`/admin/*` 接口；联调时把 `next.config.ts` 里的 `basePath` 暂时设为空并把请求代理到真实 relay，或直接在 relay 上用 `make admin-ui` 验证。

## 本地免登录（debug 通路）

改 UI 时不想走 GitHub OAuth，用这条服务端强约束的通路：

```toml
# relay.toml
dev_login = true   # 或 RELAY_DEV_LOGIN=1
```

登录页会出现「免登录进入（debug）」按钮，点击即 `POST /auth/dev/login` 换令牌。
约束在服务端，不在前端：

- 默认关闭，没开就是 403。
- 只认**回环 socket**：`RemoteAddr` 必须是 127.0.0.1/::1。
- 同时校验 `c.ClientIP()`，伪造 `X-Forwarded-For: 127.0.0.1` 仍是 403（有单测）。
- 用 `admin_logins[0]` 建账号，并写一条 `dev_login` 审计事件 + `WARN` 日志。

生产 `relay.toml` 里不要开这个开关；`deploy/relay.toml.example` 里已注释掉。

## 日志

relay 与 bridge 都通过 `slog`（`internal/logging`）输出：

```toml
log_level  = "info"    # debug | info | warn | error
log_format = "text"    # text | json
```

也可以 `RELAY_LOG_LEVEL=debug RELAY_LOG_FORMAT=json` 覆盖。

- 每条 HTTP 日志带 `rid`（响应头 `X-Request-Id` 回显，可用 `X-Request-Id` 传入）、`status`、`dur_ms`、`bytes`，鉴权通过后带 `user`/`device`。
- `/auth/*`、`/devices/enroll*`、`/admin/ui/*` 的 query 一律不落日志（含 `code`/`token`）。
- 状态码 >=500 记 `error`，>=400 记 `warn`，`/_next/`、`favicon` 等静态资源成功请求记 `debug`。
- `debug` 级别会带 `source`（file:line）；panic 走 `slog` 并附堆栈。
- WSS `/ws/device` 记设备上线/下线（`device`/`kind`/`online` 总数）与握手失败原因。

## 视觉方向（改样式前先读）

`unslop` 之后定下的方向，改 UI 时保持它，别再退回通用模板：

- **性格** graphite / exact / quiet：像交换机面板，不像 SaaS 后台。页面底 `bg-secondary`，面板 `bg-card` + `ring-1 ring-border` hairline，不用阴影和渐变。
- **签名细节** 每行一个 6px LED 点（`components/led.tsx`）：`on` 石墨实心、`bad` 红、`off` 空心 hairline。全站唯一装饰，别加第二个。
- **元数据用 mono** GitHub ID、时间、IP、事件名、计数都是 `font-mono text-xs` + `tabular-nums`，不用彩色药丸徽章。
- **状态用文字 + 1 个点**，不用 badge 表达状态；语义色只有破坏性（`text-destructive` / 红点）。
- **图标** 只有 lucide，统一 16px + `strokeWidth={1.5}` + 无自带颜色。`Button size="sm"` 默认会把
  图标压到 14px，所以图标一律显式写 `className="size-4"`。
- **站点图标** `src/app/icon.svg` + `src/app/favicon.ico`（16/32/48）+ `public/apple-icon.svg`；
  `layout.tsx` 里显式写 `/admin/ui/...` 路径，因为静态导出不会给约定生成的 `<link>` 加 `basePath`。
- **亮色单主题** `viewport.colorScheme: "light"`，否则系统深色模式下原生控件和滚动条会发黑。
- **字号/字重** 标题 `text-lg font-medium`，无 `font-semibold`、无负字距；层级靠大小和颜色。
- **动效** 只允许 `transition-colors` 和真实加载的 `animate-spin`，禁止 `transition-all`、pulse、hover 位移。

## 约定

- **只能静态导出**：不要用 server actions、route handlers、middleware、动态路由参数、`next/image` 优化、Google Fonts。全部页面是 client component + `fetch`。
- `basePath`（`next.config.ts`）必须等于 `adminui.BasePath`（`internal/adminui/adminui.go`），默认 `/admin/ui`。
- UI 挂在 `/admin/ui/*`，JSON API 在 `/admin/*`，两级前缀不同是刻意的——Gin 里 `/admin/*filepath` 会和 `/admin/users` 这类静态路由冲突。
- 鉴权走 Bearer JWT（`sessionStorage`），权限由 relay 的 `adminOnly()` 按 `relay.toml` 的 `admin_logins` 判定；非管理员会收到 403。
- 加 shadcn 组件：`npx shadcn@latest add <name>`（`components.json` 已配置 `base-nova` + lucide）。
  本机有本地代理时 CLI 会报 `other side closed`（代理掐断 CLI 自带的请求客户端，与网络无关），
  直连即可：`env -u HTTPS_PROXY -u https_proxy -u HTTP_PROXY -u http_proxy -u ALL_PROXY -u all_proxy npx shadcn@latest add <name>`。
- 组件里的 `cn` 是 shadcn 官方的 `cn` 包（`clsx` + `tailwind-merge` 的替代），直接用，不要改成本地 utils。
- 亮色单主题：`layout.tsx` 不挂 `next-themes`，`ui/sonner.tsx` 固定 `theme="light"`。

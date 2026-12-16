# Sidekick Server · Rust 实验分支

Rust 实验分支与新 App 使用 V3。开发前先读[协议与模块设计](docs/design-v3.md)。Go 主线和生产连接独立运行。历史 570 项验证属于升级前的基线。Bridge 与 Relay 已有入口，真实设备联调尚未完成。

下一位 Agent 请从[剩余任务与接手顺序](docs/agent-handoff.md)开始，先核对工作树。

## 实验连接

独立 Android 分支为 experiment/rust-v3。参阅 [Docker 与手机浏览验收](docs/verification.md#docker-与手机浏览验收)。

默认 serve 仅监听本地 socket。使用 `serve --config /tmp/sk-lab/config.toml --socket /tmp/sk-lab/bridge.sock --relay-dir /tmp/sk-lab/identity` 显式启用回环 Relay。要求配置中的 relay_url 和已登记设备一致，例如 `ws://127.0.0.1:8080`。仅使用隔离环境已配对设备，目录格式见[出站连接设计](docs/design-v3.md#r36-出站连接)。当前没有 WSS 或自动令牌刷新。

ctl 支持 sessions、start、capture、input、keys、stop、status、messages、history。停止单个会话使用 `ctl stop --id <sid>`，顶层 stop 退出本地进程。

原生恢复要求工具、对话和工作目录匹配。历史超过 10000 条或估算超过工具上限（Codex 32 MiB，其他 8 MiB）时仅支持分页浏览。订阅首屏默认 100 条，游标超前或缺口超过 500 条时按 [R3.7 恢复规则](docs/design-v3.md#r37-恢复与分页一致性) 重取尾窗。

## 技术栈

固定 Rust 1.100.1 和 Edition 2024。已按阶段引入 `sha2`（SID 生成）、`serde_json`（状态 JSON 与事件尾读）、`toml`（配置）与`rustix`（文件锁和进程探测），后续按阶段验证 Tokio、Prost、Axum、rustls 和 snow。SQLite 与 TLS 后端须单独审查。详见[技术栈与依赖准入](docs/tech-stack.md)。

## 目录结构

分层与命名是硬约定：新增文件先在这里找到归属，找不到就先改这张表再写代码。

| 路径 | 职责 |
|---|---|
| `examples/oms_lab.rs`、`examples/oms_pi.rs` | Docker 实验登录和合成 Pi 会话，仅用于隔离对比 |
| `src/lib.rs` | crate 根：模块声明与共享路径工具（`clean_path`、`join_clean`、环境读取） |
| `src/atomic.rs` | 原子写（临时文件 + 同步 + 重命名 + `.bak`），状态与配置共用 |
| `src/sid.rs` | 会话身份：路径规整、SID 生成与解析 |
| `src/state/mod.rs` | 会话状态持久化、探测与列表 |
| `src/state/events.rs` | 原生事件尾读与活动分类 |
| `src/config.rs` | Bridge/Relay TOML 配置、`RELAY_*` 覆盖、工作区校验 |
| `src/logging.rs` | 结构化日志（级别过滤、文本/JSON）与凭据路径脱敏 |
| `src/writerlock.rs` | 跨进程单写者锁（flock） |
| `src/frames.rs` | V3 帧类型与 protobuf wire 编解码（**生成文件**，生成区禁止手改） |
| `src/frames/validation.rs` | 手写版本与消息身份校验 |
| `src/bridge/remote_handler/` | 每条连接的状态、订阅、取消及轮询 |
| `src/runtime/response.rs` | 运行时问题、选项和答复校验 |
| `src/relayclient/transport.rs`、`router.rs` | 出站连接、心跳和设备密文分流 |
| `src/session.rs` | 单会话事件状态机：序号分工、草稿合并、待决请求、订阅队列 |
| `src/local_rpc.rs` | 本地 Unix socket 控制面（status/list/history/messages/rpc_*） |
| `src/history/mod.rs` | 历史层契约：`Parser`、`SummaryCache`、`Registry` 之外的纯函数（预览、时间戳、分页、注入信封清洗） |
| `src/history/registry.rs` | 跨 Provider 聚合、TTL 缓存、游标分页、定位与分页读取 |
| `src/history/<tool>.rs` | 单个 Provider 的解析（`codex`/`claude`/`pi`+`omp`/`grok`/`devin`/`antigravity`/`opencode`） |
| `src/history/incremental.rs` | 解析结果 LRU 缓存与增量行读取 |
| `src/history/watch.rs` | 消息轮询订阅（Reset/增量/错误语义） |
| `src/history/jsonl.rs`、`media.rs`、`tool_status.rs` | 共用工具：JSONL 枚举与有界读取、内联图片、工具调用状态配对 |
| `src/runtime/mod.rs` | 原生 Agent 进程生命周期（`AgentSession`）与请求/响应关联 |
| `src/runtime/driver.rs` | `Driver` 契约：一行 ↔ 事件、提示/中断/关闭编码 |
| `src/runtime/standard.rs` | 标准库子进程实现（stdin 写、stdout/stderr 收集） |
| `src/runtime/codex.rs`、`claude.rs`、`acp.rs` | 各协议驱动（ACP 覆盖 opencode/antigravity/devin/grok） |
| `src/runtime/local_thinking.rs`、`local_mode.rs`、`agent_default.rs` | 本地配置读取：思考级别/默认模型、运行时模式映射、手机默认偏好计划 |
| `src/runtime/commands.rs`、`quota*.rs`、`usage.rs`、`compact.rs`、`btw.rs`、`http.rs`、`timefmt.rs` | 命令表、额度 Provider 与缓存、用量/上下文、压缩状态机、`/btw` 旁路、curl 传输、时间格式 |
| `src/bridge/*.rs` | 桥接层纯逻辑：弹窗识别、散文尾部、草稿、偏好存储、串线日志、帧分派、媒体与分块上传、工作区浏览/管理/上下文/索引、PTY、凭据、交接、操作去重、ctl socket、配置桥、旁白/推送差分、会话扫描、`service_*`/`remote_*` 流程、二维码、`lease`/`rpc_socket` 辅助 |
| `src/mux/` | 终端复用器抽象（tmux/zellij 后端） |
| `src/agentstream/` | Agent 结构化事件翻译与五个适配器状态机 |
| `src/auth/` | Relay 认证：JWT、令牌桶、路由表、TOTP/恢复码、HTTP 处理实体、GitHub OAuth、管理员接口 |
| `src/noise/` | Noise 会话（XXpsk3/KK）、分块与对端公钥存储 |
| `src/store/` | Relay SQLite 存储（迁移与全部查询） |
| `src/relayhub/`、`src/relay/` | Relay 设备路由中心与服务骨架（HTTP + `/ws/device` 升级） |
| `src/relayclient/` | Bridge 出站连接状态机（线缆压缩、会话管理、退避） |
| `src/push/` | 离线推送（端点 SSRF 校验、限流、ntfy 文案） |
| `src/net/` | 最小 HTTP/1.1 与 RFC 6455 WebSocket（无第三方网络栈） |
| `src/cli/` | 两个二进制的参数解析 |
| `tests/` | 与 `src` 一一对应的集成测试；`tests/common/` 放共享夹具 |
| `fixtures/` | 与 Go 基线逐字节一致的样本（`history/`、`sid/`、`state/`、`noise/`、`bridge/`） |
| `docs/` | [agent-handoff.md](docs/agent-handoff.md) 剩余任务与分工、`design-v3.md` 协议决策、`migration.md` 阶段、`progress.md` 交接、`verification.md` 验收手册、`frames.md` 帧覆盖、`go-tests.md` 用例映射、`tech-stack.md` 依赖审查、`build.md` 构建与工具链 |
| `examples/gen_frames.rs` | 帧编解码生成器（纯 Rust，`make gen-frames`；生成 `src/frames.rs`，两次生成必须稳定） |

约定：

- **职责单一文件**：Provider 的解析只写在自己的文件里；跨 Provider 的规则进 `history/mod.rs` 或共用模块，不复制。
- **翻译与管理分离**：`runtime/*.rs` 的驱动只做协议翻译，不碰进程与状态机；进程所有权、事件落地只在 `runtime/mod.rs`。
- **需要请求 id 的协议**（codex `turn/start`、ACP `session/prompt`）必须由编排层用 `rpc_request` 发送；`Driver::encode_prompt` 返回 `None` 表示拒绝直写。
- **测试文件名 = 被测模块名**（`history_grok.rs` ↔ `src/history/grok.rs`），一个文件覆盖该模块的对外行为。
- **新增 Provider**：`src/history/<tool>.rs` + `tests/history_<tool>.rs` + `fixtures/history/<tool>/`，在 `registry.rs` 注册并更新 `docs/go-tests.md`。
- **新增 Agent 驱动**：`src/runtime/<tool>.rs` + `tests/runtime_<tool>.rs`，复用 `driver::Driver`。
- **生成文件**只在文件头写生成器与复现命令，生成区禁止手改。

## 开始工作

1. 阅读 [AI 执行规则](AGENTS.md) 和 [低内存构建](docs/build.md)。
2. 查看 [进度与交接](docs/progress.md)，从 [分阶段迁移](docs/migration.md) 选择第一个依赖已满足的任务。
3. 在仓库根目录运行下列命令。默认检查不生成可执行程序。

```sh
git status --short --branch
make check
make verify
```

4. 按 [验证手册](docs/verification.md) 先写失败用例，再实现最小改动。更新 [Go 用例映射](docs/go-tests.md)、[V3 帧覆盖](docs/frames.md) 和进度。无关的表无需改动。

## 分支边界

- 后端仓库为 `sidekick.server`，实验分支为 `experiment/rust`。Go 对照提交固定为 `a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3`。使用完整 Git 历史，避免在实验目录切回 master。
- 当前树只使用 Rust 编写程序。保留 [应用协议](proto/sidekick/v1/remote.proto)、[SQL](migrations/)、[固定样本](fixtures/) 和构建配置。协议里的 go_package 是生成器元数据。Go、旧管理端和部署脚本仅在基线历史里。
- Android、Neovim 及外部 Agent 不迁移。管理端的功能和 Pi 扩展的行为仍须验收。无法纯 Rust 实现时记录阻塞，不能隐式调用旧服务。
- 本分支通过独立工作树开发。不要改父项目的子模块指针、生产服务、密钥或真实用户数据。

## 读取基线

```sh
BASE=a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3
git cat-file -e "$BASE^{commit}"
git show "$BASE:internal/sid/sid.go"
git show "$BASE:internal/sid/sid_test.go"
git ls-tree -r --name-only "$BASE" -- internal/runtime
```

基线仅用于查阅和独立对照。Rust 构建、测试、运行不能依赖 Go。实验结果只对测过的工作负载有效。

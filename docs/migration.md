# 迁移任务单

当前执行顺序见[Agent 接手任务单](agent-handoff.md)。下文保留阶段范围与基线映射。

引入新依赖前核对[技术栈与依赖准入](tech-stack.md)。

每轮选一个小项。先用 README 中的固定 BASE 查看对应源文件、测试和调用方，再写 Rust 测试。每个阶段都要执行验证手册的 V0。行为差异先记录，不得通过修改样本、协议或客户端掩盖。路径若以 internal、cmd 或 _admin 开头均指 Go 基线。

## P0　准备对照环境（已完成骨架）

保留协议、固定样本、SQL、Go 测试索引和受限构建。首次执行 P1 时先检查 git show 能读到基线并核对样本哈希。对照范围覆盖 Bridge、Relay、devtoken 和管理端，禁止将旧进程当作 Rust 的运行时依赖。

## P1　会话身份、状态与配置（P1.1、P1.2、P1.3 已完成，下一步 P2）

1. **P1.1** 读取 internal/sid/sid.go 和 sid_test.go。新建 src/sid.rs 和 tests/sid.rs，先写路径规整与解析用例。显式注入样本里的 nvim_cwd 和虚拟 home，不能依赖执行机器目录。覆盖空值、根目录、相对路径、~、空格、Unicode、尾斜线与不解析符号链接。路径规整不能替代文件授权检查。
2. **P1.2** 按工具名 UTF-8 字节长度计算 SHA-256 小写十六进制截取范围，复现 Lua 下标 0、负值及 16 字节边界。解析可选 8 位小写十六进制实例号。先审查哈希依赖，不自行实现密码算法。逐条读 fixtures/sid/vectors.json 的 17 个样本，不允许跳过未知 kind。
3. **P1.3** 对照 internal/state、config、logging、writerlock。将探测、解析、写入分离。测试临时文件、陈旧状态、重复实例、损坏输入、权限、原子替换和锁竞争。按工具、会话及实例匹配，不按最近目录猜测绑定。用 fixtures/state/state 的副本运行。
4. **出口** V1 通过，演示同目录两个实例重启仍分别绑定正确的 conversation。只有通过后才引入异步运行时。

## P2　协议、事件和本地通信（依赖 P1）

1. 对照 proto 和 gen 中字段号。建立纯 Rust 的 V3 编解码边界，先做 Hello、Ack、Error、GetMessages 与 SessionEvent。生成代码需通过相同 lint。禁止手改生成结果，记录生成器、版本及复现方式。逐步补齐 frames.md。
2. 对照 internal/runtime/proc.go、runtime.go 与 internal/bridge/streaming_draft.go。建单会话事件状态机，区分请求号、持久消息序号、每个对端与会话的事件号、轮次与草稿版本。订阅快照与后续事件必须在同一顺序边界交接。以有界队列支持慢消费者，定义满队列恢复路径。
3. 对照 internal/bridge/socket.go、rpc_socket.go。临时目录创建权限 0600 的 Unix socket。先完成 status、list、history、messages，再实现 rpc_list、rpc_watch、rpc_send、rpc_result、rpc_takeover 和终端控制。逐项核对 JSON 名、换行分帧、超时、错误响应与取消订阅。未实现的命令返回明确错误。
4. **出口** V2、V3 通过。使用模拟 Agent 即可验证首屏、补发、关闭、慢客户端及序号回退。

## P3　历史、恢复与搜索（依赖 P1、P2）

1. 从 internal/history/history.go、registry.go、fast_index.go 开始。实现目录枚举、会话定位、读页、增量监听。分页仅复制窗口。缓存同时约束条目和体积，记录单个超大记录策略。同一记录的并发解析合并为一次。
2. 每轮迁移一个 Provider。先 Codex、Claude、Pi 固定样本，再 OMP、Grok、Antigravity，最后 OpenCode 与 Devin 的临时 SQLite。查对应 *_test.go 建库语句，按只读方式打开用户库的模拟副本。禁止使用开发者本地数据库。
3. 对照 incremental.go 和 tool_status*.go。处理半行追加、截断、同长度改写、文件替换、分支变化、工具调用与结果配对。被截断的输出不能保留整块原始缓冲。恢复时保持原序号，OpenCode 整体恢复只加载一次。
4. **出口** V2、V4 和分页基准通过。记录每个 Provider 支持的历史、上下文、用量与命令能力。无数据时返回未知。

## P4　原生 Agent 与对话（依赖 P2、P3）

先对照 internal/runtime/runtime.go 的 Session 接口定义生命周期和子进程所有权，再对照 internal/agentstream、launch、bridge/runtime_bridge.go。先写能回放固定事件的 Rust 假进程。启动、恢复、输入、取消、关闭、进程退出各有明确状态和清理路径。

| 任务 | 基线 | 必验差异 |
|---|---|---|
| P4.1 Codex | codex_rpc.go | 恢复失败不新建会话，同步与异步提问，活跃轮次追答，空闲回答，审批重复响应 |
| P4.2 Pi、OMP | pi_rpc.go、pi_extension.ts | 停止后迟到事件、命令、压缩、旁路提问、额度、扩展能力。不能复制 TS 作为隐藏依赖 |
| P4.3 Claude | claude_rpc.go | 流式文本、工具结果、权限、终态、恢复和模型配置 |
| P4.4 OpenCode | acp_rpc.go、context_opencode.go | 已有历史时避免重复回放，无历史时接收回放，edit 名称稳定，恢复上下文 |
| P4.5 Antigravity、Devin、Grok | acp_rpc.go、elicitation.go | 每个单独测试选项映射、拒绝、批准范围、重连与异常退出 |
| P4.6 共用能力 | commands.go、quota*.go、usage.go、agent_default.go、btw.go | 命令能力、模型与思考级别、额度刷新合并、失败退避、套餐缺失、旁路查询不污染主会话 |

**出口** 每个 Agent 独立跑 V3、V4。验证未知选项不消耗待决请求。未接入的能力列为阻塞，禁止伪造结果。

## P5　终端、附件、工作站与 Bridge（依赖 P2 至 P4）

1. internal/mux、bridge/pty_stream.go、dialog_parser.go、handover.go、leases.go。覆盖 tmux 创建、attach、detach、切换、resize、原始字节、只读观察、写入权接管与关闭。使用独立 tmux socket 和临时会话，禁止操作用户现有终端。
2. bridge/media*.go。先做安全路径和授权，再做分块读取、上传、取消、超时清理、缩略图和校验。保持当前限制，验证同名不同路径、路径穿越、符号链接越界、上传中断、散列不符。需要改变对外行为时先同步评审对应 skills。
3. bridge/workspace*.go、operations.go、dispatch.go、remote.go。覆盖目录搜索、文件读取、变更列表、诊断、命令、工作区管理、打开 Neovim、通知订阅、交接和默认选项。每个命令在 frames.md 留证据。
4. 对照 cmd/sidekick-bridge 补 serve、stop、status、ctl、login、logout、whoami、enroll、version 的参数、退出码和错误信息。使用实验名称和独立状态根目录。
5. **出口** V3、V5 通过。退出后没有遗留子进程、监听器、临时上传或持有的租约。

## P6　加密传输与中继（P2 后可独立验证，集成需 P5）

1. internal/noise、relayclient。使用审查过的库实现首次 XXpsk3、重连 KK、25519、ChaChaPoly、BLAKE2s 和对端密钥固定。先通过已有互操作向量，再处理分片、重组、顺序和断线。禁止输出密钥、明文或生产握手。
2. internal/store、auth、audit、push。只在临时库按顺序应用 migrations。验证用户、设备、授权码、令牌刷新、双因素、配对、撤销、审计和通知。模拟外部登录与推送。按 internal/auth/server.go 枚举 /auth、/devices、/admin 所有方法和权限。
3. internal/relayhub。接入 /ws/device，验证首帧和目标 UUID，按授权转发密文。禁止 Relay 解密或重排。测试慢消费者、撤销和非法路由。
4. cmd/sidekick-relay、cmd/devtoken、internal/adminui 和 _admin。补 CLI、配置、开发令牌及管理页面。可由 Rust 渲染页面，验证登录、权限、用户管理、审计筛选和统计。禁止引入 Node 构建链。
5. **出口** V5、V6 通过。受限实验环境不连接正式 Relay，不对外开放端口。

## P7　替换决策（依赖全部阶段）

运行 V0 至 V7，复核覆盖表、未测项与成本。先在隔离环境演练恢复 Go。整理独立安装、配置迁移、回退和监控说明。只交付结论和复现步骤，生产切换须另行授权。

## 当前实现顺序（2026-12-15）

`sidekick-bridge` 与 `sidekick-relay` 前台入口已经加入。BridgeService 已把历史分页、会话列表、基础 tmux 操作和 Codex/Claude/ACP 会话接入本地 socket；RemoteConnection 已接通基本 V3 请求。Relay 已完成配置、存储、密钥和监听初始化。当前按以下顺序继续，应用帧按[新设计](design-v3.md)切换至 V3。HTTP 现有路由、Unix socket 路径和 JSON 命令名保持兼容。

### R1　进程入口与资源边界

1. Relay 已新增 `GET /healthz` liveness 路由。接下来实现可取消的服务循环与优雅退出，Bridge/Relay 均接入结构化启动错误和可控退出。
2. Bridge 的 status/stop 和现有 ctl 命令已接通，待隔离验证退出码和输出。
3. Relay 同时处理最多 64 条连接，Bridge 本地控制 socket 最多 32 条连接。后续增加的线程、队列、帧和输入都需有上限。
4. **出口** 两个二进制在隔离配置下启动，Bridge 控制面可往返；无未回收线程或监听器。禁止连接正式 Relay 或读取真实会话。

### R2　Bridge Service 实体（进行中）

1. `history::Registry`、state 记录、tmux 列表、capture/input/keys/stop、Codex/Claude/ACP Agent runtime 已接入 `local_rpc::LocalBackend`。继续完成 request response 与 Pi/OMP 缺失的运行时能力，并维持现有本地 RPC 命令。
2. 实现 session list/start/stop/status/capture/input/keys/messages/history。每个请求校验工作区、工具名单和上限，错误统一转换为协议错误帧。
3. 为会话扫描和启动增加单飞与并发配额。停止、超时和客户端断开均取消对应操作；消息与审批请求不得被草稿合并。
4. **出口** V3/V4 核心用例全部由本地 socket 驱动；假 Agent 可启动、输出、审批、失败和重启，不接真实 Agent。

### R3　RemoteHandler 与 Bridge 主循环

1. 按 `bridge::remote_frames::frame_route_name` 覆盖所有请求帧，接到 Service API，所有分支均返回正确的 reply/ack/error。
2. 回环客户端已接入 WebSocket 发送循环，需联调 Hello、Subscribe Ack、会话订阅、历史快照、增量事件、断线退避和重连恢复。每个 peer/session 只保留一个远端订阅，保留现有 WebSocket 路径。
3. 在同一状态锁下交接快照和实时事件。断线期间队列达到上限时发送 Reset 并重新拉取快照。
4. **出口** 假 Relay + 假 Agent 的端到端流程覆盖登录后连接、发消息、工具调用、断线重连、历史补齐和 stop。

### R4　功能补齐与守护流程

1. 补齐 PTY/tmux、媒体分块、工作区操作、交接、额度刷新和所有 ctl 子命令的真实接线。任何文件或进程操作都限制在显式配置目录。
2. 增加前台 serve、优雅信号退出、stop/status 与 Linux service 示例。守护模式放在基础流程稳定后实现。
3. Bridge 和 App 在 Relay 转发的密文通道中接入 Noise，逐条对照现有加密向量；验证帧大小、慢消费者和设备撤销。
4. **出口** 所有基线帧与命令有端到端结果，退出后无 socket、锁、临时文件或子进程残留。

### R5　专项验证与替换评估

1. 集中运行 `make verify`，补全 `docs/go-tests.md` 对应关系和未覆盖行为。
2. 在完全隔离的目录与端口执行 V0–V7，记录内存、CPU、首屏/首消息延迟、断线恢复、构建峰值和包体积。
3. 对照基线修复偏差并复测。形成安装、配置迁移和 Go 回退操作手册。
4. **出口** 只给出实验结论，不自动部署或替换现有服务。

执行规则：先完成 R1，再按顺序进入 R2–R5。当前按用户要求先推进实现，专项测试和性能对比集中放到 R5；代码仍须保持可编译，未运行的验证要明确标记。

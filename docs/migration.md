# 迁移任务单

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

1. 对照 proto 和 gen 中字段号。建立纯 Rust 的 V2 编解码边界，先做 Hello、Ack、Error、GetMessages 与 SessionEvent。生成代码需通过相同 lint。禁止手改生成结果，记录生成器、版本及复现方式。逐步补齐 frames.md。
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

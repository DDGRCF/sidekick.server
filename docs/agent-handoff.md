# Rust 实验分支 · 剩余任务与接手顺序

交接日期为 2026-12-15。当前进度到 R3.7。下一位 Agent 先做 **A1 历史改写与断线恢复**。如果已有负责人认领 A1，按下表选无冲突任务。本文是任务分配建议，尚未派发。以 [progress.md](progress.md) 最新交接记录判断任务是否已完成。

## 1. 先确认你拿到了工作成果

Rust 工作树位于 `/home/r/Scripts/sidekick.server-rust`，分支为 `experiment/rust`。交接时 HEAD 为 `c7840505728aa6edea2b57b721e72961030663b7`。**R3.7 包含未提交和未跟踪文件，单独检出这个提交会缺代码。** 在这个目录依次核对下列只读命令。

```sh
git status --short --branch --untracked-files=all
git rev-parse HEAD
git worktree list
git diff --stat
ls docs/design-v3.md src/bridge/service.rs src/bridge/remote_handler/connection.rs src/relayclient/transport.rs src/frames/validation.rs tests/data/v3.hex
```

若文件缺失，先定位包含完整变更的工作树或后续集成提交。单独的 git diff 不包含未跟踪文件。不要 reset、clean、覆盖或整体暂存他人的修改。Go 对照提交为 `a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3`，可用 git show 只读查看。原 Go 工作树 `../sidekick.nvim/app/server` 和现用 App 保持原状。

阅读顺序为仓库 AGENTS.md、[README](../README.md)、[当前进度](progress.md)、[V3 设计](design-v3.md)、[构建限制](build.md)、[依赖准入](tech-stack.md)。旧 [迁移清单](migration.md) 提供 Go 源码索引，章节内的历史“下一步”不代表当前状态。

## 2. 当前边界

- 已有 Bridge 和 Relay 入口、本地 ctl、8 个历史 Provider、Codex/Claude/ACP 原生驱动。已实现的主路径见 [R3.7](design-v3.md#r37-恢复与分页一致性)。历史 Provider 可读不代表能启动原生进程，也不代表额度或命令已接入。
- 默认 serve 仅本地。显式 relay-dir 仅支持隔离回环 WS、预登记设备和 Noise KK。远端已接 Hello、会话与历史列表、分页、订阅、输入按键、启动停止、打断、运行时答复。Presence 分支仍须核实实际状态更新。其余帧逐项查 [帧表](frames.md)、remote_handler 和真实后端。编码器能生成帧不等于功能已交付。
- 只使用 V3。保留 proto 的 v1 目录与 chat_identity_v2 能力名。握手先于业务。请求号仅在一条连接内递增。重连重置事件水位，保留对话消息游标。禁止因缺口、超时或断线自动重发输入。
- 当前上限为 Relay 64 连接、本地控制面 32 连接、远端 32 订阅、16 个受管 Agent。恢复上限 16384 条且估算不超过 8 MiB。首屏默认 100 条、最多 500 条。缺口超过 500 条或游标超前发 Reset 和尾窗。App 用 before_seq 补早期历史。上限不代表已做压力验证。
- 上轮仅完成受限生成、编译和 lint。历史 570 项通过属于旧基线。V3 合成用例、跨端互操作、设备和资源指标仍未验收。

## 3. 认领与集成顺序

| 顺序 | 任务 | 前置条件 | 主责范围 |
|---|---|---|---|
| 完成 | A1 历史重写和恢复 | 先做 | history、session、V3 契约（见 progress.md 2026-12-15） |
| 完成 | A2 慢任务与心跳 | A1 后 | relayclient/dispatch、remote_handler/connection（见 progress.md 2026-12-15 A2） |
| 完成 | A3 长会话内存 | A1 后 | session、history/incremental（见 progress.md 2026-12-15 A3） |
| 完成 | B1 配对公钥保存失败 | 可独立 | relayclient/client、noise/peers（见 progress.md 2026-12-15 B1） |
| 完成 | B3 Relay 背压与退出 | 可独立 | relayhub、relay/server（见 progress.md 2026-12-15 B3） |
| P0 | A2 慢任务与心跳 | 可与 A1 分开设计 | relayclient/router、remote_handler/connection |
| P0 | A3 长会话内存 | A1 确定序号与补页规则 | session、history、订阅 |
| P0 | B1 配对失败处理 | 可独立先做 | relayclient/client、noise/peers |
| P1 | B2 WSS、认证与首次配对 | B1，依赖审查通过 | net、creds、relayclient/transport、CLI |
| P1 | B3 Relay 背压与退出 | 可独立先做 | relayhub、relay/server、Relay 入口 |
| P1 | C1 Android V3 | 可先搭建独立分支，A1 后定稿 | Android 仓库 |
| 进行中 | C2 Agent 与会话功能 | A2 接口稳定 | runtime、Bridge 服务（远端 9 个帧与命令缓存已接线，Pi/OMP 驱动未做） |
| 进行中 | C3 终端和交接 | A2，C1 配合 | mux、pty_stream、handover（PtyWrite/PtyResize 与 Screen 订阅已接线；PTY 流与交接未做） |
| 进行中 | C4 文件、附件与工作区 | A2，C1 配合 | ListDir/ReadFile、UploadMedia/GetMedia、ListFiles、GetWorkspaceContext、BrowseHostDirs 已接线；AddWorkspace/OpenInNvim 未做 |
| P2 | D1 工具及运维缺口 | 与协议生成改动错开 | tools、CLI、管理端、文档 |
| 收尾 | D2 联调与替换评估 | 各模块提交验收证据 | tests、fixtures、验证记录 |

单人按表顺序推进。多人时先在进度页写任务号、负责人、可写文件和预计交付。协议变更由当轮协议负责人统一编辑 proto、生成器、frames 和样本。共用的 service.rs、local_rpc.rs、remote_handler.rs 同时只由一人接线，其余人先交模块接口和夹具。所有工作树共用一条构建队列。

## 4. P0 任务细则

### A1 历史重写和恢复

1. 先读 `src/history/{registry,incremental,watch}.rs`、`src/session.rs`、`src/bridge/remote_handler{.rs,/subscription.rs}`、`src/runtime/mod.rs`。确认 DriverEvent::Reset 当前只刷新草稿的路径。核对同序号工具更新、进程退出后切回 Provider、旧分页请求晚到三种情况。
2. 先在 design-v3.md 定义改写判据。建议使用可跨进程验证的消息锚点或快照代际，写明存储、失效和冲突处理。普通追加不使旧游标失效。不能仅比较 latest_seq，也不能把同轮工具状态推进当作整链改写。确认需要改线协议后再改 proto 和 App。
3. 同一快照生成分页与水位。发现旧链时显式重置，阻止旧响应覆盖新链。重置后恢复尾窗、活动草稿和未答审批。断线后查历史确认输入结果，无法确认时保持未知，不能自动再提交。
4. 用 550 条合成消息验证 after=10、before=31、limit=20 均返回 11–30 和 latest=550。再分别覆盖 550→550 等长替换、550→120 截断、550→551 追加、缺口 500 与 501、重启后旧请求晚到、同 SID 换对话。断言用户消息只出现一次、工具状态不倒退、草稿属于正确用户轮次。入口为 tests/history_registry.rs、tests/session.rs、tests/bridge_remote_logic.rs。

### A2 慢任务与心跳

沿 `src/relayclient/transport.rs` 的 connected → router.rs 的 binary → RemoteConnection::process_request → BridgeService 追踪。先模拟一个长期未完成的握手以及一个快速请求。将磁盘解析、启动握手、耗时子进程调用移出网络读取循环。明确并发上限、队列字节数、总截止时间和断连取消。保留单写者，接收时校验请求号，完成时按连接实例和 reply_to 回送。同会话写操作有序。断开只取消未完成操作，已运行的可恢复会话按生命周期策略保留。

验收时让一个模拟 Agent 阻塞超过一次心跳周期，另一对端仍可收到 Ack、事件和心跳。队满返回明确错误，旧连接结果不能送入新连接。启动失败释放 SID、配额和子进程。补 ACP 缺失完成响应的超时与中断测试，超时不能推断输入未送达。

### A3 长会话内存

先量化 SingleSession.messages、订阅快照、慢消费者队列、缓存解析副本和大工具输出。为条数及字节数同时设预算，记录阈值来源。检查 seq 与 Vec 下标耦合，尤其 append、update、message_by_seq 和工具结果定位。淘汰前必须证明旧页可恢复，无法保证时明确拒绝继续积压，不能截掉后重新编号。合并同一历史源的并发读取，禁止持全局锁读盘。

验收覆盖长历史、多订阅者、一个不读的客户端、持续工具更新和全部断开后的回收。记录峰值及稳定期 RSS、线程数、队列字节数和首屏耗时。只允许合并同轮可替换草稿。提交、审批、关闭和重置必须送达或显式触发恢复。

### B1 公钥保存失败

检查 `src/relayclient/client.rs` 的 finalize_xx。当前忽略 peers.pin 的结果，缺少存储时也可能报告 Paired。先写临时存储失败、缺少存储、错误公钥长度、固定成功后重启的用例。核对 `src/noise/peers.rs` 的内存与落盘顺序。只有持久化成功才发布配对成功。失败清理半建立会话，禁止继续业务转发。明确一次性配对凭据在成功、失败和过期时的处置。验证重启后只有正确固定的设备能通过 KK。

## 5. 后续任务及出口

### B2 外部连接与设备注册

- 阅读 `src/net/{http,ws}.rs`、`src/bridge/{creds,qr}.rs`、`src/relayclient/{transport,router,client}.rs`。先按 tech-stack.md 审查 TLS、根证书、许可证、构建成本和传递依赖。审查未通过时保留回环限制，不允许公网明文降级。
- 接入登录、注册、短期配对凭据、XXpsk3、持久化、KK 重连和令牌刷新。并发刷新合并，失败区分临时离线与撤销，限制重试并可取消。禁止把凭据放进日志或进程参数。
- 用临时证书和模拟服务验证可信连接、证书不匹配、过期、刷新失败、重复配对、设备撤销和重启。不得读取已有设备身份。

### B3 Relay 背压与退出

检查 `src/relayhub/mod.rs` 的 broadcast_status、route_binary 和 `src/relay/server.rs` 的写端。锁内只取目标句柄，锁外发送。慢设备使用有界队列、写截止时间和明确关闭原因。核实服务端主动心跳与超时。处理退出时停止接入、取消读写、限时等待、按连接实例注销。模拟一个慢设备和两个正常设备，验证正常路由不断流、旧连接退出不会误删新连接、重复启动端口可复用。

### C1 Android V3 独立分支

Android 是独立 Git 仓库 `../sidekick.nvim/app/android`。先核对分支、工作树和仓库规则。建议在独立 worktree 使用 `experiment/rust-v3`，避免切换现用 App 分支。同步两边的 `proto/sidekick/v1/remote.proto`，记录同一份协议摘要。不要手改生成代码。

按 `app/src/main/kotlin/dev/ddgrcf/sidekick/` 下 data/SessionRepository.kt、vm/BridgeViewModel.kt、ui/ChatTimeline.kt 排查。先完成 Hello、请求与响应关联、分页、订阅、Reset、启动和结构化审批，再接功能面板。使用独立 Android 编解码器双向验证 tests/data/v3.hex 和新样本。空白首屏、工具消失、重复发送、审批漏弹、恢复后上下文、额度过期都要有复现脚本。用户上翻时保持消息锚点，流式结束不强制滚动。无记录首次进入落底。未支持的能力不展示可操作入口。

### C2 Agent、命令和运行时功能

- 拆分原生 Pi/OMP 驱动与现有只读历史能力。先用假进程走启动、恢复、输入、打断、关闭、错误退出。Codex、Claude、ACP 补齐未映射的问答、拒绝反馈和取消。未知选项不能自动批准。用例覆盖重复答复、过期答复和写失败后仍可重试。
- 对照 `src/runtime/{commands,usage,quota,quota_providers}.rs`、`src/bridge/{agent_defaults_rpc,btw_compact}.rs` 和远端分发，接入 quotas_only、ListCommands、Get/SetSessionConfig、BtwQuery、CompactSession、Get/Set/ClearAgentDefault。核对 Presence 实际更新和离线推送去重。未提供套餐字段时显示未知，禁止从模型或用量猜套餐。
- 为每个工具登记历史、原生恢复、上下文、额度、套餐、斜杠命令和审批的实际支持状态。验收要求 App 操作能到达相应 Provider，失败有类型化错误，刷新不会阻塞消息流。

### C3 终端与交接

从 `src/mux/`、`src/bridge/{pty_stream,leases,handover}.rs` 起步。先做 tmux 的 Screen/PTY 订阅、PtyWrite、PtyResize，再接 HandoverSession、SwitchToTerminal、恢复与 zellij。明确写入所有者、只读观察者、尺寸来源及断线释放。核对本地 rpc_takeover 与远端交接互斥。模拟重复 attach、detach、切换目录、二次抢占、慢读和进程退出，验证不串会话、不双写、不误杀。端到端通过后再声明 terminal 能力。

### C4 工作区、文件和附件

使用 `src/bridge/{workspace_browse,workspace_context,workspace_index,workspace_manage,media,media_upload}.rs`。先做 ListFiles、ListDir、ReadFile、GetWorkspaceContext，再做 GetMedia、UploadMedia 和 BrowseHostDirs、AddWorkspace、OpenInNvim。每次文件操作复核授权根和实际目标，明确浏览主机目录的权限。限制分块、总字节、并发和超时。中断清理临时文件，不能覆盖同名文件。覆盖越界路径、符号链接、空文件、多选、重复分片、取消与重试。App 区分主动附件卡和可点下载链接，同一动作只留一个入口。

### D1 工具与运维

逐项对照 CLI 参数、二进制入口和真实执行路径。确认 Bridge 与 Relay 的优雅退出、服务示例、开发令牌、管理端静态资源、推送和剩余 ctl 能力。生成器已改为纯 Rust（`examples/gen_frames.rs`，`make gen-frames`），保持两次生成稳定、重复 oneof 与保留字段号检查。登记依赖审查和未覆盖项。不得安装或启动生产服务。

### D2 集成、性能和回退

1. 按 [验证手册](verification.md) V0–V7 串行验证。当前用户优先实现，先补可复现用例并标记未测，集中验证时执行 make verify。分开记录编译、测试、文档和跨端证据，补 [帧覆盖](frames.md) 与 [Go 用例映射](go-tests.md)。
2. 仅用隔离的假 Agent、临时密钥和回环端口跑完整链路。首次配对 → Hello → 启动 → 输入 → 工具与审批 → 断网 → 重订阅 → 历史补页 → 停止 → 重启恢复。覆盖断在写入成功但 Ack 尚未到达时的情况。逐条核对用户输入次数、消息 seq、事件水位和审批终态。
3. 同样本重复测量冷启动、首屏、首条消息、工具更新、断线追赶、空闲 CPU、RSS、网络字节和构建峰值。记录设备、样本规模、轮次、P50/P95 和失败数。App 另记帧耗时、内存和后台耗电。没有数据时保留未测，禁止据语言推断收益。
4. 输出实验结论、剩余阻塞和撤回步骤。停止隔离实例并清理本任务创建的临时资源。保留 Go 与原 App 组合，不上线、不推送、不迁移用户数据。

## 6. 每名 Agent 的交付格式

先写设计决策和失败场景，再实现。新增文件先登记 README 目录表。禁止 unsafe、FFI 逃生口、静默回退到旧协议和真实用户数据。临时目录放 /tmp 并隔离 HOME、XDG、socket、数据库和端口。长任务后台串行运行，只用受限 make 入口。禁止裸 cargo、并行构建、提高内存上限或 OOM 自动重试。

日常按需依次使用 make fmt、make check、make lint。改协议时先 make gen-frames。检查 git diff --check、git diff --cached --check、Cargo.lock 和未跟踪文件。仅文档修改核对链接和路径即可。任务完成后更新 progress.md 与 CHANGELOG.md 的 Unreleased，并在交接中填写下表。

| 字段 | 需要记录 |
|---|---|
| 身份 | 任务号、负责人、起点提交、继承的未提交改动、修改文件 |
| 设计 | 复现场景、原因、协议变化、所有者、取消、截止时间、资源上限 |
| 证据 | 命令、退出码、用例数、失败数、忽略数、峰值、脱敏证据位置 |
| 状态 | 已实现、已验证、未测、阻塞分别说明，写清跨端依赖及回退方式 |
| 接力 | 下一任务号、具体入口、第一条断言、仍需协调的共享文件 |

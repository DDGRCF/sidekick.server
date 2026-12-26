# Changelog

## [Unreleased]

### Features
- Bridge 根据 ACP 握手接入原生插话，并为 RPC 输入增加显式排队选项。
- 移除 Bridge 的 Rig 协调模块、`rig_provider`、`rig-clock` 调度线程、`rig_v1` 能力发布，以及 `docklet-hindsight`、`rig-core`、`rig-memory`、`jiff` 依赖和 `crates/hindsight`；对旧版 `RigRequest` 显式返回不支持错误。
- Rig 在派工前保存调用凭证，按前置步骤的验收结论放行，支持原成员返工、产物变更检查和重启后核对。
- Bridge 为已启用的 Rig 自动建立个人技能目录，同名技能按项目、Rig 专用、用户通用的顺序选取。
- 自动识别的 Rig 模型需要手机确认导入方可使用，移除只撤销当前工作目录的引用。
- Rig 通过 SDK 注册表选择服务商，可选读取本机 Pi 的 API 模型并按工作区保存手机选择，网关只接受本机授权的 HTTPS 地址。
- Bridge 和 Relay 发布程序裁剪符号表，保留开发构建的诊断信息。
- Rig 集中定义工具参数、权限和回放规则，拆分调度循环的会话范围与单步状态，并向手机返回脱敏的模型故障类别。
- Rig 改用内置的服务商接口流式回复，移除 Pi 模型通道和 Rig CLI。工作站须设置 `DOCKLET_RIG_MODEL` 与 `DOCKLET_RIG_API_KEY_FILE`。
- Rig 工作记忆直接使用官方 rig-memory 的 Pi 压缩策略，短对话不再固定在第 17 轮生成摘要。
- Bridge 默认使用官方 rig-core 0.47.2 定义和校验工具，移除独立维护的校验器副本。Rust 构建与文档生成统一采用 2 GiB 软阈值、3 GiB 硬上限。
- Rig 接受单条回复中的多个工具请求，独立读取并行，审批逐项处理，按原顺序回放结果和错误。
- 新增 docklet ui，支持在原生会话或独立临时会话中打开、更新、等待和关闭受限 A2UI 表单。
- Rig 支持原生工具定义与参数校验、受限纠错和按执行记录判定状态，拒绝审批后禁止本轮继续写入或派工。
- Bridge 持久化 Rig 任务和定时计划，重启后恢复可安全重查的任务，并通过加密连接发送审批和结果提醒。
- Rig 自动发现当前项目的技能和简介，支持手机指定本轮技能，按需分页读取并遵守工具权限。
- Rig 支持逐条确认项目偏好、工作经验和带来源的归纳，多轮查询可回查原文，遗忘来源时同步删除相关归纳。
- 将 Rig 长期记忆拆为独立 Rust 包 docklet-hindsight，可单独测试本地检索和向量模型，兼容原有记忆文件。
- Rig 记忆改用 Hindsight 默认的 BGE-small-en-v1.5，Bridge 在本地执行 384 维向量检索并复用未变化的事实向量。
- Rig 长期记忆移植 Hindsight 1.4.1 的等权倒数排名融合、RRF 重排、时间窗口候选选择与事实预算裁剪。
- 新增受限的 make rig-eval 入口和 Rust 评分器，按相同规则统计 Rig 与 Hindsight 的召回、排序和文档命中。
- Rig 记忆工具对齐 Hindsight 部分查询与返回字段，支持事实类型、正文预算、时间锚点和来源编号校验。
- Rig 用 Rust 融合离线稠密向量、BM25、实体图和事件时间，记忆工具支持时间范围并返回关系路径与原始证据。
- Rig 移植 rig-memory 的上下文估算和切分算法，Rust 本地记忆支持确认写入、相关性召回与证据反思，任务控制状态独立保存。
- Rig 新增工作区文件、搜索、并行读取、项目技能、Git、命令与本地 MCP 工具，支持单次审批、追加指令和跟进原会话。
- Rig 增加有界工具循环，支持查询受管任务、分页读取对话和关联文本产物、检索记忆和补派任务。
- Bridge 通过 Rig 协调原生 Agent，支持独立移交、按需推荐和工作目录级长期记忆。
- Docklet 本地 CLI 开放命令查询、JSON 输入、会话与终端管理、事件订阅、结构化答复、工作区检索和分块附件传输。
- Bridge 接收 Codex 和 ACP 原生标题，解析 Claude 自定义标题，使用首条有效请求兜底，Codex 过程消息不再替换最终回复预览。
- macOS Bridge 开发预览按应用包定位 Swift 投屏进程，沿用 v5 协议，Relay 仅支持 Linux。
- Bridge 拆分进程、终端和投屏模块，AMD 输出优先 VA-API，协商前预热失败可在同一授权内回退一次 VP8。
- Bridge 隔离 Linux 终端与主机能力，加入 Ubuntu 基础容器检查，区分 AMD 和 Intel 输出缓存并支持系统内存转 VA 硬编。
- 手机上传路径统一为 `.docklet/attachments/`，不再识别旧路径。
- Bridge 独立保存会话绑定和终端目录，避免重复恢复活动终端，默认停用 Neovim 探测与打开操作。
- Linux 投屏检测显示输出并按输出类型隔离硬件编码缓存。
- 投屏 v5 缓存经验证的编码路径，增加 VA-API 和 DMA-BUF 协商，暂停未选中的来源，按事件返回协商状态并异步采集网络反馈。
- 已连接的投屏允许 WebRTC 短暂断线，播放期间请求临时防空闲和防休眠，支持按设备和权限恢复共享。
- Linux Bridge 新增只读 desktop-status 命令，分别显示 GNOME 屏保、显示输出供电及 Portal 进程状态。
- Pi 接入当前供应商的 OAuth 额度，OMP 一次查询按供应商索引，模型切换清空旧额度并拒绝迟到结果。
- Linux 投屏 v4 组合申请屏幕与键鼠，按实际权限接收快捷键、输入法提交的文本和主动粘贴。
- 投屏按手机画面大小、解码压力和温度动态限流，点击投屏直接请求并尝试恢复屏幕与鼠标组合授权。
- Linux 投屏支持经系统授权的鼠标控制，输入通过独立的 WebRTC 数据通道直连。
- 投屏 v2 支持多屏切换、按设备记住系统授权的来源、横竖屏适配和可用时在显存内缩放转色。
- Linux 屏幕预览根据连续 RTT 趋势提前调速，弱网运动场景降分辨率，静态和小范围更新优先保留 720p。
- Linux 预览并行处理硬编探测和桌面授权，只缓存缩放后的待编码帧，连接建立时请求新关键帧。
- Linux 预览在缩放前排除静帧，硬件编码可直接使用桌面 RGB 格式，超大帧改为缩放后判重。
- Linux 预览增加 NVENC 低延迟 H.264、VP8 回退、丢包重传和基于 RTCP 的自适应码率与静帧抑制。
- Linux Bridge 可选内置只读屏幕预览，按连接授权和释放，通过 WebRTC 单向传送 VP8 画面。
- Bridge 转发 Claude 独立任务状态、Pi/OMP 委派工具的执行结果和 ACP 子会话编号，保留任务名称。
- 目录列表返回 Git 仓库标识，兼容工作树和子模块的 .git 文件。
- Bridge 新增 Codex 原生分支启动，传递子任务编号与状态，过滤上一轮迟到的工具事件。
- Bridge 按 Codex、Pi 和 OMP 提供的时限结束请求，处理 Claude 撤销，拦截迟到的回复。
- Bridge 切换历史分页后释放会话正文，空闲时回收可重建的历史缓存。慢连接合并同一轮次的连续草稿，尾段按剩余等待时间调度。
- Bridge 将文件摘要保存在独立的 SQLite 索引，合并相同的历史读取，按页排序无关联列表并限制缓存内存。
- 历史列表传递上级编号与子任务、分叉关系，分页前优先列出来源。子任务允许读取历史，禁止独立恢复。
- 实时消息和历史分页均识别手机上传的附件，保留原始引用，卡片显示文件原名。
- 已配对设备可以按路径读取 Bridge 账号可读的工作区外普通文件。助手消息和历史分页支持本地 HTML、SVG、图片等附件卡片，普通链接仍按需下载。
- 控制面按五类能力拆分，Relay 的 SQLx 查询统一在单连接入口执行，连接等待上限为 5 秒。
- Relay 存储及 OpenCode、Devin、Agy 历史读取统一使用 SQLx 0.9，保留 SQLite 文件格式，OpenCode 的消息和部件在同一读事务内获取。
- Rust Relay 和 Bridge 使用 Tokio、Axum 与 Tungstenite 异步通信，聊天和慢请求按事件唤醒，限制转发积压并减少历史正文和编码缓冲区复制。
- 可查询受支持的全局 npm Agent 版本、安装已确认的稳定版本并原地重启空闲会话。

### Docs
- 记录 Rig 委派的运行边界、Hermes 与 Codex 源码对照，以及后续验收场景。
- 屏幕预览验收步骤改用独立 WebRTC 接收端，移除对旧 Android HTML 页面的依赖。
- 记录八个 Agent 访问模式的实际请求、生效时机与后续验证要求，见 docs/access-mode-audit.md。

### Bug Fixes
- Agy 保留有效型号并更新备用目录，ACP 接收迟到的窗口信息，Agy、OpenCode 和 Devin 会在轮末与配置刷新时补查缺失用量。
- ACP 只上报窗口时把占用标为未知，保留同模型已观测的用量与容量。
- Rig 每次只派一个成员，等本次有效回复再决策。旧回复、运行中的消息和进度说明不再触发下一次派工。
- Rig 对可恢复的断流、限流和服务故障按剩余时限重试当前推理，不重新执行工具。Pi 等待自动重试时保持运行状态。
- Bridge 为手机新建的原生会话分配独立编号，修复同一目录关闭空 Codex 后立即重建报冲突、迟到的关闭请求可能误停新会话的问题。
- ACP 切换模型时保留先到的新模型确认，允许 agy 模型键失效后手动重选。Codex 历史列表独立读取原生改名。
- Rust 文档生成改在独立构建组执行，限制内存为 1536 MiB 并禁用构建交换，避免占用 Bridge 服务组的资源。
- Bridge 减少消息入库、长回复预览和附件分块时的重复复制，覆盖断线清理订阅和重连补发待答请求。
- 附件并发上传使用独立临时文件，避免交错完成时相互覆盖，修复上传目标变化时的重复加锁。
- Bridge 将 ACP 表单映射为提问卡，按原请求提交回答。中断时取消待答请求，超时后关闭无响应的会话进程。
- 投屏刷新已连通的编码缓存，优化独显上传前的重复帧检查、多屏核显限帧和 VP8 线程开销。
- 远程控制优先 NVIDIA 独显编码，然后尝试 VA 硬编，最后使用 VP8。历史缓存不再跳过优先级更高的编码器。
- 投屏在 RTP 格式就绪前持续向硬编码器送帧，修复 Intel VA 在真实桌面上只收到一帧而超时的问题。
- Linux 投屏为每次 Portal 请求生成独立标识，避免 GNOME 重复导出同一路径，授权成功后立即报告共享来源数量。
- 修复 Intel VA 硬编在横竖屏切换时复用错误尺寸的输入缓冲区导致画面冻结的问题。
- GNOME 锁屏时明确提示解锁后重连，Portal 启动成功后立即保存新授权，避免 PipeWire 初始化失败丢失恢复记录。
- Linux 投屏协商时拦截过期媒体帧，连接后保持 720p 和 30 帧上限，按接收反馈逐步提升初始码率。
- Pi/OMP 单轮中止、模型报错或无编号请求失败时保留会话和已收到的文本，允许继续发送。
- Codex 手动压缩只更新一条系统进度，原生压缩事件不再重复生成工具和草稿，保留自动压缩进度。
- 移交时发送来源 Agent、SID 和工作区，按来源会话取最新正文，创建新会话前先校验内容。
- 修复 Agy 等 ACP 会话在列表已空闲、进入聊天却又显示执行中的问题，空闲时不再回放上一轮的活跃草稿。
- 切换模型后重新解析上下文容量、用量和思考档位，切回时只复用该模型已知的容量。
- 恢复 Agy 时从当前会话最近的助手消息补齐缺失的模型和档位。原生列表缺失时在后台查询可选模型。
- Bridge 优先从 Grok 安装目录识别 grok 和 agent，避免将 Cursor 的同名命令当成 Grok。
- ACP 首次请求写入成功后立即推送运行状态，关闭后的迟到事件不再重启计时。
- 修复 Agy、Devin 和 Grok 忙碌时拒绝追加输入的问题。追加内容在当前轮完成后按发送顺序处理。
- 核心库的开发和测试构建拆分 LLVM 代码生成单元，保持单任务和原内存上限。
- OpenCode 执行中可以追加消息，上一轮完成后依次发送，停止时标明未发送内容。首次连接合并 ACP 窗口与计数，恢复 Devin 时读取主链指标。
- Agy 密钥环超时后按需检查临时回退标记，仅在密钥环已解锁且 CLI 明确未登录时重试，失败还原并退避。
- 权限面板按原生能力展示，Codex 和 Claude 以实际设置回执为准。会话忙碌时拒绝切换，设置默认模型不再附带权限。
- 工作区查询优先使用会话目录，按编号直接读取状态记录。新建面板能在没有活动会话时查询已安装的 Devin、Claude、OpenCode Go、Agy 和 OMP 额度。
- 长对话恢复时按原序号载入最近消息，较早记录仍可从磁盘分页读取。
- 独立终端随工作站提供，所有已配对设备可在允许的目录新建和挂接 Shell。同一目录可同时开启多个终端。Agent 白名单继续限制 Agent 启动。
- 切换终端时按工具传递原会话编号，Agy 使用 agy --conversation，OpenCode 使用 --session。新终端继承工作站的工具搜索路径，窗口缺失或已退出时明确报错。
- Codex 恢复时若编号未命中历史索引，使用 Bridge 核验过的本地历史文件重试一次。Codex 和 Agy 等 ACP 工具的启动错误按阶段显示，保留数字错误码并过滤原始报文。
- Codex 和 ACP 初始化或鉴权失败即关闭子进程，握手所有请求共享等待预算。
- Codex 成功结束时补交遗漏的流式正文，Android 重进会话时保护已提交回复及已加载分页。
- Rust 服务端分离会话、控制接口、认证和存储职责，为写入、HTTP 缓冲与吊销期间的握手增加保护。
- Codex 历史和摘要按提问编号还原异步答复，过滤接收回执和重复答复，避免在聊天气泡中展示内部 JSON。
- Rust Bridge 修复 Agy 等 ACP 会话的模型目录与配置同步，补齐 Agy 轮末上下文和 Claude、Pi、OMP 的实时模型，额度刷新结果同步到同一工具的活动会话。
- Codex 中断回归测试按实际启动通知等待目标轮次并核对中断编号，避免确认回包先到时误判。
- 活动列表回收已退出的原生 Agent，旧实例不再接受订阅、配置查询或发送，关闭竞态返回 NotFound。
- 后台分页获取 Codex 可见模型及推理强度，校验并在新轮次传递选择，避免界面切换后仍使用原模型。
- Codex、Claude 常规输入按确认顺序写入实时记录，避免多轮合并和提问错位。Codex 中途追加输入使用正在运行的轮次。
- 修复额度查询返回空列表、Codex 通知未进入配置流的问题。活动会话使用限频后台查询，Codex 的套餐可独立读取，查询额度时跳过会话枚举。
- Codex 恢复会话时可跨过大段工具输出找回最近的上下文。保留同一模型已知窗口，切换模型时清除旧读数。
- 按调用编号收尾 Codex 和 Claude 工具，空输出也结束，ACP 增量输出保留运行态。
- 本机控制 socket 改为 `$XDG_RUNTIME_DIR/oms-v3/bridge.sock`，与 Neovim 和当前部署一致。

### V3 迁移记录
- Codex 恢复按实时会话预算预留容量，使用 excludeTurns 避免重复下载历史。
- 增加受限的 Rust Bridge 和 Relay 发布构建入口及隔离容器启动检查。
- Pi 会话优先确认身份，在后台加载模型目录。流式切换到终端后可按实际进程和会话状态切回，空会话不再复用无效历史编号。
- Codex 原生及异步问题保留时间线位置，按问题编号返回答案。Pi 扩展区分通知、确认、选项与文本输入。

- 修复 Docker 中会话首进程抢占控制终端、混合终端订阅失败和 tmux 会话未挂接，空闲终端不再阻塞连接。

- Codex、Pi 和 OMP 手动压缩调用原生接口，压缩期间输入有界排队，成功后顺序提交，失败或停止时提示。

- 修复同一工具和目录下两段不同历史恢复时的运行 ID 冲突，保留同对话防重复启动检查。

- 会话历史和文件等慢请求只在顺序键空闲时占用工作线程，断线回收请求额度。根据请求状态调整回包等待，按帧数和字节预算批量发送积压事件。

- Pi Free 实验 RPC 启用工作区文件工具 read、write、edit、ls，使用只读扩展限制路径。非 RPC 模式继续禁用工具。

- 修复 Pi/OMP 草稿、提交和历史中出现的 DSML 文本调用，显示未执行提示并保留可复制的源码。Pi Free 增加工具使用指令。Pi、Claude、Codex、ACP 合并增量后，在模型暂停时自动补发尾段。

- 优化 Pi/OMP 分页历史和列表缓存。原生驱动复用 JSON 解码结果，合并高频草稿，订阅队列共享事件并修正替换时的字节计数。增加会话启动软预算和超限后的历史回读。

- 接通 Pi/OMP、Codex、Claude 和 ACP 的会话上下文快照和更新。保留轮次切换时的用量和会话能力。恢复时补读已验证的历史，减少大文件尾部读取开销，修正 Pi Free 恢复时被强制切回默认模型的问题。

- Pi 按发现目录向进程发送真实模型与思考级别切换指令，回读当前值并统一模型标识。新增隔离实验目录的 Command Code 免费模型同步脚本。

- Docker 浏览实验改为真实 Pi 与 Command Code 免费 Flint，保留离线样例，记录 Pi 历史恢复和模型隔离条件。

- 增加隔离的 Docker 浏览环境、一次性设备登记和模拟 Pi 数据。修复新设备首次打开会话时无法获取锚点、运行中登记手机公钥未生效、Pi 增量和用户回显遗漏、tmux 3.8 控制字符替换后找不到活跃终端。

- 修复：`SwitchToTerminal` 的缺陷。① 已存在的活终端会话因 `live` 判定取反而误报 `NotFound`，改为先查会话列表命中即返回；② 切换时生成新随机 instance 的 sid，不再复用 RPC 的 sid；③ 停 RPC 后等待写锁释放（250 ms 宽限 + 最多 1.5 s 轮询）；④ 工作区错误透传原信息。
- 修复：Pi 发现的三条 RPC 共享同一截止时间（不再各自 10 s 放成最长 30 s），`update_config` 时间戳写当前时间而非 0。

- 新增 [Agent 接手任务单](docs/agent-handoff.md)，明确任务依赖、共享文件和验收条件，修正验证手册中旧协议的比较方式。

- C3：切换到终端。`SwitchToTerminal` 经 `LocalBackend` 到 `BridgeService`：已是终端会话直接返回；live 会话运行中返回 `UNAVAILABLE`，否则校验工具/工作区后停止 RPC 进程并用交互式命令（codex resume、claude --resume、pi --session、omp --resume 按工具）在 tmux 重建。判据见 [设计文档](docs/design-v3.md#c3-切换到终端第五部分)。

- C2：Pi RPC 发现。启动时查询 `get_available_thinking_levels`/`get_available_models`/`get_state`，把思考级别、模型列表与当前模型写回配置，`sessionId` 绑定对话；`response_key` 按 id 关联响应。判据见 [设计文档](docs/design-v3.md#c2-pioomp-原生驱动)。

- C2：Pi/OMP 原生驱动。新增 `src/runtime/pi.rs`：`PiDriver` 翻译 Pi RPC 事件（agent/message/命令/UI 请求），`PiSession` 编排提示与中断；`BridgeService` 的 `pi`/`omp` 启动改走 `--mode rpc`（omp 按运行时模式映射 `--approval-mode`），`ManagedAgent` 增加 Pi 分支。判据见 [设计文档](docs/design-v3.md#c2-pioomp-原生驱动)。

- C3：会话交接。`HandoverSession` 经 `LocalBackend` 到 `BridgeService`：校验源/目标/备注，解析源会话（live Agent 或状态记录）并校验工作区，目标可指向现有会话或按工具启动新会话，提示 = 备注 +（可选）最近 200 条消息上下文后投递；单飞、参考文件与 `SwitchToTerminal` 未做。判据见 [设计文档](docs/design-v3.md#c3-会话交接第四部分)。

- C3：PTY 字节流。`STREAM_PTY` 可订阅：`LocalBackend::open_pty/read_pty/close_pty`（`BridgeService` 用 `PtyAttachment` 打开真实 PTY，cwd 校验工作区），20 ms 轮询发 `SessionEvent::PtyOutput`；`PtyWrite`/`PtyResize` 优先作用于 PTY、无 PTY 时回退复用器；退订与连接断开都会关闭 PTY。判据见 [设计文档](docs/design-v3.md#c3-pty-字节流第三部分)。

- C4：`AddWorkspace`。可创建新目录（`parent_path` + `folder_name`，拒绝 `..`/含 `/` 名字）或登记现有目录；`register_workspace` 时追加到运行时工作区列表并写回配置文件（保留其他字段），写回失败回滚；`validate_workspace` 改为动态列表，新增目录立即对浏览/读取/索引/上下文生效。判据见 [设计文档](docs/design-v3.md#c4-添加工作区第五部分)。

- C4：`OpenInNvim`。校验 cwd 后在 `state_dir` 匹配 nvim server；无实例返回 `opened=false` 与提示，有实例时生成 resume 命令与打开模板并执行 `nvim --server ... --remote-send`，失败上报 `UNAVAILABLE`；未做请求单飞与 `stop_remote_rpc` 交接。判据见 [设计文档](docs/design-v3.md#c4-在-nvim-中打开第四部分)。

- D1：进程信号与优雅退出。`sidekick-relay` 的 SIGINT/SIGTERM 经 `signal-hook` 转成 `RelayState::shutdown()`（停止接入、连接 200 ms 内关闭、`wait_idle(5 s)` 后退出 0）；`sidekick-bridge` 信号走 `SocketServer::close()`，与 `ctl stop` 同一收尾路径。新增 `signal-hook 0.3.18` 依赖（仅二进制用，审查见 `docs/tech-stack.md`）与端到端 SIGTERM 测试。

- D1：管理端静态界面。`/admin/ui` 及其子路径在鉴权之前挂载，静态资源不做 bearer 校验；二进制暂未打包前端时返回与基线一致的「admin UI 未构建」页（不读文件系统，路径穿越无泄露）。判据见 [设计文档](docs/design-v3.md#d1-管理端静态界面)。

- C4：主机目录浏览。`BrowseHostDirs` 经 `LocalBackend` 到 `BridgeService`：允许根 = home + 已登记工作区（解析软链接/去重/仅目录），越界返回 `FORBIDDEN`；只列目录、默认隐藏 `.` 目录，标记工作区与 git 仓库。判据见 [设计文档](docs/design-v3.md#c4-主机目录浏览第三部分)。

- C3：屏幕订阅。`Subscribe` 的 `STREAM_SCREEN` 改为可订阅：`LocalBackend::capture_screen`（`BridgeService` 走 `mux.capture`），每 120 ms 轮询、按 ANSI 哈希去重、内容变化才发 `SessionEvent::Screen` 并递增 `revision`；`Unsubscribe` 同时移除屏幕订阅，只有屏幕流时不占消息订阅配额。判据见 [设计文档](docs/design-v3.md#c3-屏幕订阅第二部分)。

- D1：帧生成器改为纯 Rust。新增 `examples/gen_frames.rs`（零第三方依赖），逐字节复现原 Python 生成结果（14 枚举 / 100 消息），`make gen-frames` 改为 `cargo run --frozen --example gen_frames && cargo fmt --all`；删除 `tools/generate_frames.py`，README 目录表同步。

- C4：工作区上下文。`GetWorkspaceContext` 经 `LocalBackend` 到 `BridgeService`：校验 cwd 后采集 `git status --porcelain -z --branch`、numstat 与按需 diff，合并未跟踪文件预览；按 `state_dir` 匹配 nvim 服务器（未连接时 `nvim_connected=false`）。判据见 [设计文档](docs/design-v3.md#c4-媒体上传与读取第二部分)。

- C4：工作区文件索引。`ListFiles` 经 `LocalBackend` 到 `BridgeService`：校验 cwd 后由 `workspace_index` 扫描（git 优先、否则遍历，上限 4000）并按查询过滤排序（`limit` 默认 200、上限 1000）。判据见 [设计文档](docs/design-v3.md#c4-媒体上传与读取第二部分)。

- C4：媒体上传与读取。`UploadMedia` 经 `LocalBackend` 到 `BridgeService`，从 session 解析 cwd 并校验工作区后由 `UploadStaging` 处理分块/sha256/并发与同名去重（`.sidekick/attachments/`）；`GetMedia` 走 `MediaStore::get_chunk` 分块读取，未知 id 返回 `NOT_FOUND`。判据见 [设计文档](docs/design-v3.md#c4-媒体上传与读取第二部分)。

- C4：工作区浏览接线。`ListDir`/`ReadFile` 经 `LocalBackend` 到达 `BridgeService`：先按 `validate_workspace` 校验 cwd（越界 `FORBIDDEN`），再由 `workspace_browse` 处理 `../` 逃逸、符号链接、非目录与缺失文件；读取沿用分块/整包语义。判据见 [设计文档](docs/design-v3.md#c4-工作区浏览第一部分)。

- C3：终端输入与尺寸接线。`PtyWrite`/`PtyResize` 经 `LocalBackend` 到达 `BridgeService`：文本写入走复用器字面粘贴，控制字节明确返回 `UNSUPPORTED`（不静默错写），尺寸按 `clamp_pty_dimensions` 夹取后 `resize-window`。Screen/PTY 订阅与交接仍未完成。判据见 [设计文档](docs/design-v3.md#c3-终端输入与尺寸第一部分)。

- C2：Agent 斜杠命令目录。`AgentSession` 缓存驱动声明（整体替换、含清空），ACP 解析 `available_commands_update.availableCommands`、Claude 解析 `initialize` 的 `response.commands`，非法名称过滤；`ListCommands` 返回该快照。

- C2：远端运行时接线。`Get/SetSessionConfig`、`ListCommands`、`BtwQuery`、`CompactSession`、`Get/Set/ClearAgentDefault` 与 `ListSessions.quotas_only` 从「不支持」改为经 `LocalBackend` 路由到 `BridgeService`；配置只更新非空字段、压缩返回忙/开始状态、Agent 默认读写 `agent-defaults.json`、额度无 Provider 时返回空数组。判据见 [设计文档](docs/design-v3.md#c2-远端运行时接线)。

- B3：Relay 背压与退出。Hub 锁内只计算目标（`status_broadcast`/`plan_route`），帧在锁外发送；每连接有界写队列（默认 256 条）+ 写线程 + 5 s 写截止，队列满回 `4429`、写失败回 `1001` 并尽力发出关闭帧；服务端 20 s 主动心跳、55 s 空闲关闭；`RelayState::shutdown` 停止接入、连接限时退出、端口可复用。判据见 [设计文档](docs/design-v3.md#b3-relay-背压与退出)。

- B1：配对公钥持久化。`PeerStore::pin` 改为先落盘、成功后才更新内存（无路径/写盘失败返回错误）；`finalize_xx` 在缺少存储、公钥长度错误或写盘失败时清理半建立会话、消费一次性 PSK、返回 `Rejected` 并丢弃完成包，不再误报 `Paired`；过期 PSK 拒绝时立即擦除。判据见 [设计文档](docs/design-v3.md#b1-配对公钥保存失败)。

- A3：长会话内存预算。消息保留上限 1 万条 / 32 MiB，超限拒绝追加或种子历史（不截断不重编号）；订阅队列 4 MiB 字节预算，超限丢弃非终态事件并补 `Reset`；订阅改为直达会话队列（删除每订阅 1 个 drain 线程与 128 条中转通道），`memory_usage()` 暴露消息/订阅/队列字节与丢弃计数；`TranscriptCache` 合并同一文件的并发解析（只解析一次）且不持全局锁读盘。判据见 [设计文档](docs/design-v3.md#a3-长会话内存)。

- A2：慢请求异步分发与心跳。Relay 读循环只处理校验与快帧，`ListSessions/ListHistory/GetMessages/GetMedia/文件与工作区读取/Start/Handover/Compact/Btw/ListCommands/UploadMedia` 进入每连接有界队列（16 条 / 1 MiB，满时回 `UNAVAILABLE`），由 4 个 worker 执行；按 `frame_timeout` 到点回新增的 `ERROR_CODE_TIMED_OUT=7`；结果按 `peer_id#N` 实例键回送，旧连接结果丢弃；同会话慢操作串行、跨会话并行；断开只取消未完成请求。ACP 请求超时改为 `RuntimeError::TimedOut`，缺失完成响应时不再混同为「不支持」，且不推断输入未送达。判据见 [设计文档](docs/design-v3.md#a2-慢任务与心跳)。

- A1：历史锚点与改写恢复。`GetMessagesRequest.anchor`（`MessageAnchor{seq, message_id}`）在同一快照上校验消息身份；等长替换、截断、重启后旧请求晚到都返回 `RESET_REASON_HISTORY_REWRITE` 与当前尾窗，普通追加与同轮工具状态推进不误报；锚点必填，缺失或为空返回 `INVALID_ARGUMENT`（全新协议，不兼容旧客户端）。同 SID 换对话清空轮次并保持 `event_seq` 连续。判据见 [设计文档](docs/design-v3.md#a1-历史改写与断线恢复)。

- 原生会话恢复沿用历史序号，活动会话分页和实时订阅共用消息链。修正最新序号、ACP 重复回放和草稿轮次。限制恢复与订阅窗口，历史缓存共享快照，增量文件按行读取。暂时撤下 terminal 能力声明。

- 显式启用本机回环 Relay，接入 WebSocket、Noise KK、V3 订阅推送、心跳与断线退避。修正升级头冲突、流写错误与分片超时。
- 接通本地 ctl 命令。Bridge 的 ACP 输入提交与轮次结束分离，工具状态更新复用原消息，Codex 与 ACP 绑定实际会话身份。

- 应用协议仅接受 V3。新增互斥分页、启动和运行时回复分支，握手前拒绝业务操作。升级要求 App 同步适配。
- 分离连接、订阅、手写校验与生成类型。修复未知 ACP 决策误选唯一选项，接通 Codex 和 Claude 的结构化问答。
- 新增按工作区与对话挂接活跃实例、指定行列新建 tmux 终端。范围与限制见 [架构审查](docs/architecture-review.md)。


### Features
- R1.1：Relay TCP 服务将活跃连接限制为 64 个，超限以 HTTP 503 关闭；accept 中断错误重试，其他监听错误返回；线程结束后通过 RAII 归还连接配额。
- R1.2：新增 `sidekick-relay` 二进制，接入已有参数解析、配置、SQLite 迁移、Ed25519 私钥创建与 TCP Relay 服务。支持版本输出与前台运行。
- R1.3：本地 Bridge Unix socket 将并发控制连接限制为 32 个；超限返回明确的 `UNAVAILABLE`，工作线程退出后自动归还配额。
- R1.4：新增 `sidekick-bridge` 前台进程入口，接通配置、0600 本地 socket、status/stop/version 与 `ctl status`。会话相关 ctl 暂时明确报错，等待 Service 实体接入。
- R2.1：新增 `BridgeService` 并接通 mux/state 会话列表、终端 capture/input/keys/stop，以及历史列表与消息分页本地 RPC；按配置拒绝未启用工具，历史存储错误映射为不泄露路径的本地错误。
- R2.2：Bridge Service 增加 Codex、Claude 与 ACP Agent 的受限工作区启动/恢复、会话列表、RPC watch/send 句柄、提示发送和关闭管理。
- 性能：Agent stderr 改为 128 行有界非阻塞队列，每行最多保留 64 KiB；满队列丢弃后续诊断行，避免子进程 stderr 积压耗尽内存。
- R2.3：native Agent 总会话数限制为 16，接入 interrupt 与审批回复接口；会话表锁在停止子进程和等待 Agent 回复前释放。
- R3.1：新增同步 `RemoteHandler`，接入 Hello、会话/历史/消息分页、终端输入按键、native start/stop/interruption/request-response 与 Presence ack。未接线的路由返回明确错误。
- R3.2：新增最多 32 个并发的 `RemoteSubscription`，把消息、草稿、配置、运行时请求、会话更新/关闭/重置映射为原有 V2 事件帧，并维持 peer/session 的事件序号和草稿身份。网络发送循环尚未消费该适配器。
- R3.3：收敛远端能力状态、接通订阅取消/替换/peer 清理入口、明确超时与关闭结果、校验 V2 事件身份、恢复 `after_seq` 的 turn 身份；分页和 quota 能力未实现时返回明确 unsupported，避免伪造游标或空成功。`RespondRuntimeRequest.cancelled` 不再中断整轮。
- R3.4：新增连接级 `RemoteConnection` actor，集中管理请求和订阅，负责 Subscribe Ack、Unsubscribe、重复订阅替换与公平事件轮询；每连接独立 peer scope，断连清理不会误伤同设备的新连接。实际 WebSocket 客户端尚未接线。
- R1.5：Relay 增加只读 `GET /healthz` 探活路由，不改变既有 HTTP/API 路由；Bridge Hello 工具安装状态按 PATH 与可执行权限判断。
- 建立独立 Rust 后端实验骨架，限制编译资源，强制安全 Rust、公开文档与代码质量检查。
- P1.1：新增 SID 路径规整与解析模块（`src/sid.rs`），显式注入虚拟 home 与当前目录，按词法规则处理相对路径、`~`、根目录、空格、Unicode 与尾斜线，不解析符号链接。
- P1.2：新增 SID 生成（`generate_sid`），复用标准 `sha2` 计算 SHA-256 后按工具名 UTF-8 字节长度截取并复现 Lua 下标，带/不带实例号均与 Go 基线逐项核对（生成时实例号原样透传、解析时校验）；固定向量改由仅测试依赖 `serde_json` 读取样本，未知 kind 失败。Makefile 增加同 guard 的定向 `lock-update` 目标用于索引缺失时更新 `sidekick-core`。
- P1.3：新增状态、配置、日志与写锁模块（`src/state`、`src/config.rs`、`src/logging.rs`、`src/writerlock.rs`）。状态按 SID 键探测/解析（旧格式、损坏、键错配、空白会话 id 均拒绝），保存采用临时文件同步后原子重命名加 `.bak` 备份（0600）；同目录双实例按实例号分别绑定并在重启后复验，未知实例不回退。配置对齐 TOML 默认值、`RELAY_*` 覆盖、思考等级原样保留、工作区软链逃逸拒绝与原子保存保留未知字段。原生事件尾读复现活动分类与 15 分钟陈旧降级。日志显式持有写入器输出文本/JSON 并按阈值与来源过滤，凭据路径查询脱敏。备份使用原子替换，写锁拒绝越界路径，子进程异常退出后验证锁释放。写锁对齐 Lua 路径方案并支持探测、竞争拒绝与释放。新增生产依赖 `toml` 1.2.3 与启用文件与进程接口的 `rustix` 1.1.6，`serde_json` 转为生产依赖，审查见技术栈文档。
- P2：新增 V2 帧编解码（`src/frames.rs`，由 `tools/generate_frames.py` 从 proto 生成）、单会话事件状态机（`src/session.rs`）与本地 Unix socket 控制面（`src/local_rpc.rs`）。编解码为标准库实现的 protobuf wire 格式：57 个 `Frame.body` 分支全部往返成立，与 Go `proto.Marshal` 的 57 组金样字节互为对照，未知字段与未知枚举保留，tag 字段号超过 protobuf 上限 2^29-1 时拒绝而不截断。状态机区分请求号、消息序号、事件号、轮次与草稿版本，订阅快照与实时事件在同一临界区交接，慢订阅者按软/硬上限折叠或标记重订阅，不阻塞发布者。本地控制面以 0600 socket 暴露 status/list/sessions/history/messages/rpc_* 命令，数据面通过 `LocalBackend` 注入，未实现能力返回 unsupported 而不是空成功。
- P2 复审：`decode_fields` 的字段号不再静默截断（新增 `CodecError::FieldNumberOverflow`，按 protobuf 上限 2^29-1 拒绝）；订阅队列硬上限触顶时在队尾放置去重的 `Event::Reset`，`rpc_watch` 收到后写 reset 帧并重拉尾部快照，删掉无人读取的 `resync_required`；本地控制面读请求行改为 4 MiB 有界读取，超限直接断开而不是在内存里攒完整行。
- P3 起步：新增历史模块基础设施 `src/history/mod.rs`（与 Provider 无关的纯逻辑）。预览按「去 ANSI → 去 Markdown 标记 → 折叠空白 → 160 字符封顶」实现；工具输出在 64 KiB 处按 UTF-8 字符边界截断；时间戳把 RFC3339（含小数秒与时区偏移）、Unix 秒、Unix 毫秒统一为毫秒；消息窗口分页复现基线的前进/后退两种游标语义（limit 0 取 100、上限 500、缺号按 seq 比较）；`clean_user_prompt` 剥掉 environment_context/system-reminder/permissions instructions/t3_code_* 等 harness 信封并优先取 `<USER_REQUEST>` 正文。根目录与环境全部注入，不读隐式全局状态。
- P3.2：新增 Codex rollout 解析器（`src/history/codex.rs`）、JSONL 枚举与有界读取（`src/history/jsonl.rs`）、工具调用状态配对（`src/history/tool_status.rs`）、内联图片转媒体部件（`src/history/media.rs`，自带 base64 解码与 SHA-256 媒体 id）与注册表（`src/history/registry.rs`）。列表摘要按文件大小分流：256 KiB 以内整份解析，超过则只读头 128 KiB + 尾 96 KiB 生成标题/预览/时间戳/估算条数；`Find` 先按文件名命中再按头部 `session_meta` 与摘要缓存复核。注册表提供跨 Provider 聚合（2 秒 TTL、cwd 过滤、base64url 游标分页）、定位，以及一次定位返回窗口/更多标记/最新序号/cwd 的 `get_messages_page`。
- P3.3：新增 Claude Code 解析器（`src/history/claude.rs`）。标题优先取 `summary` 记录、缺失时回落首条用户文本；`isMeta`/`isSidechain` 记录丢弃；只含 `tool_result` 的 user 记录归为 `ROLE_TOOL`，含文本的混合记录保持 `ROLE_USER`，用户文本经 harness 清洗；`thinking`/`tool_use`/`tool_result`/`image` 块归一化，工具输出 64 KiB 截断；大文件仍走头 128 KiB + 尾 96 KiB 摘要。注册表默认 Provider 增加 claude。
- P3.4：新增 Pi agent v3 树状 JSONL 解析器（`src/history/pi.rs`）。按 `parentId` 从最后一个消息节点回溯主链，分叉节点丢弃；`type=title` 节点优先做标题；`model_change` 等非消息节点不消耗序号；`toolResult` 角色的内容合并为单个工具结果部件（字符串或文本块数组），用户文本经 harness 清洗。根目录依次取 `PI_CODING_AGENT_SESSION_DIR`、`settings.json` 的 `sessionDir`、`PI_CODING_AGENT_DIR` 与默认 `~/.pi/agent/sessions`。注册表默认 Provider 增加 pi；`json_string`/`flatten_tool_result` 提为模块级共享函数，codex/claude 改为复用。
- P3.5：树状 JSONL 解析器参数化（`src/history/tree.rs` 取代 `pi.rs`）。`TreeJsonlParser` 用「Provider 名 + 根目录规则」两个字段复用同一套主链解析，新增 Oh My Pi（`omp`，根目录 `OMP_SESSION_DIR` → `~/.omp/agent/sessions`）实例，注册表默认 Provider 增加 omp；`build_entry` 改为接收字段结构体，避免参数膨胀。
- P3.6：新增 Grok Build 解析器（`src/history/grok.rs`）。目录布局为 `<root>/<urlencoded-cwd>/<session_id>/`，列表优先读 `summary.json`（标题/预览/条数/时间戳），缺失字段回落到 `chat_history.jsonl`；会话 id 必须是安全单层目录名（拒绝 `.`、`..`、含路径分隔符或空白）；reasoning 行不立即成条而是合并到后续 user/assistant/tool_result，文件末尾孤立 reasoning 单独成条；`<user_query>` 正文优先，`synthetic_reason` 与纯元数据用户行丢弃。注册表默认 Provider 增加 grok。
- P3.7：新增解析结果缓存与增量行读取（`src/history/incremental.rs`）。缓存按「大小 + 修改时间」命中；文件只在尾部追加时（inode 未变、大小变大、断点前 256 字节锚点未变）把状态机从句柄处继续消费新增的完整行，截断、替换或同长度改写会因校验失败触发整份重解析；LRU 上限 16 条、24 MiB，占用按消息编码体积估算。`Parser::messages` 增加 `cache` 参数，codex/claude/grok 接入（Pi/OMP 的树状记录需要全量节点，暂不接入并在文档注明）。
- P3.8：新增 Devin SQLite 解析器（`src/history/devin.rs`）与 SQLite 依赖准入。经负责人明确批准（选项见 docs/tech-stack.md 的 P3 审查记录），引入 `rusqlite 0.37.0` + `bundled`（打包 SQLite C 源码，构建期调用系统 `cc`），一律 `SQLITE_OPEN_READ_ONLY` + 3 秒 busy timeout 打开用户库。主链用只读递归 CTE 从 `main_chain_id` 回溯到根（深度上限 100000 同时截断损坏库的环），只取主链因而跳过影子兄弟行；`hidden=1` 的会话不进列表；`thinking` 支持字符串与 `{thinking}`/`{text}` 对象；列表结果按数据库大小+修改时间缓存。注册表默认 Provider 增加 devin。
- P3.9：新增 Antigravity CLI（`agy`）解析器（`src/history/antigravity.rs`）。列表优先读 `conversation_summaries.db`（只读、busy timeout，按 `parent_conversation_id` 过滤子会话，`step_count` 作消息数），缺库时回落扫 `brain/` 目录；transcript 的同一 `step_index` 后续快照**原位替换**（保留首次出现顺序），`PLANNER_RESPONSE` 的工具调用先登记 RUNNING、由 `GENERIC` 行配对成完成/失败（RUNNING 的后台命令保留到下一步收尾），`SYSTEM_MESSAGE` 在调用全配对后收尾剩余后台调用，`CHECKPOINT` 不产出消息。时间戳同时接受 RFC3339 与 `YYYY-MM-DD HH:MM:SS[.frac][±HH:MM]`；`workspace_uris` 的 `file://` 前缀与百分号编码会解码成 cwd。注册表默认 Provider 增加 antigravity（`agy` 别名）。
- P3.10：新增 OpenCode SQLite 解析器（`src/history/opencode.rs`），历史模块至此覆盖基线全部 8 个 Provider（codex、claude、pi、omp、grok、devin、antigravity、opencode）。列表只取未归档且无父会话的行（上限 300），隐藏 `/btw` 一次性会话；`Find` 要求 `ses_` 前缀并同样拒绝 btw；消息按 `message` + `part` 组装，工具 part 的结果拆成独立 `ROLE_TOOL` 消息交给共享配对逻辑结算状态，模型名拼成 `provider/model`。另提供 `context_usage` 读取最近一次非空 token 用量（顶层取不到时回退 `model.providerID/model.modelID`，比基线更宽容，已在进度文档标注差异）。
- P3.11：新增消息订阅（`src/history/watch.rs`）与 `Parser::watch`，8 个 Provider 全部接入。纯轮询实现（默认 120ms，与 Devin 基线节奏一致），不引入 fsnotify/inotify 依赖；语义与基线对齐：消息 id 前缀被改写或数量变少时先发 `Reset`，其余情况只补发新增或摘要变化的已提交消息，并在消息量足够时回看 16 条以捕捉同 seq 改写；读取失败发 `Error` 事件后继续下一轮而不是终止。`WatchReceiver` 丢弃或 `close()` 后后台线程退出。
- P4.1：新增原生 Agent 进程生命周期层（`src/runtime/`）。`AgentSession` 独占子进程，独占读线程按行读取输出（单行上限 16 MiB，超限即关闭会话），驱动（`Driver`）只做「行 ↔ 事件」翻译、不碰进程与状态机；事件统一落到 P2 的 `SingleSession`，因此序号、草稿合并、待决请求与订阅广播沿用既有实现。关闭路径统一：先发关闭帧 → kill 子进程 → 落 `Closed` 终态；`Drop` 也保证回收。`standard::StdChild` 提供标准库子进程（stdin 写、stdout 交读线程、stderr 逐行收集）。
- P4.2：`AgentSession` 增加 JSON-RPC 请求/响应关联（`next_request_id` / `rpc_request` / `Driver::response_id`）。带 `id` 且含 `result`/`error` 的行交给正在等待的调用方，不再当成事件；迟到的响应被丢弃。进程退出或会话关闭时 `fail_pending` 立即唤醒所有等待者（对齐基线 `failPending`），不必等到超时。这是 codex app-server 与 ACP 驱动的前置能力。
- P4.3：新增 Codex app-server 驱动（`src/runtime/codex.rs`）。提供 `initialize`/`initialized`/`thread/start`/`thread/resume`/`turn/start`/`turn/interrupt` 的请求行生成、thread 响应解析（thread id 与模型）、`turn/started`/`turn/completed`/`item/agentMessage|reasoning` 增量与完成、`item/started|completed` 的工具调用与结果消息、服务端请求（命令/文件/权限/提问审批）→ 运行时请求并可 `respond_line` 原样带回 JSON-RPC id、`serverRequest/resolved` 标记解决、限流与模型更新记录。`response_id` 只识别真正的响应行，服务端请求仍走事件路径。
- P4.4：新增 `CodexSession` 编排层（`src/runtime/codex.rs`）。用 JSON-RPC 请求把 `initialize` → `initialized` → `thread/start`（新会话）/ `thread/resume`（恢复）串起来，恢复响应缺 thread id 时**不新建会话**而是关闭并报错；`send_prompt` 发 `turn/start` 并等待响应，`interrupt` 用通知里记录的 turn id 发 `turn/interrupt`，`respond` 把审批决定原样带回服务端请求的 JSON-RPC id 并从待决表移除。`Driver` 增加 `as_any_mut`，`AgentSession` 增加 `write_raw`，编排层据此读写驱动状态。
- P4.5：新增 Claude Code `stream-json` 驱动（`src/runtime/claude.rs`）。控制通道（`control_request`/`control_response`，字符串 `request_id`）与事件流分开处理：`initialize`、`set_permission_mode`（按运行时模式映射 bypassPermissions/acceptEdits）、`interrupt` 生成控制请求；`stream_event` 的 text/thinking delta 合并成带 thinking+text 的草稿，`assistant`/`user` 行把 content 块转成文本/思考/工具调用/工具结果消息，`result` 行结束轮次并记录 token 用量与 `total_cost_usd`，`is_error` 时发错误事件。为此 `AgentSession` 的等待表改为字符串键（数字 id 的 Codex 仍走 `rpc_request`），`Driver` 的 `response_id` 换成 `response_key`。
- P4.6：新增 ACP 驱动（`src/runtime/acp.rs`），opencode / antigravity / devin / grok 共用。`AcpSpec` 参数化各工具的命令行（`opencode acp`、`agy acp`、`devin acp`、`grok agent stdio`）与协议差异（grok 需 `authenticate cached_token`、antigravity 需 `initialized` 通知）。提供 `initialize`/`authenticate`/`initialized`/`session/new`/`session/load`/`session/prompt`/`session/cancel` 请求行与 `apply_session_response`；`session/update` 的思考/正文块合成草稿，`tool_call`/`tool_call_update` 翻译成工具调用与结果消息，`usage_update` 记录上下文用量；`session/request_permission` 把 `allow_always`/`allow_session`/`allow_once`/`reject_once` 映射成 `acceptAlways`/`acceptForSession`/`accept`/`decline`，回复时把决策换回对方的 `optionId`，多选项下未知决策拒绝而不是瞎猜。
- 结构审查：README 增加「目录结构」一节（每层职责、命名与归属约定、新增 Provider/驱动的落点）；删除 `fixtures/history/` 下三份未被引用的重复样本目录；`src/runtime/acp.rs` 移除未使用的 `text_part`/`thinking_part`/`turn_finished_events`，`src/runtime/mod.rs` 移除未使用的 `CLOSE_TIMEOUT`。
- P4.7：新增 `AcpSession` 与 `ClaudeSession` 编排层（`src/runtime/acp.rs`、`claude.rs`）。ACP：`initialize` →（grok `authenticate`）→（antigravity `initialized` 通知）→ `session/load`（恢复）或 `session/new`，响应缺 `sessionId` 时关闭并报错；`send_prompt` 用请求 id 等 `session/prompt` 响应并在成功后收尾草稿与运行态；`interrupt` 发 `session/cancel`；`respond` 用原 `optionId` 回权限。Claude：启动时尽力发 `initialize`（失败不阻断，与基线一致）并按模式切换权限模式；`send_prompt` 直接写 `user` 行；`interrupt` 走控制请求并等待响应；`respond` 回 `control_response` 后从待回复表移除。
- P4.8：新增命令目录（`src/runtime/commands.rs`），对齐基线 `commands.go`。`CommandSpec::parse_list` 兼容 Claude（`argumentHint`）、Pi/ACP（`input.hint`）三种声明形状；`to_slash_commands` 去掉前导 `/`、拒绝空名与含空白的名字、`input.hint` 优先于 `argumentHint`、来源固定 `PLUGIN`；`CommandCatalog` 提供整体替换（新声明为空即清空旧目录）与快照。
- P4.9：新增额度快照缓存（`src/runtime/quota.rs`），对齐基线 `quota_cache.go`。注入式时钟；有快照且未过期直接返回，过期或缺失时在退避到期且无在途刷新时触发一次刷新（默认后台线程，调用方不阻塞）；刷新失败保留上一可用值并推进退避；`merge_newer` 只接受 `updated_unix_ms` 更大的观测。
- P4.10：`SingleSession::set_quota` 把额度快照写进会话配置并广播 `Config` 事件；迟到的旧快照（`updated_unix_ms` 更小）与已关闭会话的写入都被拒绝，等价于基线的 `publishCachedQuota`。
- P4.11：新增本地思考级别与默认模型解析（`src/runtime/local_thinking.rs`），对齐基线 `local_thinking.go`。按工具列出候选配置文件（项目内优先于 home），按扩展名读 JSON 或 TOML，`thinking_level_rank`/`normalize_level` 只接受运行时已知级别（拼错的配置项视为未配置）；Claude 支持 `modelSettings.<model>.effortLevel` 且不借用其它模型的级别；优先级为「每工具覆盖 > 全局覆盖 > Agent 配置文件 > RPC 报告值」；`clamp_thinking_level` 把请求级别夹到 Agent 支持的列表里。
- P4.12：新增 `AgentDefault` 应用逻辑（`src/runtime/agent_default.rs`）与运行时模式解析（`src/runtime/local_mode.rs`）。前者复现基线「失效模型作废整对、级别按模型能力夹取、无变化不写入」：`plan_agent_default` 纯计算、`config_request` 生成 `SetSessionConfigRequest`、`apply_agent_default` 在无计划时不调用写入。后者提供 `parse_runtime_mode`（覆盖 `plan`/`acceptEdits`/`bypassPermissions` 等别名）与 `resolve_local_default_runtime_mode`（每工具覆盖 > 全局覆盖 > Agent 配置文件 > CLI 默认，pi/omp 默认 `FullAccess`，codex 读 TOML `approval_policy`，claude 按项目→home 顺序读 `permissions.defaultMode`）。
- P4.13：新增 `/btw` 旁路查询（`src/runtime/btw.rs`），对齐基线 `btw.go`。命令识别、UTF-8 安全的首尾截断、有界转录（40 KiB/10 轮/12 KiB/4 KiB）与提示词拼装（上下文 → 兜底终端转录 → 引用 → 侧线程历史 → 问题）全部复现；`is_aside_text` 过滤历史 `/btw` 提问与旁白回答以保持侧线程隔离；`btw_command_spec` 复现 8 个工具的一次性参数（jiti `--no-session`/codex `--ephemeral`/opencode `--title sidekick btw` 等）；`execute_btw` 通过 `BtwRunner` 抽象注入进程执行，超时/非零退出/空白输出映射为基线的用户可见文案。
- P4.14：Provider 额度抓取与最小 HTTP 抽象。新增 `src/runtime/http.rs`（`HttpTransport` + 默认 `CurlTransport`、`clamp_percent`/`round_to_percent`）与 `src/runtime/timefmt.rs`（RFC3339 ↔ Unix 秒、`月-日`，不引日期库）。四个 Provider：`quota_opencode`（读 `auth.json` 的 `opencode-go.key`、浏览器 UA、按消耗排序窗口）、`quota_devin`（Connect `GetUserStatus`、`flexInt64` 兼容字符串数值、`hide*Quota` 与溢出余额摘要）、`quota_claude`（两种用量形态、5h→1d→7d 稳定顺序、过期或 401 时刷新 OAuth 并 0600 原子写回凭据）、`quota_acp`（`grok agent stdio` → initialize → `_x.ai/billing`，随用随付占上限的百分比）。全部经 `HttpTransport`/`AcpStdio` 注入，测试不联网。
- P4.15：额度抓取接线。`QuotaCache` 支持克隆句柄（共享状态）；新增 `src/runtime/quota_providers.rs`：`cache_policy` 给出每个 Provider 的 TTL（60s）与 Grok 额外 30s 失败退避，`ProviderQuotas` 按归一化工具名分通道缓存，`fetch_for_tool` 按工具分派四个 `fetch_quota`，`refresh` 提供同步抓取并落缓存的入口。
- P4.16：用量与额度汇总（`src/runtime/usage.rs`，对照基线 `usage.go`）。上下文占用百分比、窗口标签、Claude/Antigravity 上下文窗口推断、模型后缀拆分；Codex rollout `rate_limits`（毫秒级时间戳、credits 摘要）与「最近 3 个 session 文件」查找；Antigravity `usage --json`（Gemini/Claude-GPT 分组、组内 5h→7d、按活动模型排序）；OMP `usage --json`（Provider 显示名、窗口按 durationMs 升序、无模型时只有唯一报告才报套餐名）；Antigravity/Codex/Claude 转录尾部快照（模型、思考级别、上下文用量）。另补 `RawQuotaCache`（缓存原始负载，支持 TTL/退避/后台刷新）。
- P4.17：上下文压缩与模式映射（`src/runtime/compact.rs` + `SingleSession` 压缩状态机）。`format_compact_token_count`/`truncate_runes`/`compact_completed_detail` 复现基线文案（`1.5k → 400`、`已按要求压缩（…）`）；`should_auto_approve_for_mode` 使用基线的只读/写类工具清单（全权放行一切、只读任意模式、写类仅自动模式）；`CompactError::{Closed,Busy}` 的文案与 `ErrCompactBusy` 一致。会话侧新增 `next_id`、`begin_compact`（写 `compact_started` 系统事件并置 running，压缩中或回合进行中返回 Busy）、`set_compact_before_tokens`、`is_compact_active`、`finish_compact`（改写为 `compact_completed`/`compact_failed`，清草稿并复位 running）。`local_mode` 补 `runtime_mode_to_string`/`map_claude_permission_mode`/`map_codex_approval_policy`；`clamp_thinking_level` 改为基线的「先向上再向下」语义。
- P4.18：`StdChild` 进程组终止（对齐基线 `stdioProc.close`）。子进程用 `process_group(0)` 独立成组，`kill` 先 `try_wait` 回收已退出的进程，再对整组发 SIGTERM，1 秒未退出补 SIGKILL，500ms 仍未退出才退回单进程 kill——孙进程（如 `sh -c 'sleep &'`）随之终止，不再泄漏。
- P5.1：开 P5（bridge）。新增 `src/bridge/dialog.rs`：交互式 TUI 弹窗识别（对照 `dialog_parser.go`）。ANSI/OSC 剥离、`\r` 行尾规整、装饰横线判定、Pi 边框选择器（`/model`、`/thinking`、`/settings`，含 80x24 视口被裁时找锚点行与 footer 行过滤）、通用权限/模型/思考菜单、左侧栏切分避免右侧预览干扰、误判防护（`❯` 空闲输入框上下都是横线时视为聊天界面）；引入 `regex 1.13.2`（离线缓存已有，`default-features = false` + `std`/`perf`），`LazyLock` 编译一次且编译失败不 panic（不满足 `expect_used` 禁令）。
- P5.2：终端散文尾部提取（`src/bridge/prose_tail.rs`，对照 `prose_tail.go`）。`extract_devin_prose_tail` 以「最后一个 `❭` 行为输入框占位符」定页脚边界，向上吞掉规则线与空行，再取页脚之上的状态行（`Thinking`/`esc twice`/`Compacting`/`interrupt`），滚动区里最后一个 `❭` 才是轮次锚点——没有锚点就只报状态、不猜散文；收集时跳过 `◆`/`●`、规则线与纯 spinner 行，空行折叠成段落，少于 4 字符视为渲染残留。`extract_antigravity_live_status` 先确认底部有 `esc to cancel/interrupt` 且不是选择器页脚，跳过 `>`/`❯` 输入框块，再从 spinner 前缀或 `●`/`○` 活动词表里取 72 字符标签，最后兜底 `工作中…`。`strip_ansi` 从 `dialog.rs` 导出复用。
- P5.3：结构化草稿状态机（`src/bridge/streaming_draft.rs`，对照 `streaming_draft.go`）。`LiveStreamState` 复现基线四步：`begin_prompt`（UI 斜杠命令直接跳过、广播一次「思考中…」）、`on_agent_draft`（非活动草稿归一化为空快照、与已提交回复等价时抑制、相同快照不重复广播）、`on_committed_message`（user 清空尾部；assistant 仅在「有正文且无待处理工具」或「交互提问」时关闭草稿）、`active_model`（空则回落到工具名）。另含 `is_interactive_slash_command`（26 个命令）、`extract_message_plain_text`、提问/非提问工具调用判定与确定性 protobuf 摘要（`sha2`，`Message`/`InteractiveDialog` 的 wire 编码天然确定性）。
- P5.4：手机默认偏好存储（`src/bridge/agent_defaults.rs`，对照 `agent_defaults.go`）。`AgentDefaultStore::{new,get,set,clear,snapshot,path}`：文件不存在即空存储；同时接受基线写出的 Go 字段名（`Tool`/`Model`/`ThinkingLevel`）与小写写法；`set`/`clear` 落盘失败**回滚内存**（覆盖要恢复旧值、新建要删除、删除要恢复）；落盘为「目录 0700 + 临时文件 0600 + `sync_all` + rename」。
- P5.5：会话串线诊断日志（`src/bridge/chat_trace.rs`，对照 `chat_trace.go`）。`ChatTrace::{info,debug,warn}` 保留基线级别策略（路由决策 Info、逐消息流量 Debug，`SIDEKICK_CHAT_TRACE=1/true/yes/on` 时提到 Info）；`short_id` 按字节截到 12 以内且只切在字符边界（基线 `id[:12]` 可能切坏多字节）；`seq_of` 取最低/最高 seq；`RpcTraceWindow::observe/count_draft/flush` 统计 user/text/tool/draft 帧数，空窗口静默并清零。`logging::LogValue` 增加 `U32`。
- P5.6：帧串行化分派（`src/bridge/dispatch.rs`，对照 `dispatch.go`）。`FrameDispatcher::dispatch` 空键完全并发、非空键按 FIFO 串行并在队列空时移除键（只在空队列删除，任务不丢）；`frame_order_key` 覆盖全部会话级帧（Input/Keys/Subscribe/Unsubscribe/SetSessionConfig/Presence/Handover/Compact/PtyWrite/PtyResize/SwitchToTerminal）、`SetAgentDefault`/`ClearAgentDefault`（按工具串行）、`StartSession`（按 tool+cwd+恢复目标串行）与 `UploadMedia`（按上传 id 串行）；`StopSession`/`InterruptTurn`/`BtwQuery` 刻意不排序以抢占排队 RPC。
- P5.7：工作区媒体库存与分块下发（`src/bridge/media.rs` 核心部分，对照 `media.go` 的解析/缓存/分块）。`MediaStore`：白名单工作区（可热更新）、按 SHA-256 前 12 字节作 id 的登记去重、条目 LRU（256 条 / 64 MiB）、内存与磁盘两种来源的 `get_chunk`（偏移/上限/EOF/`next_offset`）、带 stat 缓存的 `hash_file_sha256_cached`。路径解析 `resolve_workspace_media`：`data:`/URL 拒绝、`~` 展开、绝对/会话 cwd/工作区相对三种尝试、软链接解析后必须落在白名单工作区、非白名单扩展名仅在 `deliver` 时放行、大小与常规文件校验。`extract_image_candidates` 用「显式嵌入优先 + 普通链接目标剔除」两段式（`.apk` 裸路径刻不成卡）。另含 `fit_bounds`/`kind_from_media`/`mime_type_for_ext`/`detect_image_mime`。
- P5.8：媒体尺寸探测与内联缩略图（`src/bridge/media.rs` 补 `probe_image_dimensions`/`make_thumbnail`）。加入 `image 0.25.10`（`png`/`jpeg`/`webp`）复现基线 `image.DecodeConfig` + 3600 万像素解压炸弹上限 + 最近邻缩放到 320 + 「PNG 优先（仅原 MIME 为 PNG）→ JPEG q78 → 都超 24 KiB 则放弃」；已足够小（≤24 KiB 且 ≤320px）原样返回；标准库解不出的格式在 ≤24 KiB 时也原样返回（基线同款行为）。`register_bytes` 现在带上宽高与缩略图。
- P5.9：分块附件上传（`src/bridge/media_upload.rs`，对照 `media_upload.go`）。`MediaStore::receive_upload_chunk` 校验顺序与基线一致：upload_id/总大小（16 MiB）/块大小（512 KiB）/溢出 → 工作区 `canonicalize` → 会话（偏移、总大小、并发上限 8、工作区一致性）→ 暂存写入（0600）→ `eof` 时校验 SHA-256 → 原子改名 `<cwd>/.sidekick/attachments/<sha12>_<safeName>` 并登记媒体库存；`sanitize_upload_filename` 复现去控制字符/路径分隔符、危险点名回退、按 MIME 补扩展名、80 字符截断；`ensure_attachments_dir` 先建目录再校验软链接是否仍在工作区内并写 `.gitignore`（与基线同序）。`UploadStaging` 负责空闲 10 分钟回收与 abort（关闭句柄 + 删暂存文件）。
- P5.10：工作区浏览（`src/bridge/workspace_browse.rs`，对照 `workspace_browse.go`）。`resolve_browse_root`/`resolve_browse_path`（相对路径、`.`/`./` 归一、绝对与 NUL 拒绝、软链接解析后必须仍在根内）；`resolve_absolute_browse_path`（散文里的绝对链接按全部白名单工作区判定）；`list_dir`（1000 条上限 + `truncated`、跟随软链接但跳过指向工作区外的条目、目录优先且大小写不敏感排序）；`read_file`（默认 256 KiB / 单块夹到 1 MiB / 内联 2 MiB 上限 + `truncated` / `DOWNLOAD_FILE_SENTINEL` 下载模式把上限提到 512 MiB / NUL 嗅探 8 KiB 判定二进制 / 越界与非常规文件拒绝）。
- P5.11：工作区管理（`src/bridge/workspace_manage.rs`，对照 `workspace_manage.go`）。`allowed_host_browse_roots`（home + 已登记工作区，软链接解析、去重、只留目录，全空则 NOT_FOUND）；`resolve_allowed_host_dir`（空路径落 home、`~` 展开、绝对路径要求、软链接后复核根包含、缺失/权限/非目录分别映射错误码）；`resolve_child_host_dir`（软链接跳出根即跳过）；`browse_host_dirs`（1000 条上限、隐藏目录开关、`is_workspace`/`is_git_repo` 标记、大小写不敏感排序、`parent_path`/`home_path`）；`validate_new_folder_name` 与 `plan_add_workspace`（建目录 `0755`、已存在/权限/逃逸分别映射、`already_registered` 判定，登记落盘交给调用方）。
- P5.12：原生终端 PTY 流（`src/bridge/pty_stream.rs`，对照 `pty_stream.go`）。`clamp_pty_dimensions`（0→80x24，列 20..400、行 8..200）、`pty_attach_env`（剔除 TERM/COLORTERM/TMUX*，强制 256 色与 truecolor，缺 UTF-8 LANG 时补 `C.UTF-8`）、`resolve_default_shell`、`short_dir_label`、`PtyAttachCounts`（归零即删）、`resolve_resize`（桌面端连着且未强制时跟随桌面窗格）、`PtyWriteCoalescer`（12ms / 16 KiB 触发、64 KiB 上限）。`PtyAttachment` 用 `rustix::pty` 开 master/slave，子进程经 `setsid -c --wait` 挂上 slave（等价基线的 `Setsid` 而不使用 `unsafe` 的 `pre_exec`），支持写入上限、TIOCSWINSZ resize、SIGHUP 进程组 + 800ms 宽限后 kill 的关闭语义。
- P5.13：Bridge 身份、设备与凭据（`src/bridge/creds.rs`，对照 `creds.go`）。`IdentityKey` 用 X25519（`x25519-dalek`，RFC 7748 夹取）生成/读取 `identity.key`（base64、0600、父目录 0700），`DeviceRecord`/`Credentials` 的 0600 JSON 读写，`relay_http_url`/`relay_ws_url` 双向转换，`AuthClient` 覆盖 RFC 8628 设备登录、开发端点批准、轮询注册设备、令牌刷新（401/403 → `AuthError::Fatal`）、配对 enrollment 与注销；HTTP 走注入的 `HttpTransport`，轮询走注入的 `Sleeper`，因此测试完全离线且不睡真实时间。新增依赖 `x25519-dalek 3.0.0-rc.1`、`base64 0.22.1`、`serde 1.0.228`（derive）、`getrandom 0.3.4`。
- P5.14：会话交接（`src/bridge/handover.rs`，对照 `handover.go`）。`truncate_utf8`/`tail_utf8` 只切字符边界；`reference_id` 优先用 SID 实例号、否则 `sha256(tool\x1fsid)` 前 8 字节；`agent_reference_markdown` 生成**不含对话内容**的引用文件（Agent/Provider/Session/Sidekick session/Instance/工作目录 + 原生会话与数据路径 + `sidekick-bridge ctl capture` 提示），`write_agent_reference` 以 0600 落盘；`collect_context_from_messages`（最近 6 轮、单轮 600 字节、总 2400 字节）与 `collect_context_from_capture`（剥 ANSI、去空行、保留末 20 行、超限取尾）复现基线两路上下文；`dedupe_key` 与 `note_within_limit` 供去重与大小校验。
- P5.15：变更操作语义去重与 fd 反查（`src/bridge/operations.rs`、`src/bridge/proc_conv.rs`，对照 `operations.go`/`proc_conv.go`）。`OpRegistry::do_once` 复现两层保护：在途请求等待并共享同一结局（`Condvar` + 可选超时），成功结果按 TTL 缓存、失败与 `ttl<=0` 完成后立即遗忘；`invalidate_session` 丢弃指向该会话的成功缓存。`resolve_conv_id_from_pid` 广度优先扫 `/proc/<pid>/fd`（最多 16 个进程），按工具解析 Antigravity（`.db`/`.db-wal`/`.lock`）、Pi/OMP（`session_<id>.jsonl`）、Grok、Claude、Codex（36 字符 UUID 尾巴）的对话 id，并拒绝不安全 token。
- P5.16：旁白/压缩校验与离线唤醒（`src/bridge/btw_compact.rs`、`src/bridge/push_watcher.rs`，对照 `btw_compact.go` 纯逻辑与 `push_watcher.go`）。前者：问题与压缩指令的大小校验（32 KiB / 4 KiB）、`/compact` 命令拼装、错误文案 → 协议错误码映射、工具归一化必填；后者：`PushWatcher::poll_once` 做状态差分（首次只建基线；新增待确认 → `approval`、新增提问 → `question`、回合结束且无待处理 → `turn_completed`、进入错误态 → `error`；会话消失即清理；工具名可沿用上次）。
- P5.17：工作区上下文快照（`src/bridge/workspace_context.rs`，对照 `workspace_context.go` 的 git/nvim 部分）。`parse_git_porcelain_z`（分支名清洗、重命名记录吞掉原路径）、`parse_git_numstat`（多次调用累加）、`synthesize_untracked_diff`（`new file` 预览、12 KiB 上限、截断标记、二进制/越界/目录拒绝）、`merge_git_workspace`（统计填充 + 未暂存/已暂存/未跟踪三段拼接 + 192 KiB 截断）、`match_nvim_servers`（精确 > 更长前缀 > 原序，去重）、`build_resume_command`（pi/codex/claude/agy/devin 与兜底）、`vim_single_quote`、`choose_str`、两段 nvim Lua 模板渲染与 `parse_nvim_snapshot`（缓冲区 20、诊断 50 上限）。
- P5.18：工作区索引与命令发现（`src/bridge/workspace_index.rs`，对照 `workspace_index.go`）。文件侧：`FileIndexCache`（15s TTL）、`scan_workspace_files`（有 `.git` 且 `git` 可用时优先 `ls-files -co --exclude-standard -z`，否则有界遍历并跳过 8 个构建/VCS 目录）、`filter_and_rank_files`（文件名前缀/包含 → 路径前缀/包含 → 子序列，同分短路径优先）、`fuzzy_subseq`。命令侧：六个工具的内置命令表、Sidekick 提示词、`/agents`、`.claude`、`.codex` 的项目与用户级 markdown 命令（子目录 slug 以 `:` 连接）、skills（读 `SKILL.md` frontmatter）、插件（`commands/` + `skills/`）、frontmatter 元信息解析与 96 字符截断，以及 `rpc_commands` 的「核心子集 + Sidekick 提示词 + RPC 上报」去重合并。
- P5.19：本地 ctl socket 协议（`src/bridge/socket.rs`，对照 `socket.go`）。`ControlRequest`/`ControlResponse` 的 JSON 契约（`omitempty` 等价 `skip_serializing_if`，字段顺序与 Go 结构体一致）、`parse_keys`（14 个按键别名，含 `KEY_` 前缀与 `c-c` 形式）、`call_socket`（连 0600 unix socket，单行请求/响应）、`SocketServer::bind`（目录 0700、socket 0600、替换旧 socket）、`handle_connection`（一行请求 → 注入 `SocketDispatch` → 一行响应，未知命令回 `INVALID_ARGUMENT`）。
- P5.20：RPC 会话配置桥（`src/bridge/runtime_bridge.rs`，对照 `runtime_bridge.go` 的纯逻辑）。`control_path_for_session`（从状态记录的 `conversation.data.control` 取 sideband 路径）、`sibling_control_file`、`parse_pi_snapshot` + `config_from_pi_snapshot`（pi 的 `.state.json` → 会话配置，含模型列表与思考级别兜底）、`config_command_line`（`set_model` 优先于 `set_thinking_level` 的 `.cmd.jsonl` 行）、`overlay_config_request`（写入后的乐观覆盖，避免立刻读回旧值）、`validate_approval_decision`（未提供的决策拒绝）、`find_pending_request` 与 `validate_respond_request`。
- P5.21：终端复用器抽象与 tmux 后端（`src/mux/{mod,tmux}.rs`，对照 `internal/mux/{mux,tmux}.go`）。`Backend` trait 覆盖 list/start/capture/input/keys/stop，`MuxRunner` 把 CLI 执行抽象出来（生产 `ProcessRunner`、测试假实现）；tmux 侧复现 `-L` socket 前缀、`=sid` 精确匹配、`list-sessions`+`list-panes` 解析（非法 SID 跳过、`pane_dead` 标记）、`capture-pane -e` 与 `display-message` 尺寸/光标、`new-session` 的 `-x/-y` 与按名排序的 `-e`/`env -u`、`load-buffer`/`paste-buffer` 粘贴、导航键 + Enter 的两段发送（30ms 间隔）、`resize-window`/`refresh-client`/`set-option mouse`/`kill-session`、错误映射（无服务器 → 空列表、找不到会话 → NotFound、按键白名单）。
- P5.22：zellij 后端（`src/mux/zellij.rs`，对照 `zellij.go`）。`list`（`-ns` 失败回落普通 `list-sessions`，「无活动会话/已退出」视为空）、`parse_list`（剥 ANSI、`[Created …]` 截断、`(EXITED` 跳过、非法 SID 跳过）、`strip_ansi`、`capture`（`action dump-screen -f`）、`input`（`write-chars` + 单独 `write 13` 回车，含 50ms 间隔；zellij 未知会话只写 stderr 却退出 0 也映射 NotFound）、`keys`（11 个按键的终端字节序列，逐次 `action write` + 30ms 间隔）、`stop`（`kill-session`）。`start` 与基线一样返回 `Unsupported`。
- P5.23：Relay 认证原语（`src/auth/{tokens,ratelimit}.rs`，对照 `internal/auth/{tokens,ratelimit}.go`）。`tokens`：Ed25519 PKCS8 PEM 密钥的读取/生成（0600、父目录 0700）、`issue_access_token`（`EdDSA` JWT，claims 含 `sub/jti/iat/exp/device_id`，手工 RFC 7519 拼装 + base64url，避免引入 JOSE 生态）、`verify_access_token`（算法、签名、过期、空 `sub` 全查）、`generate_opaque_token`/`hash_token`/`random_code`。`ratelimit`：每键令牌桶（注入时钟），每 256 次操作或超上限时扫描清理，超限淘汰最旧桶。新增依赖 `ed25519-dalek 2.2` + `ed25519 2.2.3`（`pkcs8`/`pem`）。
- P5.24：L2 Noise 传输（`src/noise/{chunk,peers,session}.rs`，对照 `internal/noise`）。`chunk`：9 字节头（u48 msg_id | u8 flags | u15 len）、60 KiB 分块、8 MiB 帧上限、重组器（半成品上限 64、超限丢弃）；`peers`：`deviceID → base64(pubkey)` 0600 JSON 固定与 `verify`（`peer not pinned`/`peer static key mismatch`）；`session`：用 `snow 0.9.6` 复现 `XXpsk3`（PSK 位置 3）与 `KK` 两种握手、`chunk_frame`/`encrypt_chunk`（支持按优先级交错加密）/`encrypt_frame`/`decrypt_chunk`，握手完成后清零 PSK 并记录对端静态公钥。
- P5.25：Relay SQLite 存储（`src/store/{mod,queries}.rs`，对照 `internal/store`）。迁移脚本原样内嵌（`fixtures/migrations/`），`Store::open` 开 WAL + `busy_timeout(5000)` + 外键，`migrate` 按文件名排序并逐条 `BEGIN IMMEDIATE` 记入 `schema_migrations`；查询覆盖用户（Upsert/按 id/按 gh_id/列表/禁用/TOTP 与恢复码）、一次性表（OAuth state、授权码、MFA 工单，均「不存在/已用/过期」三态）、RFC 8628 设备码（批准/消费）、刷新令牌（同族轮换，**重放即吊销整族**）、设备（注册/查询/推送端点/吊销/活跃时间）、配对（创建/轮询/批准，双方置为 `paired`）、审计事件分页。时钟注入，过期语义可确定性测试。
- P5.26：Agent 翻译器纯逻辑（`src/agentstream/translator.rs`，对照 `translator.go`）。`Event`/`WatchRequest` 与 `canonical_tool`（`agy`→`antigravity`）、`message_has_text`、`format_running_tool_status`（`正在运行 <tool> · <target>…`）、`extract_tool_draft_target`（10 个候选键、路径取 basename、多行取首行、28 字截断）、提问/非提问工具判定，以及 `infer_draft_details`（user→思考中、tool→思考下一步、助手交互提问→结束、运行中工具→状态标签、已完成工具→执行工具中、纯文本→结束、仅思考→思考中，并用默认模型回填）。
- P5.27：Agent 适配器状态机（`src/agentstream/adapters.rs`，对照 `pi_adapter.go`/`codex_adapter.go` 与三个结构化适配器）。`translate_watch_events`（解析器事件 → Message + 草稿，`Reset`/`Error` 透传）；Pi：`resolve_pi_events_path`、`parse_pi_sideband_line`、`PiStreamAccumulator`（15 种事件类型、按 contentIndex 拼接块、思考尾部 1600 字截断、`take_if_changed` 去重、活动→结束边界强制冲刷）；Codex：`CodexLifecycle`（`turn_context` 模型、`task_started`/`agent_reasoning`/`exec_command_begin`/`agent_message`/`task_complete` 生命周期）；`events_for_message` 便捷入口。
- P5.28：Relay 设备路由中心（`src/relayhub/mod.rs`，对照 `relayhub.go`）。L1 握手/应答 JSON、`validate_handshake`（设备/类型/版本三项一致）、`paired_devices`（只列异类设备并带在线位）、`broadcast_status`（同用户异类对端）、`route_binary`（16 字节目标前缀、转发时改写为发送方 UUID、目标越权或已吊销 → 4404、目标离线回 `peer_offline`、消费者满 → 4429 断开以免密文失步）、`handle_control`（`ping`→`pong`、bridge 的 `push_notify`）、连接登记/替换/吊销（4401）与 UUID 文本互转。WebSocket 收发经注入的 `PeerTransport`。
- P5.29：最小 HTTP/1.1 与 WebSocket 基础层（`src/net/{mod,http,ws}.rs`）。HTTP：请求解析（方法/路径/查询串/头/体）、`query_params`、`read_request`（按 Content-Length 读满、64 KiB 头限制）、`HttpResponse::{json,text,render}`（自动补 Content-Type/Content-Length）、`write_response`。WebSocket：`accept_key`（SHA-1 + base64，RFC 6455 示例校验）、`encode_frame`/`decode_frame`（0/1/2/8 字节长度、掩码位校验、分片与非结束帧）、`WsStream`（阻塞读写、自动回 pong、分片合并、关闭帧）。新增 `sha1 = "0.10.7"` 依赖。
- P5.30：Relay 客户端状态机（`src/relayclient/{mod,compress,client}.rs`，对照 `internal/relayclient`）。线缆压缩：≥1 KiB 透明 gzip（仅当更小）、已压缩媒体 MIME 跳过、gzip magic 自动识别、8 MiB 解压上限、版本缺省补 V2。会话管理：`SessionManager`（XXpsk3 一次性 PSK 配对与固定公钥、KK 重连需已固定公钥、传输分片解密、失步丢弃会话、L2 帧按类型分发）、`Backoff`（±20% 抖动、10 秒存活重置、15s 封顶）、`ControlText`（`updated` 下线与 `peer_offline` 触发丢弃对端）、`short_device_id`（按字符边界切 8）、`push_notify_payload`。新增 `flate2 1.1.9`。
- P5.31：离线推送（`src/push/mod.rs`，对照 `internal/push/push.go`）。`normalize_kind`（unifiedpush/ntfy，空值默认 unifiedpush）、`normalize_event_kind`（approval/question/turn_completed/error/test）、`validate_endpoint`（https 强制、2048 长度、禁止内嵌凭据、localhost/.local、IPv4/IPv6 回环私网链路本地区段、`allow_private` 仅放行 http+内网）、`Notification` JSON（空字段省略）、`Sender`（15s 冷却，审批/提问 3s，`test` 不限流，2048 条后清理 60s 前记录）、`build_request`（unifiedpush JSON / ntfy text/plain + Title/Priority/Tags 头）、`format_ntfy` 文案。
- P5.32：认证服务纯逻辑（`src/auth/server.rs`，对照 `internal/auth/server.go`）。完整路由表（29 条，含方法/路径模式/处理函数名/鉴权/管理员/限流档位）与 `match_route`（`:id` 参数提取）；`allowed_redirect_uri`/`is_browser_redirect`（`sidekick://` 深链、自身回调、设备批准页、`/admin/ui/` 前缀）；`bearer_token`；TOTP：`base32_decode`、手写 HMAC-SHA1、`totp_code`（6 位/30 秒，通过 RFC 6238 五个向量）、`validate_totp`（±1 窗口常数时间比较）、`TotpReplayGuard`（按用户时间步防重放）。
- P5.33：`bridge/service.go` 纯逻辑（`src/bridge/service_logic.rs`）。`ServiceError` 与 `map_mux_error`（四类复用器错误 → NOT_FOUND/UNSUPPORTED/INVALID_ARGUMENT/INTERNAL）、`proto_workspaces`（末段取名）、`message_reply_preview`（Markdown 清洗七条正则 + 180 字截断，对照 `runtime.MessageReplyPreview`）、`is_final_assistant_prose_message`、`activity_from_last_message`（用户/工具/助手三态、3 分钟新鲜度、提问工具判等待输入）、`apply_transcript_activity`（`enrichActivityFromTranscript` 的全部状态分支）、`owner_score`（存活>RPC>本地附着>4 秒粒度活动）、`dedupe_conversation_sessions`（provider 优先分组、保留最高分）、`live_conv_to_sid`、`stamp_conversation`、`key_name`/`keys_summary`、`resume_op_key`。
- P5.34：`bridge/remote.go` 纯逻辑（`src/bridge/remote_logic.rs`）。`frame_timeout`（Subscribe 不超时、四类长任务 120s、十三类操作 15s、其余 30s）、`fnv64`（FNV-1a 64）、`plan_subscribe`（内容流优先，仅 notify 为后台通知模式）、`ChatSeqTracker`（对端 Hello 能力记录、`chat_identity_v2` 强制校验、事件序号单调递增、用户消息开启新回合、`reset` 清空、草稿修订号盖章与占位回合 id、`advance_turn_seq` 仅在更大时推进）。
- P5.35：三个 bridge 小模块。`src/bridge/agent_defaults_rpc.rs`（`validate_agent_default_tool`、`get_agent_default`、`set_agent_default`、`clear_agent_default`，对照 `agent_defaults_rpc.go`）；`src/bridge/leases.rs`（`find_mux_conversation_owner`：按 nvim 持久化的会话绑定匹配、跳过死 pane、cwd/标题取状态记录；`rpc_owner`）；`src/bridge/rpc_socket.rs`（`message_anchor` 确定性 protobuf SHA-256 前 12 字节、`rpc_anchor` 四重校验、`tool_output` 字符边界截断、`control_event_frame` 六类事件映射、角色/状态/活动名）。
- P5.36：会话清单扫描（`src/bridge/session_scan.rs`，对照 `Service.scanSessionsRaw`/`ListSessions`）。`scan_sessions_raw`：runtime 会话优先、复用器会话按 id 去重、`attached_locally` 依据远程 PTY 数重算、死 pane 标记非 live、状态记录补 cwd/标题/实例号/会话绑定与 `control` 旁路事件路径、shell 会话默认标题 `终端 · <目录>`、会话绑定回退「pid 反查 → 已记住绑定」并回传新绑定、原生活动细化；`list_sessions_sorted`（按最近活动倒序 + 去重）、`index_by_id`、`backend_name`。
- P5.37：二进制入口参数解析（`src/cli/mod.rs`，对照 `cmd/sidekick-bridge` 与 `cmd/sidekick-relay`）。`parse_bridge_command`（九个命令与三种版本写法）、`parse_flags`（`-f v`/`-f=v`/`--f`/布尔写法/`--` 终止/首个非标志即停）、`parse_serve_flags`、`parse_ctl_flags`（13 个标志与 lines=2000/limit=100/after=0 默认值、逗号分隔按键、数字校验）、`parse_login_flags`、`parse_socket_flags`、`parse_enroll_flags` 与 `default_enroll_png`、`resolve_cfg_path`、`parse_relay_args`（`-version` 与默认 `/etc/sidekick-relay/relay.toml`）。
- P5.38：二维码渲染（`src/bridge/qr.rs`，对照 `qr.go`）。`render_ascii_qr`（UTF-8 半块字符 `█▀▄`、上下各两行静区、左右各 4 空格边距）；`encode_qr_png`/`write_qr_png`（10 倍缩放、4 模块静区、灰度 PNG、父目录自动创建、文件 0600）。引入纯 Rust `qrcode = "0.14.1"`（EC level M、自动版本）替代基线的 `boombuler/barcode`。
- P5.39：`Service` 流程逻辑（`src/bridge/service_flow.rs`）。`build_hello`（14 项基础能力 + 可选 `native_pty_v1`、工具按归一化名挂额度、工作区末段取名）、`SessionListCache`（500ms TTL、失效、覆盖）、`ConversationCache`（忽略空值、覆盖）、`resolve_input_target`（同会话重复按归属分重路由，provider 归一化比较）、`resolve_stream_target`（七种来源：invalid/rpc/unknown-session/dedupe-owner/session-record/sticky-cache/unbound）。
- P5.40：`RemoteHandler` 帧构造与路由表（`src/bridge/remote_frames.rs`，对照 `remote.go` 的 `reply`/`replyAck`/`replyErr` 与 `processFrame` 分支）。`reply_frame`（V2、`reply_to` 为 0 时分配 `id`）、`ack_frame`、`error_frame`、`event_frame`（`id`/`reply_to` 固定 0）、`frame_route_name`（覆盖全部 34 个请求分支，应答/事件归 `unsupported`）、`capabilities_from_list`/`supports_chat_identity`。
- P5.41：认证 HTTP 纯逻辑（`src/auth/http.rs`，对照 `auth/server.go` 的 `jsonErr`/`requestIDMiddleware`/`isQuietPath`/`handleRelayInfo`/`devLoginAvailable`/`hasProxyHeaders`/`handleGitHubStart`）。`json_error`（`{"error":{code,message}}`）、`request_id_from_header`（≤64 字符沿用否则重生成）、`is_quiet_path`（`/admin/ui/` 静态资源四前缀）、`has_proxy_headers`（四种代理头）、`dev_login_available`（开关 + socket 回环 + client IP 回环，支持 `[::1]:port`）、`relay_info_body`、`query_escape`/`encode_query`（Go `url.Values.Encode` 字典序）、`github_authorize_url`、`default_redirect_uri`。
- P5.42：认证 HTTP 处理实体（`src/auth/handlers.rs`，对照 `auth/server.go`）。`AuthServer`（配置 + 存储 + Ed25519 签名）与 `handle` 分发（请求 id 回显、路由匹配、404/501）；已迁移处理：`/auth/relay`（开发登录可见性）、`/auth/device/code`（设备码 + 8 位用户码落库、10 分钟有效期、5 秒间隔）、`/auth/token/exchange`（授权码消费、禁用拒绝、强制 TOTP 返回 202 MFA 工单）、`issue_token_pair`（访问令牌 + 刷新令牌族落库）、`/auth/token/refresh`（轮转、重放审计 `refresh_replay`、禁用账号与吊销设备拒绝）、`/auth/logout`（按令牌哈希吊销家族）、`authenticate`（Bearer 校验）。`Store::now_ms` 公开。
- P5.43：认证服务设备与配对处理（`src/auth/handlers.rs`，对照 `auth/server.go`）。`dispatch` 对 `route.auth` 路由先做 Bearer 鉴权（吊销设备与禁用账号一律 401）；新增处理：`/devices` 与 `/devices/pair`（登记设备 + 签发绑定令牌 + 审计）、`GET /devices`（附在线标记，回调可注入）、`POST /devices/enroll`（仅 bridge 凭证，6 位数字短码 + 轮询令牌）、`GET /devices/enroll/poll`（pending/approved/expired 三态与归属校验）、`POST /devices/enroll/approve`（限流、`eid` 别名、手机归属校验、409/410/404）、`DELETE /devices/:id`（吊销 + 回调）、`PUT/DELETE /devices/:id/push`（端点与投递方式校验）、`POST /devices/:id/push/test`（测试推送，传输可注入，2xx 才算成功）、`GET /auth/device/approve`（内嵌 HTML 批准页 `no-store`）、`POST /auth/device/approve`（大小写/空白归一化）、`POST /auth/device/token`（202 pending / 令牌对）。`push::PushRequest::to_http_request` 与 `push::deliver`；批准页 HTML 提取为 `src/auth/device_approve.html`。
- P5.44：TOTP 三接口与恢复码（`src/auth/totp.rs` + `src/auth/handlers.rs`，对照 `handleTOTPEnroll/Confirm/Verify` 与 `resolveUserFromAuthOrTicket`）。`generate_totp_secret`（20 字节 → 无填充 base32）、`otpauth_uri`（`algorithm=SHA1&digits=6&issuer&period=30&secret`）、`generate_recovery_codes`（10 个 10 字符）、Argon2id 哈希/校验（PHC 字符串，替代基线 bcrypt）、`TotpReplayGuard` 接线到 `AuthServer`。处理：`/auth/totp/enroll`（Bearer 或工单、已启用 409、保存待确认密钥）、`/auth/totp/confirm`（码校验、生成并哈希 10 个恢复码、来自工单时消费工单并下发令牌对）、`/auth/totp/verify`（限流键 `totp:<ticket>`、428 未注册、TOTP 或一次性恢复码、审计 `totp_failed`/`recovery_code_used`/`totp_verified`、消费工单后签发令牌对）。新增依赖 `argon2 0.5.3`。
- P5.45：GitHub OAuth 处理（`src/auth/handlers.rs` + `src/auth/http.rs`，对照 `handleGitHubStart`/`handleGitHubCallback`/`exchangeGitHubCode`）。`/auth/github/start`（回跳白名单校验、state 落库 5 分钟、302 到授权页）；`exchange_github_code`（表单换令牌 + `GET /user`，HTTP 传输可注入，默认 curl）；`/auth/github/callback`（state 一次性消费、允许名单、禁用账号、`sidekick://` 与浏览器回跳走一次性授权码并 302、其余直接返回登录结果）；`append_query_param`（Go `url.Values.Encode` 语义）；`query_unescape`（`+` 与 `%XX` 解码）。
- P5.46：管理员四接口（`src/auth/handlers.rs` + `src/store`，对照 `handleAdminUsers`/`handleAdminAudit`/`handleAdminAuditStats`/`handleAdminPatchUser`）。`admin_logins` 权限校验（非管理员 403）；`/admin/users`（用户表 + 审计足迹 `last_seen_at`/`audit_events`，空字段省略）；`/admin/audit`（`limit`/`offset` 分页、事件 JSON 形状与基线标签一致）；`/admin/audit/stats`（`days` 默认 14、1–90 夹取、8 个负面事件名、`bucket_audit_days` 分桶）；`PATCH /admin/users/:id`（仅 `disabled` 布尔、禁用时对每台设备触发吊销回调、审计 `admin_user_patched`）。`Store::user_activity_by_user` 与 `Store::audit_event_counts_since`。
- P5.47：开发免登录处理（`src/auth/handlers.rs`，对照 `handleDevLogin`）。`/auth/dev/login`：代理头检查（`dev_login_proxied` 403）、回环校验（`dev_login_disabled` 403）、默认账号取 `admin_logins[0]` 或 `dev`、`upsert_github_user` 与 `dev_login` 审计、签发令牌对。该用户随后可访问管理员接口（已有审核校验）。
- P5.48：Relay 服务骨架（`src/relay/server.rs`，对照 `cmd/sidekick-relay/main.go` 与 `relayhub.ServeGin`）。`RelayState`（`AuthServer` + `Hub`，自动接线在线查询与吊销回调）；TCP 连接循环：HTTP 请求交给 `AuthServer::handle`，`/ws/device` 升级（鉴权 + 设备凭证 + Upgrade 头 + `Sec-WebSocket-Accept`）→ L1 握手校验 → ack（配对设备带在线位）→ 登记与上下线广播 → 读循环（ping/pong、二进制路由、越权关闭 4404、断开仅在仍是当前连接时广播离线）→ 握手非法关闭 1008。
- 逻辑修复（审查发现）：codex 工具调用的 `call_id` 之前留空，导致工具结果配不上、状态永远 RUNNING；`Driver::encode_prompt` 改为返回 `Option`，需要请求 id 的 codex/ACP 返回 `None`，`AgentSession::send_prompt` 明确拒绝而不是写出缺 id 的非法请求；`AgentSession::start` 去掉与外层重复的 `now_ms` 参数，统一取 `LaunchSpec`；`history::watch` 相同错误只上报一次，避免会话被删后每轮刷屏。

### Docs
- 记录 Rust 1.100.1 技术栈、分阶段依赖审查与受限 make tree 入口。
- 增加 AI 迁移任务、验证流程、进度模板及 328 个基线测试和 57 个协议帧的覆盖清单。

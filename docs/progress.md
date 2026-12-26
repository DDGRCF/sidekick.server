# 进度与交接

## 2026-12-26　ACP 迟到的模型和上下文

本轮服务端基线 174dccd，主仓开始于 781d512，Android 改动提交 b40de2e。模拟 Agy 占位键和晚到的窗口，修改前 77 项通过、2 项失败。已确认的型号被占位键替代，321 个已用 token 收到目录后仍缺少 4096 的容量。现已隔离未列入目录的占位型号和伴随用量，允许原生列表替换备用列表。轮末转录未落盘时可延迟补读，前台配置刷新可再试。旧轮次、旧模型及迟于原生计数的结果失效。Android 将缓存目录标为待确认，RPC 设置入口不向对话写入命令。

首次验证 801 项通过，文档生成受 2 GiB 软阈值限制，峰值 2293342208 字节，未发生 OOM。补充占位键伴随用量和备用目录回归后停止旧版文档任务，退出码 2。保持资源限制，设置 MALLOC_CONF=narenas:1,dirty_decay_ms:0,muzzy_decay_ms:0 再运行 make verify，802 项通过，失败和忽略均为 0，峰值 1946746880 字节。Android 全量构建及主仓 ./scripts/check 通过。验证日志在 /tmp/docklet-recovery.6MEge562/ 下的 red、verify、old-docs、final-verify、android 和 integration。仅使用合成协议、转录及本地测试，不使用真实对话、账号或生产连接。用户未能确认原始提示，仍需在受控测试环境中核对 Agy 具体版本返回的错误类别与时序。

## 2026-12-26　原生插话与排队

服务端基线 b32c68a，主仓开始于 2178627。模拟 Agy 和 OpenCode 握手，修改前 runtime_acp 27 项通过、1 项失败，原生插话能力始终为 false。修复后握手控制插话分发。显式排队使用原生 followUp 或 Bridge 会话队列。旧客户端保留原发送路径。ACP 上报窗口而缺少使用量时不再伪造 0%。

首次验证遇到隔离终端工作目录检查失败。指定测试 SHELL=/bin/sh 后通过。新增字段的旧字节样本必须保持空值，另加非空字段往返用例。最终 make verify 通过 795 项，失败和忽略均为 0，最高峰值 2147741696 字节。记录保存在 /tmp/docklet-context.XqwAhQLh/ 的 red、verify、verify2、verify3。未使用真实会话、额度或生产连接。未验证各 CLI 实际消费插话的时刻。下一步可用专门的测试账号核对持续工具调用中的原生事件与回执顺序。

## 2026-12-25　委派验收与可中断的模型重试

基线 8b69014，主仓 4d5354f。首次模拟半成品时旧逻辑返回 done，72 项通过、1 项失败。引入按工作区保存的派工凭证，按单链依赖执行，独立评审未通过时只允许原成员返工。模拟重启、晚到回执、凭证写入失败和文件变更，专项通过 77 项。

截图中的 model_network 只能定位到服务商传输层，没有当时的退出码。旧代码对中途断流和两次轮询之间结束的 Pi 错误均误判，77 项通过、2 项失败。本机 Pi 通过 agent_end.willRetry 和 auto_retry_start/end 表达重试。驱动在间隔内保持运行，Rig 自身用 rig-core 的可重试判定，尊重 Retry-After、取消和总时限。回环服务器连续返回截断、503、429 和正常回复，四次输入一致，无半个工具调用进入执行器。make verify 通过 901 项，主仓 ./scripts/check 通过。 ./scripts/update bridge --build-only 宿主 901 项、容器 889 项通过，发布程序启动检查通过。没有请求真实服务商，未部署。

## 2026-12-25　Rig 同轮派工按回执推进

基线 8b69014，主仓 4d5354f。新增一个决策同时分配 Pi 和 Codex 的反例，原实现未拒绝，首次专项 69 项通过、1 项失败。改为单任务决策和统一的委派、跟进状态机。会话原子快照区分进度和有效答复。专项 72 项通过。make verify 通过 890 项，主仓 ./scripts/check 通过。仅使用隔离测试，未部署。

## 2026-12-25　由 Bridge 初始化并发现个人技能

基线 7c24798，主仓 c7032fd。首次回环环境的三来源测试从目录中只找到一个项目技能，预期三个，其余 68 项通过。新增后端提供的个人目录，启用 Rig 的远端处理器启动时自动创建专用目录。手机、模型、定时计划使用相同优先级。临时后端默认只访问项目。Android 4a98617 包含技能选择、审批预览、提示条、工具调用时间线和工作站标题修正。

make rig-test 通过 70 项，./scripts/update bridge --build-only 在宿主通过 888 项、隔离容器通过 876 项，Bridge 和 Relay 发布启动检查通过。

## 2026-12-25　Rig 在发送前处理临时连接故障

基线 fd04469，主仓 1094460。回环测试在 TLS 握手阶段返回致命告警，首次 make rig-test 实际只有一次连接，预期两次，其余 65 项通过。增加一次受限重连，只有 curl 确认请求和上传均为零且未收到响应时才考虑重试，沿用原有总时限和取消机制。补测收到 POST 后对端断开的情况。一次获授权的合成推理在改动前返回 HTTP 200 和一个委派调用，未执行委派。故障发生时没有记录传输细节，无法确认当时的原因。

./scripts/update bridge --build-only 通过，宿主 886 项、隔离容器 874 项通过，均含三项重连专项测试。发布启动检查和 ./scripts/check 通过。仅获授权延迟更新 Bridge，未对改动后的版本重复发起真实推理，也未在手机复测。

## 2026-12-25　由手机导入已发现的模型配置

基线 2683de3，主仓 3b771b8。首次扩展注册表的测试报 openrouter 配置失败，其余 62 项通过。改用 Rig 注册表的 HTTPS 预设，新增账户主动开启的 Pi 目录和按名称、地址绑定的 Chat Completions 网关。配置和授权只留在工作站，忽略 OAuth 和取密钥命令。发现候选项不验证订阅或额度。

最初模型目录自动选中来源默认项，导入回归复现了确认前已选用的问题，其余 64 项通过。现由手机确认导入、选择或移除，按工作目录保存授权编号，失效后禁止切换到备用账号。第一次把列表平铺到 RigResponse 后 Clippy 报告枚举变体过大，现用独立 RigModelCatalog 消息，运行 make gen-frames，未关闭 lint。Android 063b23a，iOS aa2bb5c 只同步协议。

make rig-test 65 项通过，make lint 通过。扩展未导入时禁止发送、推荐和计划的断言后，./scripts/update bridge --build-only 在宿主通过 883 项，容器通过 871 项，分别含 141 项核心测试。启动检查和 ./scripts/check 通过。发布配置裁剪符号表，本机 Bridge 从 25053208 降至 18925256 字节，Relay 从 7965896 降至 5689504 字节。仅 Bridge 在本轮授权部署范围内。Android 全量测试报告共 554 项通过，签名打包和分包检查通过。没有进行真实模型扣费测试或真机安装。后续需在授权账户和设备上核对真实权限、弱网恢复与投屏分包安装。

## 2026-12-24　统一 Rig 工具注册、调度和模型失败提示

基线 eb6014d，主仓 386b6b1。先用回环服务复现 HTTP 401 在手机上被归为 inference_failed 的问题。首次 make rig-test 中该用例期望 model_auth，其余 59 项通过。现在服务商错误通过 Failure 和 Result 传递。非成功的 HTTP 响应只取状态码。用 401、403、408、429、503 和 400 验证分类，另测超时和取消。手机沿用 RigResponse.notice。

Worker 按归属版本保存工具目录、回执与召回缓存，追加指令只让当前推理失效。决策只有一层重算循环。工具参数、名称、定义和权限集中声明，执行器按 Query 穷尽匹配。对 22 个常规工具逐项验证最小和完整参数、名称唯一、只读权限和并行范围。派工和记忆提案单独处理。

失败分类和调度重构后 make rig-test 通过 61 项，加入注册表测试后通过 63 项。./scripts/update bridge --build-only 通过，宿主 881 项、容器 869 项，分别含 139 项核心测试。发布构建与启动检查、主仓 ./scripts/check 通过。服务商均为回环服务，未使用真实凭据、会话或生产连接，未部署。后续需在隔离账户和 Android 真机上复核弱网恢复及真实服务商的错误返回。

## 2026-12-24　Rig 原生服务商与工作区执行循环

基线 308e1b0，主仓 841afe1。初次草稿测试期望看到 partial，实际没有草稿。回环请求随后暴露了历史消息顺序、Gemini 注册名和 Anthropic 输出上限问题。改用 rig-core 0.47.2 的 ProviderId、CompletionResponse 和 ToolCall，修复请求构造。移除 Pi 模型适配脚本、Rig CLI、可执行文件选择和文本单工具协议。保留独立 Pi 会话。升级后须明确设置 DOCKLET_RIG_MODEL 和 DOCKLET_RIG_API_KEY_FILE。手机发送须带工具策略。没有自动导入或回退通道。

工作区由 Manager 处理手机请求，Worker 负责模型、工具和派工。原生调用校验后按批执行，移除敏感入参，生成配对的 Rig 消息。预算估计、摘要和下次请求共用这些消息。草稿只进当前版本快照。撤下服务商配置不阻止已打开工作区查看、拒绝或停止。HTTP 传输沿用工作站 curl，认证和正文通过标准输入传入。传输与依赖边界见 [技术栈](tech-stack.md)。

先做定向回归，再用 ./scripts/update bridge --build-only 运行集成构建。执行期间补入撤下配置的回归，容器 865 项通过，含 135 项核心测试。实验构建、发布构建、启动检查和 ./scripts/check 均通过。最后单独重跑 make verify，877 项通过，含 135 项核心测试，其中 Rig 相关 59 项。测试阶段 cgroup 峰值 2148012032 字节，略高于 2 GiB 软阈值，未触及 3 GiB 硬上限，文档阶段峰值 2147299328 字节。没有调整构建上限。

四种服务商均用回环服务和合成凭据。DeepSeek 两轮用例核对一次临时文件读取、调用编号、单份回执和最终回答。没有向公网模型、真实会话或设备发送请求，未部署。后续优先细分认证失败、网络超时和模型失败的提示，增加工具定义与处理器一致性检查。在隔离账户和真机上验证真实服务商与弱网行为仍待单独安排。

## 2026-12-24　直接使用 rig-memory 的 Pi 压缩策略

基线 335bfc1。先用官方库对照旧逻辑，make test 复现两处差异。相同的中文与表情 JSON 旧估计 1668、Rig 估计 501，18 轮短消息在预算内也提前触发摘要。其余 122 项核心测试通过。

默认依赖 rig-memory 0.47.2，锁文件只新增这个包。对话和工具批次按组转成 Rig 消息，调用官方 Token 估计、触发条件、切分点和初次及增量摘要请求。保留本地 32 轮容量限制、最新一组、预览和无工具的受限摘要通道。默认预留 16384，窗口不足 32768 时最多预留一半。Rig 采用启发式估算，中文等内容的实际 Token 消耗可能更高。未切换模型或认证，未启用磁盘会话库，确认过的长期记忆仍由 docklet-hindsight 管理。

合成验证先复现摘要外层 JSON 与官方结构化文本约定不符。经临时测试适配器强制读取三份虚构日志，窗口 8192。使用现有 Pi ModelRuntime 访问 commandcode/deepseek/deepseek-v4.1-flash，未启动 Pi Agent。两次测试的工具任务虽通过，摘要格式检查未通过，第二次明确观察到两份 JSON 回复均缺少 reply 并回退摘录。调整后 Pi 通道直接使用官方摘要系统提示与请求正文，禁用工具。旧 CLI 仍按 reply 协议。第三轮初次及两次增量摘要分别为 1333、1842、2343 字节，按摘要哈希核对三次回填均一致，每次保留最新一批。技能读取、拒绝后不写、批准后写入分别用时 25.758、17.577、17.443 秒。只核对传输、状态和文件结果，没有对摘要的语义完整度评分。未测试 Rig Provider 直连，未使用真实会话或手机。

修复后 ./scripts/update bridge --build-only 和 ./scripts/check 通过。包含 make verify、lab-build、容器测试、发布构建和启动检查。宿主 869 项、容器 857 项通过，两组均含 127 项核心测试。后续可在独立样本上核对压缩前后事实留存及中文窗口用量。

## 2026-12-24　Bridge 默认链接官方 rig-core 0.47.2

基线 e44feea。此前只有开启 RIG_SDK 才能对照官方接口。现在使用锁定的 rig-core、关闭默认特性，移除手工维护的校验器与开关。工具定义和参数校验直接调用 SDK，五组公开接口用例和一个工具目录往返测试覆盖 Pi 请求。Pi 继续负责认证和推理，Docklet 负责调度、执行、审批和记忆。未更改锁文件、协议或客户端。

原构建组 MemoryHigh 1 GiB、MemoryMax 1536 MiB。开发构建尝试 64 和 256 个代码生成单元时，memory.events 的 high 分别达到 148126 和 49401，均手动停止。临时调整内存分配器并关闭 SDK 开发断言可链接，但发布优化级别 1 仍在首个代码生成单元持续回收，high 达 36087 时手动停止，以上均未触发 OOM。临时把 SDK 发布优化降为 0 后完成链接。按用户指定将软阈值调至 2 GiB，按原比例将硬上限设为 3 GiB，文档也使用同一限制。单核、单任务构建和零交换不变。已撤回临时分配器和编译选项调整，保留原有调试断言和发布优化。

通过 ./scripts/update bridge --build-only，包含 make verify、lab-build、Docker 隔离测试、发布构建及启动检查。宿主 864 项、容器 852 项通过，两组有重复，均含 122 项核心测试。测试、文档与发布阶段构建组峰值分别为 2149191680、1815248896、1388535808 字节。发布阶段用时 2 分 24 秒，nm 确认 Bridge 已链接 rig_core::tool::validate::validate。主仓 ./scripts/check 通过。

通过 rig_pi 和 Pi 的 commandcode/deepseek/deepseek-v4.1-flash 在隔离合成目录实测。技能读取 9.750 秒、拒绝后文件不变 11.798 秒、批准后写入 16.853 秒，三项均通过，旧审批不可复用。只记录状态与耗时。单轮结果不代表长期稳定性，未部署或使用真实会话。下一步在配对 Android 设备验证连续审批与断线重连。

## 2026-12-24　Pi 多工具批次与逐项回执

基线 2d66a1b。首次 make test 复现 pi_three_reads_do_not_trigger_a_format_retry 请求模型三次，预期一次，同批其余 114 项核心测试通过。参照 Pi 1.10.0 的 agent-loop.ts 实现独立本地读取并行、涉及审批或共享状态时整批串行、按顺序回填成功或失败回执。截断批次不执行。原有单次审批、拒绝后只读、最多三项并行读取、整轮预算和时限不变。派工与记忆提案仍是独立结束决策。未改客户端或协议。

对照本机 Pi 1.10.0 runAgentLoop 的三个合成调用，正常、拦截中间项和截断分别产生 0、1、3 条错误，共三条回执，适配器回放保留编号和顺序。以临时 Rust 验收程序经 RemoteConnection 调用 commandcode/deepseek/deepseek-v4.1-flash。合成目录同时有当前和历史报告，两次任务均未指定工具。识别当前报告、失败用例和负责人通过，用时 24.827 秒。审批写入后核对文件内容和访问事件通过，用时 45.274 秒。后者有五个多调用批次，分别为 3、3、2、3、2 项，两次任务共 14 次模型响应，没有格式纠错。仅记录调用类型、数量和结果标记。未使用生产连接或真机，不据此推断长期成功率。

通过 ./scripts/update bridge --build-only，包含 make verify、lab-build、Docker、release-build 和发布包冒烟。宿主 863 项通过，容器 851 项通过，两组均含 121 项核心测试。make check RIG_SDK=1 和主仓 ./scripts/check 通过。隔离 Pi 模型替身经实际 Node 适配器和 Rust 工作线程检查三项读取、第二项参数损坏、截断三种情况，三批分别执行 3、2、0 项，均收到三个配对回执，后续可重新查询。完整 Rig SDK 仅做接口检查。后续需在配对设备核对连续审批与断线重连。

## 2026-12-24　通过本机 CLI 给 Android 发交互表单

基线 ba4705b。旧二进制对 ui --stdin 报 unknown or repeated flag，离线能力表缺少 commands.ui。新增 rpc_ui 和 docklet ui，使用现有 docklet-bridge Skill。工具定义受限的 A2UI 界面，受管原生会话继承启动绑定，独立调用创建临时会话。回复只返回给本地持票调用者。没有新增依赖、协议字段或 Relay 改动。

首次验证因重连测试引入公共临时目录后未使用写入方法而被拒。新增对原偏好文件和目录内容的核对，确认临时表单不会写入恢复记录。主仓 ./scripts/check 通过。./scripts/update bridge --build-only 的 make verify、make lab-build 和 make docker-test 均通过。宿主 856 项、容器 844 项，两组有重复。文档阶段记录到峰值 1610612736 字节，触及硬上限并正常完成，未提高限制。

make release-build 和 deploy/test-release.sh 通过。通过 DOCKLET_BRIDGE_BIN 指向发布构建执行主仓 tests/standalone.py，核对 Skill 示例、自动绑定、临时会话容量、更新、取消、超时和结果清理。实际生成的 createSurface、updateComponents 和 action 通过 A2UI v0.9.1 JSON Schema 校验。Android 七个模块 549 项通过，调试包签名校验通过。

仅在隔离环境使用模拟 Pi。表单和未读结果只驻留内存，Bridge 重启后失效。启动器若过滤全部绑定环境变量，CLI 会进入独立模式。下一步用配对测试机核对会话发现、切后台、网络重连和真实 Agent 的环境继承。

## 2026-12-24　Rig 原生工具调用与 Pi 模型实测

基线 527b2d0。首次 make test 在 phone_gate_and_policy 中复现拒绝审批后任务仍为 done，预期 failed，其余 100 项核心单测通过。现由 Bridge 按执行记录区分普通回复、查询和成功操作。显式拒绝使本轮后续决策只读，失败不会被最终回复覆盖。配置 DOCKLET_RIG_PI_MODEL 时，通过 Pi 1.10.0 的 ModelRuntime 发送工具定义和配对回执，Rust 校验请求、管理审批并执行。模型正文不触发操作。

make lock 保留已有依赖版本，make tree 审查新增项。完整 rig-core 0.47.2 即使关闭默认特性且设为 64 个代码生成单元，make lab-build 仍在 1 GiB 软阈值下持续节流。停止本次构建时记录到 high 121495 次，峰值 1107980288 字节，oom 和 oom_kill 均为 0。未提高上限。默认构建提取该版 MIT 校验源码、数值辅助函数及五组上游测试。make check RIG_SDK=1 已通过，完整 SDK 链接验证仍受阻。

按 docs/verification.md 运行独立 rig_pi 示例。首轮发现 Pi 回放消息缺少 usage，补齐后复测通过读取和拒绝。批准样本原先仅接受不含末尾换行的替换，现也接受新旧文本均保留换行的等价操作，仍逐字节核对结果。最终通过 commandcode/deepseek/deepseek-v4.1-flash 完成三次合成任务。读报告返回随机编号和失败用例，状态 checked，耗时 13.724 秒。拒绝编辑后文件不变，状态 failed，耗时 21.789 秒。批准编辑后文件完全匹配，状态 done，耗时 18.539 秒。两次旧审批均失效。没有使用真实会话、生产连接或真机。该样本不能推断其他模型、Pi 安装方式或长期成功率。

首次 ./scripts/update bridge --build-only 由 Clippy 提示上游数值检查元组过于复杂，提取类型别名后通过。复查跨轮 send_agent 时补充失败、关闭、无新回复和超时回执测试。原工作区 Docker 验证遇到并行修改的 tests/cli_args.rs 要求新增 ui 命令，未改动该文件。用 527b2d0 加本次 24 个文件的隔离副本串行通过 make verify、make lab-build、make docker-test、make release-build 和 deploy/test-release.sh。宿主 853 项通过，容器 841 项通过，均含 112 项核心测试。两组有重复。后续用隔离 Android 设备验证真实审批与断线重连。

最终隔离构建再次通过三个 Pi 实测，读取、拒绝和批准分别用时 8.174、44.601 和 73.570 秒。外部推理延迟波动较大。主仓 ./scripts/check 通过。

## 2026-12-24　Rig 后台任务、定时计划与结果提醒

基线 4ec0a84。先增加 task_book_survives_reconnect，首次 make test 在请求 tasks 时得到 unknown Rig action，其余 97 个核心单测通过。新增本地任务簿、基于 IANA 时区的日历调度、重启后只读重查、待核对状态和按连接订阅的加密提醒。接纳任务与推进计划使用同一次原子替换。审批令牌不写盘，跨重启不重放写操作或派工。任务簿包含明文目标与助手结果，文件由工作站账户持有。

make gen-frames、make tree、./scripts/update bridge --build-only 通过，覆盖 make verify、lab-build、Docker 测试、release-build 和发布包冒烟。101 项核心单测通过，含 4 项新增任务回归。使用模拟模型、临时工作区与注入时间，未连接真实模型或生产工作站。手机完全离线时需重连才能补收通知。后续需用隔离测试设备验证锁屏和重连行为。

## 2026-12-24　Rig 项目技能目录与本轮加载

初测基线 10e4ad1，提交基线 1312967。在只同步新协议时，`make test` 复现 `project_skill_is_scoped_to_one_auto_turn` 期望一个有效技能但空闲快照返回零个，同批其余 95 个核心单测通过。原 list_skills 会列出缺少说明文件的普通目录。改为统一校验目录和 SKILL.md，自动规划只提供短索引，手动选择在接纳消息前加载首页。模型续读、审批和取消继续使用原工具循环。只识别项目 skills 目录和单行前言简介，未接入个人目录、安装器或额外执行权限。

make gen-frames、make verify、lab-build 和 Docker 测试通过。首次 ./scripts/update bridge --build-only 在 release-build 阶段遇到同名 systemd scope 被占用，释放后以 --build-only --skip-tests 补跑该阶段并单独通过 deploy/test-release.sh。两项新增 Rig 回归使用临时项目与模拟模型，未连接真实工作站或验证真实模型选择准确率。

## 2026-12-24　远端新建原生会话的身份隔离

基线 10e4ad1。使用临时 HOME 和模拟 Codex 复现同一目录的空会话关闭与新建重叠时报 session already active or starting。远端普通 native 启动沿用分支会话和终端的实例号生成方式，不改本地默认会话、协议、停用流程或历史排重。tests/bridge_native_start.rs 覆盖无输入关闭重建、旧关闭请求迟到、重复恢复同一对话和最终清理。

首次本机测试通过，Docker 的临时目录无法执行模拟脚本。改为从只读 fixtures 加载后，以该基线加本次改动单独运行 make verify 和 make docker-test，均通过。未连接生产会话，未部署。

## 2026-12-24　自研长期记忆的归纳、反思和 Rig 适配

基线 de048e4。按用户最终选择继续使用 docklet-hindsight。试接 Rustsight 0.1.2 时锁解析会把 libsqlite3-sys 从 0.35.0 降至 0.30.1，验证可适配后已完全撤回该分支方案。当前清单、锁、模型文件与构建入口均未改变。切换前自研包在本机另存为独立备份，单独的受限 make rig-eval 通过 17 项，Bridge 不依赖备份路径。

先加入来源和删除的测试，发现旧库缺少 observe，见 /tmp/docklet-rustsight.YXalyJpl/obsRed.log。加入确认归纳、来源约束、联动遗忘和官方 proof_count_boost 后首轮 19 项通过。接入只读反思与 Rig 适配后 22 项通过。后续增加从已见归纳展开原始证据和时间候选分池。反思复用现有 Rig 模型，新候选沿用手机确认卡，未改协议。有效性和边界见[验证手册](verification.md)和[上游对应关系](tech-stack.md)。

复核同一 1.4.1 wheel 的 SHA-256，在临时目录对原始 apply_combined_scoring 和 _parse_tool_int_arg 分别计算证据强度及检索预算边界。见 proof.log、budgets.log。原始记录语料的 `./scripts/rig-eval --json` 用时约 185 秒，三档召回 12、12、10 题，SciFact 首位 36/50、Recall@5 为 0.894，完整报告与 de048e4 逐字节一致。此回放不含归纳，不能代表多轮回答质量。未重跑实时官方服务、在线生成模型、移动端打包或真实对话。

最终 `./scripts/update bridge --build-only` 通过，工作区 834 项（其中独立库 24 项及两个示例）、隔离容器 822 项通过，发布构建及启动检查成功。文档阶段 cgroup 峰值 1,610,612,736 字节，触及现有 1.5 GiB 上限但未失败，未调整限制。最后复核 make fmt、make lint 和主仓 `./scripts/check` 通过。详见同一临时目录 full.log 和 post.log。没有安装、部署、推送或发布。后续优先用固定的中英文冲突、跨时间和多跳样本比较引用正确率和延迟，仍以同输入对照上游函数为准。

## 2026-12-24　拆出 docklet-hindsight

基线 be09896。独立的 [Rust 记忆库](../crates/hindsight/README.md) 持有事实、时间类型、检索索引、反思引用校验和评测。Bridge 只负责按工作区加载和保存、权限控制、工具调用及请求生成模型。记忆 JSON 不需要迁移。主仓 Linux、macOS 和测试脚本按新路径获取模型，模型权重不随 Git 分发。未更改上游模型修订、排序参数、题库、评分规则或协议。

先将受限的 make rig-eval 指向 docklet-hindsight，复现未注册工作区包的失败。注册并迁移后首次独立验证 16 项通过，随后加入 UTC 边界及旧格式读写测试。锁文件复核保留已有第三方依赖的版本。首次 make verify 824 项、隔离容器 813 项通过。记录在 /tmp/docklet-bge.uNW3fWVE 的 packageRed.log、pkgtest.log 和 pkgFull.log。

`./scripts/update bridge --build-only` 的发布构建和启动检查、主仓 `./scripts/check` 均通过。将独立包测试缺失资源的提示改为主仓入口，文档示例增加 Window 与 reflection。随后 `./scripts/rig-eval --json` 通过 17 项测试，10 组向量分量与相似度误差不变。三档分别为 12、12、10 题，SciFact 首位 36/50、nDCG@5 约 0.8286、Recall@5 为 0.894。对比拆分前后 bge-report.json 和 package-report.json，完整报告逐字节相同。最后一次 make verify 824 项通过，包括公开接口示例。详见 pkgcheck.log、packageEval.log 和 pkgFinal.log。默认对照仍是冻结 E5，本轮未跑实时 Hindsight 或 macOS 打包。未部署、推送或发布。

## 2026-12-24　Rig 同步 Hindsight 默认嵌入模型

基线 ad2a25c。将 Potion 子集替换为 [BAAI/bge-small-en-v1.5](../crates/hindsight/assets/README.md)，首个非空查询在本地加载，模型不可用时停止语义检索并保留其他候选来源。向量不落盘，项目内按确认原文复用。CPU 计算在房间锁外执行，推理结束时复核轮次。原有自动提示对无关记忆的限制保留，自动带入要求词法、可追溯的查询实体关系或明确日期命中。工具仍可返回纯语义候选。没有安装、推送、部署或发布。

复现步骤为先向旧版加入专名查询的单位向量断言，再运行 make rig-eval，13 项通过、1 项失败。首次编译遇到 ndarray 的 s 宏包含 allow(unsafe_code) 以及摘要不支持直接十六进制格式化，改为安全的 slice_axis 和逐字节格式化。第二轮中文图谱返回额外语义候选，调整为核对直接路径、过滤后的中间证据和自动提示内容。之后修正评测器中 Vec 的类型标注。首轮完整库测试 106 项通过、1 项失败，已遗忘的 Rust builds 没有返回，另一个 Rust preference 仍被 BGE 召回。改为逐条检查编号、正文和磁盘事实，遗忘所有记录后确认反思证据为空。记录在 /tmp/docklet-bge.uNW3fWVE 下的 bgeRed.log、bge1.log、bge2.log、bge3.log 和 bgeFull.log。

同一固定修订的上游 SentenceTransformers 查询与文档输出一致。十组参考输入的 Rust 结果逐维、两两相似度绝对误差均低于 1e-5。完整 `./scripts/rig-eval --json` 用单核调试构建约 298 秒，三档通过 12、12、10 题，SciFact 首位命中 36/50，详见[对照与局限](../crates/hindsight/fixtures/README.md)。这是 Rust 复测，并未用更新后的在线对照重算原有 E5 参考。随后把小写转换移入官方分词器的归一化阶段以保留特殊标记识别，加入同项目未变原文的向量复用。

最终 BGE 向量分量最大绝对误差 1.90e-7，相似度最大绝对误差 6.56e-7。对照用的上游 ONNX 文件首次临时校验遇到 Python tokenizers 接口变化，改用 Hindsight 采用的 AutoTokenizer，向量对 SentenceTransformers 最大绝对误差 2.39e-7。最终离线复测三档结果与全量评测完全相同。make verify 820 项通过，隔离容器 810 项通过，`./scripts/update bridge --build-only` 构建和启动通过，主仓 `./scripts/check` 通过。见 bgeFull2.log、bgeCheck2.log、onnxFixed.log、offlineFinal.log。未运行 macOS 打包和完整的 `--live`，未测生产对话。

## 2026-12-24　Rig 移植 Hindsight 的 RRF 排序

基线 74e1ef7。对照 [1.4.1 发布包与源码位置](tech-stack.md) 移植融合、RRF 直通重排、显式时间窗的入口选择与预算裁剪。移除关键词、短语、相似度、图谱距离与最近记录的自定义融合加分。未修改评测题、判定规则、冻结参考、存储格式或项目上限。无新增依赖。

先以成本 10、2、3 和预算 5 复现旧实现选择首条的失败，官方选择后两条。首轮移植后库测试 102 项通过、1 项失败。旧测试期望时间窗口总能把 Orion 提至第一，实际三个相似度都是 0，低于上游 0.1 门槛。保留时间入口筛选，改为分别断言 Orion 的原始顺序、严格范围只返回 Atlas、Project 的时间偏好提升 Atlas。记录在 /tmp/docklet-rig-rank.OrofWDlh/officialRed.log、verifyFirst.log。

临时对照仅使用公开冻结语料和合成输入，在相同候选、时间戳与成本下，124 组 Rust 和上游函数的排序、预算选择一致。详见[结果和限制](../crates/hindsight/fixtures/README.md)。端到端检索仍使用本地 BM25、Potion 子集、规则实体图和估计 Token。没有复测整套外部服务。300 条压力测试从 8/19 降至 6/19，SciFact 首位从 29/50 降至 25/50。下一步应对比融合前各路候选，分别评估向量模型、数据库文本检索和交叉编码器的影响。

`./scripts/rig-eval --json` 通过 13 项模块测试并完整出分。`./scripts/update bridge --build-only` 通过，make verify 本地 818 项、隔离容器 808 项通过，发布构建与启动检查成功。主仓 `./scripts/check` 通过。见同一临时目录的 final.json、allVerify.log、checkPort.log。未部署、推送或发布。

## 2026-12-24　Rig 与 Hindsight 召回评测

基线 a62fa83。按上游固定修订的 19 个合成用例和 50 个 SciFact 查询对跑，附[逐题结果和复现条件](../crates/hindsight/fixtures/README.md)。使用上游冻结事实、pg0、本地量化 ONNX 嵌入和重排。Rust 在三档干扰记忆下通过 9、9、8 题。本机 Hindsight 各通过 6 题。SciFact 首位命中分别为 29 和 41 题。多跳三题都未通过，下一步应检查实体抽取和跨句路径，再测相对时间及新旧事实排序。未采集真实对话，未连接生产服务。

外部对照服务首次把两个工作槽都预留给归纳，导入等待。禁用该预留后，运行到第 13 题时临时数据库与推理进程合计触及 1536 MiB，独立评测 scope 被系统终止，退出 137。没有提高限额。保留前 12 题完整结果，减少池连接、推理和写入批量，另建临时库完成其余 7 题和 SciFact。脚本每 7 题轮换 pg0。首次 Rust 评测解析 4 条早于 Unix 纪元的时间失败，改为按时间未知处理。记录见 /tmp/docklet-rig-eval.Lqv3qYfh/rigFirst.log、grade2.log 和 scriptTest.log。

默认命令和离线 JSON 模式均成功。用真实对照结果复核 Rust 评分器，19 题三个档位的逐题判定及 SciFact 共同指标与独立统计一致。实时入口做了两次临时服务启动、导入、查询和退出清理检查。本次全量官方数据对跑分阶段执行，未将新的 --live 命令从全新安装到全量出分再运行一遍。未测真实 Rig CLI 的生成、归纳、反思质量或完整长对话基准。

最终 `./scripts/update bridge --build-only` 通过。本地 812 项、隔离容器 802 项通过，发布构建和启动检查通过，主仓 `./scripts/check` 通过。见 fullEval.log、checkEval.log。临时服务已停止，已清理模型、依赖、临时数据库和归档。没有部署、推送或发布。

## 2026-12-24　Rig 记忆工具输入输出

基线 e70f8f2。以公开 Recall 和 Reflect 文档为参考，使用合成记忆核对本地工具行为。旧版返回数组，调用方读取 results 失败，库测试 96 项通过、1 项失败。首次静态检查发现搜索选项字段跨模块不可见，已限制为父模块可访问。首轮完整验证 97 项通过、1 项失败。按日期和按关键词找到了相同的事实，测试误将检索路径也要求为相同，改为比较稳定字段并单独断言命中方式。证据在 /tmp/docklet-hindsight.QAV1CE1I 的 redIO.log、lintIO.log、fullIO.log。

确认和删除使用原有手机请求，模型查询结果改为带编号和类型的 results 对象。反思通过受限的 JSON 返回答案和引用编号，编号校验失败时仅保留证据。没有新增依赖和持久化字段。当前仍未生成 observation，正文 Token 采用估算。无真实 Rig CLI 或官方实例对跑，无法据此断言检索质量等价。后续可用同一批合成输入在隔离环境对比召回率和前几名顺序。

最终 `./scripts/update bridge --build-only` 通过，make verify 通过 811 项，隔离容器通过 801 项，发布版构建峰值 1074479104 字节，启动检查通过。主仓 `./scripts/check` 通过。见 verifyIO.log 和 finalCheckIO.log。未部署。

## 2026-12-24　Rig 四路长期记忆检索

基线 473340e。先增加英文两跳查找和忘记中间记录的用例，库测试 90 项通过、1 项失败。检索 Orion 时缺少经 Atlas 和 Cedar 关联的维护人记录。生成器首轮编译遇到摘要类型未实现 LowerHex，改成逐字节转十六进制。Clippy 提示固定宽度切片，已改成 as_chunks_mut。证据在 /tmp/docklet-hindsight.QAV1CE1I 下的 redGraph.log、vectors.log、lintGraph.log 和 graphTest.log。

Rust 本地索引融合预训练词向量、BM25、实体图与事件日期。按目录从确认记录重建，忘记后同时去除向量和路径。沿用已有记忆文件，手机和同步协议无变化。内置量化词表约 5.52 MiB，覆盖部分中英文，实体关系和日期按规则提取，日期边界为 UTC。尚无交叉编码器重排或外部 Hindsight API 兼容层。使用合成事实和模拟模型测试，当前环境缺少 Rig CLI，下一步可在隔离主机上评估真实模型使用路径证据的效果。

最终 `./scripts/update bridge --build-only` 通过，make verify 通过 809 项，隔离容器通过 799 项，发布版构建峰值 1074466816 字节，启动检查通过。固定版本输入重新生成 41786 个词项、5787372 字节，SHA-256 一致。主仓 `./scripts/check` 通过。见 fullGraph.log、repro.log 和 checkGraph.log。未部署。

## 2026-12-24　Rig 分层记忆

基线 e8b5ae2。先增加完全无关的查询用例，原版召回返回所有已存事实，库测试 85 项通过、1 项失败。工作记忆按轮次和工具交换切分，反思从确认的证据生成。控制状态独立存放，验证早期轮次从手机记录移除后任务仍在。长期记忆以 Rust 实现，保留原文件格式的 facts 和 transfers，新增可选的确认时间与经验标记。无自动保存原始对话或工具结果。

尝试直接接入关闭默认功能的 rig-memory 和 rig-core 0.47.2，离线锁缺索引，定向更新后增加 35 个版本。make check 通过。Clippy 发现单字符 push_str，已修复。测试编译 rig-core 持续触发软阈值，单代码生成单元峰值 1090715648 字节，32 单元峰值 1096159232 字节，均手动停止本次构建 scope，未发生 OOM。保留原内存预算，改用所需的 Rust 文本算法移植版，撤销全部依赖和构建配置变更。证据在 /tmp/docklet-rig-memory.IFwXimHB 的 redRecall.log、depCheck.log、testMem.log、memTestSplit.log 和 soft-*.log。

移植后的首次验证中，库测试 89 项通过、1 项失败。短语检索误把 BIOS 当成 iOS，已增加标识符双向边界检查。移交台账改用独立的原子文件，项目记忆损坏时可继续移交。

最终 `./scripts/update bridge --build-only` 通过。make verify 通过 803 项，隔离容器通过 793 项，发布版构建和启动检查通过。见 finalMemory.log。通过合成数据测试压缩、反思、召回、删除和损坏文件下的移交。未部署或连接生产服务。当前实现没有官方 Hindsight 向量和图谱服务，窗口估计可能偏离实际用量，下一步可在配好 Rig CLI 的隔离主机上验证真实模型的摘要质量。

## 2026-12-24　Rig 工作区工具和手机审批

基线 145196c。先在 accepts_scoped_tool_request 增加文件读取和编辑用例，旧解析器拒绝 read，make test 的库测试 79 项通过、1 项失败。扩展受管工具协议、工作区文件访问、并行读、单次提案审批、追加指令、停止和原会话跟进。增加可选 MCP stdio，保持原有依赖。修正首轮编译时历史过滤后无法逆序迭代的问题。审批以工作目录、轮次和随机编号匹配，校验会话归属，工具输出只进入短期决策上下文。程序以 Bridge 账户执行，未经系统沙箱隔离，注意命令和输出的访问范围。

补充跟进测试，审批后只采纳本次发送后新增的助手消息。移交使等待确认的任务失效。通过主仓库 `./scripts/update bridge --build-only` 验证，make verify 通过 799 项，隔离容器通过 789 项，发布版构建和启动检查通过。证据位于 /tmp/dock-rig-run.AxO9SMUz 的 red.log、compile.log 和 serverFinal.log。只使用合成样本、临时目录和模拟服务，未部署、推送或接入真实会话。未安装 Rig CLI，下一步可在配好模型的隔离环境检查实际工具选择、命令审批和 MCP 服务兼容性。

## 2026-12-24　Rig 受管工具循环

基线 b8bab05。先加入 accepts_scoped_tool_request，原解析器拒绝 read_conversation，make test 的库测试 77 项通过、1 项失败。引入结构化只读工具、决策级短编号、读取前后身份校验和同轮补派。模型不能指定真实路径和会话。移交撤销访问，工具结果不写入记忆库。授权输入只取用户和助手的消息正文及符合条件的助手附件，仍需注意这些文本会交给模型处理。

补充独立回答和工具预算回归，长消息改走会话分页。最终 make verify 通过 793 项，隔离容器通过 783 项，发布版构建及启动检查通过。证据保存在 /tmp/rig-polish.yJsPTMq9/ 中的 rigRed.log、rigVerify.log 和 toolBridge.log。使用隔离模型和内存 Pi 会话，未部署、推送或连接生产会话。当前环境缺少 Rig CLI，后续可在已配置模型的隔离工作站验证真实模型工具选择与产物读取。

## 2026-12-24　Rig 工作区协调器

基线 fb6c064。新增 V3 帧后首次验证在覆盖表的帧数量断言失败，补齐清单和 63 帧契约后通过。增加候选记忆过滤时修复了一处 Rust 迭代器编译错误。模拟模型最初把记忆字段名当成候选值，改为不同样本值后验证了未确认候选不会出现在汇总请求中。合成测试还覆盖了拒绝陌生目录、幂等发送、拒绝跨对话移交、移交后不再中断、独立回答模式拒绝派工、记忆重载和删除。

`./scripts/update bridge --build-only` 通过，make verify 通过 790 项，隔离容器通过 780 项，失败和忽略均为 0，发布构建和启动检查通过。证据在 /tmp/dockrig.raIDcg/ 的 buildbridge.log、bridge3.log、bridge4.log 和 bridge5.log。未部署、推送或使用生产连接。Rig 为工作站可选外部程序，未增加 Cargo 依赖。本机没有实际 Rig 模型，后续需在已配置 v0.47.2 兼容 CLI 的测试工作站检查真实模型输出、Pi 调用和手机移交。请先预热 Rig 首次构建。工作区记忆为本地明文，模型服务和 Rig 自身的保留策略独立。

## 2026-12-24　恢复后的模型选择和 Codex 改名

基线 39d2468。模拟响应复现了 ACP 已推送新模型，随后旧值回包覆盖选择的问题。另一个用例复现了 agy 报执行器找不到模型后，主动重选同名模型没有发出请求。已保留同会话对新选择的明确推送，模型键失效后重新向 agy 请求确认。不重发提问，不擅自切换模型。上游模型键本身能否正常解析仍取决于 agy。

Codex 仅改名称时 rollout 缓存未失效，原先历史列表仍显示首问。现在刷新列表时另查原生索引，临时库测试覆盖名称变化、同名不同目录和不完整行。带投屏的 make verify 通过 820 项，失败和忽略均为 0。日志在 /tmp/docklet-resume.0HSUxlML/ 的 red、red2、green 和 verify。未部署或修改 Relay，未用真实聊天和手机测试。后续真机验证需在历史恢复后立即选择另一模型，核对一次确认后保持选中，并在原生端改名后刷新历史。

## 2026-12-24　Bridge 内存开销和断线恢复

基线 5fe6282。工具结果入库与附件缓存的所有权测试在修改前失败。运行时改为直接移交正文，只向需要正文的订阅生成共享事件，附件按请求区间读取。约 2 MB 的合成回复用同一调试构建配置单独运行预览测试，进程峰值从 34780 KiB 降到 11300 KiB。数值包含合成数据，不代表实际工作站或 Agent 的总内存降幅。

模拟远程连接在运行中断开，旧队列释放，原会话可继续提交消息，按原进度重新订阅后补回缺失消息和未决请求。CLI 上一版 73debedba0d1 已由 systemd 切换成功。本次本机仅重载用户服务配置，采用 OOMPolicy=continue。未切换新二进制、未部署 Relay。系统仍可能终止进程，真正重启服务仍会中断任务。

原先 `make -n docs` 可见文档构建未进入独立 scope。现在与其他阶段共用 1536 MiB 硬上限和零交换，保留文档软阈值例外。首次仅构建验证在修改运行中的主仓库脚本后收尾报错。静态检查后重新执行完整投屏版 `./scripts/update bridge --build-only`，使用 `RUSTDOCFLAGS="-D warnings"` 重新生成文档，实测文档组峰值 892968960 字节。make verify 通过 816 项，隔离容器通过 806 项，失败与忽略均为 0。发布文件启动检查、正式构建的模拟 Pi 断线问答、重连审批及主仓库检查均通过。证据在 /tmp/docklet-oom.qdA0H9QH/ 的 red.log、before-rss、after-rss、build.log、guard-build.log 和 integration。未模拟真实系统内存耗尽，未用生产连接或手机断网测试。真机验收留待下一次获准切换后进行。

## 2026-12-24　Docklet 本地 CLI v1

基线 0727c2d。旧客户端无法离线查询命令，三次交错上传在最后一次提交时找不到暂存文件。新增 25 条公开命令与 JSON 调用入口，包括原生会话收发、事件订阅、问答、审批、中断、工作区文件和分块附件。CLI 与后台共用现有程序和 Unix socket。修复暂存文件碰撞和目标变化时重复获取同一锁。未新增依赖或调整移动端帧。

常规 make verify 通过 779 项，投屏版通过 812 项，隔离容器通过 802 项，失败和忽略均为 0。投屏版构建受限阶段峰值 1077284864 字节。系统缺少 GLib 的 pkg-config 文件，已复用本机投屏构建配置和测试镜像。正式版 SHA-256 前缀为 73debedba0d1。主仓库检查、启动检查和临时模拟 Pi 的附件往返、问答、审批、中断与恢复均通过。验证记录位于 /tmp/docklet-cli.7q8TyAFV/ 下的 red.log、red-media.log、v2.log、build2.log 和 integration-final.log。

CLI 已安装。当前会话由本机 Bridge 托管，计划延迟切换，最终结果以 systemd 切换日志和该临时目录的 bridge-check.txt 为准。没有部署 Relay，未使用真实 Agent、手机、macOS 或投屏画面验收。下一次手机验收需重新连接并检查带附件的消息与卡片下载。

## 2026-12-23　会话标题与回复预览

基线 353873d。合成 ACP 标题回调原先只得到工具名和目录。现在 Bridge 接收 ACP 和 Codex 标题，保留显式标题，过滤无效首问，切换会话时清除旧预览。历史页解析 Claude 的自定义及自动标题，Codex 过程消息保留在时间线。没有调用额外模型，未更改协议。

make verify 通过 773 项。日志在 /tmp/docklet-native.aromv5My/{red2,v2}.log。尚未连接真实 Agent 或手机验证，未部署。没有原生标题事件时仍依赖首条有效请求，没有阶段字段时只能根据已提交的助手文本预览。

## 2026-12-23　ACP 问答与停止

基线 e3ebc83，模拟 Antigravity 和 OpenCode 复现缺少提问卡，模拟忽略取消复现回合持续运行。四个 ACP 入口统一协商表单，回答按原请求返回。停止时撤销待答请求，同轮 2 秒未结束则关闭对应进程组。已有会话重新打开后协商新能力。

常规 make verify 通过 768 项，启用投屏通过 801 项。默认容器缺少 GStreamer，且 /tmp 配额不足。使用投屏镜像并临时将测试分批阈值调至 20 MiB，隔离测试 792 项及发布启动检查通过，已恢复分批阈值。记录在 /tmp/docklet-ipa.6AoYgN/{red,stop-red,update4}.log。本机 Bridge 切换成功，运行文件与构建产物一致，SHA-256 前缀 803e6e41。未操作 Relay。尚未用手机实测网络延迟或真实 Agent 的交互。

## 2026-12-23　Mac 应用包工作进程

基线 6c6b07b 缺少 Mac 路由，原实现固定启动当前程序。新增工作进程定位和 Apple arm64 交叉构建入口。启用投屏 make verify 通过 795 项，Linux 合成投屏六组和独立会话恢复通过。Swift 6.1 容器复现 CRLF 被误判，按换行字符分隔后协议检查通过。当前构建机缺少 macOS SDK、Apple arm64 标准库和交叉链接器，make macos-bridge 在预检阶段阻塞。未完成 Xcode 编译和真机验收，未部署。

## 2026-12-23　Bridge 平台隔离和投屏回退

基线 a50723e。新增边界检查先复现 proc_conv 和 state 直接解析 procfs 的问题。进程和 PTY 启动迁入 platform/linux，通用后端无能力时明确拒绝。投屏拆分授权采集、编码器选择、预热、协商和传输。AMD 输出先试 VA，预热失败在协商前最多回退一次 VP8。Relay 仅支持 Linux，未修改 Relay 实现。

开启投屏后 make verify 通过 794 项，Docker 复测 785 项，正式构建与隔离冒烟通过。合成单屏和双屏的 VP8、va-system、自动选择共六组通过。关闭投屏后 Ubuntu 22.04、24.04 容器及独立会话恢复通过，22.04 仍有 GLIBC_2.39 弱符号警告。已验证模拟 AMD 选择与失败回退逻辑，尚需实际 AMD 设备、Portal 连接重开和端到端画面验证。macOS 尚未编译或实现原生后端。未部署。

## 2026-12-23　Bridge 平台与编码器拆分

基线 03429ef。先用 amd_output_has_its_own_cache_key 复现 AMD 只返回 va 的失败。分离平台、Linux PTY 和编码管线，AMD 与 Intel 独立缓存，补充 va-system。启用 desktop-preview 的 make verify 通过 790 项，Fedora 的 Intel VA-API 合成帧编码、va-system 与 VP8 工作进程生成 offer 均通过。默认 make lab-build 后通过 Ubuntu 22.04、24.04 基础容器测试和本机独立会话恢复、主仓库检查。22.04 运行 Fedora 构建产物时有 GLIBC_2.39 弱符号警告（pidfd_spawnp 和 pidfd_getpid），正式分发前需在最低目标系统构建并验证。未验证 Ubuntu 桌面或 AMD 真机。macOS 尚需原生工具链验证、构建资源限制适配、终端与投屏后端。未部署。

## 2026-12-23　Docklet 附件目录

基线 51abc29。旧实现对新路径只返回文本，已用 uploaded_references_keep_text_and_hide_digest_in_card 复现。上传、实时和历史卡片只使用 `.docklet/attachments/`，旧文件保留在原处。默认 make verify 通过 758 项，未新增依赖。启用投屏后通过 787 项本机测试、容器复测和正式版冒烟测试。本机 Bridge 已切换并通过健康检查。Android 0.3.63 起使用新路径，iOS 修改尚待构建验证。

## 2026-12-23　独立会话与编辑器接入

基线 7d4cd33。单独运行的 Bridge 会把状态目录中残留的编辑器注册项报告为活动连接，通用 Hello 默认声明打开编辑器。原生会话启动时未设置状态目录，新建终端也未保存工作目录。

新增 standalone_ignores_editor_registry 先复现连接误报，修复后默认 make verify 通过 758 项。无 Neovim 和 tmux 的临时 Bridge 完成模拟 Pi 启动、停止和重启恢复。可选投屏检查缺 glib-2.0.pc，未做真机或部署验证。

## 2026-12-22　降低投屏开销

上轮部署 1c10ed77，Rust 验证 782 项、容器 773 项通过。手机实测 H.264 从启动到播放 4610 毫秒。NVIDIA 插件独立测试冷加载 2.94 秒，热加载 1.35 秒。合成画面比较显示，VA 多屏缩放后才限帧、VP8 双线程均增加进程 CPU 时间。

## 2026-12-22　真实桌面硬编预热

基线 8dde282 加工作树中的授权改动。相同双屏来源和 VA 编码器，单帧门控时 10 秒无 RTP 输出，持续送帧两轮分别用时 291 和 277 毫秒。保留单帧缩放队列和握手期间媒体拦截，改由 RTP 格式就绪事件结束预热。

## 2026-12-22　投屏授权和画面准备

基线 8dde282。GNOME 日志多次报告重复导出默认请求路径。模拟 Portal 拒绝重复路径时，旧进程在 SelectDevices 失败，新进程四个请求标识互异，在模拟 PipeWire 错误前先报告一个已授权来源。新增准备阶段测试在旧实现失败。启用 desktop-preview 的 make verify 通过 781 项。Chromium 合成回环已验证 VA 和 VP8 的 1280×720 首帧、键鼠通道打开与关闭输入后退出。未使用真实桌面和手机，仍需部署后核对授权及弱网下的连接阶段。

## 2026-12-22　投屏显卡识别

基线 8fba591 加本地 v5。先记录固定顺序缺少输出识别的回归测试失败，按 DRM 输出类型选编码顺序并隔离缓存。启用 desktop-preview 的 make verify 通过 781 项。本机息屏识别为 va，独立工作进程约 202 ms 生成 offer，前后独显均为 suspended。Chromium 合成回环自动选择 VA，注入 nvidia:cuda 旧缓存后仍选 VA，同类 va:valp 命中。回环首轮约 1.8 秒，复测 323 至 393 ms，首轮差异原因未确定。未验证 NVIDIA 直连显示器或真实手机，未部署。记录在 /tmp/sk-gpu.UErLzOeP。

## 2026-12-22　核显多屏验证

基线 8fba591 加本地 v5 改动。Fedora 43 的 Intel iHD 26.1.5 驱动已生效。合成横竖屏切换复现 VA 导入错误并冻结，按源隔离后 VA 和低功耗 VA 各 24 次、CUDA 和 VP8 各 12 次通过。启用 desktop-preview 的 make verify 通过 779 项。合成 DMA-BUF 至 VA 编码路径通过。固定 2560×1440 运动源输出 720p 时，三轮首帧中位数分别为自动选择 370 ms、指定 VA 337 ms、指定低功耗 VA 307 ms、指定 CUDA 1693 ms。未使用真实桌面和手机，未部署。记录在 /tmp/sk-va.cGEFhLBG。

## 2026-12-22　投屏 v5 性能

基线 Bridge 8fba591、Android 25a460b 加本地轻量投屏恢复改动。先复现旧协议缺少 ICE 字段。修正 NV 插件动态注册顺序以及合成多屏的自适应测试源尺寸。启用 desktop-preview 的 make verify 通过 778 项，Android 离线全量 526 项通过并构建 Debug APK。双端协议已同步，需要同时升级，未部署。

同机 Chromium 回环，合成画面 CUDA H.264。每组交替三轮，从启动工作进程至 video.currentTime 首次大于 0 的毫秒数为原版 2232、2142、2167，新版未缓存 2132、2063、2123，新版按已验证路径启动 1722、1729、1646。缓存命中组通过环境变量复现父进程传参。这些数据不含真实手机、Portal 授权和中继延迟。VP8 和 CUDA 均通过键鼠通道协商及四次横竖屏切换。随机丢包初测 20 秒内未恢复全分辨率，增加向已验证速率的受限回升后再次观察到恢复 720p。随机样本不足以推算改善比例。

本机没有注册 VA H.264 编码和 vapostproc，未实测 VA 和 DMA-BUF 导入。未实测 Android 设备解码延迟、功耗及真实多屏暂停后的资源变化。验证目录 /tmp/skperf.4n2iQUqp。

## 2026-12-22　轻量投屏恢复

基线 Bridge 8fba591、Android 25a460b 加上述版本之后的本地修复。临时断线首次验证发现旧 poll 被当作正常中断应答，恢复拒绝语义后启用 desktop-preview 的 make verify 通过 776 项。Android 离线全量 524 项通过。合成视频 VP8 和 CUDA H.264 均在本地 Chromium 收到 1280 × 720 并在 EOF 后退出，独立关闭接收端也收到了 interrupted。8 秒仅指 WebRTC 已报告断线之后的宽限，非端到端时限。

未使用真实配对连接、屏幕内容或电源策略验证。未部署。新版自动恢复需同步更新 Bridge 与 Android，系统锁屏后仍需解锁。

## 2026-12-22　投屏锁屏提示和重连

基线 8fba591。合成 locked 状态曾被报告为预览结束。工作进程现在先检查 GNOME 屏保状态，锁屏时返回解锁提示。Portal 启动成功后在打开视频源前保存轮换令牌。未调整锁屏时间或部署。

内置只读 desktop-status 在 Fedora 43 / GNOME 49 Wayland 上返回 screensaver=active display_power=off portal=active。logind 另行确认已锁屏。内屏和 HDMI 的 DPMS 均为 Off。当前用户不能直接写入虚拟输入设备。未测试真实捕获、虚拟输入或解锁。现有 Portal 无法保证锁屏接回原会话，独立远程登录不满足原桌面要求。未安装其他服务。

启用 desktop-preview 的 make verify 通过 774 项，Android 离线全量 520 项通过，Debug APK 构建成功。未做真机投屏验证。

## 2026-12-22　模型额度和 Android 常驻通知

Bridge 以 1a55243 加当前投屏工作树为基线，Android 基线 cbb9e62。回归测试先复现 OMP 切换供应商后仍保留旧套餐。修复后按模型和来源隔离 Pi 与 OMP 额度，Pi 仅查当前 OAuth 供应商，OMP 从一份脱敏报告建立索引。Android 禁止用工具汇总回填会话，通知按优先级展示会话标题和动作。

启用 desktop-preview 的 make verify 通过 772 项，Android 离线全量通过 519 项并生成 Debug APK。验证记录在 /tmp/sk-quota.2kDLWtac。未使用真实账号验证第三方服务、未做真机通知检查、未部署。上线需同步更新 Android 和 Bridge。

## 2026-12-22　投屏 v4 单次申请键鼠与 Android 输入法

基线 1a55243 加当前工作树及 Android 0.3.44。原实现合成源只接受了十条输入中的六条鼠标命令。v4 用 interact 申请画面、鼠标、键盘和可选的剪贴板写入，按授权位决定是否展示控制键。手机端键鼠切换无需重新申请，输入焦点与聊天框分离。组合授权与上一版仅鼠标的令牌隔离。主动粘贴会覆盖电脑剪贴板。按键、文本和指针共用同一个有序通道。

启用 desktop-preview 的 make verify 通过 767 项，Android 离线全量测试 515 项通过，Debug 构建和协议同步检查通过。H.264、VP8 两个合成源均在一条连接上接收十条测试消息。日志在 /tmp/sk-input.YWYHWl 下的 verify、android、h264.log 和 vp8.log。尚未部署。下一步需在手机和真实桌面验证授权、输入法窗口、触感、组合键、中文字符映射和剪贴板传输。本地合成测试不触发系统输入。

## 2026-12-21　投屏 v3 组合授权与移动端动态限流

基线 1a55243 加当前投屏工作树，Android 0.3.43。此轮替代下文的单次鼠标方案。点击投屏申请画面和鼠标，RemoteDesktop v2 的 SelectDevices 请求持久化。投屏与鼠标联合授权独立于只读令牌，用户一次操作即可忘记两类记录。手机本地暂停手势不重建连接。按实际显示像素、解码压力、温度发送画质上限。

原工作进程收到 C 时停止，首版恢复全屏曾额外切换到 540p。修复后本机合成运动源与 Chromium 在同一连接内完成 H.264、VP8 的 720p → 360p → 720p 和 720p → 540p → 360p 温控 → 720p。360p 小窗约 15 FPS，温控约 10 FPS。DESKTOP_PREVIEW=1 make verify 766 项通过，Android 离线全量测试 512 项通过并完成 Debug 构建，协议一致。日志在 /tmp/sk-mobile.kBsKZ3 下的 finalverify、and、final-*、heat-*。

尚未部署。下一步在目标手机和 GNOME 上验收首次授权与再次打开、鼠标手势、渲染和实际功耗。本轮未使用真实桌面，温控测试由合成输入发档位模拟。

## 2026-12-21　投屏 v3 单次鼠标授权与分屏吸附

基于 1a55243 加投屏 v2 工作树及 Android 0.3.43。投屏默认只读，control 单独请求 Linux RemoteDesktop 鼠标权限，输入经 WebRTC 有序数据通道直连。原合成源测试未出现鼠标通道。新增授权模式和相对触控板，分屏可双向吸附并跟随视频比例变化。

启用 desktop-preview 的 make verify 通过 765 项。Android 离线全量测试通过 508 项，Debug 构建和协议检查通过。合成源 H.264 和 VP8 验证鼠标通道、六类事件与横竖屏切换，详见 /tmp/sk-stream.IQFYqiUb 下的 pverify、pmobile、ptr-h264 和 ptr-vp8。尚未验证真实桌面授权与真机手势。仅 v2 已上线，新功能需后续授权同步更新 Android 和本机 Bridge。

## 2026-12-21　预览 v2 多屏、授权恢复与低延迟传输

基线 1a55243 加当前工作树，Android 基线 0.3.42。两端只用 desktop_preview_v2。最多四个授权来源共用一个编码器，切屏唤醒控制线程。按设备和固定公钥隔离 Portal 恢复令牌。协商仅通行一帧用于确定格式，连接后请求新关键帧。队列只保留一张已缩放的待编码帧，判重最多引用一张 16 MiB 以内的帧。CUDA 可用时在显存内完成缩放、转色和硬编，主机内存输入仍需上传。

启用 desktop-preview 的 make verify 通过 763 项，Android 离线全量单测通过 506 项并生成 Debug 包，协议同步检查通过。合成运动画面由本机 Chromium 接收，H.264 与 VP8 各两轮在同一连接内从横屏切到竖屏再切回。直接按新来源尺寸重配时 H.264 最大帧间隔达 500 ms，改为先切换输入再适配后两轮均为 200 ms，VP8 为 84 和 51 ms。数据和构建日志在 /tmp/sk-stream.IQFYqiUb 下的 fast、settle1、settle2、verify-final 和 android3 等文件。

2560×1440 合成运动源缩至 720p，开播前 20 个采样点（约一秒）H.264 接收量从优化前单轮 2.22 Mbit 降至 CUDA 三轮 1.46 至 1.50 Mbit，约 5.5 秒解码 166 至 167 帧，接收端报告零丢帧。相同启动策略下，CPU 缩放加 NVENC 与 CUDA 缩放加 NVENC 的工作进程 RSS 中位数分别约为 258 和 242 MiB，未计显存。运动场景 CPU 占用存在波动。见 before-h264 和各轮 cpu-motion、gpu-motion 数据。

未部署。下一步在目标手机验收开播、旋转、系统授权恢复和跨网表现。本机合成测试不能代表设备实际延迟。

## 2026-12-21　按内容和网络切换分辨率

基线 1a55243 加当前工作树。Linux Rust 预览增加运动估计、分辨率连续确认、RTT 趋势和乱序报告保护。先在缺少 Quality 和 Size 时记录失败，再执行 DESKTOP_PREVIEW=1 的 Bridge build-only 全量验证。主机 758 项，容器 749 项，零失败零忽略，发布版启动通过。日志位于 /tmp/sk-trans.UFUGVd/content 的 red、verify、final-h264 和 final-vp8。

本机合成输入与 Chromium 直连，H.264 记录 78 个丢包，8.105 秒切换到 540p，VP8 记录 82 个丢包，9.019 秒切到 360p。11 秒停止变化后分别在 13.088 秒、13.043 秒回到 720p，持续播放到 19 秒后 EOF 退出。未访问真实桌面或手机，未部署。当前没有独立区域编码、完整 GCC 或全 GPU 管线。

## 2026-12-21　预览首帧与缓存

基线 1a55243 加当前工作树。启用 desktop-preview 的受限验证 754 项，容器 745 项，均无失败或忽略，发布版启动通过。本轮只改 Rust 预览，未部署。日志在 /tmp/sk-trans.UFUGVd 的 latest-verify、ab-*、latest-vp8、latest-loss。VP8 静态播放与管道关闭通过。H.264 调试合成源模拟丢包 82 个，目标码率从 2470 降到 816 再回升到 1091 kbps，管道关闭后退出。

本轮基线为上次判重优化后的调试二进制。在 CPU 4、6、8 上交替运行每组两次。静态 1440p 合成源单核 CPU 均值 14.9% 到 9.4%，VmRSS 均值约 284 到 262 MiB。动态 CPU 32.0% 到 21.2%，VmRSS 277 到 259 MiB，动态解码均为 30 FPS。样本短，负载和频率波动明显。首帧仍约 2.1 到 2.3 秒，无法推断真实 Portal 选择和显卡探测并行后的收益。未读取真实桌面或连接真实手机。

## 2026-12-21　预览传输与负载

基线 1a55243 加当前工作树。Rust 调速、硬件探测、判重和退出路径走 DESKTOP_PREVIEW=1。全量验证通过 753 项，容器 744 项，零失败零忽略。受限构建峰值 926441472 字节，发布版启动与合成画面直连通过。Android 全量 458 项与调试包构建通过。验证目录 /tmp/sk-trans.UFUGVd，日志 final、android、last-loss、sim-vp8 和 pin-*。早期硬编退出残留已修复，复测 EOF 均退出。

同一台 RTX 3050 Laptop 主机的调试版固定在 CPU 4、6、8 上，按 verification.md 各采 5 秒，比较判重前移前后的 1440p 合成输入。静态单核 CPU 41.8% 到 23.8%，VmRSS 261988 到 308444 KiB。动态单核 CPU 47.2% 到 45.4%，VmRSS 256876 到 266696 KiB。调度变化会显著影响测值，不能推断真机性能。合成丢包测试中 H.264 记录 77 个丢包，目标码率从 2470 降到 358 再回升到 537 kbps，VP8 也观察到降速及恢复。未测试真实桌面、手机和跨 VPN 的端到端延迟，未部署。

## 2026-12-21　Linux 只读预览

基线 1a55243 加当前工作树。Linux 预览使用 DESKTOP_PREVIEW=1，默认构建无媒体依赖。新增帧在首次契约测试中缺少清单行，补齐 92、93 后 make verify 通过 748 项，容器通过 739 项，无失败或忽略。发布版启动通过，受限构建峰值 1074266112 字节。Android 全量 458 项通过。临时验证目录 /tmp/sk-screen.w24RsL，使用系统版本库临时链接元数据、临时 libnice 插件及加入动态库的独立测试镜像。调试版和发布版对接 Chromium 测试图 1280 × 720 连续播放，只有 sendonly 视频，管道关闭后退出。缺插件与不可用会话总线分别返回 missing、portal。未访问真实桌面、未在手机上实测、未部署。后续在装好 libnice-gstreamer1 的电脑和手机上验收授权、跨网和退出。

## 2026-12-20　Pi/OMP 单轮错误

基线 1a55243 加当前工作树。模拟管道发送中止、无编号请求失败、模型错误与下一轮回复。修复前在单轮中止处关闭，修复后保留部分输出，后续消息可达，最后的真实 EOF 仍关闭会话。受限 make verify 通过 743 项，隔离容器 734 项及发布版启动检查通过。日志位于 /tmp/sk-pi.SPGVGl 的 red、verify 和 bridge。已安排本机切换，需以 oms-switch-ZoskX7LN.service 日志确认。未调用真实模型，无法从手机退出记录推断上游中止原因。

## 2026-12-20　Codex 手动压缩进度

基线 1a55243 加当前工作树。按本机 Codex 0.178.0 的协议生成模拟事件，手动压缩中收到 contextCompaction 条目时，修复前会另发工具和草稿。修复后只由同一线程的压缩回合终态改写分隔线，自动压缩仍产生原生进度。受限 make verify 通过 742 项，包含 Pi 压缩成功、失败和排队回放。另通过隔离容器 733 项测试与发布版启动检查。日志在 /tmp/sk-compact.XsKasS 下的 red、verify 和 bridge。未连接真实会话或部署。

## 2026-12-19　同机 Agent 移交

基线 1a55243。模拟 Pi 管道复现备注未附带来源信息。空移交在校验前尝试创建目标，尾部无正文事件也会挤掉有效上下文。修复后用 210 条合成消息验证实际写入与回执一致，开启上下文仅包含最新片段，关闭时不带正文。受限 make verify 通过 741 项，日志在 /tmp/sk-handover.x2i6DB 下的 red、red-driver 和 verify。未连接真实 Agent 或手机，未部署。

## 2026-12-19　ACP 空闲后草稿回放

基线 e3aa0c3。只读状态核对发现同一订阅先返回空闲配置，随后返回活跃草稿。模拟管道在原实现复现 Agy 正常结束后迟到的思考及工具通知激活草稿。新增回归覆盖四种 ACP 的结束、继续输入、取消回执、迟到正文和用量，以及普通和通知订阅的重连快照。受限 make verify 通过 738 项，隔离 Docker 通过 729 项。没有向真实会话发送测试输入，未用手机复测。发布和切换结果以 systemd 日志为准。

## 2026-12-19　多 Agent 后台任务

修复前 Claude 任务通知仅触发主会话更新，新增回放测试可复现。覆盖任务进度与结束、Pi 工具执行结束、OpenCode、Agy、Devin 与 Grok 的 ACP 结构化结果。make verify 通过 737 项测试。未使用真实会话或部署。

## 2026-12-18　文件树标识

目录测试覆盖无 Git 标记和子模块样式的 .git 文件。

## 2026-12-18　会话分支与子任务

Codex 模拟测试覆盖原生分支握手、子任务状态、上一轮工具事件。修改前迟到工具事件会重新产生草稿。make verify 通过 734 项测试。未连接真实用户会话，未部署。

## 2026-12-18　交互请求时限与撤销

已覆盖 Codex 限时和可选问题、Pi 到期清理、Claude 撤销。make verify 通过。ACP 权限请求沿用原生生命周期。未连接真实用户会话，未部署。

## 2026-12-18　切换模型后的上下文

新增从空模型切到有窗口的模型，以及历史值与目标相同仍需确认的测试。模拟 ACP 配置切换返回 8192 窗口和 1024 用量，修复前缺失上下文。补充直接切换、回切容量、Pi 缺少统计和档位检查。


## 2026-12-18　Agy 恢复后模型为空

模拟 session/load 只返回档位、未返回模型的情形，旧实现显示空字符串。新增恢复窗口回填和有界的后台目录查询。实机 CLI 只读查询返回按制表符分隔的模型编号和名称。未测试真实会话切换模型。

## 2026-12-18　Grok 命令识别

工具编号保持 grok。安装检测、终端、ACP、额度和旁白查询共享命令发现逻辑。仅在已知安装位置或链接目标符合 Grok 布局时信任 agent 别名。未改动其他工具的命令和后台额度刷新频率。

当前分支为 `rust`，迁移前 Go 对照基线为 a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3。

## 2026-12-18　ACP 首次运行反馈

本机运行的 86b36964 已支持排队追加。后续修改仅在工作树验证。首次成功写入后通知运行，消息确认时机不变。未测真机首段耗时。

## 2026-12-18　ACP 追加输入

基线 63d5cd6。移除仅允许 OpenCode 排队的限制。Agy、Devin、Grok 和 OpenCode 共享会话级队列，执行期间可继续发送。等待匹配的响应后才发送下一条，避免将不同请求的流式更新错误合并。停止和异常断开沿用原有的未送达提示。

## 2026-12-18　长会话和首段延迟

基线 dc1e19b 加工作树。回收已切换历史分页的会话正文、空闲历史缓存、结束草稿和取消订阅的队列。Pi、Codex、Claude、ACP 共享草稿调度策略。本轮性能优化未改协议。本机 719 项和 Docker 710 项通过。发布版通过隔离启动检查，本机 Bridge 已切换至 b28ee61d，Relay 未变。

## 2026-12-18　ACP 首次上下文和 OpenCode 追加输入

基线 dc1e19b 加工作树。模拟管道先复现首次窗口丢弃和第二次输入被拒。拆分 acp/context、catalog、followups。恢复读 Devin 主链与 OpenCode 历史，原生消息缺少用量时在轮次结束补查。保留现有协议，未重启服务。单任务开发构建分为 16 个代码生成单元，避免单个 LLVM 单元长期受内存节流。最终本机 713 项、Docker 704 项、发布启动检查通过，详见验证手册。

## 2026-12-18　历史索引与分页

基线 dc1e19b 加工作树。拆分列表快照、摘要索引与解析器注册表。已复现旧缓存缺少持久化入口，新增索引重开与失效测试。资源边界和清理方式见设计文档。

## 2026-12-18　会话树

历史列表传递来源与可恢复状态，Android 0.3.19 按已加载记录构树。只接纳明确的会话级元数据，未提供来源的工具继续平铺。验证范围见 docs/verification.md。
Bridge 基线 dc1e19b 加工作树，候选 71b4f32a。705 项本地测试、696 项 Docker 测试和发布容器检查通过。Android 基线 75baf66 加工作树，437 项测试通过，正式包 e263b1ed 已对照 0.3.18 校验。尚未真机复核。


## 2026-12-17　Agy 密钥环恢复

基线 dc1e19b 加当前工作树，上一版本 08c0b493。一次密钥环读取超时后，Agy 在一小时内沿用文件回退，已登录的账户在额度查询时被判为未登录。抽样 450 份日志，1 份记录首次超时，307 份记录命中超时标记。只统计状态，无法从这些记录推断发起方。此前现场移开该临时标记后，本机和 Bridge 环境均能读到 Gemini、Claude/GPT 的 5 小时和周额度。

候选 4052a81b 在额度查询和启动前按需复查。隔离回滚测试、699 项本地测试、690 项 Docker 测试和发布容器启动检查通过。未对真实密钥环注入超时，未模拟进程在重命名期间崩溃。若 Agy 更改未登录提示或标记格式，恢复逻辑会保留原状态，后续按原生版本重新核验。

## 2026-12-17　原生权限、工作区和额度合并验证

以 dc1e19b 加工作树为基线。候选 08c0b493 合并会话目录和额度改动。修复前八类会话均宣告相同的四个选项，Codex 的四种输入请求相同。修复后覆盖新建和历史权限来源、审批与沙箱联合判断、忙碌期拦截、错误回执和不同线程通知。OMP 只展示启动参数，Pi 与 ACP 由工具自行管理。见 [访问控制核查](access-mode-audit.md)。

本机 698 项通过。首次进入 docker-prepare 时可用内存低于 3 GiB，守卫停止，日志保存在 /tmp/oms-access.r2oBh2TL/stopped-at-docker。内存恢复后按原预算串行继续 make docker-test、make release-build 和 deploy/test-release.sh。Docker 689 项与发布容器启动检查通过，日志见 /tmp/oms-access.r2oBh2TL/full。未在实际用户目录测试沙箱越界或授权写入，未操作真实订阅。

## 2026-12-17　会话目录和新建额度

基线 dc1e19b 加工作树。空目录提示的 Agy 会话回归测试修复前返回 Forbidden，修复后空提示与错误的父目录提示均命中实际子目录。额度查询按工具合并，新增无会话可用性与别名测试。候选 6bb760f4 经 ./scripts/update bridge --build-only 验证通过，本机 697 项、Docker 688 项及发布容器启动检查通过。日志在 /tmp/oms-inline.Jc2nmcPY。未用真实账号变更套餐。

## 2026-12-17　上传附件回放

基线 dc1e19b 加工作树。用户消息原先跳过附件登记，历史页只有路径。实时与历史出站副本现共用上传引用识别，拒绝目录穿越与符号链接。
本机 make verify 通过 695 项测试，覆盖上传引用、保留正文、过滤普通示例和越界路径。未进行 Docker 及真机验证。

## 2026-12-17　长对话恢复

基线 dc1e19b 加工作树。原逻辑对 10001 条消息直接报 conversation exceeds resume budget。改为保留连续尾部，跨边界时按需查询原历史。原生工具仍按原对话编号恢复。快照解析峰值仍取决于工具。
本机 make verify 通过 694 项测试，包含原序号追加、更新、双向分页与交界改写重置。未部署，未使用真实对话。

## 2026-12-17　工作区外文件与自动预览

- 基线 dc1e19b。原测试先复现工作区外附件无法解析。排查发现只定义了文件候选提取，正式消息和历史页未登记媒体。现在三个入口共用附件登记，普通下载链接走 ReadFile。目录和上传检查保留。
- 候选 a93c5151 已通过 ./scripts/update bridge --build-only，本机 693 项、Docker 684 项和发布容器启动检查通过。附件与文件访问专项测试 25 项通过。已配对设备可下载 Bridge 账号可读的敏感普通文件，授权时需按此权限评估。尚未验证实体手机渲染及长时间多设备并发。

## 2026-12-17　工作站内置独立终端

- 已复现未列 shell 时启动被拒，以及同目录重复创建时 tmux 报编号冲突。独立终端统一按 PTY 能力提供，Agent 列表隐藏 shell，保留配对和起始目录检查。所有已配对设备均有 Bridge 账号的命令执行权限。
- bridge_switch_terminal 四项通过，包含同目录连续新建、逐个挂接、未启用 Agent 和目录越界。无需修改本机 tools 配置。
- 候选 a9334e79 通过本机 690 项、Docker 681 项和发布版启动检查。再次检查 Agy，当前终端和 systemd 用户环境均已登录。未提交真实模型对话。

## 2026-12-17　终端工具启动和登录状态

- 候选 Bridge d9937779 已通过 ./scripts/update bridge --build-only，包括 689 项本机测试、680 项 Docker 测试和发布版启动检查。

- 基线为本机 Bridge dee1f6ab。该版本已完成切换和进程校验。线上 Agy 新建失败的脱敏错误是需要登录（-32000）。在当前进程、登录 Shell 和 systemd 用户环境检查 agy login --status 均返回 1，认证须由账号持有人在对应工作站完成。CLI 能启动不能代表已登录。
- 单元测试先复现 antigravity 被当作实际命令以及 tmux 窗口已退出却报告启动成功。工具程序和恢复参数由终端与编辑器共用。新建 Shell 采用工作站可执行的默认 Shell。传入 PATH、HOME 和已配置的 XDG 目录，避免 tmux 长驻进程沿用旧搜索路径。
- /tmp/oms-terminal.vqYfr83R 中 red、red2 是原始失败记录。probe 用临时 HOME 和独立 tmux 服务器模拟旧 PATH，按新环境启动 agy，确认真实进程仍存活。未访问用户终端内容，未登录或提交对话。

## 2026-12-17　Codex 历史恢复与 ACP 启动诊断

- 验证通过。主仓库 ./scripts/update bridge --build-only 通过 687 项本机测试、678 项 Docker 测试及发布容器启动检查。候选 Bridge dee1f6ab 在独立 systemd 用户任务、临时 HOME 和套接字中使用真实 CLI。Agy 新建、Codex 标准历史和无索引合成历史均成功，检查了存活状态和返回编号。原始记录在 /tmp/oms-recover.tQKD64kr 的 build 和 newtest。

- 基线 970a4bb。隔离 HOME、CODEX_HOME、工作目录与控制套接字，使用合成历史和 codex-cli 0.177.4。原版 Bridge 恢复标准历史成功，历史文件名未被 Codex 索引时返回 Agent operation unsupported。直接查询确认错误码 -32600，CLI 指明缺少 rollout。记录在 /tmp/oms-recover.tQKD64kr 的 oldtest、red。
- 仅有本地历史句柄且经工具、对话编号、工作区和历史根目录核验的 Codex 恢复才声明 experimentalApi。按编号恢复优先，仅在明确找不到 rollout 时在同一进程以新请求编号传 path，沿用原 30 秒预算，核对返回编号。禁止向客户端开放路径参数。超时、其他拒绝和身份冲突不重新执行。
- Codex、Agy、OpenCode、Devin、Grok 在握手阶段分别处理拒绝、通信关闭和编号错误。启动错误日志只写阶段、固定原因和数字码。子进程回收前若已异常退出则记录进程编号与状态。真实用户配置下 Agy 故障原因未确认。

## 2026-12-17　控制接口、握手与数据库执行边界

- 基线为 da7f404 上一轮工作树构建的 Bridge 296d9d40 和 Relay 39b47a68。复现 Codex 初始化被拒绝后仍然写出三帧。新测试用管道返回明确错误，断言只发出一帧。原进程关闭用例独立保留。
- 五组能力通过 LocalBackend 组合，Codex 进程编排、事件处理和各 Agent 用量解析独立。Codex 与 ACP 使用统一的握手等待预算，通知写入失败也关闭子进程。Pi 和 Claude 保留各自的启动语义。
- Relay 账号存储在有界阻塞池内借用单个 SQLite 连接。同步入口等待连接最多 5 秒，释放互斥锁后执行异步查询，连接随作用域结束归还。新增四线程同一授权竞争与失败后复用测试。
- 主仓库 ./scripts/update server --build-only 通过。684 项本机测试含 9 项文档测试，675 项隔离 Docker 测试，发布构建与容器启动检查均通过。日志在 /tmp/oms-session-jqjxsNEo 的 rred、server、memory。未部署，尚未测真实 Agent 并发。详见 [验证手册](verification.md#控制接口重构后对照)。

## 2026-12-17　服务端边界与重新进入会话

- 基于 da7f404 工作树上已验证及部署的 SQLx 版本。先复现三个问题。合成 Codex 增量缺少 item 完成事件时没有提交正文，Room 收到空重置页时清空已缓存回复，Agent 不读管道时 12 秒后才解除写入。失败记录在 /tmp/oms-BNOI4d/ref 的 codex、ared、red。没有读取用户聊天、设备缓存或生产日志。
- 消息重连策略见 design-v3.md。会话、控制面、Bridge 服务、认证、SQLx 存储按职责拆开。去掉会话到运行时、Relay 认证到运行时的反向依赖，保留调用入口。控制面保留最多 32 个同步连接，watch 用无等待 poll 探测断开。保留 SQLx 单连接和阻塞池边界。HTTP 原始请求体总预留 32 MiB，不含解码对象和连接开销。
- Android 完整测试与签名检查通过，版本为 0.3.11（22）。没有自动安装，没有改线上版本。设备上缺失的原回复没有可用的逐事件证据，不保证恢复此前没有落盘的内容。
- Rust 全目标检查、Clippy、文档、本机 682 项、Docker 673 项、发布编译和 Release smoke 通过。Android 完整测试 344 项通过。验收日志见 /tmp/oms-BNOI4d/ref/android 和 full。外层 zsh 在构建完成后给只读变量 status 赋值报错，已核对构建脚本完成标记和两个程序的 SHA-256。

## 2026-12-17　异步网络与 SQLx

- 基线 da7f404，首个失败样例为 64 条半开 HTTP 连接让测试线程从 3 个增至 67 个。第二个失败样例为销毁 RemoteHandler 后仍有分发器和工作线程强引用。合成请求和结果保存在本机 /tmp/oms-BNOI4d，red、dispatch-red、base 分别为旧实现的两个失败记录和往返基线。
- Relay 改用单线程 Tokio、Axum、Hyper 和有界工作池。每个设备独占一条读写任务，连接许可覆盖升级和退出。慢设备按条数与字节双上限关闭。Bridge 改用 tokio-tungstenite，聊天和工作池回包通过 Notify 唤醒，超时按最早截止时间安排。分发器弱引用处理器。Agent 子进程和本地 Unix 控制面保持现有执行模型。
- protobuf 编码和字节计数共用生成的字段逻辑。Codex、Claude 与 Grok 增量缓存移交正文所有权，只有存在并发快照时复制，追加前恢复原始工具状态。Codex 整份解析改为有界逐行读取。通知订阅只复制状态。
- SQLx 0.9.0 替换 Relay 和三个只读历史 Provider 的 rusqlite。SQLx SQLite 在专用工作线程执行，外部认证与历史接口仍同步，若增加异步调用方必须通过现有受限工作池，不能在网络循环直接阻塞。未修改数据库文件格式、App、Relay 地址或运行进程。
- 首次 Docker 暂存测试文件超出 tmpfs 用户配额。现以 64 MiB 为批次上限串行运行完整清单。第一次分批时外层路径变量被覆盖，已改为函数局部变量。verify 为 SQLx 切换前的成功日志，sqlfull 对应最终代码。依赖树和审查分别见 tree、treesql、audit、auditsql 与 docs/tech-stack.md。
- 最终 ./scripts/update server --build-only 通过。676 项本机测试（含 9 项文档测试）、667 项 Docker 测试、发布构建和两个发布程序的容器启动检查均通过。受限构建峰值 1107017728 字节。64 个半开连接下，发布版 Relay 线程从 66 个降到 4 个，总 PSS 从 4794 增到 5413 KiB。[测量范围与结果](verification.md#2026-12-17-网络与-sqlx)。
- 待评估真实手机网络下重连、持续多用户流量、慢连接以及活跃 Agent 的内存。未部署。

## 2026-12-17　Codex 异步问答回放

- 基线 b265916。旧解析器只识别带 questions 的助手消息。函数形式提问、接收回执、中间正文、两次相同答复的模拟输入被解析为五行，预期为提问、正文、答复三行。
- 历史和摘要共用问答还原逻辑。只将已识别异步调用的 accepted 回执丢弃。完整答复按调用编号回到原问题，缺失问题时利用信封内的问题文本还原，不能恢复原题中未选择的选项。普通 JSON、混合内容与媒体保留。源文件不变，不会重新向 Agent 发送回复。
- 回归覆盖 history_codex 的 async_answer_replay_handles_function_receipt_and_missing_call 和 codex_large_file_uses_head_tail_summary。日志目录 /tmp/oms-answer.illJ3z9F。使用模拟记录，未读取生产聊天内容。

## 2026-12-17　ACP 会话模型、上下文和共享额度

- 基线 c64c280。Agy 1.5.32 空会话握手返回八个模型，当前模型和推理档位分别位于 configOptions，旧驱动仅读顶层 model，且忽略 config_option_update。没有 sessionId 的 load 回包也会携带配置。
- Agy、OpenCode、Grok、Devin 在新建、恢复、配置通知时只合并模型目录与当前选项，避免改变运行状态和额度。优先使用 configOptions，只有 models 的驱动使用其目录。切换须经 Agent 确认，依赖会话 RPC 截止时间，断开即取消。
- Agy 优先使用 usage_update。缺少单轮用量通知时，异步输入完成后在驱动锁外读本会话最多 256 KiB 转录尾部。已上报窗口优先，窗口未知时仅显示已用量。没有真实用量时不生成占用百分比。
- 额度请求复用工具缓存，Agy 启动即预热，60 秒缓存、失败退避 15 秒、CLI 最长 25 秒和 1 MiB 输出限制。查询完成后按工具分发给当时存活的会话。Pi 无统一账户额度接口，不能从上下文用量反推剩余额度。
- Grok 处理独立模型目录通知。Claude 初始化或模型变化时更新配置，Pi/OMP 从助手消息补齐模型，保留已知的提供商前缀。
- make verify 通过 666 项，包含 9 项文档测试。make lab-build、make docker-test（657 项）、make release-build、deploy/test-release.sh 通过。日志在 /tmp/oms-polish.7Tdjw5Cj/{final,docker}.log。Agy、OpenCode、Devin、Grok 使用空会话检查字段，另核对 Agy usage 输出结构，未用生产对话或手机端实测。

## 2026-12-17　已退出 Agent 的会话归属

基线 9522777。模拟 Pi 关闭后重新获取 RPC 句柄，修复前仍能获取。新操作检查进程与会话的关闭标志，列表扫描时回收已退出的原生实例。既有订阅继续持有独立句柄接收关闭事件，保留对话历史。未增加轮询、线程或协议字段。

回归用例 `closed_pi_is_not_a_live_target` 检查关闭前后订阅、发送、配置、列表和对话编号。受限 `make verify` 通过（661 项）。未在生产连接上测试。

首次 Docker 验证中 Codex 握手测试在确认后立即中断，此时模拟响应没有轮次编号。改为等待订阅推进并核对驱动轮次和发出的中断目标，保留两秒上限。 复验通过，本机 661 项、Docker 652 项，正式二进制冒烟测试通过。

## 2026-12-17　Codex 模型目录

基线 b46652a 未向 Codex 获取模型目录，选择模型时只更新本地快照。现已按会话异步读取可见模型和各自推理强度，选择经校验后随新轮次发出。已有轮次的追加输入保持原模型。会话持有首次成功的目录，重启会话后重新查询。

make verify 通过 660 项，隔离 Docker 通过 651 项，发布二进制容器启动检查通过。Bridge SHA-256 前缀 e46677d8。详情见验证手册。没有使用真实账户发送模型请求，实际可见性和调用权限由服务端决定。

## 2026-12-17　输入顺序、执行状态和 Agent 维护

基于 ef2b70a。Codex 与 Claude 的常规输入进入会话记录，确认后只记一次。问答仍关联原问题。Android 依据首序号定位临时消息，按实际模式显示设置。增加维护帧 90/91，Android 在确认安装后请求原地重启。

make verify 通过 658 项，隔离 Docker 通过 649 项，发布二进制通过容器启动检查。Bridge SHA-256 前缀 68c600bd。见 [验证手册](verification.md)。没有在工作站安装新版 CLI，也未在真实会话中演练升级。

## 2026-12-17　会话用量与工具状态

以 1fb198c 为起点。原有 Codex 限额通知未转发，后端额度入口返回空列表，空输出命令跳过收尾。修复与观测范围见 [运行指标与工具详情](design-v3.md#运行指标与工具详情)。配套 Android f5a7a2f 为正式版 0.3.2。

通过 make verify 655 项、隔离 Docker 646 项、发布二进制容器启动检查。发布 Bridge SHA-256 前缀 8c723ee4。原始日志在本机临时目录 `/tmp/oms-clean.v3JyOLQo` 的 final-verify.log、docker-test.log、docker-release.log。未经真实计费接口和手机实测。仅授权切换本机 Bridge，Relay 和实验容器不变，部署结果以用户服务和切换日志为准。

## 当前交接（2026-12-16）
2026-12-17 00:18 切换结果 CUTOVER_OK。Rust Bridge ca6284cf、Relay 5778e36f，设备握手成功，原 Go Relay 已停用，旧 Bridge 已冻结并定时退出。
2026-12-17 按用户决定取消分流，原公网地址和 8080 上游由 Rust Relay 接替，旧 Go 服务退出。迁移前保留离线备份。工作站本地 18083 隧道指向远端 8080，身份、令牌和配对独立落盘，oms-v3-refresh.timer 负责续期。以 /tmp/oms-031.9m3Rew68/cutover.log 的 CUTOVER_OK 判定实际切换成功。Codex 大历史恢复及 excludeTurns 已通过本机 649 项、Docker 640 项。
2026-12-16 23:56 经授权并行部署。Rust 发布 Bridge 与 Relay 摘要和上一条记录一致。两个进程以及 SSH 隧道已启动，Bridge status 正常，Relay 完成设备握手，超过两个心跳未断开。旧服务保留，详见验证手册「正式环境并行部署」。
2026-12-16 23:49 基线 3f0595b 加工作树。原 make release-build 无规则，新增受限发布入口。构建峰值 1074049024 字节。make verify 648 项和 Docker 639 项通过，无跳过。两个发布文件的隔离启动、状态与退出探针通过，见 /tmp/oms-backend.DBynXJeI。待部署文件及校验和位于 target/candidates/linux-amd64-a6c871eb-9f155799，内部版本仍为 0.0.0，以 SHA256SUMS 区分。尚未部署，等待用户明确指令。

2026-12-16 22:40 更新。基线 3f0595b 加工作树，详见[回切与问答验收](verification.md#pi-回切与问答验收)。make verify 648 项、隔离 Docker 639 项通过，均无忽略。真实 Pi 离线容器完成空会话及已有历史双向切换、重复挂接和 Shell 验证。Android Lab 0.2.8 通过 33 项专项测试和签名核验。首次探针发现终端首屏早于 session_start，改成有界等待后通过。一次协议生成因内存不足在编译前停下，资源恢复后按原预算执行。检查结果与隔离探针位于 /tmp/oms-qa.HPAjvBm5。Codex 使用模拟管道，未用真实账号或手机验证。Claude、ACP 未做全链路问答联调。

已获授权，仅重启公网 oms-free-bridge。运行摘要 346bda53257305d7406d1151831b11867b6c3a0247386a531a22f163440e3afd。两次检查 status 正常，Bridge 已连接，原 7 份历史文件和身份配对保留，其余 OMS 容器启动时间未变。旧实验进程已中断。下一步按验证手册在真机检查切换和原位回答。

实验分支 3f0595b 加当前工作树已完成[Docker 终端挂接验收](verification.md#docker-终端挂接验收)。修复无状态文件订阅 NotFound、混合订阅拒绝、tmux 目标错误、空闲读阻塞、容器控制终端 EPERM 与 RPC 子进程未关闭。make verify 644 项、隔离 Docker 635 项通过。真实 Pi 1.10.0 使用合成历史和空会话各挂接两次成功，独立 Shell 在明确开启的隔离配置下回显通过。未测试实体手机、真实账号及多端同时挂接。2026-12-16 20:52 香港时间已按授权重启公网 oms-free-bridge 并在该容器内直接启用独立 Shell。运行中 status 返回 pi、shell，程序摘要 c2b43a2f92072ea1858f1893d4d7964437c6ed46af0b06cea4f5674b05604a86 与验证构建一致，连接正常，配对与 7 份历史保留，其他 OMS 容器及 Go Bridge 未重启。已配对设备可访问该容器用户可读的凭据。

实验分支 3f0595b 加当前工作树完成[手动压缩期间发送验收](verification.md#手动压缩期间发送验收)。宿主 643 项、Docker 634 项通过。真实 Pi 进程使用离线摘要扩展，Codex 使用模拟 app-server。2026-12-16 19:47 香港时间按授权切换公网 oms-free-bridge，程序 SHA-256 为 cd7f4d92af9e62db364525ea5e69eaa7ae8d3eb65c21956b3b360659035056ea。配对校验不变，7 个历史文件均保留，控制接口和 TCP 连接正常，其他 OMS 容器未重启。公网容器仅开放 Pi。未实测手机、真实 Codex 或 OMP。

已完成[历史会话恢复验收](verification.md#历史会话恢复验收)。配套 Android 0.2.6 在严格挂接返回未找到后才请求原会话恢复。已按授权更新公网 Pi Free，运行中程序摘要与测试构建一致，status 与 TCP 连接正常，身份、配对、7 份历史文件及其它 OMS 服务启动时间核验通过。

完成[会话进入与消息延迟验收](verification.md#会话进入与消息延迟验收)，宿主 640 项和隔离 Docker 631 项通过。按用户授权切换公网 Pi Free，保留文件工具及配对数据。Android 实验版同步改进首屏订阅、事件断档判断和附件状态。

已获授权更新公网 oms-free-bridge。运行中的 Bridge 二进制及 Pi 启动脚本与测试版本摘要一致，配对文件校验不变，原 6 个历史文件均保留，其他 OMS 容器启动时间不变。后续依用户要求开放工作区工具，详见[工作区工具验收](verification.md#pi-free-工作区工具验收)。尚未实测手机到真实模型的端到端延迟与各免费模型的工具调用能力。

完成 [Pi Free 文本调用与流式停顿](verification.md#pi-free-文本调用与流式停顿)。复现旧版半截 DSML 和短句延迟后修复。在 3f0595b 加已有改动上运行 make verify、make lab-build 和受限 Docker 测试，退出码均为 0。宿主 637 项、Docker 628 项通过，均零失败、零忽略。宿主测试编译峰值 1074249728 字节。隔离 Docker 额外重复五次停顿用例，每次整项耗时约 0.09 秒，含模拟进程初始化。Pi 1.10.0 离线 get_state 成功。该轮测试先于上述公网切换，未测真实供应商与手机端时延。

在上下文接线后的实验工作树完成 [Bridge 内存专项](verification.md#bridge-内存专项)。宿主 634 项、Docker 625 项通过。三轮交替测量，550 条历史重复分页十遍的中位耗时从 1.657 秒降至 0.209 秒，读取后 PSS 从 11.06 降至 8.50 MiB。仅在隔离环境运行，未部署。下一步验证真实 Agent 在慢订阅、长输出及触限时的落盘与回读时序。

本轮完成原生会话上下文接线，参阅[专项验收](verification.md#上下文用量验收)。宿主 make verify 628 项、受限 Docker 619 项通过。隔离 Relay、Bridge、真实 Pi 与 V3 协议客户端联调，初始 Flint 为 0 / 262144，五个免费模型窗口与目录一致。SubQ 收到回复后和恢复后均为 413 / 4194304。已按授权更新并重启公网 Pi Free 实验 Bridge，保留配对与历史目录。未重启原有 Bridge 或 Relay。其余 Agent 仅验证协议样例及共享逻辑，真实 CLI 与 Android 手机仍待实测。该项不涉及套餐或额度刷新。

公网独立 Pi Free 实验实例验证了 5 个 Command Code 免费模型（Flint、Beam、Glyph、Crux、SubQ）。每个模型均在 Docker 中实际生成回复。V3 测试客户端核对了全部切换、无效选项拒绝、SubQ 实际回包。宿主 make verify 625 项通过，Docker 616 项通过。未做真机验证。目录按需刷新，Ember 已不在本次公开列表中。详见[验证步骤](verification.md#command-code-免费模型实验)。

基于 Rust 3f0595b 和 Android 7c5c9d5 两棵实验工作树，完成 C1 浏览主路径与 D2 隔离联调。两端 proto 摘要一致。Android 独立包 dev.ddgrcf.sidekick.rust，API 26+、arm64-v8a、实验签名。操作与回收见[验证手册](verification.md#docker-与手机浏览验收)。

- 首轮 Docker 615 通过、1 失败。修正 tmux 3.8 分隔符后同环境 616 通过，0 忽略。宿主 make verify 通过，含 9 个 doctest 共 625 项。实验构建峰值 982167552 字节，测试编译峰值 825401344 字节。原始结果在本机临时目录 /tmp/oms-v3.MKjDEY 的 tests.log、tests2.log、verify.log、rust.log。
- Android 离线 assembleRelease 和签名校验通过，跳过 lintVitalRelease，core:protocol:test 8 项通过。日志为同目录 android.log、protocol.log。独立测试客户端经 HTTPS 登记、WSS、Noise KK、Hello 后读取 3 段历史，550 条样例取尾部 50 条和前一页 50 条，恢复 10 条会话并发送一次得到 12 条和流式事件。随后重建实验库和工作区，确认只剩在线 Bridge 和 3 份原始样例。
- 后续已在独立 Docker 内接入真实 Pi 和 Command Code 免费模型。Ember 免费窗口已关闭，Flint v1.1 免费版验证成功。测试容器验证 10 条恢复后增长至 12 条。实验 Bridge 实际发出中文连接测试并收到回复，停止会话后历史条数为 2、550、120、10。未验证真机滚动、耗电、推送和现场网络。B2 正式 WSS、凭据续期及 XXpsk3 仍待实现。实验环境使用独立 TLS 入口和一次性登记，不能替代生产验收。其余 C2–C4、D1 缺口按任务单继续。

## 历史交接（2026-12-15）

接手先看[剩余任务与接手顺序](agent-handoff.md)。交接时 HEAD 为 c784050，R3.7 仍含未跟踪源码。首项 A1 处理等长重写与重连，A2、B1、B3 可分工。尚未派发。本次仅整理文档并纠正 V3 验证口径，未运行构建与测试。

已完成范围：P0–P2 环境、身份/状态/配置、协议帧与本地 RPC；P3 全部 8 个历史 Provider 与增量缓存；P4 Agent 生命周期、Codex/Claude/ACP、命令/额度/上下文等；P5 已迁移 Bridge 纯逻辑、Relay 存储/认证/HTTP/WS 骨架与 CLI 参数解析。README 中登记 570 项历史验证通过，但该数字不代表当前工作树在本轮重新验证。

## R3.7 会话恢复与分页（2026-12-15）

- 起点 c784050 加 R3.6 工作树。先更新 [V3 设计](design-v3.md#r37-恢复与分页一致性)，再改 Provider 快照、缓存、Bridge 原生启动与订阅。修正部分页 latest_seq、恢复空链、加载重复回放、工具序号误作轮次和重订阅修订号回退。停止后按实例移除。撤下未实现的 terminal 能力声明。
- 恢复要求历史可定位且工作目录匹配。最多 16384 条和估算 8 MiB，超限仍可分页。订阅默认 100 条，超前或落后超过 500 条触发 Reset。App 需按 before_seq 补页。LRU 超额单项不缓存，JSONL 逐行读取。
- 已补合成回归用例。受限 make gen-frames check lint 退出 0，最后一次峰值 382087168 字节。依赖未变。按实现优先安排，未运行测试、实际 Agent、App 或生产连接。回退需一起恢复 Provider 接口和 Bridge 调用点，无持久格式变更。
- 下一步处理跨进程历史重写识别、同步启动阻塞心跳、运行中消息内存增长，随后接入 App 并用模拟工具验证恢复与长会话。WSS、首次配对、刷新和 PTY 仍待实现。

## R3.6 回环传输与 ACP 轮次

- 入口为 serve --relay-dir，配置与隔离目录见[连接设计](design-v3.md#r36-出站连接)。服务绑定成功后启动客户端。已接 L1、已固定设备的 Noise KK、V3 请求和订阅、心跳、离线释放及退避。修正 101 重复 Connection 头、写失败误报成功、读取超时丢失分片和重组预算。停止时通知并等待网络线程退出。
- 接通 ctl 会话、历史、消息、启动、停止、按键、输入、抓屏与状态。ctl stop 需要 id。收紧客户端响应读取上限。凭据读取不生成新身份。
- ACP 原 session/prompt 在连接线程等待整轮结束，可能阻塞事件与审批。改为写入后返回，原 stdout 线程处理完成。工具前和结束时提交文本，同轮工具更新合并，Codex 和 ACP 绑定握手身份。现有恢复样本的请求 ID 调整为匹配模拟响应。
- make fmt-fix、make check、make lint 均退出 0。最后一轮峰值 381001728 字节。未运行测试、真实连接、Agent 或设备联调。无依赖变更。去掉 --relay-dir 即关闭实验连接。
- 后续仍需 WSS、首次配对、令牌刷新、App 分支适配、端到端验证。同步启动和历史读取仍可能延迟心跳。ACP 缺少完成响应时仍需中断或停止。其他工作包括 PTY、media、workspace、zellij、Relay 优雅退出及 P7 评估。

## R3.5 应用协议与模块整理

先读[协议与模块设计](design-v3.md)和[复审结果](architecture-review.md)。本节替代下方 R3.1–R3.4 的 V2 设计。应用帧升级为 V3，外部路径不变。App 未切换，不能与旧版混用。

- 原问题包括接收端拒绝自己生成的版本、启动枚举命名冲突和多个互斥字段同时生效。修复生成器并独立维护身份校验。原 Go 样本留作基线，V3 向量按新布局另存，未通过独立客户端互验。
- 请求须先 Hello，连接独占订阅队列。重复请求号在执行前拒绝。新增分页重置原因、唯一活跃实例挂接、按尺寸新建 tmux，以及 Codex、Claude、ACP 的类型化答复。驱动写入失败保留待处理请求。
- 首次静态检查发现迁移样本时误删 Subscribe.after_seq，已恢复。最终 make gen-frames、make check、make lint 均退出 0，峰值分别为 43651072、360378368、374292480 字节。git diff --check 通过。未运行测试、真实进程或设备联调。
- 现有资源限制为 Relay 64 条连接、本地控制面 32 条连接、远端 32 条订阅、16 个受管 Agent。下一阶段接入出站连接、完善终端流与独立 App 适配。回退使用原 Go 与 App 组合。

| 阶段 | 状态 | 证据或下一步 |
|---|---|---|
| P0 环境与清单 | 已完成 | 低内存构建入口、协议清单与 unsafe/文档负向编译检查已留记录 |
| P1 身份与状态 | 已完成 | SID、状态、配置、日志、写锁均有实现与历史验证记录 |
| P2 协议与订阅 | 已完成（未接真实 Agent） | 57 帧编解码、事件状态机、本地 socket 控制面已实现；本轮新加并发限制，尚未专项测满载行为 |
| P3 历史 | 已完成 | 8 个 Provider 与增量缓存已实现；README 记录 570 项历史验证通过，本轮未重跑 |
| P4 Agent | 已接入首批（未覆盖全部 Provider） | Bridge Service 已接 Codex/Claude/ACP；Pi/OMP 等仍缺 |
| P5 Bridge 与 Relay 模块 | 部分完成 | Bridge Service 与同步远端 handler 已覆盖基础请求，订阅事件适配已完成；已接回环发送和接收，zellij、PTY/media/workspace 未完成 |
| P6 传输与 Relay 集成 | 部分完成 | 回环 WebSocket 与 Noise KK 已接线，外部 TLS 和端到端未验 |
| P7 对比与回退 | 未开始 | 尚无当前 Rust 运行时的性能数据 |

## AI 每轮追加记录

- 日期、任务号、起始提交、涉及文件
- 对应基线文件和用例、预期行为、首次失败原因
- 实现选择、依赖与安全审查、文档变更
- 验证命令、退出码、通过数、忽略数、内存峰值
- 未测项、异常、阻塞原因、回退办法
- 下一项任务、输入、预期结果

## 2026-12-15 · R1.1 Relay 连接资源上限

- 任务：核对实验分支已提交实现，明确 R1–R5 实施路径，并开始 R1。
- 发现：Relay 的 `serve` 对每条接入连接无上限创建线程，遇到非中断 accept 错误则持续重试；现有 CLI 只有参数解析，没有二进制入口。迁移路径已写入 `docs/migration.md`。
- 实现：`src/relay/server.rs` 限制最多 64 条并发连接，超额返回 HTTP 503；非中断 accept 错误向上传递；连接配额由 RAII 在线程结束或 panic 后释放。
- 验证：受限 `make fmt-fix` 完成；首次 `make check` 遇到 Rust 1.100 的 `AtomicUsize::fetch_update` 弃用错误，改用 `try_update` 后再次 `make check` 退出 0，构建 cgroup 峰值 348872704 字节。未运行测试套件，按用户要求延后。
- 下一步：继续 R1 的 Relay 启动入口与本地 Bridge 控制入口。
- 风险/限制：拒绝超额连接时写 503 仍是同步短写；现有连接处理尚无独立读写截止时间，入口补齐时需一并处理。
- R1.2 实现：新增 `src/bin/sidekick-relay.rs`，顺序执行参数解析、配置加载、数据库父目录创建、SQLite 打开与迁移、Ed25519 密钥加载/创建、监听绑定和服务循环。仅支持前台运行及 `--version`，尚无信号优雅退出和启动日志。
- R1.2 验证：Relay 启动入口已通过 `make check`；随后 Bridge socket 并发限制又有改动，需在本轮末尾一起复核编译。
- R1.3 实现：`src/local_rpc.rs` 的 Unix socket 控制连接最多 32 个，超限立即返回 `UNAVAILABLE`；线程启动失败会中止 accept 循环并报告错误。
- R1.2/R1.3/R1.4 验证：这部分初次 `make check` 通过，后来增加 BridgeService 后由 R2.1 整批复核。未运行测试套件。
- R1.4 实现：新增 `src/bin/sidekick-bridge.rs`，在前台启动本地 Unix socket，状态字段返回 pid/socket/tools/workspaces；`stop` 通过 socket 回调唤醒 accept 并清理 socket；`status` 与 `ctl status` 输出 JSON；会话类 ctl 显式报错。
- R1.4 验证：最终 `make fmt-fix` 与 `make check` 退出码 0。未做真实 socket 往返或测试套件。
- 下一项：先推进 R2.2 接入 native Agent 生命周期，再做 R3 的 RemoteHandler/relayclient 主循环；R1 尚缺的健康/就绪与优雅关闭在二进制联调前补上。
- R2.1 实现：新增 `src/bridge/service.rs`，将八个 Provider 的 `Registry` 接到 history/messages；用 state 记录和 tmux 清单合并会话，接入 capture/input/keys/stop；按工具 allowlist 校验，历史与状态错误不暴露本地路径。Bridge 二进制改用此 Service。`MuxRunner` 增加 `Send + Sync` 约束，以便 Service 安全共享给 socket 工作线程。
- R2.1 验证：受限 `make fmt-fix` 与 `make check` 退出 0，构建峰值 351178752 字节；未运行测试或真实本地历史读取、tmux 命令。
- R2.2 实现：Service 管理 Codex、Claude 与 ACP 会话，启动前校验工作区及工具 allowlist，使用 sid 生成器，配置历史会话恢复参数；接入状态列表、rpc watch/send、stop 与本地 prompt。Pi/OMP 未伪装成已支持。并发启动用 reservation 防重复；发送 prompt 不持有会话表锁等待 Agent。stderr 使用 128 行 × 64 KiB 上限，满载丢弃诊断行。
- R2.2/R2.3 实现：管理中的 native Agent 上限为 16 个；Service 提供 interrupt 与审批回复入口。停止、发送、中断与审批操作在持有 Arc 后释放会话表锁再调用 Agent。
- R2.2/R2.3 验证：后续 R3.1 的最终 `make check` 一并覆盖编译；未运行测试、Agent 子进程或真实会话。
- R3.1 实现：新增 `src/bridge/remote_handler.rs`，将 Hello、session/history/messages 页、input/keys/start/stop/interrupt/respond、Presence、unsubscribe 接到 Service。端点、字段、帧号均未修改。
- R1.5 实现：Relay 增加 `GET /healthz` 200 liveness 路由。它是 additive path，未重命名或改写任何已有 HTTP 路由。Hello 工具探测要求文件存在且有执行权限。
- R3.1/R1.5 验证：受限 `make fmt-fix` 与 `make check` 退出码 0，峰值 354684928 字节。未运行测试或网络/设备验证。
- R3.2 实现：RemoteHandler 提供最多 32 个活动订阅的 `subscribe`/`RemoteSubscription::recv_timeout`，从 `RpcSessionHandle` 原子订阅窗口并把内部事件转换为现有 `SessionEvent` oneof；共享 tracker 按 peer/session 保持 event_seq、turn_id 与草稿 revision。丢弃订阅对象释放订阅和并发配额。此接口尚未由网络连接循环调用，屏幕/PTY 流明确返回 unsupported，不改变现有传输路径。
- R3.2 验证：受限 `make fmt-fix` 和 `make check` 退出码 0，峰值 354684928 字节。未运行测试、帧互操作或端到端设备验证。
- R3.3 实现：能力状态合并到 ChatSeqTracker；RemoteHandler 的 unsubscribe 会取消同 peer/session reader，重订阅替换旧 reader，disconnect_peer 清理 peer 所有状态；事件读取区分超时/关闭/非法帧，补齐 after_seq turn 恢复与 notify-only Draft 过滤。分页、quota 未实现时显式 unsupported；取消 RuntimeRequest 不再误当整轮 interrupt；请求帧形状检查 id/reply_to。
- R3.3 验证：受限 `make fmt-fix`、`make check`、`make lint` 均退出码 0；`make check` 峰值 356241408 字节，lint 峰值 371908608 字节。未运行测试或端到端验证。
- R3.4 实现：新增 `RemoteConnection` 连接级 actor，统一接收请求、安装/替换/移除订阅并公平轮询事件，网络层可以使用单一 WebSocket 写循环；每个连接分配 peer scope，旧连接退出不会清理新连接状态。原始 `RemoteHandler::process` 对 Subscribe 明确返回接线错误，避免误以为已启动事件流。
- R3.4 验证：受限 `make fmt-fix`、`make check`、`make lint` 均退出码 0；编译峰值 356098048 字节，lint 峰值 372461568 字节。未运行测试或网络连接。
- 下一项：把连接级 actor 接入实际出站 WebSocket 客户端和 Relay 连接生命周期，再实现结构化 RuntimeResponse；随后按 App 新分支适配计划升级协议主版本。现有 URL 路径不变。

## 2026-12-14 · P0 验证记录

- 基于上方固定提交，建立无外部 crate 的工作区。16 个数据样本、2 个 SQL 文件和协议与基线逐字节一致。
- 从暂存区导出干净副本，在已安装工具链、无 target 的条件下运行 make verify，退出码 0。1 个清单测试通过，0 个忽略。当前没有业务测试。构建组峰值 102182912 字节，约 97.4 MiB，仅代表本次骨架验证。
- 负向验证通过。临时副本分别加入 unsafe 函数、无文档公开函数，编译均失败。构建 scope 被占用时第二个 make check 被拒绝。
- 后续从 P1.1 开始。未运行服务、真实客户端或运行时基准。回到现有 Go 工作树即可继续主线开发。

## 2026-12-14 · P0 工具链与技术栈

- 从 2e52de6 升级实验工作区工具链到 Rust 1.100.1，补充技术栈及 make tree，保留单任务和 cgroup 上限。无业务行为变更。
- make tree 与 make verify 均退出 0。未引入外部 crate，1 项清单测试通过，0 忽略，验证峰值 209432576 字节。逐字节比对基线的 16 份样本、协议和两份 SQL，19 项一致。
- 后续候选库尚未接入或通过审查。回退本次工具链与文档提交可恢复原版本。

## 2026-12-14 · P1.1 路径规整与 SID 解析

- 任务与基线：起始 HEAD 为 2e52de6（其后工具链改动由负责人另行提交，本轮未触碰 Makefile、Cargo.toml、rust-toolchain.toml）。对照基线 a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3 的 `internal/sid/sid.go`、`internal/sid/sid_test.go` 与 `fixtures/sid/vectors.json`；样本与基线逐字节一致（`git show` 后 `cmp`）。
- 首次失败：先写入 `tests/sid.rs`，串行运行 `make check` 以 E0432（未找到 `sidekick_core::sid`）失败，确认测试检测目标行为后才实现最小模块。
- 实现：新增 `src/sid.rs`，`normalize_cwd(cwd, home, current_dir)` 显式注入虚拟 home `/home/r` 与样本 `nvim_cwd`，按词法规则展开 `~`/`~/`、补全相对路径、清除 `.`/`..`/重复斜线/尾斜线，不访问文件系统、不解析符号链接、不要求路径存在，文档明示路径规整不能替代文件授权检查；`parse_sid` 按工具名 UTF-8 字节长度校验小写十六进制哈希与可选 8 位实例号，返回借用切片的 `ParsedSid`。覆盖空值、根目录、相对路径、`~`、`~foo` 不展开、空格、Unicode、尾斜线、缺失注入参数与 Go 的 `TestParseInvalid` 全部用例。未实现哈希生成（留待 P1.2）。
- 依赖与安全：无第三方依赖，`make tree` 仅显示 `sidekick-core v0.0.0`，Cargo.lock 无变化；新增代码无 `unsafe`，单文件模块、借用返回、无全局 `allow`。
- 初版通过后，审查版移除手写 JSON 解析器，按样本列出八项路径用例，统一用单个字符串规整路径，实例号改用 Option。make verify 退出 0，清单 1、SID 7、文档 2，共 10 项通过，0 忽略，峰值 61538304 字节。隔离副本额外对照路径组合与样本中的所有 SID，均通过。回退本提交即可恢复工具链骨架。
- 文档：更新本文件与 `CHANGELOG.md` 的 Unreleased，并在 `docs/go-tests.md` 映射 `TestNormalizeCwdVectors`、`TestParseInvalid` 两个用例；`TestSIDVectors` 仅解析部分由本轮测试覆盖，生成部分待 P1.2。
- 未测项：SID 哈希生成与 17 个样本全量逐条对照（含 Lua 下标 0/负值与 16 字节边界）属 P1.2；V1 的状态、锁与同目录双实例绑定属 P1.3；真实符号链接仅作词法断言（按 V1 不创建样本路径）；未运行服务、真实 Neovim/Android 或运行时基准。
- 下一项：P1.2。先审查 SHA-256 依赖（无审查通过的依赖不得合入），按工具名 UTF-8 字节长度计算截取范围，复现 Lua 下标语义与 8 位小写实例号，逐条读完 17 个样本且不跳过未知 kind。

## 2026-12-14 · P1.2 SID 生成与 17 条向量

- 从 ee095a1 开始。对照固定基线 internal/sid/sid.go、sid_test.go 和 fixtures/sid/vectors.json。首次离线锁定缺少 sha2 0.11.3，使用受限 make lock-update 更新索引后按锁下载。测试先行的 make check 报 E0432，缺少 generate_sid 和 GenerateSidError。
- src/sid.rs 中的生成与解析共用 hash_len。工具名按 UTF-8 字节计数，复现 Lua 的零和负结束下标。按基线先判空工具名，再规整路径。非空实例号生成时原样追加，解析时严格校验。截断摘要仅用于命名。
- Pi 初版 15 项测试通过。审查后合并两次读样本为一次，逐项校验 8 条路径和 9 条 SID。只向输出写入所需的十六进制字符，空哈希跳过摘要计算。移除测试的冗余 alloc 功能。依赖和构建脚本见[技术栈审查记录](tech-stack.md)。
- 审查版 make tree 和 make verify 均退出 0，清单 1、SID 10、文档 3，共 14 项通过，0 忽略。构建组内存峰值 225935360 字节。原始记录位于本机临时目录 /tmp/sk-pi.HZUM1l/final.log。
- 隔离副本用独立 SHA-256 结果对照 1236 组组合，全部匹配。工具名为 1 到 99 个 a 或四组 Unicode 名，交叉四组目录与空、合法、非法三种实例号。另将一项 kind 改成 unknown，确认测试失败。仓库样本未修改。
- 未测其他架构、真实客户端、状态与写锁。回退本提交可恢复 P1.1。下一轮 P1.3 交付状态、配置、日志和写锁，临时目录验证原子替换、锁竞争和同目录双实例恢复。

## 2026-12-14 · P1.3 状态、配置、日志与写锁

- 从 7c67274 开始整批执行。对照基线 `internal/state/state.go`、`events.go` 及两者测试、`internal/config/config.go` 与 `config_test.go`/`thinking_test.go`、`internal/logging/logging.go` 与测试、`internal/writerlock/writerlock.go` 与测试；固定样本用 `fixtures/state/state` 副本核对（样本、协议、SQL 与起始提交无差异）。先写五组失败测试串行 `make check`，以 E0432（缺少 config/logging/state/writerlock 模块）确认检测目标后才实现。
- 状态（`src/state/mod.rs`）：`list`/`read` 有界读取（4 MiB 上限）、字段类型与旧格式（裸 conversation 字符串）拒绝、键与内容 SID 不一致及空白会话 id 拒绝、缺失目录返回空列表、目录按文件名预排序后稳定按修改时间降序；`save` 校验后以 0600 临时文件写满同步、旧版备份为 0600 `.bak`、原子重命名，失败原文件不变且无临时残留；空会话省略、空 provider 回填工具名、零值字段按 omitempty 省略。出口用例 `same_cwd_two_instances_restart_bind_by_instance_not_recency` 验证同目录双实例写入、重启重列表、B 重新绑定、未知实例不回退、B 损坏后 A 完好。`list_nvim_servers` 复现注册表对象/数组双形态、死 PID 与缺失路径过滤、运行时 `nvim.<pid>.0` socket 发现与 `/proc/<pid>/cwd` 补全（pid 存活以 `/proc` 存在性近似，隐藏命名空间为已知偏差）。
- 事件（`src/state/events.rs`）：候选按修改时间优先，尾读至多 64 KiB 并丢弃截断首行，共享 `unknown` 文件按对话编号过滤，`antigravity`/`agy` 双向别名，活动分类与中文状态文本与基线一致，>15 分钟的 WORKING 降级 IDLE，RFC3339（含纳秒与时区偏移）与秒/毫秒数值时间戳均有注入时钟用例；活动枚举提供 proto 数值映射。
- 配置（`src/config.rs`）：TOML 按基线默认值整体覆盖、限额 ≤0 回落、路径字段展开 `~`（仅基线列明项）、思考等级未知值原样保留、`RELAY_*` 覆盖逐项复现（含 `RELAY_REQUIRE_TOTP=0` 覆盖默认 true）、Go 时长解析（纳秒）及工作区软链逃逸拒绝。`save_bridge_workspaces` 以通用 TOML 表仅替换 workspaces 并保留未知字段与嵌套表，0600 临时文件同步后原子重命名、新建目录 0700，损坏的既有文件拒绝改写并原样保留。解析错误展示不含任何配置值（密钥文件类型错误用测试锁定）。
- 日志与锁：`src/logging.rs` 无全局状态，显式写入器、注入时钟，级别未知回退 info、格式大小写不敏感、低于阈值丢弃、debug 时记录含来源 file:line（无函数名，与基线差异已在模块文档注明），`redact_query` 对三类凭据路径丢弃查询串。`src/writerlock.rs` 路径与 Lua 逐字节一致（含 sha256("abc") 已知摘要断言），探测/申请共用不阻塞独占 flock，竞争返回 AlreadyHeld，显式 unlock 与析构释放均有用例，另以 Rust 子进程验证跨进程探测与崩溃释放。
- 依赖：经 `make lock-update` 定向锁定新增 15 包。生产新增 toml 1.2.3（无构建脚本、无过程宏，经通用表 API）与 rustix 1.1.6（启用 fs、process、std，构建脚本探测编译功能与目标架构；其系统调用封装内部含 unsafe，业务层只用安全签名），serde_json 1.0.157 转生产。未引入 tracing/serde 派生。锁内 indexmap 与 windows 系列未进 Linux 目标编译树；逐项审查见[技术栈 P1.3 记录](tech-stack.md)。未宣称依赖树零 unsafe。
- Pi 初版验证：串行 `make verify` 退出 0（fmt、check、Clippy -D warnings、test、docs 同 guard 串行），共 50 项通过、0 失败、0 忽略（清单 1、SID 10、config 8、logging 4、state 10、state_events 3、writerlock 5、doctest 9），其中新增 30 项集成测试。最终复跑构建组峰值 80805888 字节（缓存命中；首次完整 verify 为 105463808 字节）。原始日志在工作树上一层 `/tmp/sk-p13.kMLsi1/p13-verify-final.log` 等。`git diff --check`（含 `--cached` 为空）通过，proto/migrations/fixtures 与起始提交无差异，样本与基线逐字节一致。
- 未测与偏差：未在真实 Neovim/Android、真实 Bridge/Relay 或生产状态目录运行（按边界禁止）；`TestList` 在同刻样本下不断言相对次序（Go 用例的次序依赖检出修改时间），列表仍复现「文件名预排序 + 稳定按修改时间降序」算法；日志无进程全局 logger 与来源函数名。回退本提交可恢复 P1.2。
- 审查版复现并修复备份跟随符号链接误写、锁路径越界和时长解析边界。状态、备份、配置共用原子写入，失败只清理本次创建的文件。绝对路径校验省去逐项环境与目录查询。进程存活使用信号 0，跨进程竞争用管道握手并检查异常退出释放锁，移除外部 flock 和 sleep。补充敏感日志字段测试。
- 从暂存区导出独立副本，以空 target 串行运行 make verify，退出 0，53 项通过、0 失败、0 忽略，峰值 285290496 字节。临时记录位于 /tmp/sk-p13.kMLsi1/clean.log。
- 下一项：P2。先按帧清单与基线 gen/字段号建纯 Rust 编解码边界（Hello/Ack/Error/GetMessages/SessionEvent），订阅快照与后续事件同序交接，本地 socket 0600 与有界队列；出口 V2、V3。

## 2026-12-14 · P2 协议帧、会话事件与本地控制面

- 任务与基线：起始 HEAD 为 9b18dfe（P1.3 完成）。对照基线 a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3 的 `proto/sidekick/v1/remote.proto`、`gen/go/sidekick/v1/remote.pb.go` 字段号、`internal/runtime/proc.go`（`sessionBase`/`subscriber`）、`internal/bridge/streaming_draft.go`、`socket.go`、`rpc_socket.go` 与其测试。proto 与基线 `git diff --exit-code` 无差异。
- 交接状态：工作树继承 Ember 停摆前的初稿（`src/frames.rs`、`src/session.rs`、`src/local_rpc.rs` 及三个集成测试、Python 生成器、`tests/data/go-v2.hex`）。本轮先修真实缺陷再补文档。
- 首次失败：首轮 `make verify` 只有 `cargo fmt` 差异（三处换行）；修后 `rejects_oversized_field_numbers` 失败——`decode_fields` 用 `(tag >> 3) as u32` 把 64 位 tag 静默截断，字段号 `2^32+1` 被当成字段 1 即 `Frame.version`，畸形输入因此被接受并解出 `Ok`。第三轮 `cargo doc` 因 `-D rustdoc::broken-intra-doc-links` 失败（`src/frames.rs`、`src/local_rpc.rs` 模块文档里的同模块链接未解析）。
- 修复：生成器加入 `MAX_FIELD_NUMBER = 536_870_911` 与 `CodecError::FieldNumberOverflow(u64)`，字段号超限显式拒绝、不再截断；顺带删除 wire type 5 分支里 `let _ = raw;` 的死代码（`FieldValue::Fixed32` 不携带载荷）。模块文档链接改为显式 crate 路径。`rejects_oversized_field_numbers` 改为断言具体错误变体，并补 2^29-1（跳过、解码成功）与 2^29（拒绝）两个边界用例。
- 实现：`src/frames.rs` 为生成文件（`//!` 文档 + 手写编解码脚手架 + 字段号/枚举驱动的生成区），标准库实现 proto3 wire 格式，未知字段跳过、未知枚举保留数值；`Frame::validate_v2` 校验版本与身份字段。`src/session.rs` 提供 `SingleSession` 消息主链、`PeerSessionSequencer`（请求号/消息序号/事件号/轮次/草稿版本分工）、有界订阅队列（软 4096 折叠同轮草稿、硬 16384 标记 resync）与快照-实时同临界区交接。`src/local_rpc.rs` 提供 0600 socket、单行 JSON 控制命令与 `rpc_watch` 长连接，数据面全部经 `LocalBackend` 注入，未实现能力返回 unsupported。
- 依赖与安全：本轮无新增 crate；`make tree` 与 P1.3 一致。生成代码不使用任何 lint 豁免，未引入 unsafe。
- 验证：串行 `make verify` 退出 0（fmt、check、Clippy `-D warnings`、test、docs 同 guard 串行）。90 项通过、0 失败、0 忽略：集成 78（frames 8、session 18、local_rpc 8、state 11、sid 10、config 8、logging 5、state_events 3、writerlock 6、contract 1）、src 单元 3、doctest 9。构建组内存峰值 295960576 字节（约 282 MiB）。
- 未测与偏差：与 Go 的对照全部来自离线导出的 57 组金样字节（`tests/data/go-v2.hex`），未启动真实 Go 进程双向对传；本地 socket 未与真实 nvim/Android 客户端联调；V3 的「模拟 Agent 首屏/补发/关闭/慢客户端」端到端场景需要 P4 的假进程，当前只覆盖到会话状态机层的同序与重订阅语义。`tools/generate_frames.py` 用 Python，违反 `AGENTS.md`「程序、测试、生成器都用稳定版 Rust」，已记为待办阻塞，下一轮须改写为 Rust 生成器并保持 `src/frames.rs` 逐字节一致。
- 下一项：P3。先按 `internal/history/history.go`、`registry.go`、`fast_index.go` 建目录枚举、会话定位与有界分页，再按 Provider 逐个迁移固定样本。

## 2026-12-14 · P2 复审（ponytail review）与修复

- 复审对象：9cd7c94 的 `src/frames.rs`、`src/session.rs`、`src/local_rpc.rs` 与相关测试。按「正确性 → 安全 → 负载 → 测试 → 性能 → 精简」逐项读连接代码，不只看 diff。
- 必修 1（内存）：`handle_conn` 用 `BufRead::read_line` 读请求行，`MAX_REQUEST_LINE_BYTES` 只在整行读完后判断，客户端不发换行时服务端会无界攒内存。改为 `take(上限 + 1)` 有界读取，超限即回 `request line too large` 并断开；新增集成测试写 4 MiB + 4 KiB 断言该响应。
- 必修 2（丢消息）：订阅队列打到硬上限时只置 `resync_required`，而该标记没有任何消费者，`Event::Reset` 也从未被产生——慢客户端会静默丢事件且没有恢复路径。改为触顶时在队尾放一个去重的 `Event::Reset`，`rpc_watch` 收到后写 `{"ok":true,"reset":true}` 并重拉尾部快照（编辑器侧 `rpc.lua` 已有 mid-stream reset 分支）；删除无人读取的 `resync_required` 字段与 getter。硬上限仍保留（防御性），但其上界是 16384 个待发事件，集成层面无法在合理时间内造出，因此只做会话层单测（触发一次 Reset、去重、终态仍入队）加 `watch_frame` 单测（Reset → reset 帧、Closed → 无帧）。
- 未改项（记录）：本地控制面与每个订阅各起一个线程，连接数无上限。基线用 goroutine 每连接一个，本地 0600 socket 单用户场景维持现状；若后续出现客户端重连风暴再加并发上限。
- 验证：`make verify` 退出 0。测试数 92 项（集成 79、src 单元 4、doctest 9），0 失败、0 忽略。新增用例：`oversized_request_line_is_rejected_without_buffering`、`watch_frame_maps_reset_and_hides_closed`、`subscriber_hard_bound_drops_with_reset_and_keeps_terminal`。
- 目录结构：`src/` 按「身份（sid）→ 状态（state/config/logging/writerlock）→ 协议（frames/session/local_rpc）」分层，`tests/` 与 `src` 一一对应，`tools/` 只放生成器，`docs/` 放阶段与验收文档。未发现需要拆分的越界模块。生成器为 Python 仍是唯一未合规项，见上一条记录。

## 2026-12-14 · P3.1 历史基础设施（纯函数）

- 任务与基线：起始 HEAD 为 ff9c75b。对照基线 `internal/history/history.go` 的 `Preview`、`TruncateOutput`、`ParseTimestamp`、`paginateMessagesBefore`、`lastPreview`，`fast_index.go` 的 `CleanUserPrompt`，以及 `history_test.go::TestPaginateMessagesBeforeWindow`、`window_test.go::TestTranscriptWindowSparse`。
- 实现：新增 `src/history/mod.rs`。为免引入正则依赖与编译成本，ANSI 与 Markdown 清洗用显式扫描器实现（与基线正则等价：`#{1,6}` 后必须跟空白、任意位置的 `*`/`_`/`` ` ``/`~` 串、完整 CSI 才整体丢弃）；RFC3339 解析用 `days_from_civil` 自行换算，不引入时间库。`ToolCfg` 的 env 覆盖优先于进程环境，`expand_home` 注入 home，`parse_timestamp` 不读当前时间。
- 首次失败：`tests/history_core.rs` 首版用了 `unsafe { std::env::set_var }` 验证进程环境回落，被 `#![forbid(unsafe_code)]` 拒绝；改为只断言「注入优先」与「未注入且进程环境没有时返回空串」，不修改进程环境。
- 验证：`make verify` 退出 0。新增 8 项测试（`tests/history_core.rs`），覆盖基线分页四类游标、缺号序列、limit 上限、ANSI/Markdown/160 字符封顶、64 KiB UTF-8 边界截断、RFC3339 与秒/毫秒归一化、最后预览跳过工具与思考部件、harness 信封清洗（含 `<USER_REQUEST>` 优先、`permissions instructions`、`t3_code_*`）。
- 未测：尚未实现 Provider（List/Find/Messages/Watch）、Registry 聚合与解析缓存，因此 `TestProvidersTable`、`TestTranscriptCacheBudget`、`TestCleanUserPromptAndCodexSystemFilter` 的解析部分仍待迁移。
- 下一项：P3.2（Codex Provider + Registry）。先按 `internal/history/codex.go`、`codex_incremental.go`、`registry.go`、`fast_index.go` 的摘要与句柄缓存语义实现，再用 `internal/history/testdata/codex` 固定样本与 `fast_index_test.go` 的两条断言验收。

## 2026-12-14 · P3.2 Codex Provider 与注册表

- 任务与基线：起始 HEAD 为 aeabe75。对照基线 `internal/history/codex.go`、`codex_incremental.go`、`tool_status.go`、`fast_index.go`（文件扫描与头尾摘要）、`registry.go`，以及 `fast_index_test.go` 两个用例、`history_test.go::TestRegistryAndAntigravity`、`TestGetMessagesPageLatestSeqAbove500AndCache`。
- 实现：`src/history/codex.rs` 复现逐行状态机（session_meta 给 id/cwd、turn_context 给模型、只有 response_item 消耗序号、通知事件不占号），消息/思考/工具调用/工具输出的归一化与基一致；用户消息经 `clean_user_prompt` 过滤注入信封；工具输出按 64 KiB 截断并在 UA 前标记 `truncated`。列表摘要按大小分流：≤256 KiB 整份解析，否则只读头 128 KiB + 尾 96 KiB，且头段负责标题、尾段负责预览；`updated_ms` 缺失时回落到文件修改时间，`created_ms` 缺失时回落到 `updated_ms`，估算条数取 `size/2048` 与预览条数的较大值。`Find` 分两趟：文件名含会话 id 的走头部 32 KiB/10 行；其余优先命中摘要缓存，否则同样读头部。
- `src/history/jsonl.rs` 用 `read_dir` 递归代替 `WalkDir`，头尾读取用 `take` 限流并按行首对齐丢弃半行；`src/history/media.rs` 自带 base64 解码，只接受 `image/*` 的 base64，用 SHA-256 前 12 字节做媒体 id；`src/history/tool_status.rs` 按时间顺序配对，在途调用保持 RUNNING、错误结果转 FAILED、无结果调用在对话推进时收尾 COMPLETED。
- `src/history/registry.rs`：列表按 2 秒 TTL 缓存（时钟注入，`invalidate_list_cache` 可显式失效）、`cwd` 过滤、`limit` 默认 50/上限 200、base64url 无填充游标分页；`find` 按 Root 顺序尝试；`get_messages_page` 复现「窗口非空且未给 before 时取窗口末条 seq，否则在 after 命中空页时回读 1 条尾部」的 latest 语义，避免 >500 条会话的假 reset。
- 与基线的已知差异：没有进程级全局缓存（摘要缓存与列表缓存都挂在 `Registry` 实例上）；聚合列表串行遍历 Provider 而非并发 goroutine（当前只注册 codex）；`Find` 尚未加基线那层句柄缓存；解析结果 LRU 与增量 offset 解析未实现，因此 `Messages` 每次整份重解析。
- 验证：`make verify` 退出 0。新增 `tests/history_codex.rs`（9 项：harness 过滤、大文件头尾摘要、工具配对与 70 KiB 截断、not found、分页窗口、Roots 注入、基线固定样本逐字段、媒体部件、工具状态收尾）与 `tests/history_registry.rs`（4 项：排序/过滤/分页/非法游标、TTL 与失效、latest 序号 >500、unsupported tool）。基线固定样本存于 `fixtures/history/codex/`，与 `internal/history/testdata/codex/...` 逐字节一致。
- 下一项：P3.3 增量解析与 Watch（LRU 缓存、半行追加、截断重置），随后按 Provider 推进 claude/pi/omp/grok/antigravity/opencode/devin。

## 2026-12-14 · P3.3 Claude Provider

- 任务与基线：起始 HEAD 为 5761abe。对照 `internal/history/claude.go` 与 `testdata/claude/-home-r-Scripts-demo/claude-conv-1.jsonl`（已复制为 `fixtures/history/claude/claude-conv-1.jsonl`，逐字节一致）。
- 实现要点：`summary` 记录优先做标题；`isMeta`/`isSidechain` 记录直接丢弃；user 记录里只含 `tool_result` 的归为 `ROLE_TOOL`（否则多步助手回合会被拆散、工具调用配不上结果），同时含文本的混合记录保持 `ROLE_USER` 并把文本过一遍 harness 清洗；`thinking`/`tool_use`/`tool_result`/`image(base64)` 块归一化，工具输出 64 KiB 截断；无 summary 时标题回落到首条用户文本，无 id 时回落到文件名；大文件依旧头 128 KiB + 尾 96 KiB 摘要，且小文件必须至少有一条消息才产出条目（与基线一致）。
- 注册表默认 Provider 变为 codex + claude，`providers()`、`supports_structured`、`find` 的 UnsupportedTool 用例随之调整。
- 验证：`make verify` 退出 0；新增 `tests/history_claude.rs` 5 项（固定样本逐字段与工具配对、List/Find/Messages/分页、harness 与 meta 过滤、混合 user 记录分类、Roots 注入）。测试总数 118。
- 未测/差异：仍未实现增量解析与 Watch（每次整份重解析），大文件摘要路径按基线简化分类（不重分类 TOOL），`Find` 未使用句柄缓存。
- 下一项：继续 Provider（pi、omp、grok、antigravity、opencode、devin），随后补增量解析与 Watch。

## 2026-12-14 · P3.4 Pi Provider（树状 JSONL）

- 任务与基线：起始 HEAD 为 5fe1948。对照 `internal/history/pi.go` 与 `testdata/pi/-home-r-Scripts-demo/2026-11-23_pi-conv-1.jsonl`（已复制为 `fixtures/history/pi/`，逐字节一致）。
- 实现要点：整份解析先把节点按 id 收进 map 并记住最后一个 message 节点，再沿 `parentId` 回溯到根、反转为主线，分叉节点（样本里的 `n2_dead`）自然丢弃；`type=title` 节点优先做标题，`title` 也要过 `preview` 清洗（`## Rename **this**` → `Rename this`）；`toolResult` 角色把字符串或文本块数组合并成一个工具结果部件并截断；user 文本过 harness 清洗，清洗后为空则整条丢弃；根目录按 `PI_CODING_AGENT_SESSION_DIR` → `settings.json:sessionDir` → `PI_CODING_AGENT_DIR` → `~/.pi/agent/sessions` 的顺序解析。
- 重构：`json_string` 与 `flatten_tool_result` 从 codex/claude 的私有函数提为 `src/history/mod.rs` 的共享函数，claude 的工具结果展平改为复用。
- 验证：`make verify` 退出 0；新增 `tests/history_pi.rs` 4 项（固定样本主链与工具配对、List/Find/Messages、title 节点与 harness 清洗、Roots 优先级），测试总数 122。
- 未测/差异：仍无增量解析与 Watch；Pi 的 Watch 需要用 `chain_ids` 判断分叉切换（Reset），留待 Watch 阶段一并用 `chain_ids` 实现。
- 下一项：omp（Pi 变体）与 grok，随后评估 SQLite 依赖（antigravity/opencode/devin 需要）的准入审查。

## 2026-12-14 · P3.5 树状解析器参数化与 omp

- 任务与基线：起始 HEAD 为 dd7910d。对照 `internal/history/omp.go`（Pi 的变体，`listTreeJSONL`/`findTreeJSONL`/`messagesTreeJSONL` 复用）。
- 重构：`src/history/pi.rs` 改为 `src/history/tree.rs`，引入 `TreeJsonlParser { provider, roots: fn(&ToolCfg) -> Vec<PathBuf> }`，把 Provider 名与根目录规则参数化，主链回溯、标题清洗、工具结果合并等逻辑只保留一份。`pi_roots` 与 `omp_roots` 作为两个根目录规则函数，`TreeJsonlParser::pi()` / `TreeJsonlParser::omp()` 为现成实例。`build_entry` 改为接收 `EntrySpec` 结构体（此前 8 个参数触发 `too_many_arguments`）。
- 注册表默认 Provider 变为 codex、claude、pi、omp，注册表测试断言同步更新。
- 验证：`make verify` 退出 0；`tests/history_pi.rs` 增加 1 项（omp 的 Provider 名、根目录优先级与共用解析器），该文件合计 5 项，测试总数 123。
- 未测/差异：与 Pi 相同的增量/Watch 缺口；omp 未单独取固定样本，共用 Pi 样本验证解析器本身。
- 下一项：grok（JSONL 变体），随后是三个 SQLite Provider（antigravity、opencode、devin），需要先做 SQLite 依赖准入审查。

## 2026-12-14 · P3.6 Grok Provider

- 任务与基线：起始 HEAD 为 fbeb163。对照 `internal/history/grok.go` 与 `grok_incremental.go`。Grok 的存储不是「一堆 jsonl 文件」而是 `<root>/<urlencoded-cwd>/<session_id>/{chat_history.jsonl,summary.json}`，因此不复用 `collect_recent_jsonl`，改为两级目录扫描。
- 实现要点：会话 id 必须是安全单层目录名（拒绝空、`.`、`..`、含 `/`、`\`、空格与控制字符），目录名按 URL 百分号解码得到 cwd 回落值，`summary.json` 的 `info.cwd` 优先；摘要缺标题/预览/条数时按需回落到聊天记录解析；reasoning 行累积到 `pending_thinking`，在下一条 user/assistant/tool_result 处合并，文件末尾孤立的 reasoning 单独成条且时间戳回落到文件修改时间（与基线 `flushOrphanThinking(defaultTsMs, lastModel)` 一致）；用户行优先取 `<user_query>` 正文，`synthetic_reason` 非空或只有 `<user_info>`/`<system-reminder>` 的行丢弃。
- 注册表默认 Provider 变为 codex、claude、pi、omp、grok；`supports_structured`/`providers`/UnsupportedTool 断言改用 devin 作为未注册工具。
- 验证：`make verify` 退出 0；新增 `tests/history_grok.rs` 4 项（summary 摘要与回落、reasoning 合并与工具配对、合成行过滤、安全 id 与 GROK_HOME），测试总数 127。
- 未测/差异：仍无增量解析与 Watch；`summary.json` 的 `step_count` 等其它字段不参与展示。
- 下一项：三个 SQLite Provider（antigravity、opencode、devin）需要先做依赖准入审查（docs/tech-stack.md 要求 SQLite 后端单独审查）。

## 2026-12-14 · P3.7 解析缓存与增量行读取

- 任务与基线：起始 HEAD 为 a3861ac。对照 `internal/incremental.go`（`loadOrParseIncremental`、`readIncrementalLines`、`incrementalAnchor`）与 `fast_index.go` 的 `transcriptLRUCache`（容量 16、预算 24 MiB、cost 估算）。
- 实现：`src/history/incremental.rs` 提供 `IncrementalState`（prepare_append/consume/snapshot）与 `TranscriptCache`。命中策略三层：文件未变直接复用消息；inode 未变且大小变大且断点前 256 字节锚点匹配时，把缓存里的状态机取出来只消费新增完整行（半行留到下次）；其余情况整份重解析。占用按消息编码体积 + 160 + 128×部件数估算，超出容量或预算按 LRU 淘汰，但保留最近一条。
- 接入：`Parser::messages` 增加 `&TranscriptCache` 参数；Codex/Claude/Grok 的 `State` 实现 `IncrementalState`（snapshot 时对克隆结果做工具状态收尾），注册表持有缓存；Pi/OMP 的树状记录需要先收集全部节点才能确定主链，暂不接入并在代码与文档标注。
- 验证：`make verify` 退出 0。新增 `tests/history_incremental.rs` 5 项：未变命中、追加只消费新增行且序号连续、同长度改写与截断必须重解析、半行不消费且偏移只推进到换行、超出容量按 LRU 淘汰，以及消费闭包错误必须冒泡。测试总数 132。
- 与基线的行为差异（已按基线复现）：`Messages` 走增量状态机时不 flush 文件末尾孤立 reasoning（基线 `grokIncrementalState.Snapshot` 同样不 flush，只有摘要回落的冷解析 `parseGrokChatHistory` 在 EOF flush），`tests/history_grok.rs` 同时锁定这两条路径。
- 未测/差异：未做的部分——并发同文件解析合并（基线用 flight 机制去重）、状态机跨进程持久；Pi/OMP 仍是每次整份解析。
- 下一项：三个 SQLite Provider 的依赖准入审查（rusqlite 等）与实现；Watch（轮询或 inotify）待 P5 桥接消费方就绪后一并接入。

## 2026-12-14 · P3.8 Devin SQLite Provider 与 SQLite 依赖准入

- 依赖决策：SQLite 三个 Provider 触发「未经明确批准禁止打包 C 源码」的规则，已向负责人列出三个选项（原生 rusqlite / 纯 Rust turso_core pre-release / 跳过），负责人**批准 rusqlite + bundled**。审查记录写入 `docs/tech-stack.md`（只读打开、busy timeout、unsafe 边界、编译成本、后续替换点）。
- 依赖变更：新增 `rusqlite 0.37.0`（`default-features=false`，`features=["bundled"]`），经 `make lock-update` 锁定 13 个新包（libsqlite3-sys 0.35.0、cc 1.14.0、pkg-config、vcpkg、find-msvc-tools、shlex、fallible-iterator、fallible-streaming-iterator、hashlink、hashbrown 0.15.5、foldhash、smallvec）。`make fetch` 下载后 `make check` 在受限 cgroup 内完成打包 SQLite 的 C 编译，未超 1 GiB `MemoryHigh`。
- 实现：`src/history/devin.rs`。只读打开 `sessions.db`（`SQLITE_OPEN_READ_ONLY` + `busy_timeout(3000ms)`）；`sessions` 查询过滤 `hidden`，按 `last_activity_at` 降序；主链用递归 CTE（`depth < 100000` 防环）从 `main_chain_id` 回溯并按 depth 降序输出；`chat_message` 解析出 thinking（字符串或 `{thinking}`/`{text}`）、文本/工具结果（64 KiB 截断）、`tool_calls`，user 文本过 harness 清洗，最后做工具状态配对。列表条目按「数据库大小+修改时间」走 `SummaryCache`。
- 兼容：`HistoryError` 新增 `Storage(String)` 表示结构化存储错误，供后续 OpenCode/Antigravity 复用。
- 验证：`make verify` 退出 0；新增 `tests/history_devin.rs` 3 项（主链与死分支、隐藏会话过滤、工具配对与分页；摘要缓存失效；Roots 与缺库行为）。测试总数 135。
- 未测/差异：Watch 未实现（基线是 120ms 轮询 + 廉价 probe，待 P5 接入消费方后补）；`message_nodes` 的 `row_id` 增量缓存未做，列表每次按需读主链。
- 下一项：antigravity（summaries.db + brain 日志）与 opencode（SQLite + JSON）两个 Provider，之后是 Watch 与 P4。

## 2026-12-14 · P3.9 Antigravity Provider

- 任务与基线：起始 HEAD 为 646b6c4。对照 `internal/history/antigravity.go` 与 `history_test.go` 的 `createTestAntigravityRoot`、`TestRegistryAndAntigravity`、`TestAntigravityOrderingAndToolResultPairing`、`TestAntigravityDeduplicatesStepIndexAndDefersToolCompletionUntilGeneric`。
- 实现：`src/history/antigravity.rs`。列表优先 `conversation_summaries.db`（只读 + 3 秒 busy timeout；`parent_conversation_id` 非空的子会话不进列表；`step_count>0` 作消息数；标题空时用 `preview`），数据库缺失时回落 `brain/` 目录扫描并用 transcript 解析结果。transcript 解析先按行收集记录并对同一 `step_index` 做**原位替换**（保留首次出现位置），再跑状态机：`USER_INPUT`/`USER_EXPLICIT` 清洗 `<USER_REQUEST>` 与元数据块；`PLANNER_RESPONSE` 输出思考/正文并把每个 tool_call 记为 RUNNING；`GENERIC` 按 `unpaired` 队列配对，错误行把状态置 FAILED 并把错误文本并入输出；`SYSTEM_MESSAGE` 在无待配对调用时收尾剩余后台调用；`CHECKPOINT` 跳过。工具状态改在消息创建后统一回写（此前直接改局部 map 导致状态丢失，已修）。时间戳支持 RFC3339 与空格分隔格式（无时区按 UTC）。`workspace_uris` 解析 `file://` 与百分号编码。
- 缓存：transcript 走 `TranscriptCache` + `AntigravityState`（记录累积、快照时重跑状态机），因此追加行与快照替换都能增量处理。
- 验证：`make verify` 退出 0；新增 `tests/history_antigravity.rs` 4 项（summaries 列表与子会话过滤、固定 transcript 的消息与工具配对、step 快照原位替换、时间戳与 Roots、错误结果与未配对调用收尾）。测试总数 139。
- 未测/差异：`TestAntigravityBackgroundRunningGenericFinalizesOnSubsequentStep` 的完整断言只覆盖到「下一步收尾」这一条；Watch 仍未实现。
- 下一项：最后一个 SQLite Provider——OpenCode，随后 Watch 与 P4。

## 2026-12-14 · P3.10 OpenCode Provider（历史 Provider 全覆盖）

- 任务与基线：起始 HEAD 为 c3db940。对照 `internal/history/opencode.go` 与 `opencode_test.go` 的三个用例（List、Find+Messages、Registry 集成）。
- 实现：`src/history/opencode.rs`。列表 `WHERE time_archived=0 AND parent_id IS NULL ORDER BY time_updated DESC LIMIT 300`，跳过标题为 `sidekick btw` 的一次性会话；`Find` 要求 `ses_` 前缀、查库拿 `directory`/`title` 并再次拒绝 btw；消息按 `message`（按 `time_created,id` 排序）与 `part`（同序）组装，`text`/`reasoning`/`tool` 三类部件中工具结果拆成独立 `ROLE_TOOL` 消息，模型名拼成 `provider/model`，最后统一做工具状态配对。
- 与基线的差异（已在代码注释与本记录标注）：`context_usage` 在顶层 `providerID`/`modelID` 取不到时回退到 `model.providerID`/`model.modelID`。基线只读顶层，真实库里这两项在 `model` 对象内，会导致整行被跳过；这里选择更宽容的读法，行为差异仅限「能用时能显示出 provider/model」。
- 注册表默认 Provider 变为 8 个，`supports_structured`/`providers` 断言同步；`UnsupportedTool` 用例改用 `unknown-agent`（所有基线 Provider 都已注册）。
- 验证：`make verify` 退出 0；新增 `tests/history_opencode.rs` 3 项（列表过滤与 btw 隐藏、消息/部件拆解与工具配对、用量读取、Roots 优先级）。测试总数 142。
- 未测/差异：Watch 未实现（基线是 900ms 轮询 part 计数）；`AllMessages` 与 `Messages` 未共用缓存（每次翻页重读库），后续与 Watch 一起优化。
- 下一项：Watch（codex/claude/pi/grok/antigravity 的 JSONL 轮询 + devin/opencode 的 SQLite probe），随后 P4 Agent。

## 2026-12-14 · P3.11 消息订阅（Watch）

- 任务与基线：起始 HEAD 为 0281a09。对照 `internal/history/watch.go`（fsnotify + 80ms ticker、`truncated` 判定、`Reset` 先发、回看 16 条、摘要比对）、`devin.go` 的 120ms 轮询 + 廉价 probe、`opencode.go` 的 900ms 轮询。
- 设计取舍：只做轮询，不引入 fsnotify/inotify。理由记录在模块文档：轮询不漏 inode 替换与 WAL 提交，且不增加依赖面与 unsafe 风险；代价是最坏延迟等于一个轮询周期。默认 `DEFAULT_POLL` 取 120ms（Devin 基线节奏）。
- 语义：`watch_messages(load, poll)` 负责三件事——按消息 id 前缀判断「截断/换分支」并先发 `Reset`；只补发新增或 SHA-256（对 `Message::encode` 结果）变化的消息；读取失败发 `Error(String)` 后继续轮询。事件队列上限 32，`WatchReceiver` 丢弃或 `close()` 后线程退出。
- 接入：`Parser` 新增必选方法 `watch(&self, handle, poll)`；codex/claude/grok/antigravity 用各自 `IncrementalState` + 独立 `TranscriptCache`，pi/omp 走整份树解析，devin/opencode 复用新增的 `load_handle_messages` / `load_messages`。
- 验证：`make verify` 退出 0。新增 `tests/history_watch.rs` 3 项（Codex 追加只发新增、截断必发 Reset；Devin SQLite 追加子节点并推进 main_chain_id 后收到新消息；close 后句柄释放）与 `src/history/watch.rs` 内 3 项单元测试（首轮发全量、追加/截断、错误不终止、同 seq 改写重发）。测试总数 148。
- 未测/差异：SQLite Provider 未做基线那种「廉价 probe」（devin 的 MAX(row_id)、opencode 的 COUNT/MAX(time_updated)），当前每轮直接读主链，轮询成本略高；真实 nvim/Android 客户端联调属 P5。
- 下一项：P4（原生 Agent 与对话），先做假进程 + 驱动接口，再按 Provider 逐个接入。

## 2026-12-14 · P4.1 原生 Agent 进程生命周期与假驱动

- 任务与基线：起始 HEAD 为 4e90b4e。对照 `internal/runtime/runtime.go` 的 `Session` 接口（ID/Tool/Cwd/Config/SendPrompt/Interrupt/RespondRequest/Messages/SubscribeWindow/Close）与 `internal/agentstream` 的适配器契约，按 `docs/migration.md` P4 的要求先搭「可回放固定事件的假进程」。
- 实现：`src/runtime/mod.rs` + `driver.rs` + `standard.rs`。`LaunchSpec` 收齐 SID/工具/cwd/实例号/恢复会话/预置历史；`AgentSession::start(spec, driver, child, output, now_ms)` 起读线程按行消费输出（`read_bounded_line` 上限 16 MiB，超限报错并关闭），每行交给驱动翻译成 `DriverEvent`，再统一落 `SingleSession`（Message→append_message、Draft→update_draft_coalesced、Config→update_config+set_running、Request→open/resolve_request、Updated→set_conversation_id+活动态、Reset→flush_draft_now、Closed/Error→关闭并 kill）。`send_prompt`/`interrupt` 由驱动编码后写入；`close()` 先发关闭帧再 kill 再落终态，`Drop` 同样保证回收。`standard::StdChild` 用标准库起进程并把 stdout 交给读线程、stderr 逐行收集。
- 与基线的差异：没有常驻 Tokio 运行时，读线程是普通线程、写入用互斥锁串行；`Reset` 在会话层等价于「冲刷未提交草稿」（真正的历史重拉由客户端按 reset 帧处理）。
- 验证：`make verify` 退出 0。新增 `tests/runtime_session.rs` 7 项：脚本事件落地（含配置与终态）、握手/提示/中断/关闭帧的写入内容与 kill、请求打开与解决、驱动错误关闭并回收、超长行关闭会话、预置历史与恢复会话 id、部件保真。测试总数 155。
- 未测/差异：真实 Provider 驱动（codex app-server、claude stream-json、pi rpc、ACP）尚未接入；`CLOSE_TIMEOUT` 目前只用于 kill 后的 wait，没有单独的优雅退出等待。
- 下一项：P4.2 Codex 驱动（`internal/runtime/codex_rpc.go`）：JSON-RPC 初始化、线程/轮次、同步与异步提问、活跃轮次追答与审批重复响应。

## 2026-12-14 · P4.2 JSON-RPC 请求/响应关联

- 任务与基线：起始 HEAD 为 1bf4cd3。对照 `internal/runtime/codex_rpc.go` 的 `call`（按 id 关联响应、12s 初始化超时）与 `failPending`（进程退出时唤醒全部等待者）。真实驱动（codex app-server、ACP）都需要同步请求，而 P4.1 的 `Driver` 只有「行 → 事件」翻译，不够用。
- 实现：`AgentSession` 增加 `pending`（id → 结果通道）与 `next_id`；`Driver::response_id` 默认 `None`，实现者按需把响应行标识出来。读线程先问驱动「这行是响应吗」，是则把 JSON 交给等待者（无等待者直接丢弃，迟到/重复响应属正常），否则才走 `on_line` 事件路径。调用方用 `next_request_id()` 拿 id、`rpc_request(line, id, timeout)` 等待结果；超时会清理等待项，会话关闭后直接返回 `Closed`。
- 验证：`make verify` 退出 0。`tests/runtime_session.rs` 增加 2 项（响应行解析并返回 result；超时错误与关闭后拒绝），该文件合计 9 项，测试总数 157。
- 进程退出/会话关闭时的 `fail_pending` 已补齐（读线程 EOF 与 `close_with_reason` 都会唤醒等待者），新增用例覆盖「不写响应直接关管道」时请求立即失败而不是等超时。
- 未测：真实 codex app-server 二进制尚未接入。
- 下一项：Codex app-server 驱动（初始化、thread/start|resume、turn/start|interrupt、通知翻译、审批与异步提问）。

## 2026-12-14 · P4.3 Codex app-server 驱动（协议翻译层）

- 任务与基线：起始 HEAD 为 369ac01。对照 `internal/runtime/codex_rpc.go` 的握手（initialize → initialized → thread/start|resume）、`turn/start`、`turn/interrupt`、通知分发（`turn/started|completed`、`item/*`、`serverRequest/resolved`、`account/rateLimits/updated`）与 `handleServerRequest`。
- 实现：`src/runtime/codex.rs` 的 `CodexDriver` 只做协议翻译与状态记录（thread id、turn id、模型、流式缓冲、服务端请求表、工具调用表），进程与请求等待仍归 `AgentSession`。提供 `initialize_line`/`initialized_line`/`thread_start_line`/`thread_resume_line`/`turn_start_line`/`interrupt_line`/`respond_line` 与 `apply_thread_response`；`on_line` 处理流式增量（草稿带 thinking/text/status）、提交消息（先发 inactive 草稿）、工具调用与结果、轮次结束（`Config.is_running=false`）、服务端审批请求（转 `RuntimeRequest` 并记录原 JSON-RPC id）与解决通知、限流与模型更新。`response_id` 只把「无 method 且含 result/error」的行当响应，服务端请求仍按事件处理。
- 与基线的差异：未实现 models 列表加载、审批策略反向映射、异步提问（`requestUserInput` 的多问题表单）与 token 用量聚合；这些在文档里列为待补，不伪装支持。
- 验证：`make verify` 退出 0。新增 `tests/runtime_codex.rs` 7 项（握手请求行、thread 响应与缺 id、流式增量到提交、工具调用与结果、审批往返与解决、响应识别、turn 与 interrupt 行）。测试总数 165。
- 未测：未接真实 `codex app-server` 二进制（需真实 codex 安装与登录态，按边界不在本机跑）；`CodexSession` 的线程级封装（initialize→thread→turn 的编排）尚未落地，当前只到驱动层。
- 下一项：`CodexSession` 编排（用 `rpc_request` 串起握手与轮次）+ 审批回复路径，然后按同样套路推进 Claude（stream-json）与 ACP 系（opencode/antigravity/devin/grok）。

## 2026-12-14 · P4.4 CodexSession 编排层

- 任务与基线：起始 HEAD 为 bf0c609。对照 `internal/runtime/codex_rpc.go` 的 `startCodexRPC`（12s 初始化超时、`initialize` → `initialized` → `thread/resume` 或 `thread/start`、恢复失败必须关闭而不是新建）与 `SendPrompt`/`Interrupt`/`RespondRequest`。
- 实现：`CodexSession::start` 用 `AgentSession::rpc_request` 完成握手并把 thread id/模型写回驱动；`send_prompt` 发 `turn/start` 并校验错误响应；`interrupt` 依赖 `turn/started` 通知记录的 turn id，没有轮次时返回明确错误；`respond` 用驱动里记的服务端请求表生成响应行、写回后从表里移除（未知 id 报错）。为此 `Driver` 增加 `as_any_mut`、`AgentSession` 增加 `write_raw`。
- 验证：`make verify` 退出 0。`tests/runtime_codex.rs` 增加 3 项编排测试（握手 + 轮次 + 中断；resume 走 thread/resume；握手无法完成时返回错误且不留下会话），该文件累计 10 项，测试总数 168。
- 未测/差异：审批回复走 `respond`，但「重复响应同一请求」的幂等性尚未单独测；models 列表、异步提问与 token 用量仍未实现（记录在案）。
- 下一项：Claude stream-json 驱动（`internal/runtime/claude_rpc.go`），复用 P4.1–P4.4 的生命周期与请求关联。

## 2026-12-14 · P4.5 Claude stream-json 驱动

- 任务与基线：起始 HEAD 为 d657489。对照 `internal/runtime/claude_rpc.go` 的启动参数（`--print --verbose --input-format stream-json --output-format stream-json --include-partial-messages --permission-prompts host`，恢复加 `--resume`）、控制通道（`sendControl`/`control_response`/`control_request`）、`handleStreamEvent`、`assistant`/`user`/`result` 分支与 usage/cost 记录。
- 协议差异：Claude 的控制请求用字符串 `request_id`，而 Codex 用数字 id。为了不复制两套等待逻辑，`AgentSession` 的等待表改成字符串键并新增 `rpc_request_key`；`Driver::response_id(u64)` 改为 `response_key(String)`，Codex 实现把数字 id 转成字符串，Claude 实现解析 `control_response.response.request_id`。
- 实现：`ClaudeDriver` 只做翻译与状态记录。`content_block_delta` 的 text/thinking 增量合成草稿（同时携带 thinking 与 text，与基线一致）；`message_start`/`message_stop` 控制草稿起止；`assistant` 行提交消息并清空流式缓冲，`user` 行里的 `tool_result` 块转成独立 `ROLE_TOOL` 消息；`control_request`（`can_use_tool`/`elicitation` 等）转成 `RuntimeRequest` 并记入待回复表，`control_response_line` 用原 `request_id` 回 `behavior`；`result` 行记录 usage 与成本并结束轮次，`is_error` 发错误事件。
- 权限模式映射：`FullAccess → bypassPermissions`、`AutoAcceptEdits`/`Auto → acceptEdits`、`ApprovalRequired/Unspecified → 不切换`（与基线 `mapClaudePermissionMode` 同义）。
- 验证：`make verify` 退出 0。新增 `tests/runtime_claude.rs` 6 项（控制请求行形状、流式增量到提交、工具调用与结果、权限往返与未知请求拒绝、result 的用量与错误、`control_response` 识别）。测试总数 174。
- 未测/差异：`ClaudeSession` 编排（spawn 参数 + initialize 控制请求 + 恢复）尚未落地；`set_permission_mode` 的实际发送时机、compact 与模型切换未实现；真实 `claude` 二进制联调未做（按边界不在本机跑）。
- 下一项：ACP 系驱动（opencode/antigravity/devin/grok 共用 ACP，`internal/runtime/acp_rpc.go`），随后补 `ClaudeSession`/`AcpSession` 编排与额度、命令能力等共用模块。

## 2026-12-14 · 工具链与门禁陷阱（P4.5 期间发现）

- 现象：一次 `make verify 2>&1 | tail -3` 报告 `sidekick-core@0.0.0 requires rustc 1.100.1`，而同一时间 `make lint` 通过。原因是 `PATH` 里没有 `~/.cargo/bin` 时 cargo 落到系统包 `/usr/bin/rustc`（1.100.0），与 `rust-toolchain.toml` 的 1.100.1 不符。
- 陷阱：命令用管道接 `tail` 时，shell 的退出码取的是 `tail`，失败会被掩盖。本轮一次提交就是这样在「verify 失败」的情况下完成的（提交后用显式 `PATH` + `set -o pipefail` 复验为通过）。
- 处置：`docs/build.md` 增加「工具链必须显式命中 1.100.1」一节，写明 `export PATH="$HOME/.cargo/bin:$PATH"` 与 `set -o pipefail` 要求；此后每次验证都显式设置。复验结果：`make verify` 退出 0，测试 174 项通过，构建峰值 691089408 字节。

## 2026-12-14 · P4.6 ACP 驱动（opencode/antigravity/devin/grok）

- 任务与基线：起始 HEAD 为 a4b9966。对照 `internal/runtime/acp_rpc.go` 的启动参数（opencode `acp`、agy `acp`、devin `acp`、grok `agent stdio`）、握手（`initialize` → grok 的 `authenticate methodId=cached_token` → antigravity 的 `initialized` 通知 → `session/new` 或 `session/load`）、`session/update` 的 `agent_thought_chunk`/`agent_message_chunk`/`tool_call`/`tool_call_update`/`usage_update`，以及 `handleServerRequest` 的权限选项映射。
- 实现：`AcpSpec` 把四个工具的差异收敛成常量；`AcpDriver` 负责翻译与状态（会话 id、模型、草稿缓冲、工具调用表、待回复权限表、上下文用量）。权限选项映射与基线一致（`allow_always→acceptAlways`、`allow_session→acceptForSession`、`allow_once→accept`、`reject_once→decline`），重复决策只保留首个；回复时用原 JSON-RPC id 与对应 `optionId`，多选项下未知决策返回 `None`（唯一选项时才回退）。正文/思考块的 `content` 支持字符串、`{text}`、`[{text}|{content:{text}}]` 三种形态。
- 验证：`make verify` 退出 0。新增 `tests/runtime_acp.rs` 6 项（工具规格与 `agy` 别名、握手请求行、会话响应与 prompt/cancel 行、思考/正文/工具更新、权限选项映射与未知决策、用量与响应识别）。测试总数 180。
- 未测/差异：未实现 `session/load` 的回放捕获（`beginReplayCapture`/`recordReplayText`）、`available_commands_update` 的命令表、`_x.ai/*` Grok 专用通知与模型上下文窗口推断、`AcpSession` 编排层；真实二进制联调未做。
- 下一项：`AcpSession`/`ClaudeSession` 编排 + 各工具的模型与额度能力（`quota*.go`、`commands.go`、`agent_default.go`），再进入 P5 桥接层。

## 2026-12-14 · 目录结构与逻辑审查（ponytail）

- 范围：`src/`（含 `history/`、`runtime/`）、`tests/`、`fixtures/`、`docs/`、`tools/` 与 README。按「正确 → 安全 → 负载 → 测试 → 精简」读连接代码，不只看 diff。
- 结构结论：分层合理（身份 → 状态/配置 → 协议/会话 → 历史 → 运行时），`tests/` 与被测模块基本一一对应；不拆 crate 符合 AGENTS 的「先用模块划分」。发现并处理三处结构问题：README 缺目录说明（已补「目录结构」一节）、`fixtures/history/` 下三份重复且未被引用的样本目录（已删）、`runtime/acp.rs` 与 `runtime/mod.rs` 有未使用的公开辅助与常量（已删）。
- 逻辑必修（已修）：
  1. codex `item/started` 生成的 `ToolCallPart.call_id` 被留空，而结果消息用的是 item id → 工具结果永远配不上、状态停在 RUNNING。已回填并加回归断言。
  2. `Driver::encode_prompt` 返回 `String`，codex/ACP 只能用 id=0 拼 `turn/start`/`session/prompt`，直接调 `AgentSession::send_prompt` 会写出缺 id 的非法请求。改为返回 `Option`：需要请求 id 的驱动返回 `None`，`send_prompt` 明确报 Unsupported；新增用例锁定该行为。
  3. `AgentSession::start(..., now_ms)` 与 `LaunchSpec.now_ms` 双入口，易漂移。去掉参数，统一用 spec。
  4. `history::watch` 读失败每轮上报，会话被删后会持续刷错误事件。改为同一错误只发一次，新增用例。
- 记录未改（判断为非问题或已记录）：`config::expand_home` 与 `history::expand_home` 语义不同（前者空 home 报错、后者原样返回），分别对应基线的不同调用点，保留两份并在文档说明；`AcpSpec::for_tool` 目前只被测试使用，留给下一步的 `AcpSession` 编排；`fixtures/bridge/devin_capture.txt` 与 `fixtures/noise/` 为尚未迁移的 P5/P6 用例保留的基线样本。
- 验证：`make verify` 退出 0（1.100.1 + `pipefail`），测试 182 项通过。

## 2026-12-14 · P4.7 AcpSession / ClaudeSession 编排

- 任务与基线：起始 HEAD 为 10a4510。对照 `internal/runtime/acp_rpc.go` 的 `startACPRPC`（15s 初始化超时、grok 的 `authenticate cached_token`、antigravity 的 `initialized` 通知、`session/load` 恢复失败必须关闭）与 `claude_rpc.go` 的 `startClaudeRPC`（10s 初始化、initialize 失败不致命、按模式 `set_permission_mode`）。
- ACP：`AcpSession::start` 用 `rpc_request` 串握手，`apply_session_response` 取 `sessionId`/`model`，缺 id 时报错并关闭；`send_prompt` 等 `session/prompt` 响应后把草稿收尾为 inactive 并置 `is_running=false`；`interrupt` 发 `session/cancel` 通知（不需要响应）；`respond` 用原 JSON-RPC id 与映射到的 `optionId` 回权限，未知请求报错。
- Claude：`ClaudeSession::start` 先发 `initialize` 控制请求（失败只丢模型/能力信息，不阻断，与基线一致），`permission_mode` 有映射时再发切换；`send_prompt` 直接写 `user` 行（流式结果由事件推送）；`interrupt` 用字符串键等控制响应；`respond` 回 `control_response` 并从待回复表移除。
- 验证：`make verify` 退出 0。新增 `tests/runtime_acp.rs` 3 项（session/new + prompt 收尾、session/load 恢复、未知权限请求拒绝）与 `tests/runtime_claude.rs` 2 项（prompt/interrupt 写入与用量初值、未知控制请求拒绝）。测试总数 187。
- 未测/差异：ACP 的 `session/load` 回放捕获、`available_commands_update` 命令表、Grok `_x.ai/*` 通知与模型窗口推断、Claude 的 compact 与模型切换仍未实现；真实二进制联调未做（边界内不跑）。
- 下一项：模型/额度能力（`quota*.go`、`context_opencode.go`）与命令能力（`commands.go`），再做 `agent_default.go` 与旁路查询（`btw.go`）。

## 2026-12-14 · P4.8 命令目录

- 任务与基线：起始 HEAD 为 4340a04。对照 `internal/runtime/commands.go` 的 `replaceCommands`/`RuntimeCommands` 与 `commands_test.go::TestCommandsFromAgentAnnouncements`。
- 实现：`src/runtime/commands.rs`。`CommandSpec::parse_list` 同时接受 `argumentHint` 与 `input.hint`；`to_slash_commands` 复现基线校验（去前导 `/`、空名丢弃、含空白丢弃、`input.hint` 优先、来源 `PLUGIN`）；`CommandCatalog` 用互斥锁保存快照，`replace` 是整体替换（空声明清空目录），`snapshot` 返回副本。
- 验证：`make verify` 退出 0。新增 `tests/runtime_commands.rs` 3 项（三种 Provider 声明形状与清空、非法名字与 hint 优先级、整体替换与快照隔离）。测试总数 190。
- 未测/差异：尚未接到各驱动（Claude initialize 响应、Pi/ACP `available_commands_update`）与 `list_commands` RPC；Pi 的「每分钟最多刷新一次」节流未实现（需要挂到 Pi 驱动上）。
- 下一项：额度与模型能力（`quota*.go`、`context_opencode.go`、`local_thinking.go`），再做 `agent_default.go` 与 `btw.go`。

## 2026-12-14 · P4.9 额度快照缓存

- 任务与基线：起始 HEAD 为 90a3ebf。对照 `internal/runtime/quota_cache.go`（TTL/退避/单飞）与 `quota_cache_test.go` 的四个用例。
- 实现：`src/runtime/quota.rs`。`QuotaCache::new(clock)` 注入时钟（返回 Unix 毫秒），`get(ttl, retry_after, background, fetch)` 复现基线策略：缺失或过期才刷新；失败过的刷新同样受退避约束（上次尝试早于上次成功或已过退避）；`in_flight` 保证同一时刻只有一个刷新，后台模式起线程且立即返回旧快照；失败只更新退避、不清空旧值。`merge_newer` 只接受更新的 `updated_unix_ms`。
- 验证：`make verify` 退出 0。新增 `tests/runtime_quota.rs` 4 项（首次不阻塞 + 抖动期单飞、失败保留旧值并退避、TTL 过期刷新、最新观测优先）。测试总数 194。
- 未测/差异：尚未接到具体 Provider 的额度抓取（`quota_opencode.go`/`quota_claude*.go`/`quota_devin_http.go`）与 `publishCachedQuota`（把缓存快照推进会话配置）——后者需要 `SingleSession` 增加额度字段，下一轮做。
- 下一项：把额度接进会话（`publishCachedQuota` 等价物）与 `local_thinking.go` 的思考级别解析，再做 `agent_default.go`。

## 2026-12-14 · P4.10 额度入会话

- 任务与基线：起始 HEAD 为 4575f01。对照 `internal/runtime/quota_cache_test.go::TestSessionQuotaPushJoinsDashboardRefresh` 与 `sessionBase.setQuota`：缓存快照要推进会话配置，且旧值不能覆盖新值。
- 实现：`SingleSession::set_quota(quota)`——已关闭返回 false；`updated_unix_ms` 更小的旧快照返回 false；否则写入 `config.quota` 并广播 `Config` 事件（订阅者据此刷新面板）。
- 验证：`make verify` 退出 0。`tests/session.rs` 增加 1 项（首次写入、旧快照拒绝、广播 Config、关闭后拒绝），该文件 19 项，测试总数 195。
- 未测：尚未把 `QuotaCache` 与各 Provider 的抓取函数接起来（`quota_opencode.go` 等仍是待迁移）。
- 下一项：`local_thinking.go`（思考级别解析与覆盖优先级）与 `agent_default.go`（记住的模型/思考级别应用到新会话）。

## 2026-12-14 · P4.11 本地思考级别与默认模型

- 任务与基线：起始 HEAD 为 51b15b8。对照 `internal/runtime/local_thinking.go` 与 `local_thinking_test.go` 的六个用例，以及 `proc.go::thinkingLevelRank`、`runtime.go::CanonicalTool`。
- 实现：`src/runtime/local_thinking.rs`。`local_config_paths` 复现各工具的候选文件与优先级（Claude 的项目 `settings.local.json` > 项目 `settings.json` > home 同名文件）；`read_config` 按扩展名分流 JSON/TOML 并统一成 JSON 值；`lookup_thinking_level` 支持 `modelSettings.<model>.<key>` 嵌套键且不会借用其它模型的级别；`normalize_level` 只接受已知级别（`off/none/minimal/low/medium/high/xhigh/max`），拼错即视为未配置；`resolve_local_default_thinking_level` 的优先级是「每工具覆盖 > 全局覆盖 > 配置文件 > RPC 报告值」；另补 `clamp_thinking_level`（`agent_default` 会用到）。
- 验证：`make verify` 退出 0。新增 `tests/runtime_thinking.rs` 7 项（各工具配置读取与坏 JSON、Claude 模型维度与项目优先级、默认级别优先级、覆盖与别名、模型查找、路径作用域、级别排序与夹取）。测试总数 202。
- 未测/差异：`resolveLocalDefaultRuntimeMode`（`local_mode.go` 里的运行时模式解析）尚未迁移，属下一步 `agent_default` 的配套。
- 下一项：`agent_default.go`（把记住的模型/思考级别应用到新会话）与 `local_mode.go` 的模式解析。

## 2026-12-14 · P4.12 Agent 默认值与运行时模式

- 任务与基线：起始 HEAD 为 a0c6278。对照 `internal/runtime/agent_default.go`（与 `agent_default_test.go`）、`local_mode.go`（与 `local_mode_test.go` 的 `TestResolveLocalDefaultRuntimeMode`）。
- `agent_default`：`plan_agent_default` 纯计算（空模型/模型失效/无变化都返回 `None`），级别按「该模型的 thinking_levels，否则会话通用列表」夹取；`config_request` 生成带 `session_id` 与 `runtime_mode` 的请求；`apply_agent_default` 在没有计划时**不调用**写入闭包，避免无意义 RPC。
- `local_mode`：`parse_runtime_mode` 覆盖基线全部别名（含 `plan`→ApprovalRequired、`acceptedits`→AutoAcceptEdits、`bypasspermissions`/`dontask`/`never`→FullAccess）；`resolve_local_default_runtime_mode` 优先级「每工具覆盖 > 全局覆盖 > Agent 配置 > CLI 默认」，pi/omp 无配置时默认 FullAccess，codex 读 TOML `approval_policy`，claude 按项目 `settings.local.json` → 项目 `settings.json` → home 同名顺序读 `permissions.defaultMode`。
- 验证：`make verify` 退出 0。新增 `tests/runtime_agent_default.rs` 6 项与 `tests/runtime_local_mode.rs` 4 项，测试总数 212。
- 未测/差异：尚未把这些计划接到真实会话（需要一个带 `set_config` 的会话抽象）；`local_mode.go` 里 `readJSONModeField` 对非字符串值的容忍度与基线一致（忽略），未额外覆盖。
- 下一项：会话 `set_config`（模型/思考级别/运行时模式热更新）与 `btw.go`（旁路查询不污染主会话）。

## 2026-12-14 · P4.13 /btw 旁路查询

- 任务与基线：起始 HEAD 为 dce0b1f。对照 `internal/runtime/btw.go`（基线无 `btw_test.go`，行为以源码为准）。
- 实现：`src/runtime/btw.rs`。命令识别 `/btw` / `/btw <问题>`；`tail_utf8_safe`/`head_utf8_safe` 按字符边界截断；`build_btw_prompt_transcript` 只取 user/assistant 的文本与工具调用（工具输入截 300 字节），并跳过历史 `/btw` 提问与「旁白」回答；上下文 40 KiB、历史 10 轮/12 KiB、引用 4 KiB；`build_btw_prompt` 顺序与基线一致；`btw_command_spec` 覆盖 pi/claude/codex/antigravity/omp/grok/opencode/devin（含 codex 的 `-m` 与 stdin `-`、opencode 的 `--title sidekick btw` 过滤标记）；`execute_btw` 走 `BtwRunner` 抽象，`ProcessRunner` 为真实实现（90s 超时、kill 后返回 TimedOut）。
- 验证：`make verify` 退出 0。新增 `tests/runtime_btw.rs` 10 项：命令识别、UTF-8 截断、转录过滤与容量、历史容量与标签、提示词各段、8 个工具的参数字面量、空问题/不支持工具、成功/空白/失败/超时/启动失败、回复渲染。测试总数 222。
- 未测/差异：`handleOutOfBandBtw`（把结果写回消息、草稿与 running 状态）属于会话编排，待会话层接入；`ResolveToolBinary` 的路径解析暂以 `ProcessRunner::binaries` 覆盖表表达，等 `resolver` 迁移后统一。
- 下一项：会话 `set_config` 热更新接线，然后各 Provider 额度抓取的运行期部分（`quota_opencode.go` 等）。

## 2026-12-14 · P4.14 Provider 额度抓取

- 任务与基线：起始 HEAD 为 4add127。对照 `quota_opencode.go`、`quota_devin_http.go`、`quota_claude.go`、`quota_claude_oauth.go`、`quota_acp.go`。
- 基础设施：`src/runtime/http.rs` 定义 `HttpRequest`/`HttpResponse`/`HttpTransport`，默认实现 `CurlTransport` 调系统 `curl`（`--max-time`、`--write-out "\n%{http_code}"` 取状态码、响应体按上限截断）；`src/runtime/timefmt.rs` 实现 RFC3339（含小数秒与 `±HH:MM` 偏移）→ Unix 秒、Unix 秒解析与 `月-日` 格式化（Howard Hinnant 算法），不引入日期库。
- OpenCode：`OPENCODE_DATA` > `XDG_DATA_HOME/opencode` > `~/.local/share/opencode`，读 `opencode-go.key`，浏览器 UA 绕过 Cloudflare，`rolling/weekly/monthly` → `5h/7d/30d`，按 `used_percent` 降序（稳定排序），Plan 留空。
- Devin：`~/.local/share/devin/credentials.toml`，POST Connect `GetUserStatus`（api key 在 `metadata`），`flexInt64` 同时接受数字与字符串，`hideDailyQuota`/`hideWeeklyQuota` 隐藏窗口，`overageBalanceMicros` 生成「溢出余额 %.2f」，全空返回 `None`。
- Claude：两种用量形态（按窗口名索引的对象 / 条目数组），`utilization` 0..1 自动乘 100，`resets_at|resetsAt|reset_at|reset` 兼容 RFC3339 与数字，输出顺序固定 5h → 1d → 7d；`expiresAt` 过期或返回 401 时用 refresh token 换新令牌，`persist_tokens` 只改 OAuth 三字段、保留其它字段、0600 原子 rename。
- Grok：`resolve_binary`（覆盖表 > `~/.grok/bin/grok`）→ `agent stdio` 发 initialize（id=1）→ `_x.ai/billing`（id=2），跳过服务器通知；`parse_billing_json` 产出 `weekly` 窗口（随用随付占上限，未知上限报 0）、`周期自 MM-DD`、`预付`、`随用随付` 摘要。
- 验证：`make verify` 退出 0。新增 `tests/runtime_quota_fetch.rs` 11 项，全部用桩传输（不联网）：HTTP 助手与 curl 参数、时间解析/格式化、OpenCode key/排序/403、Devin 凭据与两种 planStatus、Devin POST 形状、Claude 两种形态与坏负载、Claude 令牌写回与权限、Claude 过期刷新链路、Grok billing 三态、Grok 缺二进制与失败路径。测试总数 233。
- 未测/差异：`CurlTransport` 的真实网络行为未跑（CI 无网络）；`quotaCache` 的 TTL/失败重试接线已在 `runtime/quota.rs`，尚未把这些 `fetch_*` 注册进去；`usage.go` 里的额度汇总（`clampPercent` 之外）仍未迁移。
- 下一项：把四个 `fetch_*` 注册进额度缓存与 Provider 选择，然后 `usage.go`/`proc.go` 剩余部分。

## 2026-12-14 · P4.15 额度抓取接线

- 任务与基线：起始 HEAD 为 943316f。基线每个 Provider 一个包级 `quotaCache`（`opencodeQuotaCache` 等），TTL 均 60s，Grok 另有 `grokQuotaFailureRetryAfter = 30s`。
- 实现：`QuotaCache` 增加 `Clone`（共享 `Arc<Mutex<State>>`）；`src/runtime/quota_providers.rs` 提供 `cache_policy(tool) -> Option<(ttl_ms, retry_ms)>`、`ProviderQuotas`（按归一化工具名分通道，未支持的工具返回持久空缓存且从不调用 fetcher）、`get/peek/in_flight`、`fetch_for_tool`（opencode/devin/claude/grok 分派，其余 `None`）、`refresh`（同步抓取并写缓存）、`supports`、`default_home`、`data_dirs`。
- 验证：`make verify` 退出 0。新增 `tests/runtime_quota_providers.rs` 5 项：策略表、通道隔离与 TTL 行为、失败保留旧值并退避 30s、不支持的工具不触发 fetcher、`fetch_for_tool` 无凭据时零请求 + Claude 有凭据时解析（同时验证 `plan` 回落 `subscriptionType`）。测试总数 238。
- 未测/差异：真实网络与真实 `grok` 二进制仍未跑；`QuotaSources.acp` 的二进制覆盖表目前写死为空表（真实路径解析等 `resolver` 迁移）。
- 下一项：`usage.go` 剩余额度汇总与 `proc.go`（驱动/进程管理）迁移。

## 2026-12-14 · P4.16 用量与额度汇总

- 任务与基线：起始 HEAD 为 6435a27。对照 `internal/runtime/usage.go`（1131 行）的纯逻辑部分：`computeContextPercent`、`formatQuotaWindowLabel`、`inferClaudeContextWindow`、`inferAntigravityContextWindow`、`splitAntigravityModelAndThinking`、`parseCodexRolloutRateLimits`、`readLatestCodexRolloutQuota`、`parseAntigravityUsageJSON`、`ompProviderLabel`、`parseOmpUsageJSON`、三个转录快照、`agyQuotaCacheEntry`/`ompQuotaCache` 形态。
- 实现：`src/runtime/usage.rs`。`compute_context_percent` 上限未知返回 -1；`format_quota_window_label` 处理 0/天/时/分；Codex rollout 取最后一条含 `rate_limits` 的行，毫秒时间戳（`2026-12-14T08:30:00.250Z` → ms），`credits.unlimited` 优先于余额，只扫最近 3 个 session 的 `.jsonl` 且遍历预算 200 项；Antigravity 分组名归一化 `Gemini`/`Claude/GPT`，`remaining_fraction` 夹到 [0,1]，组内 5h→7d→其它稳定排序，活动模型含 claude/gpt 时第三方组优先；OMP 用 `usedFraction`/`remainingFraction`/`used÷limit` 三级回退，组内按 `durationMs` 升序，无活动模型时仅当只有一份报告才取套餐名（否则清空，避免把别的订阅当成当前套餐）；三个转录快照都只读尾部 256 KiB 且从后往前找；`antigravity_transcript_path` 拒绝 `/`、`\`、`..`；新增 `RawQuotaCache` 复现 `agyQuotaCacheEntry` 的「缓存原始字节 + TTL 60s + Antigravity 15s 退避 + inFlight」语义。
- 验证：`make verify` 退出 0。新增 `tests/runtime_usage.rs` 12 项：百分比与窗口标签、上下文窗口推断、模型后缀拆分、Codex rollout（毫秒、Unlimited、空/无关行）、最近 rollout 回退、Antigravity 分组两方向与坏负载、OMP 报告（三级回退、套餐守卫、时间戳）、Provider 显示名、Antigravity 转录（路径穿越拒绝）、Codex/Claude 转录与工具分派、`RawQuotaCache`（TTL/失败退避/后台刷新）、尾部读取。测试总数 250。
- 未测/差异：`usage.go` 里依赖 `Manager`/`sessionBase` 的部分（`setContextUsage`/`setQuota` 的 `config_updated` 广播、`RecordQuota`、`WarmCodexQuota`、`ToolQuotas`/`ToolQuotaForModel` 的 Provider 混合、`RefreshUsage` 接口）需要 Manager 与 CommandFactory，属 P5 会话/管理器接线；`runAntigravityUsageCmd`/`runOmpUsageCmd` 的进程执行待 CommandFactory 迁移后接入。
- 下一项：`proc.go`（进程/CommandFactory/二进制解析）迁移，之后 P5。

## 2026-12-14 · P4.17 上下文压缩与模式映射

- 任务与基线：起始 HEAD 为 f100f53。对照 `proc.go` 的 `formatCompactTokenCount`、`truncateRunes`、`ErrCompactBusy`、`beginCompact`/`isCompactActive`/`setCompactBeforeTokens`/`finishCompact`、`shouldAutoApproveForMode`、`clampThinkingLevel`、`runtimeModeToString`/`mapClaudePermissionMode`/`mapCodexApprovalPolicy`。
- 实现：`src/runtime/compact.rs`（纯函数 + `CompactError`），`SingleSession` 新增压缩状态字段与 `next_id`/`begin_compact`/`set_compact_before_tokens`/`is_compact_active`/`finish_compact`。自动批准清单逐项对齐基线（只读 10 项、写类 8 项）；`clamp_thinking_level` 由「不超过目标的最高项」改为基线的「命中 → 向上最近 → 向下最近 → 列表首项」。
- 验证：`make verify` 退出 0。新增 `tests/runtime_compact.rs` 11 项：token 单位、字符截断、完成文案、自动批准三维矩阵、模式字符串、级别夹取、压缩全生命周期（含 Busy/Closed/失败路径/改写信道）、`next_id` 单调。测试总数 261。
- 未测/差异：`stdioProc`（长驻子进程的 spawn/写行/读行/close）与 `sessionBase` 里依赖 `Manager` 的部分仍未迁移；`proc.go` 的 `subscriber`（队列软上限 4096）已由 `session.rs` 的 `Subscription` 表达。
- 下一项：`proc.go` 的 stdio 进程封装（`stdio_proc`）接线到驱动层，然后 P5。

## 2026-12-14 · P4.18 stdio 进程组终止

- 任务与基线：起始 HEAD 为 6043d17。对照 `proc.go::stdioProc`（`startStdioProc` 的 `Setpgid`、`close` 的「SIGTERM 整组 → 1s → SIGKILL → 500ms」）。
- 结论：`stdio_proc` 的 spawn/写行/读行/close 语义已由 `src/runtime/standard.rs::StdChild` 覆盖，唯一缺口是**进程组终止**（基线连带孙进程，我们只杀直接子进程）。本轮只补这一处，不新建重复抽象。
- 实现：spawn 加 `Command::process_group(0)`（`std::os::unix::process::CommandExt`），`kill` 改为 `try_wait` 回收 → `rustix::process::kill_process_group(SIGTERM)` → `wait_bounded(1s)` → `kill_process_group(SIGKILL)` → `wait_bounded(500ms)` → 退回 `Child::kill`。
- 验证：`make verify` 退出 0。新增 `tests/runtime_stdio.rs` 5 项（真实子进程，非网络）：`cat` 双向往返（含中文）、进程组终止连带孙进程（`/proc/<pid>` 消失）、退出后重复 kill 幂等、关闭后写入失败、stderr 逐行收集。测试总数 266。
- 未测/差异：`Setpgid` 与 Windows 无对应实现（本项目仅 Linux，与基线一致）；`pi_extension.ts` 属于 Pi 扩展脚本，非 Rust 运行时逻辑，尚未处理。
- 下一项：P5 摸底 `bridge/`（575 KB，最大模块），先出文件清单与协议面，再按「协议 → 状态 → 媒体」顺序迁移。

## 2026-12-14 · P5.1 交互式弹窗识别

- 任务与基线：起始 HEAD 为 eebf83d。对照 `internal/bridge/dialog_parser.go`（18 KB）与 `dialog_parser_test.go`（13.7 KB，8 个场景）。
- 实现：`src/bridge/dialog.rs` + `src/bridge/mod.rs`（P5 入口）。逐条复现基线逻辑：`stripDialogANSI`（CSI/OSC/单字符转义、`\r\n` → `\n`、取最后一个 `\r` 之后、去掉行尾空白与尾部空行）；`isDialogRuleLine`（≥6 个框线字符且无其它内容）；底部 40 行窗口；`hasPiDialogSignature`；`hasPiIdleComposerPrompt`（`❯` 上下 3 行内都是横线 ⇒ 空闲输入框）；`splitLeftColumnPreserveIndent`（`│` 左边栏）；Pi footer 状态行；`parsePiBorderedDialog`（hint 行 → 块边界 → 元信息 → 搜索行 → 选项 → 空结果仍开着）；`parseGenericInteractiveDialog`（必须有底部提示行、显式标题、`<2` 选项不开）；`parseOptionRow`（光标/`✓`/序号/缩进白名单、`(current)` 提升）；`splitOptionLabelAndDescription`（model 走 `[`、否则 ≥2 空格分列）。
- 依赖：新增 `regex = 1.13.2`（`default-features = false`，`std` + `perf`）。编译在 `LazyLock<Option<Regex>>` 里完成，失败时按「无匹配器」处理，避免 `expect_used` 违规。
- 验证：`make verify` 退出 0。新增 `tests/bridge_dialog.rs` 8 项，逐字节复用基线测试快照（Pi 模型/思考选择器、claude/codex/agy/devin 菜单、80x24 裁剪视口与空搜索、`/settings`、三类误判防护、「右侧预览不得误判为思考强度」、带 `│` 边框 + 空行页脚、ANSI 注入、空输入）。测试总数 274。
- 未测/差异：`Bridge` 其余 26 个文件未开始；`dialog_parser_test.go` 里还有若干细粒度用例（如超长 title 截断）未逐条搬，可按需补。
- 下一项：`prose_tail.go`（终端散文尾部提取）与 `streaming_draft.go`。

## 2026-12-14 · P5.2 终端散文尾部

- 任务与基线：起始 HEAD 为 cba4d5e。对照 `internal/bridge/prose_tail.go`（`proseTail`、`extractDevinProseTail`、`isRuleLine`、`isSpinnerGlyph`、`extractAntigravityLiveStatus`）。
- 实现：`src/bridge/prose_tail.rs`。Devin：页脚边界（最后一个 `❭` 占位符）→ 向上吞规则/空行 → 状态行（5 行内首个非空且命中四个关键词之一）→ 滚动区最后一个 `❭` 作轮次锚点（无锚点只返回状态）→ 尾部规则/`esc twice`/空行裁掉 → 收集时 `◆`/`●` 结束段落、规则与 spinner 行跳过、空行折叠 → 去尾空行 → 全文 trim → `< 4` 字符丢弃。Antigravity：6 行内找 `esc to cancel/interrupt` 且非 `enter to select/confirm` 的页脚 → 跳过 10 行内的 `>`/`❯` 输入框（含其上方规则与空行）→ 向上最多 8 个非空行，盲文前缀清洗或 `● `/`○ ` 后命中 12 个活动词之一 → `truncate_runes(_, 72)`，兜底 `工作中…`。`collapse_space`/`is_rule_line`/`is_spinner_glyph` 逐条对齐（`─` 至少 10 个、盲文 `U+2800..U+28FF`）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_prose_tail.rs` 5 项：辅助函数边界、Devin 完整链路（散文两段 + 状态行）、无输入框/无锚点两种安静路径、短噪声丢弃、Antigravity 四条路径（spinner/`●`/空闲/兜底/选择器页脚）。测试总数 279。
- 未测/差异：真实 Devin/agy 终端捕获未跑；`streaming_draft.go` 的 `collapseSpace` 服务侧逻辑仍待迁移（本轮只搬了函数本身）。
- 下一项：`streaming_draft.go`（草稿快照、committedTail 与工具调用判定）。

## 2026-12-14 · P5.3 结构化草稿状态机

- 任务与基线：起始 HEAD 为 7e5b1f4。对照 `internal/bridge/streaming_draft.go`（`liveStreamState`、`draftSnapshot`、digest、`isInteractiveSlashCommand`、`hasNonQuestionToolCall`、`hasInteractiveQuestionToolCall`、`extractMessagePlainText`）。
- 实现：`src/bridge/streaming_draft.rs`。`LiveStreamState::{new,set_want_draft,want_draft,active_model,begin_prompt,on_agent_draft,on_committed_message}` 与基线逐条对应；`DraftSnapshot` 用 `PartialEq` 做去重；斜杠命令表 26 项照抄；摘要用 `sha2` 对 protobuf wire 编码求 SHA-256（我们的编码器按字段号顺序写出且省略默认值，等价于确定性 marshal）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_streaming_draft.rs` 9 项：命令分类、纯文本与工具判定、摘要稳定性、`begin_prompt` 去重、斜杠命令/未订阅两处跳过、草稿去重与模型回显、等价已提交抑制、轮次收尾（工具调用中间态不关、末条正文与交互提问都关、重复提交不再广播）、user 消息清空尾部。测试总数 288。
- 未测/差异：`sendDraftEvent` 的 Revision/TurnId 盖章逻辑属于 `remote.go`（RemoteHandler），仍未迁移；`draft_stamp_test.go` 因此暂不可移植。
- 下一项：`qr.go`、`leases.go`、`agent_defaults.go`（bridge 侧较小且独立），再进 `workspace_*`。

## 2026-12-14 · P5.4 手机默认偏好存储

- 任务与基线：起始 HEAD 为 a3f6f50。对照 `internal/bridge/agent_defaults.go`（`agentDefaultStore`）。
- 实现：`src/bridge/agent_defaults.rs`。`new` 缺失文件返回空存储、空文件跳过、坏 JSON 报错；读取兼容 Go `encoding/json` 的字段名（`Tool`/`Model`/`ThinkingLevel`）与小写；`set`/`clear` 在落盘失败时回滚内存（覆盖恢复旧值、新建删除、删除恢复）；落盘顺序 create_dir_all(0700) → 临时文件 0600 → `sync_all` → rename。`agent_defaults_rpc.go` 的 RPC 层（`validateAgentDefaultTool`/审计）依赖 `Service`，待 `service.rs` 迁移时一并接入。
- 验证：`make verify` 退出 0。新增 `tests/bridge_agent_defaults.rs` 5 项：空存储与路径、两种字段名读取、坏 JSON、set/clear 往返 + 无残留临时文件 + 0600 权限、只读目录下三类操作的失败回滚。测试总数 293。
- 未测/差异：`qr.go` 依赖 `github.com/boombuler/barcode`（离线缓存无对应 crate），暂未迁移；`leases.go` 依赖 `Service`/backends，待 `service.rs`。
- 下一项：`chat_trace.go`（诊断日志）与 `dispatch.go`（帧分派），然后 `service.rs` 骨架。

## 2026-12-14 · P5.5 串线诊断日志

- 任务与基线：起始 HEAD 为 d8b5d1c。对照 `internal/bridge/chat_trace.go`。
- 实现：`src/bridge/chat_trace.rs`。`ChatTrace` 注入 `logging::Logger`（不搞全局状态，便于断言输出）；`chat_trace_verbose` 解析 4 种真值写法；`debug` 在 verbose 时提升到 Info；`short_id` 按字节截断但只在字符边界切（基线 `id[:12]` 会切出非法 UTF-8）；`seq_of` 与 `RpcTraceWindow` 逐条对齐。`logging::LogValue` 新增 `U32` 变体（JSON/文本两条分支都补）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_chat_trace.rs` 5 项：标识截断（含中文）、seq 极值、env 解析、统计窗口落盘字段与空窗口静默、verbose 对 Debug 级别的影响。测试总数 298。
- 未测/差异：`dispatch.go`/`service.go`/`remote.go` 的调用点待迁移；`qr.go` 仍因缺离线 crate 未做。
- 下一项：`dispatch.go`（帧分派）——先看它对 Service 的耦合面。

## 2026-12-14 · P5.6 帧串行化分派

- 任务与基线：起始 HEAD 为 5cf4d7f。对照 `internal/bridge/dispatch.go` 与 `dispatch_test.go`（顺序保持、慢键不阻塞）。
- 实现：`src/bridge/dispatch.rs`。用 `Arc<Mutex<HashMap<String, Vec<DispatchJob>>>>` + 活跃键列表表达 Go 的 `keyQueue` 单排空者语义；排空线程在队列空时移除键并退出（删除只在空队列发生，故并发 `dispatch` 不会丢任务）；`frame_order_key` 与基线逐条对应，含 `\x00` 分隔与 `trim`。
- 验证：`make verify` 退出 0。新增 `tests/bridge_dispatch.rs` 4 项：4 键×50 任务顺序保持、慢键阻塞时其它键与空键照常完成且第二个同键任务不抢跑、7 类会话帧键、agent-default/start/upload 键形状 + 紧急帧空键。测试总数 302。
- 未测/差异：`dispatch.go` 与 Noise 读循环的接线要等 `service.go`/`noise` 迁移。
- 下一项：`service.go` 骨架（配置校验、审计、帧路由入口），这是 bridge 剩余大部分模块的依赖点。

## 2026-12-14 · P5.7 工作区媒体库存与分块

- 任务与基线：起始 HEAD 为 c5a748e。对照 `internal/bridge/media.go`（`MediaStore`、`GetChunk`、`registerBytes`、`putItemLocked`、`resolveWorkspaceMediaOpt`、`isInsideAllowlistedWorkspace`、`extractImageCandidates`、`detectImageMime`、`mimeTypeForMediaExt`、`fitBounds`、`kindFromMedia`）。
- 实现：`src/bridge/media.rs`。`get_chunk` 支持内存与文件两种来源（文件用 `seek`+循环 `read`，读不满时按实际值收尾）；LRU 同时受条数与字节数约束；`put_item` 重复写入时保持 order 唯一；`hash_file_sha256_cached` 在 stat 变化或缓存超过 1024 条时重算/清空。路径解析顺序与基线一致；`is_subpath` 用词法规整（`normalize`）判断，白名单判断前先 `canonicalize`。正则因 `regex` 关闭 unicode 特性，改用 `[^) \t\n]` 与 `[^A-Za-z0-9_]`（等价 Go 的 `\s`/`\b` 语义，避免 `\d`/`\s` 需要 unicode-perl）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_media.rs` 11 项：扩展名白名单、子路径包含、MIME/类型推断（含三种魔数）、缩略图边界、候选提取（显式 vs 裸路径、`.apk` 不成卡、普通链接不重复）、条目 id、登记去重与分块（默认/小块/尾块/越界/缺失）、磁盘文件分块、LRU 裁剪、工作区白名单解析（内部/外部/`.apk` 两态/`data:`/URL）、上限读取与哈希缓存。测试总数 313。
- 未测/差异：**缩略图生成与尺寸探测未做**——基线的 `makeThumbnail`/`image.DecodeConfig` 需要图像解码，离线缓存有 `image 0.25.10`，下一步加入并按 `MaxThumbnailBytes`/`ThumbnailMaxDim`/36M 像素上限复现；`EnrichMessages` 与 `mediaEntry` 元数据下发依赖 `media.go` 后半段与消息层，待接入。`media_upload.go`（分块上传状态机）尚未迁移。
- 下一项：`image` 依赖 + `make_thumbnail`/`register_bytes` 尺寸，然后 `media_upload.rs`。

## 2026-12-14 · P5.8 媒体缩略图

- 任务与基线：起始 HEAD 为 77554d7。对照 `media.go::makeThumbnail`/`fitBounds`/`scaleNearest` 与常量 `MaxThumbnailBytes=24 KiB`、`ThumbnailMaxDim=320`、`maxThumbnailDecodePixels=36_000_000`。
- 依赖：新增 `image = 0.25.10`（`default-features=false`，`png`+`jpeg`+`webp`，离线缓存可用）。
- 实现：`probe_image_dimensions`（`ImageReader::into_dimensions`，0 视为失败）；`make_thumbnail`（像素炸弹上限 → 解码 → 小图原样 → `fit_bounds` + `resize_exact(Nearest)` → 仅当原 MIME 为 `image/png` 时先试 PNG → 否则 JPEG q78 → 均超 24 KiB 返回 `None`）；解码失败时 ≤24 KiB 原样返回（基线行为）。`register_bytes` 填充 `width/height/thumb`。
- 验证：`make verify` 退出 0。`tests/bridge_media.rs` 增至 13 项：新增尺寸探测与缩放（640x320 渐变 → 320x160、PNG/JPEG 编码路径、小图原样、不可解码且超限放弃）、登记后尺寸与缩略图（含基线「小负载原样当缩略图」的细节）。测试总数 315。
- 未测/差异：`scaleNearest` 的逐像素最近邻与 `image` 的 `FilterType::Nearest` 在边界采样上可能有 ±1 像素差异（不可见，已记录）；`EnrichMessages`（消息里内联缩略图替换）与 `media_upload` 状态机未做。
- 下一项：`media_upload.rs` 分块上传状态机（文件暂存、偏移/大小校验、SHA-256 校验、原子提交、附件目录防逃逸）。

## 2026-12-14 · P5.9 分块附件上传

- 任务与基线：起始 HEAD 为 70f3c6d。对照 `internal/bridge/media_upload.go` 全部函数与常量。
- 实现：`src/bridge/media_upload.rs`（`UploadStaging`、`UploadSession`、`receive_upload_chunk`、`sanitize_upload_filename`、`default_ext_for_media`、`ensure_attachments_dir`）与 `MediaStore` 的 `upload_staging`/`home`/`upload_workspace` 接入。
- 设计差异（内部）：基线用一把 store 互斥锁串行化所有上传；这里用「每会话一把锁 + 暂存区表锁」，语义等价但更细粒度。踩坑记录：最初在持有会话锁时调用 `abort`（它也要取该锁）导致自死锁，已改为「先释放会话锁再 abort」的两阶段写法。
- 验证：`make verify` 退出 0。新增 `tests/bridge_media_upload.rs` 8 项：文件名清洗、分块提交（0600 权限、`.gitignore`、库存可读、相对路径）、帧字段/偏移/溢出/缺失工作区拒绝、哈希不匹配与不完整 eof 与 total_size 变化、中途偏移跳变、`upload_workspace` 匹配与 10 分钟回收（暂存文件清理）、`侧软链接逃逸拒绝（外部目录不落文件）、并发上限。测试总数 323。
- 未测/差异：与 Noise 读循环/帧路由的接线待 `service.rs`；基线「先 MkdirAll 再校验」的顺序被保留（外部可能留下空目录，但不落文件），已在测试中注明。
- 下一项：`workspace_browse.rs`/`workspace_manage.rs`（工作区浏览与管理），之后 `pty_stream.rs`。

## 2026-12-14 · P5.10 工作区浏览

- 任务与基线：起始 HEAD 为 095034a。对照 `internal/bridge/workspace_browse.go` 全部函数与常量。
- 实现：`src/bridge/workspace_browse.rs`（不依赖 `Service`，工作区列表与 home 由调用方传入）。排序、截断标记、分页 `next_offset`/`eof`/`truncated` 语义逐条对齐；`sniffBinary` 用 `read_at` 读 8 KiB 判 NUL。
- 验证：`make verify` 退出 0。新增 `tests/bridge_workspace_browse.rs` 7 项：路径解析四类拒绝、绝对路径白名单映射、列目录排序（目录优先/大小写不敏感/逃逸软链接跳过/非目录与缺失错误）、1000 条截断、文本与二进制分块（默认块、越界、非文件、缺失、空 rel）、2 MiB 内联上限与下载哨兵（含 1 MiB 夹取与跨上限续读）、绝对链接跨工作区解析。测试总数 330。
- 未测/差异：`resolveSessionOrWorkspace` 的会话根查找依赖 `Service`，暂由调用方传入 root；`workspace_manage.go`（工作区增删/校验）尚未迁移。
- 下一项：`workspace_manage.rs`，随后 `pty_stream.rs`。

## 2026-12-14 · P5.11 工作区管理

- 任务与基线：起始 HEAD 为 0b7bdef。对照 `internal/bridge/workspace_manage.go` 全部函数。
- 实现：`src/bridge/workspace_manage.rs`（不依赖 `Service`；工作区列表与 home 由调用方给出）。`plan_add_workspace` 返回 `AddWorkspacePlan {path, created_dir, already_registered}`，把基线里「建目录 + 校验 + 登记」拆成纯规划，登记/落盘/审计留给服务层。
- 验证：`make verify` 退出 0。新增 `tests/bridge_workspace_manage.rs` 8 项：`~` 展开、根集合去重与 NOT_FOUND、允许目录解析五类拒绝、子目录软链接内外两态、浏览列表（隐藏开关、`is_workspace`/`is_git_repo`、父路径、缺失）、目录名校验、新建与重复/缺参/非法名、工作区集合与根包含。测试总数 338。
- 未测/差异：`registerWorkspace` 的落盘（`config.SaveBridgeWorkspaces`）与 `Service.auditAction` 审计待服务层接线；`BrowseHostDirs` 的 `workspace_paths` 直接回传入参。
- 下一项：`pty_stream.rs`（终端流与按键处理）。

## 2026-12-14 · P5.12 原生终端 PTY 流

- 任务与基线：起始 HEAD 为 deeea4a。对照 `internal/bridge/pty_stream.go` 的纯逻辑与 `ptyAttachment` 生命周期（`Write`/`Resize`/`Close`）。
- 实现：`src/bridge/pty_stream.rs`。纯函数逐条对齐；`PtyAttachment::open` 用 `rustix::pty::{openpt,grantpt,unlockpt,ptsname}` 打开一对 PTY，标注 `NOCTTY`，再把 slave 的三个标准流交给 `setsid -c --wait <cmd>`（获得控制终端 + 独立进程组，且不触发 `unsafe_code` 禁令）；`resize` 只在尺寸变化时 `TIOCSWINSZ`，第一次 resize 或尺寸变化时返回 `true`（调用方据此刷新 tmux 客户端）；`close` 先 SIGHUP 进程组、关 master、最多等 800ms、超时 kill。
- 依赖：`rustix` 打开 `pty` 与 `termios` 特性（均为纯 Rust 绑定，无新增 crate）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_pty_stream.rs` 10 项：尺寸夹取、环境整理两态、shell 回退、短标签、计数归零、resize 决策三态、写入合并（阈值/到期/强制/超限）、真实 PTY（`stty size` 报告 40x120、写出、关闭幂等且 3s 内完成、关闭后写入报错）、超限拒绝、关闭后读取为 None。测试总数 348。
- 未测/差异：`streamPty` 的 tmux 客户端挂载、鼠标使能、序号盖章与帧推送依赖 `RemoteHandler`/`mux`；`SwitchToTerminal`/`startShellSession` 的会话编排待 `service.rs`；PTY 与 `setsid` 的路径探测在缺少 `setsid` 的环境中由测试跳过。
- 下一项：`creds.go`（凭据与二维码/配对）与 `handover.go`，随后集中攻 `service.rs`/`remote.go`。

## 2026-12-14 · P5.13 凭据与设备注册

- 任务与基线：起始 HEAD 为 5f84ff6。对照 `internal/bridge/creds.go` 全部结构与方法。
- 依赖决策：`creds.go` 的 `curve25519.X25519` 无法用现有依赖表达，且手写曲线算术不可接受；本机网络可用（探测 crates.io 返回 200），因此新增 `x25519-dalek 3.0.0-rc.1`（`static_secrets`）、`base64`、`serde`（derive）、`getrandom`。P6 的 Noise 也将复用同一套原语。
- 实现：`src/bridge/creds.rs`。`identity.key` 生成时按 RFC 7748 夹取；`fingerprint` 取 `sha256(pubkey)` 前 6 字节十六进制（12 字符）；`do_json` 用注入传输层；`poll_and_register_device` 用注入 `Sleeper` 处理 202 轮询；`refresh` 对 401/403 返回 `AuthError::Fatal`；`create_enrollment` 遇 401 先刷新再重试一次；`logout` 尽力吊销并删除本地文件。
- 验证：`make verify` 退出 0。新增 `tests/bridge_creds.rs` 7 项：身份密钥持久化/权限/base64 长度/坏文件、设备与凭据往返 + 0600、URL 双向转换、设备登录轮询（202→200）与注册请求形状、刷新三态（401 致命 / 200 写回 / 500 可重试）、enrollment + poll、logout 删除本地状态并发出 DELETE。测试总数 355。
- 未测/差异：真实 relay 交互未跑（属 P6 联调）；`http.Client` 的连接复用由 `CurlTransport` 进程级承担，未做连接池。
- 下一项：`handover.go` 与 `btw_compact.go`，随后 `service.rs`/`remote.go` 主干。

## 2026-12-14 · P5.14 会话交接

- 任务与基线：起始 HEAD 为 443f8dc。对照 `handover.go` 的纯逻辑：`truncateUTF8`/`tailUTF8`、`refIDSafeRe`、`writeAgentReference`、`resolveHandoverSource`（需 Service，未搬）、`collectHandoverContext`、去重键。
- 实现：`src/bridge/handover.rs`。上下文两路：结构化消息（最近 6 轮、单轮 600 字节、总 2400 字节）与终端捕获（剥 ANSI、`\r\n` 归一、去空行、末 20 行、超限取尾）。引用文件用 `sid::parse_sid` 取实例号，非法则 sha256 兜底。
- 修正：初版多加了一条「纯规则线不构成上下文」的规则，核对基线后发现并不存在，已删除（保持镜像优先）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_handover.rs` 6 项：截断与备注上限、引用 id 两态、引用文件内容/落盘/权限（含无状态目录）、消息上下文（6 轮上限、单轮上限、空输入）、捕获上下文（剥 ANSI、末 20 行、超长取尾）、去重键语义。测试总数 361。
- 未测/差异：`handoverSession` 的目标会话创建、提示词拼接与审计依赖 `Service`/`RemoteHandler`，待主干迁移；`resolveHandoverSource` 的 `ListSessions`+`state.List` 回退逻辑同。
- 下一项：`btw_compact.go`（旁白压缩）、`operations.go`（幂等操作）、`proc_conv.go`。

## 2026-12-14 · P5.15 操作去重与 fd 反查

- 任务与基线：起始 HEAD 为 b685ef8。对照 `internal/bridge/operations.go`（`opRegistry`）与 `proc_conv.go` 全部函数。
- 实现：`src/bridge/operations.rs` 用 `Mutex<HashMap<String, Arc<EntryState>>>` + `Condvar` 表达 Go 的 `done` channel 语义，时钟由调用方注入（`now_ms`/`ttl_ms`/`timeout_ms`）；结果类型用 `Arc<dyn Any>` 承载、由调用方 `do_once::<T>` 断言（`T: Clone` 以便重建 Arc）。`src/bridge/proc_conv.rs` 用 `/proc/<pid>/task/<tid>/children` 做广度优先遍历，`/proc/<pid>/fd` 读链接后按工具解析。
- 踩坑：`Arc<T>` → `Arc<dyn Any + Send + Sync>` 的 unsize 强转必须先绑定为 `Arc<T>` 局部变量再赋给 trait 对象，否则 `Arc::clone` 会按目标类型推断而编译失败。
- 验证：`make verify` 退出 0。新增 `tests/bridge_operations.rs` 7 项：TTL 内只执行一次/过期重执行、失败不缓存且重试执行、`ttl=0` 只做在途共享、并发在途共享（线程 + 通道协调）、`invalidate_session` 失效、七种 fd 路径解析（含 `(deleted)` 与未知工具）、安全 token 与 pid 助手（含不存在 pid）。测试总数 368。
- 未测/差异：`operations.go` 与 `handover`/`switch-terminal`/`start` 的调用点待 `service.rs`；`resolveConvIDFromPID` 的真实 Provider 进程未联调。
- 下一项：`btw_compact.go`、`push_watcher.go`、`workspace_context.go`/`workspace_index.go`，然后 `service.rs` 主干。

## 2026-12-14 · P5.16 旁白校验与离线唤醒

- 任务与基线：起始 HEAD 为 71da42d。对照 `btw_compact.go`（参数校验/命令拼装/错误映射）与 `push_watcher.go`（`PollOnce` 差分）。
- 实现：`src/bridge/btw_compact.rs`（纯校验与文案）、`src/bridge/push_watcher.rs`（`SessionObservation` → `Vec<PushEvent>`，无计时器与网络；`run` 循环留给调用方）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_btw_push.rs` 8 项：问题校验三态、指令校验与 `/compact` 拼装、错误码映射与工具必填、首轮只建基线、回合完成与错误态转换（不重复推送）、新增批准/提问（含不重复）、会话清理与工具沿用、有待处理请求时不算回合完成。测试总数 376。
- 未测/差异：`BtwQuery`/`CompactSession` 的服务层编排（Runtime 会话、历史回放、mux 输入、审计）依赖 `Service`，待主干迁移；`PushWatcher::Run` 的定时循环由服务层提供。
- 下一项：`workspace_context.go`（25 KB，会话上下文快照）——先摸清它与 `Service`/history 的接口面。

## 2026-12-14 · P5.17 工作区上下文快照

- 任务与基线：起始 HEAD 为 91d332e。对照 `workspace_context.go` 的 `parseGitPorcelainZ`/`parseGitNumstat`/`synthesizeUntrackedDiff`/`collectGitWorkspace`/`matchNvimServers`/`nvimSnapshotLuaTemplate`/`nvimOpenLuaTemplate`/`buildResumeCommand`/`chooseStr`。
- 实现：`src/bridge/workspace_context.rs`。git 命令执行与 nvim 探测仍未搬（`GitRunner`/`NvimProbe` 留待服务层），但解析、合并、排名、命令拼装与模板渲染全部就位；`list_nvim_servers` 直接复用已迁移的 `state` 模块。
- 验证：`make verify` 退出 0。新增 `tests/bridge_workspace_context.rs` 9 项：Vim 引号（控制字符/单引号）、porcelain 状态（重命名吞原路径、无提交/空输入）、numstat 累加、未跟踪预览（CRLF/二进制/越界/目录/截断）、合并三段 diff、nvim 排名、续接命令七态、Lua 模板渲染、快照 JSON 解析（含缺字段与坏 JSON）。测试总数 385。
- 未测/差异：`GetWorkspaceContext`/`OpenInNvim` 的服务编排（缓存 1.5s、socket 存活探测、`nvim --headless` 调用）依赖 `Service`，待主干迁移；`nvimSnapshotLuaTemplate` 被精简为「优先 `remote_bridge.snapshot`，否则空快照」——完整内联 Lua（缓冲区遍历、诊断收集）会在 nvim 侧 remote_bridge 缺失时才需要，属已知差异。
- 下一项：`workspace_index.go`（20 KB，历史索引聚合）。

## 2026-12-14 · P5.18 工作区索引与命令发现

- 任务与基线：起始 HEAD 为 d8da320。对照 `workspace_index.go`：缓存、`scanWorkspaceFiles`/`scanGitFiles`、`filterAndRankFiles`/`fuzzySubseq`、`DiscoverCommands`、`CoreBuiltinCommands`、`sidekickBuiltinPrompts`、`scanSkillsDir`/`scanMarkdownCommandDir`/`scanPluginCommands`/`parseMarkdownCommandMeta`、`rpcCommands`。
- 实现：`src/bridge/workspace_index.rs`（无 `Service` 依赖）。`git ls-files` 直接 spawn（超时由服务层控制，这里不做 wait 超时）；遍历用显式栈而非递归以控制深度与数量。
- 验证：`make verify` 退出 0。新增 `tests/bridge_workspace_index.rs` 7 项：缓存 TTL、扫描跳过构建目录与截断、排序质量与子序列、内置命令表（各工具都有 `/compact`）、本地命令/技能/插件发现（含 slug 规则与去重）、markdown 元信息四态、`rpc_commands` 合并去重。测试总数 392。
- 未测/差异：`ListFiles`/`ListCommands` 的会话根解析与缓存接线待 `Service`；`scanGitFiles` 的 2s 上下文超时未实现（进程会等 `git` 自行退出）。
- 下一项：`socket.go`（本地 ctl socket）与 `runtime_bridge.go`（RPC 会话桥），随后 `service.go`。

## 2026-12-14 · P5.19 ctl socket 协议

- 任务与基线：起始 HEAD 为 32c8d4c。对照 `socket.go` 的结构体、`ParseKeys`、`CallSocket`、`ListenAndServe`/`handleConn`（分派部分依赖 `Service`）。
- 实现：`src/bridge/socket.rs`（协议 + 按键 + 客户端 + 服务器骨架）。命令分派抽象成 `SocketDispatch`，服务层迁移后实现 `rpc_takeover`/`rpc_list`/`rpc_send`/`start`/`capture`/… 即可，无需改动协议层。
- 验证：`make verify` 退出 0。新增 `tests/bridge_socket.rs` 5 项：JSON 契约（字段顺序/omitempty）、按键别名 14 项与未知键、单连接处理（成功/未知命令/坏 JSON，用内存 `Read+Write` 桩）、socket 绑定权限与重复绑定、端到端 `call_socket`（真实 unix socket + 线程）。测试总数 397。
- 未测/差异：`ListenAndServe` 的上下文取消与 `onStop` 回调由服务层提供；JSON 里 `Session`/`Message`/`HistoryEntry` 目前以 `serde_json::Value` 承载，等这些帧实现序列化后改为强类型（P6 帧传输也会需要）。
- 下一项：`runtime_bridge.go`（RPC 会话桥），然后 `service.go` 主干。

## 2026-12-14 · P5.20 RPC 配置桥

- 任务与基线：起始 HEAD 为 225efc2。对照 `runtime_bridge.go` 的 sideband 与校验部分（`controlPathForSession`、`siblingControlFile`、`GetSessionConfig` 的 pi 快照分支、`SetSessionConfig` 的命令写入与覆盖、`RespondRuntimeRequest` 的审批校验）。
- 实现：`src/bridge/runtime_bridge.rs`。pi 快照解析保留「模型未声明级别 → 用全局列表、全局列表缺省 → 5 档兜底、当前模型级别提升为全局列表」三段语义；命令写入生成单行 JSON。
- 验证：`make verify` 退出 0。新增 `tests/bridge_runtime_bridge.rs` 7 项：兄弟文件名、状态记录取 control 路径（真实 `state::save`/`list`）、快照转配置两态、命令行两种、写入覆盖、审批决策三态、待处理查找与必填校验。测试总数 404。
- 未测/差异：`GetSessionConfig` 的 history 回放/opencode 快照/额度合并，`SetSessionConfig` 的 Runtime 原生路径，`InterruptTurn` 的 tmux Ctrl-C 回退都依赖 `Service`，待主干迁移。
- 下一项：`service.go`（50 KB，配置/审计/会话编排主干）——这会是最长的一次提交，先拆分接口面。

## 2026-12-14 · P5.21 mux 抽象与 tmux

- 任务与基线：起始 HEAD 为 ef6cf90。对照 `internal/mux/mux.go`（类型/接口/错误）与 `tmux.go` 全部方法。
- 实现：`src/mux/mod.rs`（类型 + `Backend` + `MuxRunner` + `ProcessRunner`）、`src/mux/tmux.rs`。所有 tmux 调用都经注入 runner，测试不依赖 tmux/真实终端。
- 验证：`make verify` 退出 0。新增 `tests/mux_tmux.rs` 10 项：会话+panes 解析（非法 SID/dead/attached）、pane 信息与错误标记、按键映射、列表与无服务器空态、抓屏（命令参数/尺寸/光标）、找不到会话映射、`new-session` 参数与环境排序、粘贴+提交（含 stdin 正文）、导航+Enter 两段发送、resize/refresh/mouse/stop/attach/pane_info。测试总数 414。
- 未测/差异：`zellij.go` 尚未迁移（下一步）；`Tmux::firstPaneID` 等真实服务器行为未联调。
- 下一项：`src/mux/zellij.rs`。

## 2026-12-14 · P5.22 zellij 后端

- 任务与基线：起始 HEAD 为 afb5999。对照 `internal/mux/zellij.go` 全部方法。
- 实现：`src/mux/zellij.rs`（复用 `MuxRunner` 抽象）。保留基线细节：`-ns` 失败回落、`(EXITED` 过滤、`[Created ` 截断、「stderr 有内容但退出码 0」也判断缺失会话、按键逐次写入并停顿。
- 验证：`make verify` 退出 0。新增 `tests/mux_zellij.rs` 7 项：ANSI/名字解析（ANSI 行、`[Created]`、EXITED、非法 SID）、11 个按键字节与非法键、列表两条回落路径、`start` 不支持、抓屏/停止错误映射、输入与「退出码 0 但会话缺失」、按键逐次调用与非法键提前拒绝。测试总数 421。
- 未测/差异：真实 zellij 未联调；`writeBytes` 的字节序与基线一致但未验证 TUI 响应。
- 下一项：`auth` 包（94 KB）——先摸清文件划分。

## 2026-12-14 · P5.23 认证原语

- 任务与基线：起始 HEAD 为 cfa082b。对照 `internal/auth/tokens.go`（`LoadOrCreateEd25519Key`、`IssueAccessToken`、`VerifyAccessToken`、`GenerateOpaqueToken`、`HashToken`、`RandomCode`）与 `ratelimit.go`。
- 依赖决策：Go 用 `golang-jwt/jwt/v5`；离线无 JOSE crate 可用（`jsonwebtoken` 需 aws-lc 构建），因此手动按 RFC 7519 拼装 EdDSA JWT（base64url 头/载荷 + Ed25519 签名），语义与基线一致（`alg` 校验、签名校验、过期校验）。PEM 编码手写（标准 base64、64 列）。
- 验证：`make verify` 退出 0。新增 `tests/auth_tokens.rs` 5 项：签发/校验（头字段、claims、过期、篡改载荷、他密钥、结构错误）、PEM 往返与 0600 权限、不透明令牌与随机码、令牌桶回满语义、过期清理与上限淘汰。测试总数 426。
- 未测/差异：与真实 relay 的 JWT 互操作未联调（claims 字段名与 RFC 一致，`jti` 为 UUID 形状但非 v4 严格的随机位分布）；`server.go`（61 KB 路由）未开始。
- 下一项：`auth/server.go` 的 HTTP 路由（先摸清 handle 列表与依赖）。

## 2026-12-14 · P5.24 Noise 传输

- 任务与基线：起始 HEAD 为 606690b。对照 `internal/noise/{noise,chunk,peers}.go`。
- 依赖决策：Go 用 `flynn/noise`；这里用 `snow 0.9.6`（同样实现 XXpsk3/KK + ChaChaPoly + BLAKE2s），协议参数逐字对齐。
- 实现：`src/noise/*`。踩坑：snow 的 `TransportState` 不是 Go 那样的 `(send, recv)` 两半，而是单个双向状态，`is_ready`/加密/解密都改成单一 `transport`；`HandshakeState` 需要 `take()` 出来操作再放回，避免同时可变借用；KK 是 2 条消息（XXpsk3 是 3 条），测试驱动改成「往复直到双方就绪」。
- 验证：`make verify` 退出 0。新增 `tests/noise_transport.rs` 5 项：分块往返与三类错误、对端固定往返与权限/坏 JSON、XXpsk3 握手（双向公钥记录 + 双向传输 + 多包大帧）、KK 握手 + 长度校验、未握手/包类型/重复握手等守卫。测试总数 431。
- 未测/差异：与 Android 端的 Noise 互通向量（`testdata/interop_vectors.json`）未逐条比对；`DecryptChunk` 的乱序到达依赖重组器按 msg_id 落位（基线同样不支持乱序）。
- 下一项：`store` 包（30 KB，SQLite schema 与查询），之后 `auth/server.go`。

## 2026-12-14 · P5.25 Relay 存储

- 任务与基线：起始 HEAD 为 8fa7b19。对照 `internal/store/store.go` 全部方法与两份迁移 SQL（逐字节复制到 `fixtures/migrations/`）。
- 实现：`Store` 持 `Mutex<Connection>`（等价基线单写连接）+ 注入时钟；`queries.rs` 用同一 impl 提供 40 余个方法。刷新令牌轮换在「旧哈希已吊销」时先吊销整族并提交，再返回 `TokenReplay`（与基线一致）。
- 验证：`make verify` 退出 0。新增 `tests/store_relay.rs` 8 项：迁移幂等 + 用户/TOTP/恢复码、OAuth state 与授权码三态、MFA 工单读写、设备码批准与消费、刷新令牌轮换/重放吊销族/过期、设备与推送端点/吊销、配对批准（含跨用户拒绝与过期）、审计分页。测试总数 439。
- 未测/差异：`modernc.org/sqlite` 与 `rusqlite` 的极端并发/锁行为差异未压测；`auth/server.go` 的 HTTP 路由与 GitHub OAuth/TOTP 流程仍未迁移。
- 下一项：`agentstream`（46 KB，Provider 适配器与译者）——bridge 的远端消息解析依赖它。

## 2026-12-14 · P5.26 Agent 翻译器

- 任务与基线：起始 HEAD 为 44dbd63。对照 `internal/agentstream/translator.go`。
- 实现：`src/agentstream/{mod,translator}.rs`。五条草稿推断分支逐条对齐（含「助手先说话再调工具要保持活跃」与「仅思考仍在进行」两处易错点）。
- 验证：`make verify` 退出 0。新增 `tests/agentstream_translator.rs` 5 项：名称归一与文本判定、目标提炼（basename/首行/截断/优先级/异常）、运行中状态标签三态、草稿推断八态（含默认模型回填与系统消息）、提问判定。测试总数 444。
- 未测/差异：五个适配器（Pi sideband、Codex、Claude、Antigravity、Devin 的真实事件流）未迁移；`fsnotify` 与基线 120ms 轮询的取舍在历史 `watch.rs` 已记录。
- 下一项：`agentstream` 适配器（先 Pi，最复杂）。

## 2026-12-14 · P5.27 Agent 适配器状态机

- 任务与基线：起始 HEAD 为 f262901。对照 `pi_adapter.go`（累积器与事件表）、`codex_adapter.go`（event_msg 生命周期）、`claude/antigravity/devin_adapter.go`（共用结构化路径）。
- 实现：`src/agentstream/adapters.rs`。文件 tailing 与通道分发留给 remote 接线；纯状态机与事件解析全部就位，可离线测试。
- 验证：`make verify` 退出 0。新增 `tests/agentstream_adapters.rs` 7 项：sideband 路径四态、行解析、块拼接与思考截断、Pi 全流程（开始/思考/双块正文/工具/结束/去重）、噪声与 `message_end`/`text_end`、Codex 生命周期九步、结构化批量翻译（含默认模型回填与便捷入口等价）。测试总数 451。
- 未测/差异：`watchPiSidebandFile`/`watchCodexEventMsgs` 的 40–60ms 轮询与 45ms 草稿节流由调用方实现（历史 `watch.rs` 已有同款轮询模式）。
- 下一项：`bridge/service.go` 主干（依赖面最大，先做结构梳理）。

## 2026-12-14 · P5.28 Relay 路由中心

- 任务与基线：起始 HEAD 为 d1da92d。对照 `internal/relayhub/hub.go`（`ServeGin` 的握手/登记、`writeLoop`/`pingLoop` 之外的路由与广播逻辑）。
- 实现：`src/relayhub/mod.rs`（`Hub` + `PeerEntry` + `PeerTransport` 抽象）。踩坑：relay 的设备 id 本身就是 UUID 文本，路由按 UUID→id 查表；测试初版用了 `bridge-1` 这类非 UUID 名称导致 4404，已改为真实 UUID。
- 验证：`make verify` 退出 0。新增 `tests/relayhub_routing.rs` 10 项：UUID 互转、握手三态、对端列表、在线转发（含帧头改写）、非法路由三态、离线通知与吊销、慢消费者断开、状态广播范围、登记/替换/吊销幂等、控制帧。测试总数 461。
- 未测/差异：WebSocket 接受/读写/心跳与 Gin 中间件接线未迁移（需要 WS 依赖与服务骨架）；离线推送的 `push.Sender` 未迁移。
- 下一项：`auth/server.go`（HTTP 路由）或 `bridge/service.go`，两者都依赖尚未迁移的 HTTP/WS 骨架。

## 2026-12-14 · P5.29 HTTP/WebSocket 基础层

- 任务与基线：起始 HEAD 为 ee05993。为剩余三大块（`auth/server.go`、`bridge/service.go`、`relayclient`）准备共同前置：请求解析/响应渲染 + RFC 6455 握手与帧收发。不引入 Tokio，沿用阻塞 `TcpStream` + 线程。
- 实现：`src/net/http.rs`（`HttpRequest`、`HttpResponse`、`read_request`、`write_response`）、`src/net/ws.rs`（`Opcode`、`WsFrame`、`accept_key`、`encode_frame`、`decode_frame`、`WsStream`）。
- 验证：`make verify` 退出 0。新增 `tests/net_http_ws.rs` 8 项：请求解析与查询串、响应渲染三态、回环读请求+写响应、accept key、7 种长度帧往返（含 7 万字节）、截断/掩码错位/续帧/保留操作码、回环回显+心跳+关闭（分片合并）、客户端主动关闭与断连错误。测试总数 469。
- 未测/差异：帧写入不做分片（小帧单帧发送），没有 permessage-deflate 与 TLS（由反向代理终止）。WebSocket 服务端连接管理（读写双线程、背压队列）在 relay/bridge 服务层实现。
- 下一项：`relayclient`（重连/刷新令牌与握手转发）或 `auth/server.go` 的纯路由逻辑。

## 2026-12-14 · P5.30 Relay 客户端状态机

- 任务与基线：起始 HEAD 为 8ffed05。对照 `internal/relayclient/client.go`（会话/退避/控制帧）与 `compress.go`（线缆 gzip）。
- 实现：`src/relayclient/compress.rs`（`marshal_frame_wire`/`unmarshal_frame_wire`/`should_skip_wire_compression`）、`src/relayclient/client.rs`（`SessionManager`、`Backoff`、`ControlText`、`short_device_id`、`push_notify_payload`）。
- 验证：`make verify` 退出 0。新增 `tests/relayclient.rs` 10 项：小帧直通与 V2 补全、大帧压缩往返、7 种已压缩 MIME 跳过、坏 gzip 拒绝、短 id 与推送载荷、退避倍增/夹抖动/封顶/重置、控制帧丢弃目标、XXpsk3 三步配对+传输+失步、KK 重连三态与双向传输、二进制分发。测试总数 479。
- 未测/差异：WebSocket 建连/刷新令牌/主动续期/连接写锁由服务层接线（`auth` 刷新与 `WsStream` 已分别就绪）；`SendFrame` 的高低优先级交错未搬（写锁顺序在服务层实现）。
- 下一项：`auth/server.go` 路由与 OAuth/TOTP 纯逻辑，或 `bridge/service.go` 主干。

## 2026-12-14 · P5.31 离线推送

- 任务与基线：起始 HEAD 为 cf9e3db。对照 `internal/push/push.go` 的校验、归一化、限流与 ntfy 文案；真实 HTTP 投递留给服务层（请求描述已完整给出）。
- 实现：`src/push/mod.rs`（`Notification`、`normalize_kind`、`normalize_event_kind`、`validate_endpoint`、`is_blocked_ip`、`Sender`、`build_request`、`format_ntfy`）。
- 验证：`make verify` 退出 0。新增 `tests/push_offline.rs` 6 项：类型归一化、端点 SSRF 九种拒绝/两种放行、被禁与放行 IP、冷却（同键/跨类型/跨设备/3 秒/自定义/`test`）、两种投递请求组装与冷却返回 None、ntfy 五态文案。测试总数 485。
- 未测/差异：DNS 解析阶段的私网拦截由传输层负责；Go 的 `http.Client` 重定向禁用与超时配置留给 curl 传输实现。
- 下一项：`internal/auth/server.go`（61 KB）——先搬纯逻辑（TOTP、OAuth 状态/回跳校验、JWT 中间件、路由表），再按需接 HTTP 骨架。

## 2026-12-14 · P5.32 认证服务纯逻辑

- 任务与基线：起始 HEAD 为 6c2cfc3。对照 `internal/auth/server.go` 的 `Router`、`allowedRedirectURI`、`isBrowserRedirect`、`verifyTOTPCodeNoReplay`。
- 实现：`src/auth/server.rs`（`Route`/`routes`/`match_route`、`allowed_redirect_uri`、`is_browser_redirect`、`bearer_token`、`base32_decode`、`totp_code`、`validate_totp`、`TotpReplayGuard`）。
- 验证：`make verify` 退出 0。新增 `tests/auth_server.rs` 6 项：路由表 29 条与参数匹配、重定向白名单（与基线一致，不做路径归一化）、Bearer 提取、base32 四种输入、RFC 6238 五向量与窗口边界、防重放六态。测试总数 491。
- 未测/差异：HTTP 处理函数（GitHub OAuth 交换、设备码流程、TOTP 注册/确认、管理接口、审计统计）需存储与 HTTP 服务层接线；`/admin/ui/../x` 与基线一样按前缀放行，未额外归一化。
- 下一项：`internal/bridge/service.go` 主干（50 KB，会话编排与 RPC 分发）。

## 2026-12-14 · P5.33 service.go 纯逻辑

- 任务与基线：起始 HEAD 为 3257629。从 `internal/bridge/service.go` 抽出不依赖存储/网络的函数（预览、活动推断、归属打分与去重、辅助）。
- 实现：`src/bridge/service_logic.rs`。踩坑：`state::events::SessionActivity` 与 `frames::SessionActivity` 是两个枚举，新增 `state_to_session_activity` 桥接；`Backend` 只有 Unspecified/Tmux/Zellij/Rpc。
- 验证：`make verify` 退出 0。新增 `tests/bridge_service_logic.rs` 11 项：工作区、Markdown 预览、截断边界、最终散文判定、活动推断矩阵（11 种输入）、转录细化六分支、打分排序、去重四场景、映射/盖章/按键摘要、复用器错误映射。测试总数 502。
- 未测/差异：`Service` 实体（会话扫描、runtime/mux/history 编排、RPC 分发、审计）仍待与 `remote.go` 一起迁移。
- 下一项：`bridge/remote.go` 的纯逻辑（帧分发与请求处理不依赖 Glue 的部分）。

## 2026-12-14 · P5.34 remote.go 纯逻辑

- 任务与基线：起始 HEAD 为 6bb4515。从 `internal/bridge/remote.go` 抽出超时表、摘要、订阅计划与事件/草稿盖章。
- 实现：`src/bridge/remote_logic.rs`。
- 验证：`make verify` 退出 0。新增 `tests/bridge_remote_logic.rs` 7 项：超时表 21 种 body、FNV 向量、订阅计划 6 种、能力校验与盖章、事件/回合/重置/缺 conversation_id 状态机、草稿单调修订、对端隔离。测试总数 509。
- 未测/差异：`RemoteHandler` 实体（processFrame 分发、订阅生命周期、屏幕/消息/RPC 流）待与 `Service` 一起迁移。
- 下一项：`cmd/sidekick-bridge/main.go` 与 `cmd/sidekick-relay/main.go` 的启动编排（需要 Service/HTTP 骨架）；先做 `bridge/leases.go`、`workspace_context.rs` 余下或 `operations` 收尾等小文件。

## 2026-12-14 · P5.35 bridge 小模块（偏好 RPC、归属解析、控制帧）

- 任务与基线：起始 HEAD 为 7c2c6fa。搬 `agent_defaults_rpc.go`（72 行）、`leases.go`（113 行）、`rpc_socket.go`（132 行）的纯逻辑。
- 实现：`src/bridge/agent_defaults_rpc.rs`、`src/bridge/leases.rs`、`src/bridge/rpc_socket.rs`。
- 验证：`make verify` 退出 0。新增 `tests/bridge_small_modules.rs` 5 项：偏好读写清与四种错误、归属解析六种输入、锚点改写检测与五种拒绝、工具输出四种截断（含中文）、六类控制帧 JSON。测试总数 514。
- 未测/差异：`watchRPC` 的连接/事件循环与 `SocketServer` 订阅留给服务层；`ControlEvent::Updated` 发会话字段子集（基线是完整 proto JSON）。
- 下一项：`cmd/sidekick-bridge` 与 `cmd/sidekick-relay` 的启动编排仍是最后一块，但需要先落 `bridge/service.rs` 实体与 HTTP 服务接线。

## 2026-12-14 · P5.36 会话清单扫描

- 任务与基线：起始 HEAD 为 db8695f。对照 `Service.scanSessionsRaw`（runtime+mux 合并、状态记录补齐、pid 反查绑定、原生活动细化）。
- 实现：`src/bridge/session_scan.rs`（`ScanContext` 以闭包注入外部读取，便于离线测试）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_session_scan.rs` 6 项：合并去重与默认值、状态记录覆盖与 control 事件路径及死 pane、shell 标题两态、绑定回退链与新绑定列表、远程 PTY 计入本地附着、排序与去重及后端名。测试总数 520。
- 未测/差异：500ms 会话缓存与并发单飞（`sessFlight`）留给 `Service` 实体；`enrichActivityFromTranscript` 的存储读取部分需 `History` 注入。
- 下一项：`bridge/service.rs` 实体的剩余可测部分（HelloInfo、会话缓存、resolve_stream_target）或 `cmd/*` 启动参数解析。

## 2026-12-14 · P5.37 入口参数解析

- 任务与基线：起始 HEAD 为 6c895ed。对照 `cmd/sidekick-bridge/main.go`（子命令与各 FlagSet）与 `cmd/sidekick-relay/main.go`（`-version`/`-config`）。
- 实现：`src/cli/mod.rs`。
- 验证：`make verify` 退出 0。新增 `tests/cli_args.rs` 5 项：命令路由 12 种、通用标志解析 12 种（含布尔六写法与三种错误）、serve/socket 与配置路径、ctl 默认值与覆盖及数字校验、login/enroll/relay。测试总数 525。
- 未测/差异：`main` 的进程编排（serve 的守护进程/signal、login 的设备码轮询与 QR、enroll 的 socket 交互）依赖尚未迁移的 `Service`/`RemoteHandler`/`SocketServer` 实体。
- 下一项：`Service` 与 `RemoteHandler` 实体接线（剩余最大的两块），或 `qr.go` 的二维码编码。

## 2026-12-14 · P5.38 二维码渲染

- 任务与基线：起始 HEAD 为 ac953c7。对照 `internal/bridge/qr.go`（ASCII 半块渲染 + PNG 写出）。
- 实现：`src/bridge/qr.rs`；新增依赖 `qrcode = "0.14.1"`（EC level M，自动选版本，此前因无 crate 记的阻塞已解除）。
- 验证：`make verify` 退出 0。新增 `tests/bridge_qr.rs` 4 项：ASCII 形状/字符集/稳定性/空载荷拒绝、定位图形两条半块行、PNG 尺寸/纯黑白/10 像素块对齐、文件权限 0600 与 PNG magic。测试总数 529。
- 未测/差异：`qrcode` crate 的掩码选择与 `boombuler/barcode` 未必逐模块一致（二维码矩阵可能不同但均可扫），ASCII 图案因此不保证与 Go 基线逐字符相同。
- 下一项：`Service` 与 `RemoteHandler` 实体接线（剩余最大两块）。

## 2026-12-14 · P5.39 Service 流程逻辑

- 任务与基线：起始 HEAD 为 8f1c191。对照 `Service.HelloInfo`、`listSessionsRaw` 缓存、`ResolveStreamTarget`/`resolveInputTarget`、`RememberSessionConversation`。
- 实现：`src/bridge/service_flow.rs`。
- 验证：`make verify` 退出 0。新增 `tests/bridge_service_flow.rs` 5 项：Hello 组装两态、缓存 TTL/失效/覆盖、绑定缓存、输入重路由六态、流目标七种来源。测试总数 534。
- 未测/差异：会话扫描的并发单飞（`sessFlight`）与 runtime/mux/history 实体接线留给最终 `Service`。
- 下一项：`Service` 实体（把已迁的纯逻辑与 store/runtime/mux/history 缝起来）与 `RemoteHandler` 实体。

## 2026-12-14 · P5.40 回复帧与路由表

- 任务与基线：起始 HEAD 为 c743055。对照 `remote.go` 的 `reply`/`replyAck`/`replyErr`/`sendEvent` 帧头与 `processFrame` 的 34 个分支。
- 实现：`src/bridge/remote_frames.rs`。
- 验证：`make verify` 退出 0。新增 `tests/bridge_remote_frames.rs` 3 项：帧头盖章四态、34 分支路由全覆盖 + 3 种非请求归 unsupported、能力位图。测试总数 537。
- 未测/差异：`processFrame` 每个分支对 Service 的调用与错误回复仍留在实体层。
- 下一项：收束集成层——`Service`/`RemoteHandler` 实体与 HTTP/WS 接线。

## 2026-12-14 · P5.41 认证 HTTP 纯逻辑

- 任务与基线：起始 HEAD 为 e5b97db。对照 `auth/server.go` 中不依赖数据库的 HTTP 处理与辅助。
- 实现：`src/auth/http.rs`。
- 验证：`make verify` 退出 0。新增 `tests/auth_http.rs` 5 项：错误体结构、请求 id 边界、静默路径五态、代理头四态与开发登录十种组合、会话信息与查询编码/GitHub 授权地址。测试总数 542。
- 未测/差异：处理函数本体（GitHub code 交换、设备码/批准/令牌、TOTP 注册确认、设备管理、审计查询）需要 store 与 `Server` 实体接线。
- 下一项：`Server` 实体与 HTTP 路由分发（把 `auth::server::routes`、`auth::http`、`store` 缝起来）。

## 2026-12-14 · P5.42 认证 HTTP 处理实体（令牌流程）

- 任务与基线：起始 HEAD 为 4336595。对照 `auth/server.go` 的 `handleRelayInfo`/`handleDeviceCode`/`handleTokenExchange`/`respondLoginResult`/`issueTokenPair`/`handleTokenRefresh`/`handleLogout` 与 `Router` 分发。
- 实现：`src/auth/handlers.rs`；`Store::now_ms` 改为公开。测试注意：`default_relay_config()` 的 `require_totp` 默认为 `true`（与基线一致），非 MFA 流程需显式关掉。
- 验证：`make verify` 退出 0。新增 `tests/auth_handlers.rs` 5 项：relay 信息 + 请求 id + 404/501、设备码落库两态、授权码交换→刷新→重放审计→登出吊销全链路、强制 TOTP 的 MFA 工单与禁用账号、Bearer 鉴权与设备吊销后的刷新拒绝。测试总数 547。
- 未测/差异：以下路由处理仍返回 501：GitHub start/callback、设备批准页/批准/令牌、TOTP enroll/confirm/verify、设备创建/列举/配对/推送/吊销、管理员四接口。
- 下一项：P5.43 设备与配对处理（`create/list/enroll/poll/approve/push/revoke`）。

## 2026-12-14 · P5.43 认证设备与配对处理

- 任务与基线：起始 HEAD 为 38571d6。对照 `auth/server.go` 的 `handleCreateDevice`/`handleListDevices`/`handleEnrollCreate`/`handleEnrollPoll`/`handleEnrollApprove`/`handleRevokeDevice`/`handleSetDevicePush`/`handleClearDevicePush`/`handleTestDevicePush`/`handleDeviceApprovePage`/`handleDeviceApprove`/`handleDeviceToken`。
- 实现：`src/auth/handlers.rs` 扩展（`AuthContext`、`limiter`、`is_device_online`/`on_device_revoked`/`push_transport` 注入点、`device_json`）；`src/auth/device_approve.html`（从基线常量原样提取 10.8 KB）；`src/push/mod.rs` 增加 `to_http_request`/`deliver`。
- 验证：`make verify` 退出 0。新增 `tests/auth_devices.rs` 4 项：设备登记校验/成功/列举在线标记、bridge+phone 配对全链路（创建→轮询三态→批准→approved）、吊销幂等与推送配置/测试/清除（含 502 分支）、批准页 HTML、设备码批准与换取令牌。`tests/auth_handlers.rs` 同步改为 401/501 断言。测试总数 551。
- 未测/差异：`handleSetDevicePush` 的测试推送用 `curl` 传输（真网络未跑）；仍返回 501 的路由：GitHub start/callback、TOTP enroll/confirm/verify、管理员四接口。
- 下一项：P5.44 TOTP 三接口与 GitHub OAuth start/callback。

## 2026-12-14 · P5.44 TOTP 注册/确认/验证

- 任务与基线：起始 HEAD 为 a4ee815。对照 `auth/server.go` 的 `handleTOTPEnroll`/`handleTOTPConfirm`/`handleTOTPVerify`/`resolveUserFromAuthOrTicket`/`verifyTOTPCodeNoReplay`。
- 实现：`src/auth/totp.rs`（密钥生成、otpauth URI、恢复码、Argon2id PHC 哈希与校验）、`src/auth/server.rs` 增加 `base32_encode`、`src/auth/handlers.rs` 增加三个处理与工单解析。差异：恢复码哈希用 Argon2id（PHC）替代基线 bcrypt，旧库已有 bcrypt 哈希无法通过校验，需重新生成恢复码（已记录）。
- 验证：`make verify` 退出 0。新增 `tests/auth_totp_flow.rs` 4 项：Bearer 路径注册+确认（含 otpauth URI 断言）、未注册确认 400、强制 TOTP 全链路（工单注册→确认下发令牌→工单消费→下一轮 TOTP 验证→错码审计→恢复码一次性）、未知工单与禁用账号。测试总数 555。
- 未测/差异：恢复码哈希格式变化；测试耗时约 2.7 秒（Argon2 10 次哈希）。
- 下一项：P5.45 GitHub OAuth（start/callback 与 code 交换，HTTP 可注入）与管理员接口。

## 2026-12-14 · P5.45 GitHub OAuth

- 任务与基线：起始 HEAD 为 49b177e。对照 `auth/server.go` 的 `handleGitHubStart`/`handleGitHubCallback`/`exchangeGitHubCode`/`doGitHubRequest`。
- 实现：`src/auth/handlers.rs`（GitHub 字段与可注入 HTTP 传输、start/callback、`exchange_github_code`、`append_query_param`）、`src/auth/http.rs`（`query_unescape`）。
- 验证：`make verify` 退出 0。新增 `tests/auth_github.rs` 5 项：start 白名单/state 落库/深链、callback 正常登录与两次请求断言及 state 一次性、深链与管理界面 302 回跳、允许名单与两种交换失败、查询参数排序替换。测试总数 560。
- 未测/差异：`doGitHubRequest` 的 4 次 250ms 重试未实现（同步单次请求）；GitHub 真实接口未跑（由注入传输覆盖）。
- 下一项：P5.46 管理员四接口（用户聚合、审计列表、14 天直方图、禁用用户）。

## 2026-12-14 · P5.46 管理员接口

- 任务与基线：起始 HEAD 为 f2f59ea。对照 `auth/server.go` 的 `adminOnly`/`handleAdminUsers`/`handleAdminAudit`/`handleAdminAuditStats`/`handleAdminPatchUser` 与 `store.go` 的 `UserActivityByUser`/`AuditEventCountsSince`。
- 实现：`src/store/mod.rs`（`UserActivity`、`AuditEventCount`）、`src/store/queries.rs`（两条聚合查询）、`src/auth/handlers.rs`（路由级 admin 校验与四个处理、`audit_event_json`、`bucket_audit_days`、`NEGATIVE_EVENTS`）。
- 验证：`make verify` 退出 0。新增 `tests/auth_admin.rs` 4 项：非管理员 403 + 用户聚合字段省略、审计分页与 7 天直方图及非法 days 回落、分桶辅助函数边界、禁用回调计数与启用不触发、审计详情。测试总数 564。
- 未测/差异：审计直方图按 UTC 分桶（基线用服务器本地时区）；`queries.rs` 新方法插在 `add_audit_event` 之后（文件末尾的 `scan_enrollment` 曾因编辑少了一个 `}`，已修复）。
- 下一项：`bridge/service.rs` 实体（会话编排、mux/runtime/history 接线）。

## 2026-12-14 · P5.47 开发免登录

- 任务与基线：起始 HEAD 为 fdd0c4c。对照 `handleDevLogin` 与 `hasProxyHeaders`/`devLoginAvailable`。
- 实现：`src/auth/handlers.rs` 的 `handle_dev_login`（invoke 接线）。
- 验证：`make verify` 退出 0。新增 `tests/auth_dev_login.rs` 2 项：开关关闭/默认 dev 账号/管理员账号可访问 `/admin/users`、四种代理头与远程/伪造客户端拒绝。测试总数 566。
- 未测/差异：`/ws/device` 仍返回 501（WebSocket 升级交给 relay 服务骨架）。
- 下一项：relay 服务骨架（HTTP 监听 + WS 升级接线 `AuthServer` 与 `relayhub`）与 `bridge/service.rs` 实体。

## 2026-12-14 · P5.48 Relay 服务骨架

- 任务与基线：起始 HEAD 为 ae95a8d。对照 `cmd/sidekick-relay/main.go` 与 `relayhub.ServeGin` / `writeLoop` / `pingLoop` 之外的接线。
- 实现：`src/relay/server.rs`（`RelayState`、`handle_connection`、`serve`、`WsPeerTransport` 写半部）。
- 验证：`make verify` 退出 0。新增 `tests/relay_server.rs` 4 项：回环 HTTP `/auth/relay` 与未鉴权 WS 401、bridge/phone 双连接全链路（握手 ack、ping/pong、上线广播、二进制转发前缀改写、同类 4404 关闭）、握手类型不符 1008 关闭、坏令牌 401。测试总数 570。
- 未测/差异：服务端主动心跳（20s ping / 25s pong 超时）未实现，仅依赖读超时；WS 单连接单读线程已实现但写并发靠 `Mutex<TcpStream>`（慢消费者关闭在 Hub 内已有 4429 判定，写侧 send 恒返回 true）。
- 下一项：`bridge/service.rs` 实体（会话编排）与 bridge 主循环（relayclient 接入 Service）。

## 2026-12-14 · 阶段收尾（P5.27–P5.48）

- 本轮从 `tests/agentstream_adapters` 收尾到 relay 服务骨架，共 22 个提交、测试 444 → 570。
- 交付：agentstream 适配器、snow/relayhub 路由、HTTP/WS 基础层、relayclient、push、auth（路由/TOTP/GitHub/管理员/设备/开发登录）、bridge 纯逻辑 8 个模块、二维码、CLI 参数、relay 服务骨架。
- 验证：`make verify` 退出 0（fmt → check → clippy -D warnings → test 570 → docs）。
- 明确未完成（需要下一阶段）：`bridge/service.rs` 与 `remote.rs` 实体（会话编排/订阅流/RPC 分发）、bridge 主循环（relayclient ↔ Service ↔ socket）、`cmd/*` 启动编排、服务端主动 WS 心跳、`tools/generate_frames.py` 改 Rust、`_admin` 静态资源嵌入、`runtime` 的 pi RPC 驱动。

## 2026-12-15 · A1 历史改写与断线恢复

- 身份：任务 A1，起点提交 c784050 加继承的 R3.7 未提交改动（工作树含 `docs/agent-handoff.md`、`src/bridge/service.rs`、`src/bridge/remote_handler/`、`src/relayclient/{router,transport}.rs`、`src/bin/`、`src/frames/validation.rs`、`tests/data/v3.hex`）。修改文件：`proto/sidekick/v1/remote.proto`、`src/frames.rs`（重新生成）、`src/history/{mod,registry}.rs`、`src/session.rs`、`src/local_rpc.rs`、`src/bridge/{service,remote_handler,remote_logic}.rs`、`tests/{history_registry,session,bridge_remote_logic,bridge_remote_anchor,frames}.rs`、`docs/{design-v3,frames,progress}.md`、`CHANGELOG.md`。
- 设计：`MessageAnchor{seq,message_id}` 由客户端携带且必填（全新协议，缺省/空锚点返回 `INVALID_ARGUMENT`，不兼容旧客户端）；服务端用同一快照校验（seq 存在且 id 相同才算链延续）；不匹配返回 `RESET_REASON_HISTORY_REWRITE` 与当前尾窗（limit 0→100、上限 500）。普通追加不失效；同轮工具状态推进保留消息 id 不误报；截断使锚点 seq 缺失也归改写。判据与失败场景见 `docs/design-v3.md` A1 节。`Registry::get_messages_page`（无锚点）仅保留给本地 ctl 的 JSON 契约。
- 证据：`make verify` 退出 0（当前工作树含继承的 R3.7 改动，测试总数 580；A1 新增 7 项：history_registry 1、session 2、bridge_remote_logic 1、bridge_remote_anchor 2、frames 1）。覆盖 550 条合成消息 after=10/before=31/limit=20 → 11–30、latest=550；550→550 等长替换、550→120 截断、550→551 追加、重启后旧请求晚到、缺锚点/空锚点拒绝、同 SID 换对话、`CURSOR_AHEAD`。
- 状态：已实现并验证（无真实 App 互验，C1 需同步 `anchor` 字段与 `RESET_REASON_HISTORY_REWRITE`）；断线恢复输入保持不自动重发（`begin_input`/`commit_input` 仅确认后提交）。
- 接力：下一任务 A2 慢任务与心跳（`src/relayclient/transport.rs` → `router.rs` → `RemoteConnection::process_request` → `BridgeService`）；第一条断言：模拟 Agent 阻塞超过一个心跳周期时另一对端仍能收到 Ack/事件/心跳，队满返回明确错误且旧连接结果不能送入新连接。共享文件 `src/bridge/remote_handler.rs`、`src/bridge/service.rs`。
- 备注：本轮开始时误将工作树未提交的 `src/frames.rs` 还原为 HEAD 版本，已用工作树中的新版生成器（`python3 tools/generate_frames.py`）与新版 proto 重新生成并通过编译、测试；未提交的其他 R3.7 文件未改动。

## 2026-12-15 · A2 慢任务与心跳

- 身份：任务 A2，起点提交 efd6dfc（A1 已提交）。修改文件：`proto/sidekick/v1/remote.proto`（`ERROR_CODE_TIMED_OUT=7`）、`src/frames.rs`（重生成）、`src/bridge/remote_handler.rs`、`src/bridge/remote_handler/{dispatch.rs,connection.rs}`、`src/relayclient/router.rs`、`src/runtime/{mod.rs,acp.rs}`、`src/bridge/service.rs`、`src/local_rpc.rs`、`tests/{bridge_dispatch,runtime_acp}.rs`、`docs/{frames,design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：慢帧离开 Relay 读循环，进入每连接有界队列（`MAX_QUEUED_REQUESTS=16`、`MAX_QUEUED_BYTES=1 MiB`，按 pending 计数），4 个 worker 执行；预算按 `frame_timeout`（120s/30s），到期由读循环回 `TIMED_OUT`；结果按 `peer_id#N` 实例键匹配，断开取消后丢弃；同会话按键串行、跨会话并行；单一写者仍是读循环。ACP `rpc_request` 超时改为 `RuntimeError::TimedOut`，映射到 `ERROR_CODE_TIMED_OUT`，`submit_prompt` 只确认写入。
- 证据：`make verify` 退出 0；测试总数 584（+8：`tests/bridge_dispatch.rs` 6 项覆盖不阻塞其他对端/队满/超时/取消/同会话串行/跨会话并行；`tests/runtime_acp.rs` +2 项覆盖缺失完成响应的超时与中断语义）。
- 未测/差异：worker 处理中的慢操作本身不可抢占（子进程/磁盘调用需自行超时）；读循环在无订阅且无事件时最多 500 ms 才 drain 一次结果（有订阅时 40 ms）；Relay 服务端（`src/relay/server.rs`）仍是同步处理，A2 只覆盖 bridge 的 relayclient 读循环。
- 接力：下一任务 A3 长会话内存（`SingleSession.messages`、订阅快照、慢消费者队列、缓存副本与大工具输出），第一条断言：长历史 + 一个不读的客户端时，队列字节与条数都受预算限制且旧页可恢复。

## 2026-12-15 · A3 长会话内存

- 身份：任务 A3，起点提交 7c67621（A2 已提交）。修改文件：`src/session.rs`、`src/history/incremental.rs`、`tests/{session_memory,history_concurrency}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：消息预算 10k 条 / 32 MiB（超限拒绝，不截断不重编号）；订阅队列 4 MiB 字节预算（超限丢弃非终态事件 + `Reset`）；订阅直达会话队列，删除每订阅 drain 线程与 128 条 `sync_channel`；`memory_usage()` 统计消息/订阅/队列字节与丢弃数；`TranscriptCache` 用 inflight 门合并同一文件并发解析，解析在全局锁外。
- 证据：`make verify` 退出 0；测试总数 591（+7：`tests/session_memory.rs` 5 项覆盖条数上限、单条超字节预算、更新后字节重算、慢消费者丢弃+Reset、慢订阅者不阻塞他人且丢弃后回收；`tests/history_concurrency.rs` 2 项覆盖同文件并发只解析一次与不同文件并行）。
- 未测/差异：真实设备 RSS、线程数、首屏耗时未测；阈值未做压力验证（`docs/design-v3.md` A3 已标注）；live 会话内存消息不淘汰，超限后客户端需要按 `before_seq` 从 Provider 补页。
- 接力：下一任务 B1 配对公钥保存失败（`src/relayclient/client.rs` 的 `finalize_xx` 与 `noise/peers.rs`）；第一条断言：`peers.pin` 失败时不报告 Paired、清理半建立会话，重启后只有正确固定的设备能通过 KK。

## 2026-12-15 · B1 配对公钥保存失败

- 身份：任务 B1，起点提交 462ab83（A3 已提交）。修改文件：`src/noise/peers.rs`、`src/relayclient/client.rs`、`tests/{relayclient,relayclient_pin,noise_transport}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`PeerStore::pin` 先写盘再换内存（无路径/写盘失败返回错误且内存不变）；`finalize_xx` 在静态公钥非 32 字节、无存储、写盘失败时移除半建立会话、消费 PSK、返回 `Rejected` 并丢弃完成包；过期 PSK 拒绝时擦除；成功路径保持 `Paired` + PSK 清零。
- 证据：`make verify` 退出 0；测试总数 596（+5：`tests/relayclient_pin.rs` 覆盖缺存储拒绝、写盘失败拒绝并清理、长度校验、重启后固定与 KK/身份不符、过期凭据拒绝与擦除）。`tests/noise_transport.rs` 无路径 pin 断言改为失败；`tests/relayclient.rs` 配对/重连改用临时落盘存储。
- 未测/差异：磁盘满与只读挂载只用 `/proc` 不可写路径模拟；多设备并发写同一 `peers.json` 未做压力验证（当前每次 pin 重写整表）。
- 接力：下一任务 B3 Relay 背压与退出（`src/relayhub/mod.rs`、`src/relay/server.rs`）；第一条断言：慢设备有界队列达到上限时按明确原因关闭，正常设备路由不断流，旧连接退出不会误删新连接。

## 2026-12-15 · B3 Relay 背压与退出

- 身份：任务 B3，起点提交 609f686（B1 已提交）。修改文件：`src/relayhub/mod.rs`、`src/relay/server.rs`、`tests/{relayhub_routing,relay_backpressure}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`Hub::status_broadcast`/`plan_route` 锁内只返回目标与载荷，发送在锁外；`WsPeerTransport` 有界写队列（默认 256）+ 写线程 + `write_timeout`，队列满标记 4429、写失败 1001 并在退出前发关闭帧；服务端 20 s 心跳、55 s 空闲关闭；`RelayState::shutdown` 停止接入、`wait_idle(5 s)`、端口可复用；`RelayLimits` 注入测试参数。
- 证据：`make verify` 退出 0；测试总数 599（+3：断连设备不阻塞正常设备并回 `peer_offline`、替换连接后旧连接退出不误删新连接、退出后连接清零且端口可重绑）。`tests/relayhub_routing.rs` 的状态广播测试改用锁外发送。
- 未测/差异：真实慢读客户端（TCP 接收缓冲耗尽）未端到端压测；4429 只在 `relayhub` 的记录型传输上验证；WSS/TLS 未覆盖。
- 接力：下一任务 C2 Agent/命令/运行时功能（拆分 Pi/OMP 驱动、补齐 ACP 完成响应与超时），或 C3 终端与交接（`src/mux/`、`pty_stream`、`handover`）；共享文件 `src/bridge/remote_handler.rs`、`src/runtime/mod.rs`。

## 2026-12-15 · C2 远端运行时接线

- 身份：任务 C2（第一部分），起点提交 8e07940（B3 已提交）。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`src/bridge/agent_defaults.rs`（`empty`）、`tests/{bridge_remote_runtime,bridge_service_runtime}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend` 增加 9 个默认 `unsupported` 方法，`BridgeService` 覆盖；`ListSessions.quotas_only` 返回 `tool_quotas()`；`SetSessionConfig` 只更新非空字段；`CompactSession` 返回 `(started, status)`；Agent 默认走 `agent_defaults_rpc` + `AgentDefaultStore`；`BtwQuery` 复用 `execute_btw`。
- 证据：`make verify` 退出 0；测试总数 604（+5：`tests/bridge_remote_runtime.rs` 2 项覆盖 8 个帧路由、配额透传与 ERROR 帧；`tests/bridge_service_runtime.rs` 3 项覆盖无会话 NOT_FOUND、Agent 默认往返与禁止名单、空问题/未启用工具拒绝与空额度）。
- 未测/差异：`ListCommands` 仍返回空表（驱动 `available_commands_update` 未缓存）；Pi/OMP 原生驱动未迁；旁白真实 CLI 与额度 Provider 未端到端验证。
- 接力：C2 剩余两项（驱动命令缓存、Pi/OMP 驱动拆分），或 C3 终端与交接（`src/mux/`、`pty_stream`、`handover`）。

## 2026-12-15 · C2 命令目录缓存

- 身份：任务 C2（第二部分），起点提交 8d8727e。修改文件：`src/runtime/mod.rs`、`src/runtime/{acp,claude}.rs`、`src/bridge/service.rs`、`tests/{runtime_acp,runtime_claude,runtime_session}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`DriverEvent::Commands` 整体替换 `AgentSession` 的命令缓存（空列表清空）；ACP 解析 `available_commands_update.availableCommands`，Claude 解析 `initialize` 的 `response.response.commands`；`commands::CommandSpec` 负责去 `/`、过滤空白与 `input.hint` 优先；`ListCommands` 返回快照，未知会话空表。
- 证据：`make verify` 退出 0；测试总数 607（+3：`runtime_session` 整体替换/清空、`runtime_acp` 命令通知过滤、`runtime_claude` initialize 响应命令过滤）。
- 未测/差异：Pi/OMP 原生驱动未迁；Codex 无命令声明协议；命令目录不跨进程持久化。
- 接力：Pi/OMP 驱动拆分（`internal/runtime/pi_rpc.go` 1885 行）或 C3 终端与交接（`src/mux/`、`pty_stream`、`handover`）。

## 2026-12-15 · C3 终端输入与尺寸（第一部分）

- 身份：任务 C3（第一部分），起点提交 9330b13。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/bridge_remote_runtime.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend` 默认 `pty_write`/`pty_resize` 为 `UNSUPPORTED`；`BridgeService` 文本写入走 `mux.input`，含控制字节时明确拒绝；尺寸经 `clamp_pty_dimensions` 后 `resize_window`；`RemoteHandler` 回 Ack 或类型化错误。
- 证据：`make verify` 退出 0；测试总数 608（+1：`tests/bridge_remote_runtime.rs` 覆盖文本写入 Ack、控制字节 Unsupported、尺寸参数透传）。
- 未测/差异：Screen/PTY 订阅、HandoverSession/SwitchToTerminal、写入所有者/只读观察者、断线释放与 zellij 尺寸未做；原生 PTY 写入未接入。
- 接力：C3 剩余（Screen/PTY 订阅 + 交接互斥），或 C4 工作区/文件（`workspace_browse/workspace_context/workspace_index/workspace_manage/media/media_upload`）。

## 2026-12-15 · C4 工作区浏览（第一部分）

- 身份：任务 C4（第一部分），起点提交 b79bceb。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/{bridge_remote_runtime,bridge_service_browse}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend` 默认 `list_dir`/`read_file` 为 `UNSUPPORTED`；`BridgeService` 用 `validate_workspace` 校验 cwd 后调 `workspace_browse::list_dir/read_file`；`BrowseError` 映射为类型化 `LocalError`；`RemoteHandler` 回 `ListDirResp`/`ReadFileResp`。
- 证据：`make verify` 退出 0；测试总数 611（+3：`bridge_service_browse` 2 项覆盖列表/读取与越界/缺失拒绝；`bridge_remote_runtime` 1 项覆盖帧路由）。
- 未测/差异：ListFiles、GetWorkspaceContext、GetMedia/UploadMedia、BrowseHostDirs/AddWorkspace、OpenInNvim 未接线；真实大文件与符号链接端到端未压测。
- 接力：C4 剩余（媒体/上传/上下文），C3 剩余（Screen/PTY 订阅与交接），或 D1（tools 改 Rust、CLI 入口）。

## 2026-12-15 · C4 媒体上传与读取（第二部分）

- 身份：任务 C4（第二部分），起点提交 5dd1a37。修改文件：`Cargo.toml`（dev-dependency sha2）、`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/bridge_media_upload.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`upload_media` 由 session cwd（live Agent 优先，状态目录兜底）+ `validate_workspace` 定位工作区，`UploadStaging::receive_upload_chunk` 负责分块/总大小/偏移/并发/sha256/同名去重；`get_media` 走 `MediaStore::get_chunk`；错误映射 `INVALID_ARGUMENT`/`FORBIDDEN`/`NOT_FOUND`。
- 证据：`make verify` 退出 0；`make test` 实测 605 项通过（+2：分块提交到 `.sidekick/attachments/` 并带哈希前缀、未知会话与超大块拒绝）。
- 未测/差异：媒体 id 注册链路（消息内联图片 → MediaStore）未接，`get_media` 只对已注册/已上传媒体有效；ListFiles/GetWorkspaceContext/Host 浏览/OpenInNvim 未接。
- 接力：C4 剩余（索引、上下文、Host 浏览），C3 剩余（Screen/PTY 订阅与交接），或 D1（tools 改 Rust、CLI 入口）。

## 2026-12-15 · C4 工作区文件索引

- 身份：任务 C4（第三部分），起点提交 3de10e3。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/{bridge_service_browse,bridge_remote_runtime}.rs`、`docs/{design-v3,progress}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend::list_files` 默认 `UNSUPPORTED`；`BridgeService` 校验 cwd 后调 `scan_workspace_files`（git 优先/遍历兜底，4000 条上限）与 `filter_and_rank_files`（limit 默认 200、上限 1000）；`RemoteHandler` 回 `Files` 帧。
- 证据：`make verify` 退出 0；新增 2 项测试（索引过滤与越界拒绝、帧路由）；`bridge_remote_runtime` 5 项、`bridge_service_browse` 3 项通过。
- 未测/差异：GetWorkspaceContext、Host 浏览、OpenInNvim 未接；大仓库扫描未压测。
- 接力：C4 剩余（上下文/Host 浏览），C3 剩余（Screen/PTY 订阅与交接），或 D1（tools 改 Rust、CLI 入口）。

## 2026-12-15 · C4 工作区上下文

- 身份：任务 C4（第四部分），起点提交 85995c3。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/{bridge_service_browse,bridge_remote_runtime}.rs`、`docs/{design-v3,progress}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend::get_workspace_context` 默认 `UNSUPPORTED`；`BridgeService` 校验 cwd 后用 `run_git` 采集 branch/status/numstat/diff，`merge_git_workspace` 负责填充与未跟踪预览，nvim 服务器按 `state_dir` 匹配；`RemoteHandler` 回 `WorkspaceContext` 帧。
- 证据：`make verify` 退出 0；新增 2 项测试（真实临时 git 仓库的 branch/变更/diff 与 include_diff=false、帧路由）。
- 未测/差异：nvim 当前文件快照（remote-expr）未查询；Host 浏览/AddWorkspace/OpenInNvim 未接；大仓库与二进制文件 diff 未压测。
- 接力：C4 剩余（Host 浏览与打开），C3 剩余（Screen/PTY 订阅与交接），或 D1（tools 改 Rust、CLI 入口）。

## 2026-12-15 · D1 帧生成器改为纯 Rust

- 身份：任务 D1（第一部分），起点提交 58c276f。修改文件：`examples/gen_frames.rs`（新增）、`Makefile`、`src/frames.rs`（重生成，仅生成器路径注释变化）、`tools/generate_frames.py`（删除）、`README.md`、`docs/{agent-handoff,progress}.md`、`CHANGELOG.md`。
- 设计：生成器零第三方依赖，1:1 复刻原 Python 的解析（proto 行扫描、字段选项剥离、map/repeated/single）、命名（camel/枚举变体/oneof 枚举）、编码/解码生成与 map helper；`make gen-frames` 改用 `cargo run --frozen --example gen_frames && cargo fmt --all`，仍在受限 guard 内。
- 证据：`make verify` 退出 0；连续运行 `make gen-frames` 两次，`git diff --stat src/frames.rs` 只有生成器路径注释 1 行变化（生成逻辑逐字节一致）；`make lint` 覆盖 example。
- 未测/差异：Rust 生成器仅覆盖当前 proto（14 枚举/100 消息）；proto 未来新增特性需同步两处逻辑（现只剩 Rust 一处）。
- 接力：D1 剩余（CLI 入口完善、管理端静态资源、推送与 ctl 能力核对），或 C3 剩余（Screen/PTY 订阅与交接）。

## 2026-12-15 · C3 屏幕订阅（第二部分）

- 身份：任务 C3（第二部分），起点提交 37fcb66。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`src/bridge/remote_handler/connection.rs`、`tests/bridge_screen_subscribe.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend::capture_screen` 默认 `UNSUPPORTED`，`BridgeService` 用 `mux.capture` 返回 `Screen`；`RemoteConnection` 维护屏幕订阅，`Subscribe` 只登记屏幕流时直接 Ack（不占消息配额），`Unsubscribe` 一并移除；120 ms 轮询 + ANSI FNV-1a 去重，内容变化才发 `SessionEvent::Screen` 并递增 `revision`，事件经 `ChatSeqTracker` 盖戳并做 V3 校验。
- 证据：`make verify` 退出 0；新增 1 项测试覆盖首帧 revision=1、轮询间隔内不重复、内容未变不重复、内容变化 revision=2、退订后停止。
- 未测/差异：`STREAM_PTY` 真字节流、Handover/SwitchToTerminal、只读观察者/写入所有者与断线释放未做；`BridgeService::capture_screen` 的 tmux 端到端未测（需真实 tmux）。
- 接力：C3 剩余（PTY 流与交接互斥），D1 剩余（CLI/静态资源/ctl），或 C2 的 Pi/OMP 驱动。

## 2026-12-15 · C4 主机目录浏览（第三部分）

- 身份：任务 C4（第五部分），起点提交 b9f2c3c。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/{bridge_service_browse,bridge_remote_runtime}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend::browse_host_dirs` 默认 `UNSUPPORTED`；`BridgeService` 用 `allowed_host_browse_roots`（home + 工作区，解析软链接/去重/仅目录）与 `resolve_allowed_host_dir`（空路径回落、越界 `FORBIDDEN`），只列目录、默认隐藏 `.` 目录，标记工作区与 git 仓库。
- 证据：`make verify` 退出 0；新增 2 项测试（真实目录浏览/隐藏开关/越界拒绝；帧路由）。
- 未测/差异：`AddWorkspace`（可变配置与持久化）和 `OpenInNvim`（外部进程）未接。
- 接力：C4 剩余（AddWorkspace/OpenInNvim），C3 剩余（PTY 流与交接），D1 剩余（CLI/静态资源）。

## 2026-12-15 · D1 管理端静态界面

- 身份：任务 D1（第二部分），起点提交 b16a1dd。修改文件：`src/auth/{mod,admin_ui,handlers}.rs`、`tests/auth_admin_ui.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`admin_ui` 模块提供前缀判断与未构建页；`dispatch` 在鉴权前识别 `/admin/ui`（边界按 `/`），静态资源不做 bearer 校验；返回 `200 text/html` 且不读文件系统，路径穿越无泄露。
- 证据：`make verify` 退出 0；新增 2 项测试（任意子路径返回未构建页且回显请求号、前缀边界 `/admin/uix` 404、方法无关）。
- 未测/差异：真正的 `dist` 静态资源未嵌入（需要前端导出与 build 脚本）；管理界面本身未联调。
- 接力：D1 剩余（CLI 入口完善、ctl 能力核对），C3 剩余（PTY 流与交接），C2 的 Pi/OMP 驱动。

## 2026-12-15 · D1 进程信号与优雅退出

- 身份：任务 D1（第三部分），起点提交 d11b341。修改文件：`Cargo.toml`（signal-hook）、`src/bin/{sidekick-relay,sidekick-bridge}.rs`、`tests/relay_signal.rs`、`docs/{tech-stack,design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`signal-hook =0.3.18`（仅二进制）注册 SIGINT/SIGTERM；relay 转 `RelayState::shutdown()`（停止接入、连接 200 ms 内 1001 关闭、`wait_idle(5s)` 后退出 0）；bridge 转 `SocketServer::close()`，与 ctl stop 同一路径。库层不依赖 signal-hook，依赖审查写入 tech-stack.md。
- 证据：`make verify` 退出 0；`tests/relay_signal.rs` 启动真实 relay 进程、`kill -TERM` 后 10 s 内以 0 退出。
- 未测/差异：bridge 信号未做端到端进程测试（依赖 ctl/socket 环境）；信号只处理首个 SIGINT/SIGTERM，第二次信号不强制终止。
- 接力：D1 剩余（CLI/ctl 能力核对），C3 剩余（PTY 流与交接），C2 的 Pi/OMP 驱动。

## 2026-12-15 · C4 在 nvim 中打开

- 身份：任务 C4（第六部分），起点提交 d11b341。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/{bridge_service_browse,bridge_remote_runtime}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`LocalBackend::open_in_nvim` 默认 `UNSUPPORTED`；`BridgeService` 校验 cwd 后匹配 nvim server（无实例返回 `opened=false`），有实例时生成 resume 命令与 Lua 打开模板并执行 `nvim --server ... --remote-send`。
- 证据：`make verify` 退出 0；新增 2 项测试（无 nvim 实例/越界 cwd、帧路由）。
- 未测/差异：请求单飞去重、`stop_remote_rpc` 交接、nvim 返回结果解析未做。
- 接力：C4 的 AddWorkspace；C3 的 PTY 流与 Handover/SwitchToTerminal；C2 的 Pi/OMP 驱动。

## 2026-12-15 · C4 添加工作区

- 身份：任务 C4（第七部分），起点提交 8614f7c。修改文件：`src/config.rs`（`validate_workspace_in`）、`src/local_rpc.rs`、`src/bridge/service.rs`（动态 workspaces/config_path/add_workspace）、`src/bridge/remote_handler.rs`、`src/bin/sidekick-bridge.rs`、`tests/bridge_add_workspace.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`BridgeService` 增加运行时 `workspaces` 与 `config_path`；`validate_workspace` 走动态快照；`AddWorkspace` 可创建目录（拒绝越界/非法名）或登记现有目录，登记时同步媒体白名单并写回 TOML（失败回滚）。
- 证据：`make verify` 退出 0；新增 2 项测试（创建+登记+写回+重复去重、越界/非法名/空请求拒绝）。
- 未测/差异：并发登记单飞与审计未做；配置写回是整表重写。
- 接力：C3 的 PTY 流与 Handover/SwitchToTerminal；C2 的 Pi/OMP 驱动；D2 验收。

## 2026-12-15 · C3 PTY 字节流

- 身份：任务 C3（第三部分），起点提交 fb2ee76。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`src/bridge/remote_handler/connection.rs`、`tests/bridge_pty_subscribe.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`BridgeService` 用 `PtyAttachment` 按 session 打开真实 PTY（cwd 校验工作区、shell 由 `resolve_default_shell` 决定）；订阅登记每会话一条，20 ms 轮询 `read_pty`（64 KiB）发 `PtyOutput`；`PtyWrite`/`PtyResize` 优先 PTY、无 PTY 回退复用器；退订/断线关闭 PTY。
- 证据：`make verify` 退出 0；`tests/bridge_pty_subscribe.rs` 真实 PTY 跑通（订阅 Ack、写入 `echo pty-hello` 读到输出、resize Ack、退订后无输出）。
- 未测/差异：多观察者/写入所有者、`PtyAttachCounts` 与断线释放策略、终端模式未做。
- 接力：C3 的 Handover/SwitchToTerminal；C2 的 Pi/OMP 驱动；D2 验收。

## 2026-12-15 · C3 会话交接

- 身份：任务 C3（第四部分），起点提交 692d38e。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/bridge_handover.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`HandoverSession` 校验源/目标/备注；源解析 live Agent 或状态记录并校验工作区；目标为现有会话或按工具启动；提示 = 备注 + 可选上下文（最近 200 条）后经 `input` 投递。
- 证据：`make verify` 退出 0；新增 2 项测试（空源/缺目标/未知源/同源/未知目标/超长备注；未启用工具拒绝）。
- 未测/差异：完整交接（真实 Agent 启动 + 投递）、单飞去重、参考文件与审计、`SwitchToTerminal`、所有者模型未做。
- 接力：`SwitchToTerminal` 与所有者模型；C2 的 Pi/OMP 驱动；D2 验收。

## 2026-12-15 · C2 Pi/OMP 原生驱动

- 身份：任务 C2（第三部分），起点提交 885f2c6。修改文件：`src/runtime/pi.rs`（新增）、`src/runtime/mod.rs`、`src/bridge/service.rs`、`tests/runtime_pi.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`PiDriver` 翻译 agent/message/命令/UI 事件（content blocks → 消息与工具部件、`errorMessage` → Error）；`PiSession` 编排提示/中断；service 的 `pi`/`omp` 启动走 `--mode rpc`（omp 映射 `--approval-mode`），`ManagedAgent` 增加 Pi 分支，UI 答复复用通用 `respond_once`。
- 证据：`make verify` 退出 0；`tests/runtime_pi.rs` 3 项覆盖事件→草稿/消息/running、提示与中断写入、命令目录与审批请求、toolCall 部件。
- 未测/差异：RPC 发现（models/state/stats）、扩展注入、`/compact` 与旁白、工具结果配对、idle settle 未做；未跑真实 pi/omp 进程。
- 接力：C2 的 RPC 发现与额度；B2 WSS/TLS；D2 验收。

## 2026-12-15 · C2 Pi RPC 发现

- 身份：任务 C2（第四部分），起点提交 72f2be7。修改文件：`src/runtime/pi.rs`、`src/bridge/service.rs`、`tests/runtime_pi.rs`、`docs/{design-v3,progress}.md`、`CHANGELOG.md`。
- 设计：`PiSession::start` 增加 timeout，启动后依次请求思考级别/模型/状态，写回 `available_thinking_levels`/`available_models`/`model`/`thinking_level` 并绑定 `sessionId`；`PiDriver::response_key` 支持数字/字符串 id。
- 证据：`make verify` 退出 0；新增 1 项测试（discovery 回复 → 模型/级别/对话绑定），`runtime_pi` 共 4 项通过。
- 未测/差异：stats/context usage、扩展注入、`/compact` 与旁白、工具结果配对、idle settle 未做。
- 接力：C2 剩余（stats/额度）；B2 WSS/TLS；D2 验收。

## 2026-12-15 · C3 切换到终端

- 身份：任务 C3（第五部分），起点提交 a2f895e。修改文件：`src/local_rpc.rs`、`src/bridge/service.rs`、`src/bridge/remote_handler.rs`、`tests/{bridge_switch_terminal,bridge_remote_runtime}.rs`、`docs/{design-v3,progress,agent-handoff}.md`、`CHANGELOG.md`。
- 设计：`SwitchToTerminal` 先返回已存在的终端会话；live 会话运行中 `UNAVAILABLE`，否则停 RPC、校验工具/工作区，用交互式命令在 tmux 重建并返回。
- 证据：`make verify` 退出 0；新增 2 项测试（空 id/未知会话、帧路由）。
- 未测/差异：写锁等待、attach 计数、观察者/所有者、审计未做；tmux 端到端需真实 tmux。
- 接力：所有者模型、B2 WSS/TLS、D2 验收。

## 2026-12-15 · 缺陷修复（SwitchToTerminal / Pi 发现）

- 身份：起点提交 d59864c。修改文件：`src/bridge/service.rs`、`src/runtime/pi.rs`、`tests/bridge_switch_terminal.rs`、`docs/{design-v3,progress}.md`、`CHANGELOG.md`。
- 修复：① `live` 判断取反 → 先查 `list_sessions` 命中即返回；② 新随机 instance 的 sid（不去重旧 sid）；③ `wait_writer_lock_released`；④ 工作区错误透传；⑤ Pi 发现共享 deadline（<10 s），`update_config` 当前时间。
- 证据：`make verify` 退出 0；`bridge_switch_terminal` 新增真实 tmux 测试（已有终端会话直接返回）。
- 未测/差异：热切换的 stop→tmux 路径需要真实 agent；写锁等待未做专项用例。
- 接力：B2 WSS/TLS（需依赖审查）、C1 Android、D2 验收。

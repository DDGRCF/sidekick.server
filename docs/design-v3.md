# Rust Bridge 与 App 的 V3 设计

## Rig 的委派与移交

当前实现与待补齐的验收边界见 [Rig 委派与验收](rig-delegation.md)。

一次 delegate 只接受单个 task。每轮最多三个新会话，每次都由 Worker 接收上一步的回执后重新决定。send_agent 同样必须单独提交。独立本地读取仍可并行。参考 [Hermes 的委派指南](https://github.com/NousResearch/hermes-agent/blob/main/apps/docs/content/en/guides/delegation-patterns.md)，本地对共享工作目录采用串行委派，不让模型预先启动多名成员。

dispatch.rs 将派工状态绑定到当前轮次。Ready 可以接单，Starting 在启动进程前占用名额，启动后复核停止、归属和追加指令。Waiting 只跟踪当前成员。新派工与跟进都在发送前记录消息尾序号，等待时从同一个会话锁内取活动状态、消息尾序号和可用回复序号。会话仍匹配、已空闲且最新消息是发送后的新回复时，进入独立验收。通过后才重新开放派工。需要返工时仅可跟进原成员。失败、转出、中断、超时或运行结束却没有回执时进入 Blocked，本轮只能只读收尾。超时不保证原生进程已结束。验收用同一模型的单独请求，原工作线程持有放行权。

### Rig 原生模型与工具调用

Bridge 从 DOCKLET_RIG_MODEL 与 DOCKLET_RIG_API_KEY_FILE 读取服务商、模型编号和独立的密钥文件。显式配置使用 Rig 注册表中支持 API 密钥且基地址为 HTTPS 的服务商预设。rig_provider 模块使用 rig-core 的注册表、原生请求编码和流式解码，HTTPS 传输由工作站的 /usr/bin/curl 提供。模型请求与流式响应正文各限 2 MiB，响应头限 16 KiB，工具参数增量合计限 64 KiB。密钥文件必须是绝对路径指向的私有普通文件，最多 4096 字节。推理全部经过 Rig。

DOCKLET_RIG_PI_DIR 可选开启用户级模型发现，未配置时不访问 Pi 文件。目录须为当前用户独占，配置文件须为当前用户拥有、其他用户不可写的普通文件，每份最多 1 MiB，拒绝符号链接。只使用明确的 API 密钥，忽略 OAuth 和命令。自定义 Chat Completions 网关还须匹配 DOCKLET_RIG_PI_GATEWAYS 里的同名 HTTPS 基地址。每个配置最多显示 128 项，从 SDK 目录补充时每个服务商最多 64 项，总计最多 256 项。候选项不代表余额或订阅状态。

空闲 state 返回 RigModelCatalog，分别列出可用的已导入模型、候选项和失效引用。来源的默认项仅供排序。手机必须确认 import_model 后才可使用，select_model 只能切换已导入项，remove_model 可以移除已失效的项，移除当前项时清空选择。三个操作要求受信任的手机、已登记的工作目录、空闲状态及匹配的轮次。每个工作区最多记住 256 条模型引用，原子保存编号和选择，不持久化密钥。发送、推荐、设置或恢复计划前核对当前模型已经导入且可用。每轮 Worker 固定模型编号，模型请求前重新解析本机授权，撤销后禁止自动改投。status 只增加候选数 rig_model_count 与默认项标记 rig_has_default。

rig.rs 处理手机请求和工作区状态，worker.rs 持有单轮预算并管理模型与原生会话的调度。每次决策只生成一次工具定义，供预算估计、请求和参数校验使用。native.rs 直接消费 CompletionResponse，batch.rs 执行校验后的操作。Receipt 带有脱敏的原生 ToolCall、执行结果和错误标记，按批进入工作记忆并配对回放。消息按用户提示、助手调用、工具回执的顺序排列。运行时只把文本增量合并到当前轮次和指令版本的快照，草稿不入史、不写入记忆。模型完成前不执行工具，纯文本内容不触发动作。摘要、推荐和记忆反思均不提供执行工具。

工作线程按会话归属版本维护 Scope，包含受管成员的临时编号、工具消息和记忆召回缓存。Step 只持有单次推理的版本、追加指令序号、当前权限和可委派数量。追加指令使单步结果失效，移交使整个 Scope 失效，均不补充本轮工具预算。模型失败通过 Result 传回，停止和版本变化优先于错误提示。

registry.rs 的 tools! 声明同时生成 Query、Tool、模型名称和工具定义。Access 决定可用权限、并行读取资格和副作用标记。parallel 的子工具名称与字段从本地读取工具中提取。执行前再次按同一分类复核权限，runtime.rs 对 Query 穷尽匹配。delegate、propose_memory 是单独的结束决策，不进入通用执行分支。

服务商错误通过 RigResponse.notice 传递。HTTP 401 和 403 对应 model_auth，408 和 504 对应 model_timeout，429 对应 model_rate_limit，其余 4xx 对应 model_request，其他 5xx 对应 model_unavailable。配置、网络、拒绝和无效回复分别使用 model_config、model_network、model_refused 和 inference_failed。HTTP 失败只在本地保留状态码与 Retry-After、Retry-After-Ms，不向手机传递响应头或正文。连接故障不会触发格式纠错或重放动作。

Rig 0.47.2 的 ProviderError::is_retryable 判断能否重试，报告中的 retry_after 提供服务端等待下限。参照 Pi 的 settings-defaults 与 agent-session，每次模型采样最多重试三次，基础间隔为 2、4、8 秒。采用 [Codex 客户端的退避方式](https://github.com/openai/codex/blob/e5704dc1557174665ce8721e68004e06707ae34c/codex-rs/codex-client/src/retry.rs#L43-L52) 加入上下 10% 的抖动，并按 [Responses 重试策略](https://github.com/openai/codex/blob/e5704dc1557174665ce8721e68004e06707ae34c/codex-rs/core/src/responses_retry.rs) 将等待限制在剩余时限内。每次 curl 建连上限 10 秒。采样层复用原模型和 Prompt，不会重复调用执行器。取消和超时覆盖请求及等待过程。日志只记录退出码、分类、次数和等待毫秒数。Pi 驱动保留 agent_end 的 willRetry 状态，auto_retry_start 期间仍忙，auto_retry_end 成功等待最终 agent_end，失败释放。

工具列表按只读、逐次确认、自动编辑、独立回答和剩余预算筛选。参考 [Pi 1.10.0 的 agent-loop.ts](https://github.com/earendil-works/pi/blob/v1.10.0/packages/agent/src/agent-loop.ts#L496-L656) 实现批次处理。Bridge 直接用 rig-core 0.47.2 的 ToolName 和 ToolDefinition 构建工具目录，每条模型消息中的请求逐项经过官方 tool::validate::validate 和 Rust 类型解码，错误项返回带原编号的失败回执。正常项继续执行。输出截断时整批不执行，可配对的调用全部标记失败。无法配对、编号重复或超过整轮上限的批次在执行前拒绝，格式纠错最多再请求两次，沿用原截止时间。

Docklet 沿用每轮工具预算，parallel 按子调用计费。只含独立本地读取的批次沿用三个读取线程的上限。涉及审批、会话目录或其他操作时整批串行。拒绝审批后同批剩余调用也按只读处理，停止或移交时放弃旧决策，追加指令会跳过尚未开始的调用。委派和记忆提案作为结束决策须单独提交。回放采用一条助手消息和依次对应的多条工具结果，压缩时整批切分。写入参数、未通过校验的参数不进入回放。模型建议的记忆仍需手机确认。

任务状态 answered 仅表示模型回复，checked 有成功查询记录，done 有操作成功记录或受管成员已回复。操作失败、拒绝写入、最后一次查询失败或未获成员回执时标记 failed。成员回复和执行回执均不能证明业务验收通过。任务提醒沿用 turn_completed 或 error。

### 任务恢复与周期执行

RelayClient 运行期间有一个独立计时线程。启动时只从登记目录的任务簿恢复，每五秒检查到期计划。停止 RelayClient 时关闭通道并等待调度线程退出。工作区仍限八个，按目录互斥。每个目录计划上限 16，执行历史上限 32。任务簿按目录名的摘要命名，后缀为 .tasks.pb。只保存目标、所选技能和权限、计划时间、轮次、分工、必要工具名和状态、助手结果。普通对话的目标和结果同样保存在近期任务中。文件限 1 MiB，以 0600 暂存、同步、替换。清空对话一并清理任务历史，保留定时计划。

按时区和首次本地钟点计算下一次执行，漏跑合并，工作日仅指周一至周五。修改前比较版本，触发前在目录锁内复核完整计划，推进或删除计划和登记本次运行同批写入，之后才能启动模型。使用独立的本轮对话视图，不继承早先会话摘要。计划只允许 read 和 review。read 拒绝派工和写操作。review 允许自动派工，原生执行者仍按自己的权限运行，Bridge 侧需确认的工具继续接受一次性审批。

重启后未追加指令的只读任务允许按相同轮次和任务编号从原目标重查一次。其他中断的执行记录标记 unknown，已开始但没确认结果的写操作保留问号。不会恢复先前批准、再次派工或接管已转出的原生会话。后续只读核对由用户单独发起。执行最终记录写盘失败时报告 task_save_failed。

提醒仅投递到声明支持的已认证连接。每个工作站保留最近 64 条任务最新状态，按连接独立游标发送。完成、失败或撤销会替换旧审批。重启后从最近一天任务回填，断线客户端重新握手后按事件编号去重。此链路不依赖 Relay 的明文通知控制帧，也不能在手机完全离线时即时唤醒设备。

### 会话与权限

Hello 在启用了 Pi 发现或存在显式候选模型、且本机 curl 可用时发布 `rig_v1`。已认证的手机使用帧 94 和 95，以已登记工作目录为键请求 `state/import_model/select_model/remove_model/send/suggest/promote/interrupt/remember/forget/clear/approve/reject/steer/stop`。任务记录、计划和提醒定位使用 `tasks/schedule/pause/resume/cancel/locate`。发起请求的轮次标识保留最近 128 个，重复发送返回同一目录的快照。推荐按目录另排慢请求队列，使用请求的 text 作为界面语言提示。已打开目录的状态轮询和停止、拒绝、暂停、取消、移交与中断不依赖模型配置。新请求和批准操作仍检查配置。

RemoteHandler 拥有最多 8 个目录，每目录同一时刻一轮。工作线程持有后端和目录状态，网络断开后可继续。推荐推理限 22 秒，规划和汇总各限 90 秒，取消或超时释放子进程。每轮最多三个任务，按顺序启动新的原生会话，运行可重叠。跟进一小时后停止观察，原生会话由 BridgeService 继续管理。可根据会话状态、末次回复预览和按需查询的资料汇总。审批和问答由手机打开原生会话处理。

每轮最多二十次工具调用，合计三个新会话，补派共享总预算。受管任务允许 list_agents、recall_memory、read_conversation、read_message、list_artifacts 和 read_artifact。工具输出仅存在于当前决策的上下文。自动协作可以读取同目录受管调用的用户和助手正文、助手关联的工作区产物，文件由后端登记的媒体句柄定位，只允许分段读取限长的文本格式。读取附件时模型不能提供实际路径、会话 ID 或媒体 ID。读取前后核对归属，移交变更版本并使旧决策失效。每次仅向 RigLine 追加 `tool` 或 `tool_error` 和工具名。独立回答与推荐拒绝工具调用。

移交和中断共用目录锁，校验轮次、会话、对话及存活状态。移交先原子保存工作目录的移交记录，再解除观察、清空预览并拒绝后续中断。移交期间废弃过期的汇总并重算。转出后模型只获得移交提示。目录快照至多 32 条消息和 24 条调用，进程重启后丢弃。记忆候选不回送模型，需用户确认。每个目录最多 64 条确认事实、64 条近期移交记录，本机明文存储，最多召回 8 条事实。模型服务自身可能保留请求，需单独管理。

### 工作区工具与审批

Bridge 在初始化远端 Rig 协调器时为已启用的用户逐段创建 `~/.rig/skills`，以 0700 创建缺失目录，不覆盖文件、不跟随符号链接。项目和通用目录不自动创建。个人根路径只取自工作站后端，未提供时仅访问项目，隔离测试和实测程序无需访问开发机的真实技能。

空闲 `state`、自动协作索引、计划、手动选择和工具读取共用来源顺序。依次在项目、`~/.rig`、`~/.agents` 下查找 `skills/<目录名>/SKILL.md`，同名取第一个可读取且非空的版本。普通文件工具权限不变。手机只收到名称和简介，`list_skills` 返回的个人路径保留波浪号，不包含实际主目录。扫描在目录锁外进行，最多查看 1500 项，排序后最多检查 96 个候选，累计有效文件达 4 MiB 或 48 个技能即停止。只提取首页闭合前言中的单行 description，最多 160 字符。自动协作先给模型合计至多 2048 字节的名称和说明，可再列出、分页读取。独立回答、旧策略和推荐不加载索引。

`send.skill` 非空时在接纳前重新读取首个 8192 字节以内的 UTF-8 页，回锁后检查重复轮次和 epoch。首读占一次工具预算，后续用 read_skill 和 next_offset 续读。首屏资料只交给本轮规划和汇总，对话只显示工具名。技能不能改变权限或替代审批。

手机以非空的 `RigResponse.tool_policy` 识别扩展能力。发送时必须指定工具策略，空值和未知策略均被拒绝。`read` 模式允许工作区浏览、字面搜索、读取文本与可用技能，拒绝派工、写入和程序执行。`review` 同时允许委派和需确认的操作。只有 `edit` 可以跳过文件编辑确认。工具通过 NOFOLLOW 逐段打开相对路径，文件限单硬链接普通文本，编写时在同目录暂存，审批后复核源内容再原子替换。外部程序并发修改仍可能在复核与替换之间发生，不能充当文件锁。

每次申请操作前写入 active_tool，审批快照额外提供 approval_id 与 approval_preview。审批限时 180 秒，在目录锁内核对轮次及未消费的随机编号，决定后清空预览。断线不隐式同意。移交、停止使旧批准和在途观察失效。追加指令最多六次，打断当前模型推理，已运行的工具执行完后才读取新指令。按模型窗口估计值分别压缩较早的对话和工具结果。并行查询至多三项，只允许目录、文件、搜索和技能读取，每项占一次预算。

Shell 和固定 Git 命令、已配置的 MCP stdio 服务及对已有 Agent 的跟进始终需批准。程序以 Bridge 账户从当前目录启动，环境变量清空后只设置固定路径与必要选项，无系统沙箱。限时 60 秒，MCP 为 30 秒。MCP 只接受主机 `DOCKLET_RIG_MCP` 预设的绝对程序路径，限制为 12 个服务，使用 2025-06-18 版的初始化、单页工具列表和调用。跟进原会话按本次决策分配的短编号定位，限空闲且仍受管的原始会话，等待至多五分钟。停止协调不会撤销已执行的写入或主动终止已派发的会话。

### Rig 的工作记忆、项目记忆和任务控制

`context.rs` 在内存中按轮次记录公开对话，直接调用 `rig-memory 0.47.2` 的 estimate_message_tokens、should_compact、find_cut_point 和 summary_request。默认窗口 32768，预留 16384，小窗口最多预留一半。近期保留目标为 20000，受扣除其他输入后的剩余空间限制。按 Rig 的 UTF-16 规则估计，非模型实际分词。完整轮次和工具请求及响应各自作为不可拆的切分单元，当前轮次受到保护。对话摘要与本次决策的工具摘要独立。超出预算或达到本地 32 轮上限时生成增量摘要。对话每组作为一条 Rig 文本消息。工具批次使用配对的助手调用消息与工具结果消息，估算、压缩和下轮请求共享同一组 Arc<Message>，仅超长预览重新构造。若临界组超出可用预算则整体折叠，至少保留最新组。Rig 模型直接接收官方系统提示词和摘要请求文本，只接受带二级标题的摘要正文，限制为 4096 UTF-8 字节。摘要结果只接受纯文本回复，不能派工或批准操作。若单项观察超过模型预算，在推理输入里用带截断标识的预览代替。摘要和反思均在释放目录锁后调用现有模型，控制版本和追加指令序号用于中断过期推理。

`memory.rs` 按工作区加载和原子保存 [docklet-hindsight](../crates/hindsight/README.md) 的 MemoryBank，在同一层保留旧版 transfers 字段。`hindsight.rs` 负责通过 Rig 调用反思模型。旧文件中的移交标识用于初始化独立台账。旧版缺少 stamps 的记录视作确认时间未知的事实。原文件损坏时不覆盖它。每个目录最多 64 条确认记录，加载、写入和忘记时从原文重建内存索引，归纳在原有 stamps 中增加可选的 source_fact_ids，普通记录保持旧格式。

`crates/hindsight/src/index.rs` 按 Hindsight 1.4.1 的 RRF 模式融合 384 维 BGE 稠密向量、BM25、实体图和可选时间候选，最多返回 8 条。实体图按中英文规则提取关系，以共享实体在记录间广度优先扩展两跳，跳过关联超过 8 条的中间实体。路径只作为线索，保留实体和经过的原始证据。检索无需模型服务。reflect_memory 将证据交给 Rig 模型核对，推理限时 15 秒，失败回退原证据，不自动持久化反思结论。

[本地编码器](../crates/hindsight/assets/README.md) 在查询和文档两侧使用同一个 BGE 模型和分词器。按 Hindsight 1.4.1 默认值，语义检索及向量图谱入口均要求相似度至少 0.3。本地实体图仍按原先的图谱种子数和两跳上限扩展。保留从查询实体出发的路径，避免向量命中较远节点后丢失其中间证据。工具能获取仅语义命中的事实。对话自动带入的记忆额外要求有词法、从查询实体可追溯的图谱路径或明确日期，避免低门槛下无关向量直接进入提示。相似度只衡量模型表征，不能确认事实相关性。

首次用到时惰性计算当前目录中通过范围筛选的向量。修改记忆时只复用同一目录中完全相同的原文。当前轮次在房间锁内取得快照，锁外执行推理，返回时检查 epoch，规划与反思同时检查追加指令版本。计算中的单句不抢占，停止或变化后丢弃失效结果。

`ranking.rs` 按语义、关键词、图谱、时间的顺序，给每路第 r 名加上 1/(60+r)，r 从 1 开始。同分按首次出现顺序保留。无时间约束时不添加时间路。合并后最多取 300 个候选，按上游 `reranking="rrf"` 先从名次映射到 1.0 至 0.1，再乘以新旧程度、时间接近度和归纳来源数量的修正系数。线性衰减窗口 365 天，缺失信号中性。保留本地词法和图谱候选的生成方式，去掉精确短语、标识符和路径长度的额外融合加分。

`coverage.rs` 为显式时间窗按类型分别选择时间入口，事件或确认时间在窗内且相似度至少 0.1 才参与。每类取相似度最高的 60 条，按时间分成 8 桶，逐层按相似度取最多 10 条。事件时间优先计算接近度。未命中时间路的事实仍可从其余路径返回。空文本配严格范围、仅凭明确日期检索保留本地行为。

recall_memory 和 reflect_memory 支持 Unix 秒范围 `[since, until)`，范围内可使用空查询。未传范围时可按明确日期、今天或昨天召回当天记录。使用 UTC，优先取事实原文首个明确日期的零点，缺失时使用确认时间。指定范围后，时间未知或范围外的记录不能作为结果或中间证据。

`agent_state.rs` 保存受管调用、轮次去重、控制版本、审批决定和停止标志。手机快照复制任务状态。已移交标识从同目录 `*.transfers.json` 加载。首次移交时将原有标识与新增标识一起原子保存。项目记忆文件损坏时，已有的独立移交记录仍然可读写。对话行清理、工具折叠与任务淘汰分开，最多 24 个任务，优先回收非活动任务。新话题清空受管列表和工作记忆。重启仅加载确认记忆和移交标识，不从模型摘要推导权限。

#### Rig 记忆工具的输入与输出

`retention.rs` 将确认卡的来源和上下文压缩分开保存。自研库在相同决策版本和相同输入下复用一次检索视图，输入改变或工作区状态更新后重建。模型的最终回复可以同时携带 `facts`，每轮最多展示三张卡片。新格式的 world 必须来自本次用户消息的原句，experience 要求本轮有已完成的调用且没有移交，observation 要求本次视图中 2 到 8 条原始证据的不同编号。旧模型仍可返回单条 memory。卡片只在内存中存在，与手机手动添加共用逐条确认入口。

确认时再次在本库核对归纳的来源，禁止归纳互相引用。忘记原文同时删除依赖它的归纳及相关候选，先原子保存成功再交换内存快照。来源校验仅能证实编号和范围，无法替用户判断归纳内容是否成立。

按 [Recall](https://hindsight.ai/oss/developer/api/recall) 和 [Reflect](https://hindsight.ai/oss/developer/api/reflect) 文档对齐常用字段。手机仍用 `remember` 确认单条记忆，模型无法指定其他项目、批量写入或绕过确认。没有开放 Hindsight HTTP 服务。下例为模型提交给 Bridge 的工具请求。

```json
{"name":"recall_memory","query":"Orion","types":["world"],"max_tokens":256,"temporal_window":{"start":"2025-03-10T00:00:00Z","end":"2025-03-10T23:59:59Z"}}
```

- 返回对象中的 `results` 为有序数组。每条结果带 `id`、`text`、`type`、`entities`、`occurred_start`、`mentioned_at` 以及本地检索证据。编号取原文 SHA-256 的前 16 字节并做 URL 安全编码，只在对应项目中解释。未知日期、上下文、标签或元数据返回空值或空集合。
- `types` 可选 `world`、`experience` 和 `observation`，筛选同时约束图谱的中间证据。归纳额外返回 `source_fact_ids` 与 `proof_count`。只含标点或表情的查询返回空列表。
- `max_tokens` 默认 4096。按正文每 3 个 UTF-8 字节估算一个 Token。零预算返回空列表，正预算逐条跳过放不下的事实，仅当全部超限时保留完整首条。最多返回 8 条。路径等元数据另受工具上下文预算约束。
- `query_timestamp` 为相对日期和时间排序提供基准。可传 ISO 日期或带时分秒的时间，支持 Z 和 ±HH:MM 偏移，无时区视为 UTC。时间精度为秒。`temporal_window` 的 start、end 含两端，用于额外召回和排序，保留其他途径命中的窗外事实。严格过滤使用 Docklet 的 since、until。
- `reflect_memory` 接受 query、since、until 和 `include_facts`。返回 `text` 及兼容字段 `reflection`、`evidence`。模型用 done.answer、answer_found、memory_ids、observation_ids 提交答案，也兼容旧的 reply、从 1 开始的 citations，Bridge 去重并从原文构造 `based_on.memories`。缺少必需引用、引用越界、模型失败或无证据时返回空 text，保留可用的 evidence。首轮可直接回答。允许在原时间范围内补查事实或归纳，或按归纳中的来源编号展开原文。最多 10 轮共享 15 秒，重复查询或无新增证据时下一轮只收答案。

## 连接、会话和内存

BridgeService 持有 Agent。RemoteConnection 析构时释放该连接的订阅队列、终端附着和应答通道，清除设备的序号跟踪。Relay 重新连接时沿用同一个后端。重新握手后按会话和 after_seq 订阅，先取运行状态，再接收缺失的消息和待答请求。超出可补发窗口时仍沿用 Reset 和分页恢复流程。Bridge 自身退出会关闭进程管道。

运行时把消息部件直接交给会话历史。只有活跃的正文订阅需要一份共享广播事件。通知订阅不复制消息正文。列表预览用 UTF-8 分片清理链接，按字符上限折叠空白。内存附件只复制请求区间，文件附件在锁外读取和计算摘要。会话、订阅和附件预算不变。

## 原生标题与回复预览

Codex 的原生名称和对话文件可以独立更新。每次生成历史列表时，在当前 Codex 的 sessions 目录旁查找原生索引，仅读取已解析的最多 250 个会话。优先按 id 和 cwd 匹配 state_5.sqlite 的 threads.name，无名称时保留 rollout 的有效请求。没有匹配记录、缺少表字段或数据库不可用时，采用 session_index.jsonl 末尾最多 512 KiB 内同一 id 的最后一个 thread_name。名称不写回文件摘要缓存，也不改变历史排序或消息序号。列表本身保留两秒缓存。

已指定的会话标题优先。Codex 读取启动或恢复响应中的 thread.name 和 thread/name/updated，ACP 使用 session_info_update。缺少名称时采用首条有效用户请求。Claude 历史依次使用自定义标题、自动标题、summary 和用户请求。Codex 的 commentary 留在时间线，回复预览使用非过程回复。没有阶段标记的 Agent 仍按已提交的助手文本预览。无需新增协议字段或模型请求。

## 2026-12-23　macOS 投屏开发预览

Linux 继续使用内置工作进程。macOS 将应用包 Contents/MacOS/sidekick-bridge 同目录的 Docklet 作为工作进程，仅在固定路径存在可执行文件且非符号链接时公布投屏能力。握手和启动共用路径解析，不从 PATH 搜索。复用已有匿名管道、独占租约、心跳和子进程退出机制。每次在本机确认，live 返回 remembered=false。未授予控制时，对请求控制的手机打开 input-0 通道，丢弃所有输入。

## 2026-12-23　Bridge 平台边界

Relay 仅面向 Linux。Bridge 的主机名、进程元数据和终端后端从 `src/platform/mod.rs` 选择。Linux 通过 `linux/process.rs` 读取工作目录、后代进程和打开文件，调用方只按文件名匹配会话。终端启动在 `linux/terminal.rs`，流量、窗口尺寸和关闭逻辑留在 pty_stream。握手和实际请求使用相同的能力判断。其他 Unix 平台缺少后端时不声明终端流或投屏，不主动查询 Linux 进程目录。

Linux 投屏工作进程位于 `src/desktop/`。capture 持有 Portal 会话、剪贴板订阅和 PipeWire 文件描述符。encoder 按输出厂商选择探测顺序，每条路径等待总线事件最多 3 秒。stream 在预热后接管唯一一次 WebRTC 协商，transport 负责帧调度和码率控制。父进程只传递长度受限的缓存标识，工作进程按当前输出和有效编码器检查缓存。

硬编管线在发送 offer 前准备失败且具备软件编码组件时，销毁旧管线，沿用本次授权为每个来源重新打开连接，尝试一次 VP8。每次等待 RTP 格式最多 10 秒。切换前不消耗控制通道，不发送旧路径或旧候选。仅成功预热的路径可进入协商，协商开始后不再切换。父进程关闭输入时沿用工作进程退出机制。va-system 使用主机缩放和转色，将 NV12 帧送入 vah264enc，不需要 vapostproc。混合输出记为 unknown，不保证同类多卡机器的实际编码设备。

## 2026-12-23　Bridge 独立运行

原生会话握手后在 Bridge 数据目录的 runtime/ 下按 SID 原子保存初始绑定，随后在编号变化和关闭时更新。终端沿用根目录记录，只按实际 tmux 列表中的 SID 取绑定。没有 tmux 时直接列出原生会话。恢复时排除已校验的 Pi 接管来源，拒绝同一工具和对话的其他活动终端。原生切终端期间保留启动占位直到终端记录落盘。

默认不访问编辑器注册表和 socket。仅当 nvim_enabled 为 true 且 nvim 可执行时公布 open_in_nvim 能力。启用时优先按显式 state_dir 查注册表，未配置时使用插件的 XDG 状态目录。关闭时即使旧客户端直接请求也只返回 opened=false，仍检查工作区。保留现有帧号。

## 2026-12-22　降低投屏开销

按输出选择探测顺序。每次成功连接和正常结束 H.264 请求的直播时刷新已通过实测的路径时间，五分钟内重连省去合成探测，不保留采集、驱动上下文或休眠阻止。CPU 可读帧先查最近变化的 4 KiB，再分 32 KiB 块精确判重，发生变化时定位到 4 KiB。多屏 VA 在每路导入前先限到 30 帧。VP8 实时编码用一个线程，采用屏幕共享静态阈值 100。

## 2026-12-22　编码器预热

从采集启动到 WebRTC 输入端出现 RTP 格式前允许连续编码，最多 10 秒，缩放队列仍只保留一帧。格式确定后暂停输入直到直连成功，协商期间始终拦截媒体包。连接成功请求新关键帧并恢复正常调度。

## 2026-12-22　投屏授权和画面准备

一个投屏工作进程的 CreateSession、SelectDevices、SelectSources、Start 和 Inhibit 使用各自的 handle_token。Portal Start 返回有效来源后，工作进程在打开 PipeWire 前报告 preparing 和来源数。v5 的 waiting 回复用 source_count 为 0 表示尚未收到有效来源，1 至 4 表示已授权、正在准备视频。offer 到达前仍暂存 ICE。该阶段不会提前开启输入。

## 2026-12-22　核显多屏验证

VA 多屏在选择器之前按来源分别导入、转色和缩放，避免不同尺寸共享导入缓冲池。根据当前采集源的原始尺寸调整输出，所有来源共用一个编码器，单屏路径不增加处理步骤。

## 2026-12-22　投屏 v5

Android 和 Bridge 同步使用 desktop_preview_v5。沿用帧 92 和 93，双方在 BUNDLE 的第 0 条媒体线上增量交换 ICE，不等待全部收集完成。每端最多 32 个，每条最多 1024 字节，拒绝控制字符。Android 在 answer 或 poll 中捎带，工作进程可在 offer 前报告候选，Bridge 暂存至 offer 后交付。候选和 SDP 均不可记录。等待授权或连接期间，wait 最长 3 秒，每条配对连接最多挂起一项。工作进程通知现有路由循环返回响应，等待不占用分发线程。播放后每 4 秒一次保活，交互立即发送。

Bridge 在进程内缓存一条已连通的编码路径 5 分钟，失败清空。每次启动读取 Linux DRM 已连接输出，优先看 enabled，全部息屏时看 connected。支持 H.264 时，NVIDIA 路径依次尝试 CUDA 缩放加 NVENC、普通 NVENC，VA 路径依次尝试 VA H.264、VA 低功耗 H.264 和 va-system。AMD 输出先试 VA，其余输出先试 NVIDIA。缓存仅免除对应路径自身的合成探测，仍先检查更高优先级路径。全部失败后使用 VP8。缓存按 nvidia、amd、intel、unknown 四类隔离。desktop-status 的 display_gpu 表示输出推断，不能保证特定 Portal 来源或同类多卡的实际设备。当前连接切屏仍复用编码器。使用 vapostproc 的 VA 路径允许协商 DMA-BUF、VA 表面或普通内存，缩放后使用 NV12 VA 表面。受驱动和 PipeWire 输出限制，不保证全程零拷贝。多屏时先激活目标再暂停上一条输入。采样发现画面变化时避免整帧比较，否则先检查最近变化的 4 KiB 区域，仅完整一致才跳帧。RTCP 统计至多一个请求在途，起步或低码率时以 400 毫秒为目标间隔，正常为 1 秒，重复报告不调速。

## 2026-12-22　投屏锁屏提示和重连

恢复请求使用 resume 或 resume_interact，分别要求当前配对设备已有只读或键鼠令牌。缺少对应授权时拒绝，不自动申请另一种权限。旧连接的 poll 仍会被拒绝。新连接必须重新握手并使用新的预览 token。

WebRTC 已连接后出现 Disconnected 可等待 8 秒，恢复 Connected 后重新计时，Closed 或 Failed 立即结束并报告 interrupted。原有控制连接释放、心跳超时和停止规则仍然生效。真实预览连接成功后由工作进程向 Portal Inhibit 请求 Suspend 和 Idle 抑制，允许系统拒绝，工作进程退出即释放。合成测试不请求抑制。

工作进程创建 Portal 会话前只读查询 GNOME ScreenSaver.GetActive，查询失败仍交由 Portal 决定。Start 成功后立即保存下一次授权，避免媒体初始化失败丢失恢复机会。

启用 desktop-preview 的 Linux Bridge 支持本地命令 `sidekick-bridge desktop-status`。它只读查询 GNOME 屏保、DRM 已连接输出的 DPMS 和 Portal 总线名称的所有者。任一已连接输出通电时报告 on，全部明确关闭时报告 off，没有可靠读数时报告 unknown。屏保活动可能早于锁定，Portal 进程在线也不等于本次捕获已获授权。供电状态仅用于诊断，不影响投屏策略。命令不读取令牌或屏幕像素，不请求共享，不启动服务。

## 2026-12-21　Linux 屏幕预览与键鼠控制

启用 desktop-preview 的 Linux Bridge 在 Hello 声明 desktop_preview_v5。配对连接使用帧 92 和 93 传输 start、interact、resume、resume_interact、wait、poll、answer、stop、forget。每次交互绑定当前连接和不超过 64 字节的随机 token。offer 和 answer 各限 32 KiB，只传一个视频轨道，禁止将 SDP 写入会话、历史或日志。Relay 只承载加密信令。旧进程尚未释放时返回 busy。状态依次为 waiting、offer、connecting、live，停止返回 stopped，失败走协议错误。

Bridge 全局只允许一路，按需执行自身 desktop-preview-worker，标准流传递协商数据。首次授权限时，Portal 请求 1 到 4 个屏幕或窗口，将指针嵌入视频，不申请音频。start 只申请画面，手机默认使用 interact。来源控制流只发选择序号、可选数量和是否已记住。各路输入直接接选择器，只有选中画面进入单路编码。poll 可携带从 1 开始的来源序号，工作线程收到指令即切换并请求关键帧，约两帧后按新尺寸重新适配。PipeWire 通过授权文件描述符提供画面，GStreamer 按来源比例输出长边至多 1280、短边至多 720 的视频，最高每秒 30 帧。没有 STUN 或 TURN 服务器，要求对端地址可达。停止、连接释放、父进程管道关闭或 12 秒心跳超时均结束本次采集。连接结束后的自动恢复须满足上述授权条件。

设备已有固定公钥时，按会话类型申请系统的持久许可。只读使用 ScreenCast v4 以上的 SelectSources，键鼠和画面组合授权仅使用 RemoteDesktop v2 以上的 SelectDevices。仅在 Portal 授予并返回令牌时，在固定设备文件同目录保存 0600 的单次恢复令牌，按设备标识、固定公钥和授权类型隔离。恢复前删除旧文件，成功后按系统响应轮换。令牌不经 Relay 或手机传递。重新选择会舍弃上次记录，忘记并结束会删除本机两类令牌并停止采集。显示器消失或权限撤销时由 Portal 再次询问。

interact 在点击投屏时申请或恢复 RemoteDesktop 的 KEYBOARD 和 POINTER 权限，合并 ScreenCast 来源选择，在同一次 Start 之前请求可选的 Clipboard 接口。仅查看时不开放数据通道。组合模式使用一个有序的 WebRTC 数据通道，标签 input-N 中 N 的低三位分别表示实际授予的键盘、鼠标及写入剪贴板能力。手机本地切换手势和输入焦点，不重新申请授权。鼠标可移出共享区域。新增权限需要系统同意，仍沿用旧的只读模式令牌，组合令牌与此前鼠标令牌隔离。

输入与信令分离。每条 k 指令携带修饰键位集和受限的 XKB 键值，按下后反向释放。t 携带最多 256 字节的 UTF-8 文本，按 Unicode 键值提交，应用及桌面布局决定字符支持范围。p 仅用于主动粘贴，最多 4096 字节，覆盖电脑剪贴板文本并发出 Ctrl+V，15 秒后拒绝继续提供文本。禁止读取电脑剪贴板。鼠标与按键共用顺序队列，最多 64 条，溢出或等待超过 250 毫秒关闭通道，拖拽空闲 3 秒松开左键。

手机用 live 状态的 poll 上报 video_profile，不能与切屏合并。0 保持原设置，1 至 4 依次为 720p、540p、360p、360p 温控，最高码率依次为 5000、2200、1100、640 kbps，最高帧率为 30、30、15、10。网络调节可以继续降低上限。

请求的 h264 字段仅在 start 或 control 生效。接收端兼容时在等待 Portal 选择期间并行使用一帧合成画面探测硬件编码器。探测 NVIDIA 时优先验证 CUDA 上传、缩放和 NV12 转色到 NVENC 的显存链路，不支持时单独探测主机缩放与 NVENC。成功后启用 H.264 受限基线、零重排，va-system 保留驱动默认码率控制模式，其余路径请求低延迟 CBR。缺少硬件、驱动失败或接收端不支持 H.264 时走 VP8。RTP 的 MTU 设为 1150 字节，启用 NACK。协商阶段按需编码多帧确定格式，WebRTC 输入端放行格式事件并丢弃协商用的 RTP 缓冲区和缓冲区列表。连接成功时撤销拦截，请求新关键帧，再开放实时帧。编码前的单帧队列放在缩放和判重之后，满时用最新的 720p 原始帧替换旧帧。系统内存或普通 fd 的单平面帧先做稀疏采样，连续变化时释放参考帧。采样相同还要验证完整内容或同一份只读数据。单份参考上限为 16 MiB，超限、多段或显存输入改在缩放后比较。显存不可直接读取时不回读判重。确认相同的画面每秒最多编码一次，变化时恢复。PipeWire 以 1 秒为间隔保留静态刷新，并协商至少 4 个缓冲区。NVENC 优先沿用兼容的 RGB 或 NV12 格式。不会在压缩后任意丢弃参考帧。

发送端每秒读取 RTCP，根据报告最高序号去重并忽略过期报告，支持序号回绕。码率从 1400 kbps 起步，限制在 350 到 5000 kbps。开播时每两个不同的低丢包低排队报告提升 400 kbps，到 2200 kbps 结束快速提升。丢包达到 1% 或排队延迟达到 15 ms 时立即退出快速提升，本次连接不再重新进入。丢包比例达到 2.5% 或往返延迟较基线增加 120 ms 时减至 82%，达到 8% 或增加 250 ms 时减至 60%。退出快速提升后连续三次低丢包低排队延迟才上调。低于 1400 或 700 kbps 时帧率分别限制在约 15 或 10 帧每秒。

最近四个不同的 RTCP 报告按顺序拟合往返时间斜率。如果三个间隔内延迟持续增加，斜率至少为每报告 15 ms，且当前值比基线高至少 60 ms，提前按中度拥堵降速。该策略不依赖额外的客户端统计上报。

每个可读原始帧分散采样 256 个字节。至少四处差值超过 8 算一帧明显变化，每秒至少四帧明显变化才视为持续运动。采样结果只用于快速判异和分辨率选择，仍需完整比对或共享同一只读缓冲区才能按静帧跳过。无法判定时优先保留原分辨率。

持续运动时，目标码率低于 1200 kbps 降为 960 × 540，低于 650 kbps 降为 640 × 360。分别恢复到 950 和 1650 kbps 后允许回升至 540p 和 720p。停止运动时优先回到 1280 × 720，不要求网络先恢复。每次切换需要连续两次相同选择。GStreamer 在现有视频轨上重新协商原始帧尺寸，不重建配对连接，不重新申请桌面权限。

## 2026-12-20　Pi/OMP 单轮错误

message_end 的 aborted、error 与 errorMessage 保留部分回复并写入系统提示。无编号失败响应只提示本次请求失败。agent_end 更新忙闲状态，读循环继续处理重试与后续输入。子进程 EOF 仍触发关闭。

## 2026-12-19　ACP 空闲快照

Agy、OpenCode、Devin 和 Grok 的 session/update 没有轮次编号。握手完成或本轮结束后，直到下一次 session/prompt 才重新开放主轮次的草稿。迟到的工具更新仍可补充历史和后台任务，不能启动主轮次。普通及通知订阅在会话锁内同时检查运行状态和草稿标记，空闲时不回放活跃草稿。停止请求仍等待本轮响应，不提前放行队列。

## 2026-12-19　多 Agent 后台任务

Claude 的 task_started、task_progress、task_notification 复用已结束的 background_task_state 工具快照，输入只传 taskId、callId、state。同一任务同一状态在同一轮合并，不启动草稿。Pi/OMP 的委派工具收到 tool_execution_end 后在工具结果中附加 sidekickExecutionEnded。ACP 根据明确的工具名、subagent_type 或 TaskId 与 Action 识别任务，保留已有文本和白名单内的任务标识与状态。未变更帧定义。

## 文件树标识

DirEntry.is_git_repo 仅检查工作区内已解析目录的直接 .git 文件或目录，不跟随该标记的符号链接。Git 状态沿用工作区上下文。

## 2026-12-18　会话分支与子任务

StartSessionRequest 新增独立 fork 目标，旧 Bridge 缺少目标时拒绝启动。仅 Codex 支持。先按历史恢复规则验证工作区、可恢复性并读取有界历史，再以新实例调用 thread/fork。拒绝空编号和原编号，确认后才以新编号填充消息。失败时不回退到恢复父会话。

collabAgentToolCall 保存接收者和状态，不拷贝子任务返回正文。subAgentActivity 单独记录，不产生主轮次草稿。已结束轮次的迟到工具通知不能再次启动草稿。

## 2026-12-18　交互请求时限与撤销

Codex 的 autoResolutionMs 与 Pi / OMP 的 timeout 仅在正整数毫秒且加法不溢出时生效。Bridge 将首次接收时计算的绝对截止时间写入 RuntimeRequest.detail JSON 的 sidekickDeadlineMs，重连沿用原值。isBlocking 独立决定是否等待用户。Claude 的 control_cancel_request 和 Codex 的 serverRequest/resolved 均结束对应请求。没有时限的请求不推断截止时间。

共享定时线程最多保留 256 条记录，入口队列容量 64。到期时在回复锁内校验请求编号和截止时间。队列满时仍在提交路径检查截止时间。Android 根据设备时钟显示剩余时间，最终以 Bridge 和 Agent 为准。

## 2026-12-18　模型切换

按会话与精确模型编号记录有界的窗口容量。切换后不迁移计数。原生切换响应优先于模型目录，只有容量而用量未知时百分比为 -1。Pi 重新读取档位，ACP 通过配置选项声明档位。


## Agy 模型恢复

ACP 切换过程中同步收到 config_option_update，明确推送目标模型且成功回包仍带切换前的旧值时，保留该会话已确认的目标值。明确拒绝仍返回失败。agy 在本轮输出或 RPC 错误中报告执行器找不到模型键时，将当前型号标为需要再次确认。用户可主动选择同名模型，Bridge 会实际请求切换。禁止自动切换到其他模型、重发原问题或重启 Agent。

恢复握手以当前 ACP 返回值和推送为准。仅当模型缺失时，从同一会话已校验的恢复窗口逆序读取最近一条带模型的助手消息。用户主动选择与历史相同的模型时也要向 Agent 请求确认。历史值代表上次使用的模型，不能证明之后没有通过其他客户端切换。模型不同、已有档位或历史档位不在实时可选范围时不回填档位。新建会话不使用历史模型。

缺少可选模型时，启动和读取配置可触发同一 Bridge 内的单次后台 agy models 查询。只持有等待会话的弱引用，不阻塞输入，不发送会话内容。查询超时 12 秒，强制退出宽限 1 秒，读取不超过 64 KiB，有效目录上限 256 项。成功复用 120 秒，失败后 30 秒内不再查询。备用列表可在有效期结束后的配置读取时更新，更新失败保留会话原有列表。收到原生目录后停止使用备用列表，不默认选中第一项。原生目录未列出的 MODEL_PLACEHOLDER_ 前缀内部键不能覆盖有效型号或确认选择。按 ACP 的模型选项按族显示，直接设置模型时使用 CLI 的完整编号。

## Grok 命令发现

先检查当前用户的 ~/.grok/bin/grok 和 ~/.grok/bin/agent，再查 PATH 中的 grok 及能确认归属的 agent 链接。针对 agent，要求目标为 grok、官方目录中的 bin/agent 或 downloads/grok-*。仅做文件系统检查，不执行未知命令。这是路径识别，不验证软件发布签名。ACP 两种入口都使用 agent stdio 子命令。

本文件决定 Rust 实验分支的应用协议和目录边界。旧审查记录描述问题来源，实际交付状态见 [进度](progress.md)。HTTP 路径、Relay L1 注册、Noise 密钥与 L2 密文路由独立演进。禁止在生产连接上试切协议。

## ACP 运行中追加输入

四个 ACP 入口在初始化时声明 `clientCapabilities.elicitation.form`。Bridge 将 `elicitation/create` 的扁平字符串、枚举和枚举数组映射为现有提问卡。单选传回选项值，多选传回数组，agy 的同名 `_other` 字段用于自定义回答。每个会话最多同时保留 16 个表单，每份最多 64 个字段，每题最多 128 个选项。按原始 JSON-RPC 编号和类型回复，提交成功或回合结束后撤下卡片。无法表示的字段或 URL 请求明确拒绝。普通文本不推断为提问，工具调用记录本身不会触发第二张卡。

停止在输入锁内发出一次 `session/cancel` 并撤销待答请求。等待期间不接受新输入。匹配的回合结束会解除计时并保留进程。2 秒后仍没有该轮的结束回执时，Bridge 核对回合编号和取消状态，关闭该会话的 ACP 进程组。终止进程仍需时间，用户可从历史恢复。超时从 Bridge 处理停止请求时起算，不包含手机网络耗时。

Bridge 的 Hello 能力 `input_delivery_v1` 表示原生会话支持 InputRequest.delivery（字段 4）。空字符串保留旧行为，steer 请求原生插话，queue 等轮末。终端不接受这两个值。SessionConfig.supports_steer 表示当前驱动有明确的插话接口。Codex 使用 turn/steer，Pi 与 OMP 通过 streamingBehavior 区分 steer 和 followUp。Claude 直接写入普通 user 消息，处理时机由 CLI 决定。Codex 与 Claude 的显式队列由 AgentSession 持有，收到轮末后在输入锁内逐条交接，读线程不等待 RPC。停止和关闭时退还待发原文，未知送达不自动重发。

ACP 初始化显式声明 `_meta.steering.supported=true` 时使用 `_session/steering`。扩展回执不推进队列，非 injected 结果提示用户核对。未声明该字段的 [Agy](https://antigravity.google/docs/ide/extensions/acp/) 在 agentInfo.version 为 1.5 及以上的 1.x 版本时使用重叠 session/prompt。按请求编号等待整组回执，保留工具记录，忽略重复回执。插话的位置代表提交顺序，不表示模型已读。最多 16 条在途插话。审批、表单或停止期间拒绝插话，不发 session/cancel 模拟插话。

未确认原生插话能力的 ACP、旧客户端和显式排队请求继续串行发送。Bridge 每个会话的待发队列最多 16 条、合计 256 KiB，停止期间拒绝新增，进程重启不保留队列。Pi 与 OMP 使用原生队列，由 CLI 管理。

首次请求成功写入管道后，Bridge 在释放输入锁前推送运行状态和开始时间。此时不提交用户消息，仍等有效更新、审批或匹配的请求结果。排队输入不重置计时，队列清空时回到空闲。进程关闭后丢弃迟到的活动更新。

## 历史回收和流式调度

实时消息超过 10,000 条或 32 MiB 时，单会话保留最近消息及用户消息的序号，释放正文，通知客户端从历史分页读取。重新订阅同样发送 Reset。已有读取者可以继续使用手中的快照。超限时仍可能存在订阅队列、外部读取者和分配器保留的内存，正文计数不等于进程驻留内存。

每个历史注册表首次读取时按需启动一个弱引用清理线程，每 90 秒检查一次。单份正文空闲满 90 秒可回收。整个缓存组空闲满 90 秒且无人读取时同时释放列表和摘要并退出线程。一般回收时间为最后访问后 90 至 180 秒。下次从原始历史和磁盘摘要索引重建。

订阅队列在分配传输序号之前合并相邻、同轮次同模型同状态的活动草稿。常规保留首段和最新段，队列已有 32 项时允许覆盖同类尾段。消息和结束帧形成边界。多个驱动共享按截止时间唤醒的定时器，连续片段只等待 40 毫秒窗口的剩余时间。

## 为什么更改

中断时发送方构造 V3，生成器仍只接受版本 2。启动目标在调用方与生成代码里名称不同。当前审批接口只传字符串，ACP 甚至会把未知决策替换为唯一可选项。必须保证非法输入在触发进程或写入前失败。

## 协议决策

沿用 protobuf 包名和文件路径，避免把语言命名空间当作协商字段。应用版本只取 Frame.version，必须为 3。首个请求是 Hello，必须声明 chat_identity_v2，表示消息身份规则。握手成功前禁止读取历史和执行操作。重复 Hello、倒退或重复请求号均拒绝。握手失败允许用更大的请求号重试。断线后创建新的连接状态。

| 方向 | id | reply_to | 处理 |
|---|---|---|---|
| App 请求 | 正数递增 | 0 | 先验证再执行，同连接拒绝重放 |
| Bridge 响应 | 正数 | 请求号 | Ack 只表示对应操作已成功 |
| Bridge 会话事件 | 0 | 0 | 按连接和会话递增 event_seq |
| App 单向 Presence | 0 | 0 | 不占请求号 |

消息 seq 属于 conversation_id。草稿 revision 属于 turn_id。重连清除事件水位，按已提交消息 seq 续订。出现缺口先补历史，禁止自动重发用户输入。同一请求跨连接没有恰好一次保证。

| 请求 | 必填分支 | 错误与恢复 |
|---|---|---|
| GetMessages | cursor 为 after_seq 或 before_seq。before_seq 为 0 表示首屏 | 返回 latest_seq 和 reset_reason。游标超过最新位置时丢弃旧水位重新取首屏 |
| StartSession | target 为 native、attach_existing 或 pty。尺寸仅在 pty 内，行列各限 1 到 1000，暂只启动新终端 | 挂接要求工具、规范工作区、对话同时匹配且只有一个活跃实例。找不到时禁止自动新建 |
| RespondRuntimeRequest | response 为 approval、answers 或 cancel | 按 session_id 和 request_id 取待处理项，检查问题和允许选项，写入成功才结清。取消仅作用于一个请求 |

为防止两个互斥动作被不同解码器解释成不同结果，Bridge 在解码时拒绝同一请求中重复出现的 oneof 字段。缺少必填分支返回 INVALID_ARGUMENT。未实现的后端返回 UNSUPPORTED。失败响应不得泄露路径、令牌、原始问题或答案。保留已删除字段号。协议源是 proto/sidekick/v1/remote.proto，通过 make gen-frames 生成。App 在独立分支从同一源生成绑定，先完成 Hello 再恢复订阅。

## 目录和所有权

| 目录或文件 | 负责 | 依赖限制 |
|---|---|---|
| src/frames.rs 与 frames/validation.rs | 生成的编解码和手写的应用校验 | 禁止依赖网络、进程或 Bridge |
| src/relayclient | 限长、压缩、Noise、重连 | 传入解密后的帧，单写者发送，不保存业务状态 |
| src/bridge/remote_handler.rs | 请求映射与错误转换 | 通过后端接口调用服务，禁止直接操作子进程 |
| src/bridge/remote_handler/connection.rs | 握手、请求水位、按会话管理订阅 | 每条连接独占，断开释放所有订阅 |
| src/bridge/remote_handler/subscription.rs | 过滤、事件身份与有界配额 | 只合并同轮草稿，关闭和异常需向调用方报告 |
| src/bridge/service.rs | 工作区授权、选取实例、Agent 生命周期 | 取出句柄后释放全局表锁，再执行 I/O |
| src/runtime/response.rs 与各驱动 | 问题建模、校验、生成 Provider 响应 | 不持有连接引用，禁止推测审批选项 |
| src/session.rs | 消息、草稿、待处理请求 | 保持单一状态源，订阅上限由 Bridge 管理 |

保留单 crate。连接持有订阅，订阅持有配额，释放顺序由 Drop 保证。全局最多 32 个远端订阅、16 个受管 Agent。连接以双端队列轮流读取订阅。替换同一会话时复用配额，先建立新订阅，成功后才释放旧订阅。每次写操作以实际结果为准，失败不得产生已解决事件。生成文件之外的业务规则可独立审查。

## 实施与验收顺序

1. 分离生成与校验，统一版本，调整现有样本。分别检查缺版本、旧版本、超长明文与压缩输入。
2. 拆分连接与订阅，拒绝握手前请求、重放与重复握手。确认旧连接退出不影响新连接。
3. 对齐分页、启动和答复分支。核对首屏、断线追赶、挂接冲突、未提供的选项、重复答复和取消。
4. 串行执行受限生成、格式、静态检查与 lint。测试阶段单独使用隔离的模拟 Agent 和回环连接验证，记录峰值、漏帧和恢复耗时。
5. App 与 Bridge 成对切换。真实 WebSocket、配对、终端流和设备验收独立记录。上线前可切回原 Go 与 App 组合，禁止在同一连接降级。

## R3.6 出站连接

先接隔离环境已有固定公钥的设备。启用参数为 `serve --relay-dir /tmp/独立目录`。目录独立存放 device.json、credentials.json、identity.key、peers.json。Relay 地址必须与设备登记一致。仅允许显式回环 IP 和端口，外部地址和 WSS 不降级。未传参数时本地控制面单独运行。

1. net/ws.rs 负责 RFC 6455 两端掩码、分片、控制帧和消息上限。101 响应只发送 Upgrade 连接头。失败短写或超时必须终止有序流。
2. relayclient/transport.rs 负责 /ws/device 升级、L1 注册、心跳和退避。Bridge 只在本地监听就绪后启动它。断开销毁所有 Noise 和订阅状态，下次连接重新加载凭据。
3. relayclient/router.rs 只接受固定身份的 KK，握手完成后建立独立 RemoteConnection。按 UUID 分流，先解密重组再解压并验证 V3。回复和订阅共用一个写入者。每轮限制事件数量，避免占满读取时间。
4. 每连接最多 8 个设备，每设备未重组的明文总量上限 8 MiB。App 离线释放对应资源，停止服务唤醒退避。隔离验收覆盖握手、分片间超时、重放、断线清理和写失败。首次配对、外部 TLS 和令牌轮换单独验收。

## 本地控制面

ctl 沿用本地 Unix socket 的 JSON 契约。CLI 解析参数后复用 ControlRequest 和响应编码，capture 输出 ANSI，其他会话命令输出 JSON，status 保持已有输出。ctl stop 必须指定会话 ID，进程退出仅通过顶层 stop。客户端在读取时限制响应为 16 MiB，禁止先分配任意长度的字符串再判断。

Docklet CLI v1 使用 `ctl --json`。本机客户端启动时可离线调用 capabilities 读取参数和写入标记，再用 status.local_api 判断运行中的 Bridge 是否支持新版命令。call 从 stdin 读取单个对象，和命令行共用白名单。不允许通过 call 关闭整个 Bridge。socket 权限保持 0600，调用者必须可信。无需 Relay 和编辑器。移动端消息与帧编号不变。

send、watch、result 映射到已有 rpc_send、rpc_watch、rpc_result。新增 rpc_interrupt、rpc_respond、rpc_config、rpc_requests、rpc_commands 均要求活动 SID 和对话 ID 匹配。原生写操作在取得实际进程后再次检查身份。问答走运行时的单次答复校验。配置只取本地快照。watch 首帧后按行读取，断线释放订阅。普通请求和首帧写、读超时分别为 10 秒、60 秒。请求上限 4 MiB，响应每帧 16 MiB，每个客户端逐块处理，服务沿用 32 个连接上限。

tools、workspaces 从 Hello 取快照。files 复用授权工作区索引。附件上传和下载分别使用 media_upload 和 media_get。chunk 字段只在本地传输层对已有 Protobuf 分块帧做 Base64 编码，命令行只传文件名和媒体 ID。客户端每块 256 KiB，上传最多 16 MiB，按 ID 下载最多 48 MiB。下载发布前检查偏移、大小和 SHA-256。同目录临时文件权限 0600，硬链接发布避免覆盖。上传沿用 8 个暂存名额，后续上传触发清理超过 10 分钟的空闲项。发送附件先提交文件再发送引用，后一步失败时保留已提交的文件。

### 本地交互表单

`rpc_ui` 通过显式会话和对话编号、受管子进程继承的启动绑定或独立临时会话路由，不按目录或最近使用时间猜测。每次启动单独生成绑定，不更改用户配置。临时会话无子进程、工作目录和可恢复历史，占用活动名额，最多四个。每个会话仅一张表单，状态保留在内存中。

Bridge 校验 A2UI v0.9.1 基础目录子集，用 RuntimeRequest 的 detail 携带界面定义，同时生成等价问题和按钮选项。手机只看到公开界面编号。表单答复按请求编号、会话、截止时间和选项验证，生成 action 交还持有本地票据的调用者，不写入聊天或 Agent 标准输入。更新时递增版本，撤销旧问题，不延长截止时间。普通问答、审批和 Relay 协议保持原样。

CLI 等待时按次查询。每个表单默认有效五分钟，最长十五分钟。关闭、过期或退出会话释放资源。结果在原截止时间后最多保留三十秒，允许读取刚提交的答复。共用提问计时器，通道容量 64，待处理上限 256。界面只支持静态布局和表单事件，不执行按钮提供的命令。

## ACP 长轮次

Bridge 写入 session/prompt 后即可确认投递。轮次完成由原 stdout 读取线程按请求 ID 收尾，接收循环必须能继续处理权限请求与取消。每个 ACP 实例只允许一轮在途，忙时拒绝新输入，禁止自动重试。首个关联事件先提交用户输入，工具前提交已生成文本，结束时提交剩余文本。轮次一直保留到对应响应或进程关闭，允许人工中断。握手结果须绑定到 SingleSession，恢复时拒绝不同的对话 ID。

同一对话、同一轮次中，单独的工具调用和结果以消息 ID、角色和 call_id 确认归属。收到后续快照时沿用原 seq，未提供的名称和参数继承原值，完成后不回到运行中。跨用户消息禁止复用工具位置。

## R3.7 恢复与分页一致性

复现基线为 c784050 加 R3.6 工作树。用 550 条合成记录请求 after=10、limit=20，旧注册表给 latest_seq=30，before=31 则给 0。原生恢复传空历史，下一条消息从 1 开始，订阅与磁盘分页可能互相覆盖。

- history 的各 Provider 只生成有序快照。Registry 在同一快照上取窗口及最后序号。增量缓存用共享只读快照，命中需同时核对文件身份、长度、修改时间。逐行读取限制单行 16 MiB，保留未完成末行的起始偏移。
- BridgeService 负责启动占位。同一个工具与对话只能由一个原生会话恢复。启动前核对可恢复标记、规范化工作目录、对话和从 1 连续递增的序号。单次恢复不得超过实时会话的 10000 条。Codex 的恢复上限沿用实时会话的 32 MiB，其余工具为 8 MiB。按各自上限预留并发恢复空间，共享的 96 MiB 准入阈值不变。Codex thread/resume 显式设置 excludeTurns，回复仅获取身份及状态，消息由已有的本地历史解析器提供。恢复只载入最近 7500 条且估算成本不超过对应预算的四分之三，为新消息留空间。只在末条消息本身超过该窗口时返回恢复预算错误。保留原序号，跨窗口分页从磁盘读取旧消息，校验交界消息和请求锚点，改写时重置。失败释放占位，关闭的进程不占新启动名额。
- SingleSession 在启动读线程前接收历史。ACP 加载期间忽略重复回放的对话内容，保留用量更新。新消息接续历史序号。运行时由同一状态机提供订阅、ctl 和 V3 分页，停止后由 Provider 提供。分页默认 100 条，上限 500。去掉尚未实现的 terminal 能力声明。
- 验收覆盖尾页、向前、向后、追平、超前、恢复后第一条提交与加载回放。历史解析仍为同步操作，预算限制恢复时的常驻副本，不保证 Provider 解析峰值或后续会话内存。跨进程重启后若工具改写历史仍需另行设计快照代际。

订阅快照在同一把会话锁内取最后一条用户消息的序号。after_seq 可能指向工具结果，不能充当草稿轮次。首屏默认 100 条，上限 500。游标超前或增量超过 500 条时，先发 Reset 再送尾窗，客户端通过 before_seq 补早期历史。重订阅同轮不能回退草稿修订号。单份缓存估算超过 24 MiB 时只返回给本次调用者，不留在 LRU。

草稿在用户消息之前到达时，临时轮次只供展示。真实用户序号独立保存，后续即使小于临时轮次也应接管。重用同一 SID 时核对 conversation_id，换对话时清空轮次并保持连接事件号连续。停止会话先关闭进程再按实例身份移除，防止旧停止请求移除已重启的会话。

## A1 历史改写与断线恢复

判定改写不能只看 `latest_seq`：550→550 等长替换后水位不变，旧游标会静默拼接两条不同的链；同轮工具状态推进又会误报改写。

- **消息锚点**：`MessageAnchor { seq, message_id }` 是客户端已确认的「在 seq 处看到的消息身份」。`GetMessagesRequest.anchor` 在增量和向前翻页时必填。首屏 before_seq=0 没有已知消息，允许省略。其他请求缺失或显式传入空 seq/id 时返回 `INVALID_ARGUMENT`，不做旧链静默拼接。服务端从同一份快照校验：seq 处存在且 `id` 相同才算链延续；seq 缺失或 `id` 不同即判定改写，返回 `RESET_REASON_HISTORY_REWRITE` 与当前尾窗（默认 100、上限 500 条，`has_more` 表示更早可补），客户端必须丢弃旧响应并用尾窗替换本地链。
- **不误报**：普通追加只延长尾部，锚点仍在；同轮工具状态更新保留消息 `id`（只改 parts），不算改写；只有 `id` 变化或缺失才算。截断（550→120）使锚点 seq 超出水位，带锚点时归为改写而不是 `CURSOR_AHEAD`。
- **跨进程**：锚点由磁盘快照重算，不依赖内存代际，进程重启后同样成立。增量缓存的文件身份/长度/修改时间校验只用于缓存命中，不参与改写判定。
- **失败场景**：改写前发出的旧分页请求在改写后到达 → 锚点不匹配 → 响应带 `HISTORY_REWRITE` 与当前尾窗，旧请求不能覆盖新链。同 SID 换对话由 `conversation_id` 戳在消息与订阅上区分；会话内轮次在对话变化后重置，连接 `event_seq` 保持连续。
- **断线恢复输入**：`Input` 确认仅在收到 Ack 后 `commit_input`；投递结果不明（超时/断线）时不自动重发，保持未知，由用户重新发起。
- **不改线**：`SubscribeRequest.after_seq` 仍按 `SingleSession` 游标判定（超前或缺口 > 500 先发 `Reset` 再送尾窗），会话内草稿与待决审批随尾窗恢复。

## A2 慢任务与心跳

复现：`Router::binary` 在 Relay 读循环里直接调用 `RemoteConnection::process_request` → `BridgeService`，磁盘解析、启动握手的同步子进程（最多 30 s）会占住整条 WS 读循环，同一连接上的心跳与其他设备的事件一起停摆。

- **不在读循环里做慢操作**：`RemoteConnection::process_request` 只做帧校验、请求号递增与快帧（Hello/Ack/Presence/Unsubscribe/Keys/PtyWrite 等）。慢帧（`RespondRuntimeRequest`、`GetMessages`、`ListHistory`、`GetMedia`、文件/工作区读取、`StartSession`、`HandoverSession`、`CompactSession`、`BtwQuery`、`ListCommands`）进入每连接的 dispatch 队列，`process_request` 立即返回 `None`。
- Bridge 的 Tokio 任务独占 WebSocket。慢任务通过连接实例和请求编号归还结果，用 Notify 唤醒同一个写者。实例编号在重连后更新，旧结果不得进入新连接。
- **有界队列与截止时间**：队列按条数与字节数双重上限（16 条 / 1 MiB，超出返回 `UNAVAILABLE`「request queue full」）；每个慢请求按 `frame_timeout` 取截止时间（120 s / 30 s），到点由读循环回 `Error(TimedOut)`，worker 完成后若已过期或已取消则丢弃结果。
- **取消与生命周期**：断开连接把该实例未完成的请求标记取消（worker 开始前与完成回送时各检查一次）；已启动的可恢复会话仍归 `BridgeService` 所有，不随连接丢失而杀进程。同会话写操作保持有序：同一连接的慢请求串行（按入队顺序），跨会话并行。
- **心跳**：读循环保持 20 s 主动 ping、55 s 无入站判定超时；慢请求不再影响心跳与其他设备的事件投递。
- **验收**：模拟 Agent 阻塞超过一个心跳周期时，另一对端仍能收到 Ack、事件与心跳；队满返回明确错误；旧连接结果不进入新连接；启动失败释放 SID 与占位。ACP 缺失完成响应要有超时与中断用例，且超时不能推断「输入未送达」。

## A3 长会话内存

复现：长会话（10 万条消息）叠加多订阅者与一个不读的客户端时，订阅队列此前经 `sync_channel(128)` 中转，通道里的 128 条大工具输出不受任何字节预算约束；`SingleSession.messages` 也没有上限。

- **预算**：消息保留 `SESSION_MESSAGE_COUNT_LIMIT=10_000` 条、`SESSION_MESSAGE_BYTES_BUDGET=32 MiB`（按 protobuf 编码 + 96 B 固定开销估算）；订阅队列 `SUBSCRIBER_BYTES_BUDGET=4 MiB`；缓存沿用 24 MiB。阈值按「单会话可完整重放一屏以上、仍小于一个按 100 条/500 条分页的窗口」估算，不依赖机器内存。
- **拒绝而非截断**：超预算的 `append` 返回 `None`、`seed` 整体拒绝，已提交消息的 `seq` 不变；订阅队列超预算丢弃非终态事件、计数并补 `Reset`，客户端重拉快照或按 `before_seq` 补页。任何路径都不截尾重编号。
- **旧页可恢复**：live 会话的内存消息不做淘汰（拒绝继续积压）；磁盘历史始终由 Provider 分页重读，因此「不留在内存」的那部分仍是权威副本。
- **队列直达**：`Subscription` 从会话队列直接读取（`Condvar` 超时），删除每订阅一个 drain 线程与 128 条通道，预算统计覆盖全部积压；`memory_usage()` 暴露消息条数/字节、订阅数、队列字节与丢弃数。
- **并发读取合并**：`TranscriptCache` 对同一文件只允许一个在途解析，其余调用者等待后重新命中缓存；不同文件并行。解析在全局缓存锁外进行（`take_for_append` 只独占条目），不持锁读盘。
- **未测**：真实设备上的 RSS、线程数与首屏耗时没有测量数据；预算阈值在长历史/大工具输出下未做压力验证。

## B1 配对公钥保存失败

复现：`SessionManager::finalize_xx` 忽略 `peers.pin` 的结果，`peers` 为 `None`（没有存储路径）时也返回 `Paired`；`PeerStore::pin` 先把公钥写进内存再落盘，写盘失败时内存与磁盘不一致——重启后固定公钥丢失，但本次连接已按「已配对」继续转发业务帧。

- **落盘优先**：`PeerStore::pin` 计算新映射 → 写盘成功后才替换内存；无路径、目录不可写、写入失败都返回错误且内存不变。
- **失败即清理**：`finalize_xx` 在静态公钥长度不是 32、没有存储、或写盘失败时移除半建立 Noise 会话、清零一次性 PSK、返回 `Rejected`，并丢弃本应发给对端的完成包（对端不会误以为配对成功）。
- **一次性凭据**：PSK 使用一次即消费——成功、失败都清零；过期的 PSK 在拒绝时立即擦除。
- **重启**：只有固定成功的设备能通过 KK；错误身份返回 `PinMismatch`。
- **未测**：真实磁盘满/只读挂载只以 `/proc` 不可写路径模拟；多设备并发固定同一文件未做压力测试。

## B3 Relay 背压与退出

复现：`Hub::broadcast_status` 与 `route_binary` 在 `Mutex<Hub>` 内直接调用 `transport.send`，慢设备的写阻塞会占住锁，其他设备的路由与广播一起停摆；服务端没有主动心跳、没有写队列上限，进程也没有退出路径。

- Hub 在锁内只查目标并校验权限。在线设备的帧在锁外重写前 16 字节，转移缓冲区所有权。未命中时在阻塞池查询 SQLite，验证同用户、异类设备且未吊销后才返回离线通知。
- 每个连接使用 Tokio 有界队列，默认 256 条，排队和写入合计最多 4 MiB 载荷。超限标记 4429 并唤醒写者，关闭通知不占数据队列。写超时默认 5 秒，失败后释放连接。禁止跳过有序密文继续转发。
- 心跳和空闲由独立时限驱动。每 20 秒主动发送心跳，55 秒未收到入站消息则以 1001 关闭。HTTP 阶段最多 30 秒，L1 最多 60 秒。每帧与重组后的消息均限 128 KiB，读缓冲初始 8 KiB。
- HTTP 接入、升级与设备任务共用同一个连接许可，总数上限 1024。阻塞任务最多 16 个在途、4 个并行。连接退出释放许可，服务停止接入后最多等待 5 秒，随后运行时最多等阻塞任务 1 秒。
- **验收**：`tests/relay_backpressure.rs` 覆盖「对端断开后正常设备不阻塞且收到 `peer_offline`」「替换连接后旧连接退出不误删新连接」「shutdown 后连接数清零且端口可重绑」；慢消费者 4429 由 `tests/relayhub_routing.rs` 的记录型传输覆盖。
- **未测**：真实慢读客户端（TCP 接收缓冲耗尽）未做端到端压力验证；WSS/TLS 与多用户并发未覆盖。

## C2 远端运行时接线

复现：远端 `GetSessionConfig/SetSessionConfig/ListCommands/BtwQuery/CompactSession/Get/Set/ClearAgentDefault` 与 `ListSessions.quotas_only` 全部落到 `_ => unsupported`，App 面板能发出的操作在 Bridge 侧根本没有调用路径。

- **契约**：`LocalBackend` 为这 9 个能力提供默认 `unsupported` 方法，`BridgeService` 覆盖实现；错误带类型化 `ErrorCode`（NOT_FOUND / FORBIDDEN / INVALID_ARGUMENT / UNAVAILABLE）。
- **配置**：`GetSessionConfig` 返回 live 会话的实时配置；`SetSessionConfig` 只更新非空字段（模型、思考级别、运行时模式），未知会话返回 NOT_FOUND。
- **压缩**：`CompactSession` 在 live 会话上走 `SingleSession::begin_compact`；忙时返回 `started=false` 加状态文案，关闭/未知会话返回 NOT_FOUND。
- **Agent 默认**：读写状态目录的 `agent-defaults.json`（`agent_defaults_rpc`），工具不在允许名单返回 FORBIDDEN，写盘失败上报 UNAVAILABLE。
- **旁白**：`BtwQuery` 校验问题与会话工具，复用 `runtime::btw::execute_btw`（ProcessRunner）；空问题 INVALID_ARGUMENT、未启用工具 FORBIDDEN。
- **额度**：`quotas_only` 返回 `tool_quotas()`（无 Provider 时为空数组），不从模型或用量推断套餐。
- **命令目录**：`AgentSession` 缓存 Agent 声明的斜杠命令（`DriverEvent::Commands`，整体替换含清空）；ACP 解析 `available_commands_update.availableCommands`，Claude 解析 `initialize` 响应的 `response.commands`，非法名称（空/含空白）被过滤；`ListCommands` 返回该快照。
- **未完成**：Pi/OMP 原生驱动仍未迁移；旁白真实 CLI 与额度 Provider 实例未做端到端验证；Codex 没有命令声明协议。

## C3 终端输入与尺寸（第一部分）

复现：`PtyWrite`/`PtyResize` 帧此前落到 `_ => unsupported`，终端面板的键入与尺寸变化无法到达会话。

- **契约**：`LocalBackend` 增加 `pty_write` / `pty_resize`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 转成 `Ack` 或类型化错误帧。
- **写入**：复用器会话只接受文本（走 `mux.input` 字面粘贴）；含控制字节（除 `\t`/`\n`）时明确返回 `UNSUPPORTED`，不把控制序列当文本写入。原生 PTY 写入尚未接入。
- **尺寸**：`pty_resize` 按 `clamp_pty_dimensions` 夹取后调用 `Tmux::resize_window`；`force` 目前只参与协议，不改变行为。
- **未完成**：Screen/PTY 订阅、HandoverSession/SwitchToTerminal、写入所有者与只读观察者、断线释放、zellij 尺寸；在完成这些与端到端验证前不声明 terminal 能力。

## C4 工作区浏览（第一部分）

复现：`ListDir`/`ReadFile` 之前落到 `_ => unsupported`，App 的文件浏览与只读查看没有调用路径。

- **契约**：`LocalBackend` 增加 `list_dir` / `read_file`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `ListDirResp`/`ReadFileResp` 或类型化错误帧。
- 列目录、搜索、上传与会话启动继续校验工作区。ReadFile 的绝对路径和用户主目录路径独立解析，相对路径以通过校验的会话目录为基准。已配对设备可以按路径读取 Bridge 账号有权读取的普通文件，包括工作区外的敏感文件。设备、管道、目录和 /proc、/sys、/dev 下的路径不提供下载。解析软链接后使用非阻塞打开并复核文件类型。
- **读取**：`read_file` 的 `limit` 语义沿用浏览模块（0 为默认块、>= sentinel 为整包下载），越界偏移与缺失文件分别返回 `INVALID_ARGUMENT`/`NOT_FOUND`。
- **未完成**：ListFiles（工作区索引）、GetWorkspaceContext（git/nvim 进程）、GetMedia/UploadMedia、BrowseHostDirs/AddWorkspace、OpenInNvim；这些能力在完成与端到端验证前不声明。

## C4 媒体上传与读取（第二部分）

复现：`GetMedia`/`UploadMedia` 之前落到 `_ => unsupported`，App 上传附件与取回媒体没有调用路径。

- **契约**：`LocalBackend` 增加 `get_media` / `upload_media`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `Media`/`UploadMediaResp` 或类型化错误。
- **上传**：`upload_media` 从 `session_id` 解析会话 cwd（live Agent 优先，其次状态目录记录），再用 `validate_workspace` 校验；分块、总大小、偏移、并发块与 sha256 校验全部由 `UploadStaging::receive_upload_chunk` 负责，提交到 `.docklet/attachments/` 且同名文件带哈希前缀避免覆盖。
- **读取**：`get_media` 走 `MediaStore::get_chunk`（按偏移分块），未知 id 返回 `NOT_FOUND`。
- **文件索引**：`ListFiles` 先校验 cwd，再走 `workspace_index::scan_workspace_files`（git 可用时 `git ls-files`，否则目录遍历，最多 4000 条），查询用 `filter_and_rank_files` 过滤排序，`limit` 默认 200、上限 1000。
- **工作区上下文**：`GetWorkspaceContext` 校验 cwd 后跑 `git status --porcelain=v1 -z --branch`、`git diff [--cached] --numstat -z` 与（按需）两段 diff，经 `merge_git_workspace` 合并未跟踪文件预览；nvim 服务器按 `state_dir` 匹配，未连接时 `nvim_connected=false`。
- 实时消息和历史分页共用 MediaStore.attach_files。只处理已提交的助手文本，跳过思考、工具记录、代码、通知和草稿。每个文本部件最多 128 KiB，每条消息检查前 12 个候选，附件总数最多补至 6。普通链接不主动发送。只按原会话目录解析相对路径，避免把其他项目的同名文件发出。
- 注册时只取普通文件元数据，按路径、设备、inode、大小、修改及状态变更时间生成版本键，不持有文件内容或打开的描述符。首次请求首块时计算 SHA-256，后续请求按版本复核，文件变化时请刷新消息。手机在可见区域按自身大小上限拉取原图或文档。单张图片上限 6 MiB，其他附件 48 MiB，显式下载链接仍可读至 512 MiB。


## C3 屏幕订阅（第二部分）

复现：`Subscribe` 里 `streams=[SCREEN]` 之前直接返回 `UNSUPPORTED`，App 的终端面板没有数据源。

- **契约**：`LocalBackend` 增加 `capture_screen(id, lines)`（默认 `UNSUPPORTED`），`BridgeService` 用 `mux.capture` 返回 `Screen`。
- **订阅**：`RemoteConnection` 为每个 `session_id` 维护一条屏幕订阅；`Subscribe` 里只要 `plan.want_screen` 就登记，若同时没有 messages/notify 流则只回 Ack（不占消息订阅配额）。`Unsubscribe` 同时移除屏幕订阅。
- **轮询与去重**：每 120 ms 抓一次屏幕，按 ANSI 内容 FNV-1a 哈希去重；内容变化才发 `SessionEvent::Screen` 并递增 `revision`（从 1 起单调递增）。事件仍走 `ChatSeqTracker` 盖 `event_seq`，并做 V3 身份校验。
- **未完成**：`STREAM_PTY` 真字节流（需要原生 PTY 会话与所有者模型）、HandoverSession/SwitchToTerminal、只读观察者/写入所有者与断线释放；`BridgeService::capture_screen` 的 tmux 端到端未测。

## C4 主机目录浏览（第三部分）

复现：`BrowseHostDirs` 之前落到 `_ => unsupported`，App 的「添加工作区」流程无法浏览主机目录。

- **契约**：`LocalBackend::browse_host_dirs`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `BrowseHostDirsResp`。
- **允许根**：`workspace_manage::allowed_host_browse_roots` 只给 home 与已登记工作区（解析软链接、去重、只留目录）；空路径回落到 home 或首个根，越界路径返回 `FORBIDDEN`。
- **条目**：只列目录，默认跳过隐藏目录（`include_hidden` 可开），`is_workspace` 按允许根匹配，`is_git_repo` 看 `.git` 存在。
- **未完成**：`AddWorkspace`（需要可变配置/持久化）与 `OpenInNvim`（外部 nvim 进程）；主机浏览的权限边界仍以 home/工作区为准。

## D1 管理端静态界面

复现：基线把 Next.js 静态导出嵌进 Go 二进制并挂在 `/admin/ui/*`；Rust 侧该前缀落到普通路由（404/501 或 bearer 校验），管理界面直接不可达。

- **挂载**：`dispatch` 在任何鉴权/管理员校验之前识别 `/admin/ui` 及其子路径（前缀边界按 `/` 判断，`/admin/uix` 不算），静态资源不参与 bearer 校验（与基线 `r.Any` 挂载一致）。
- **缺少资源**：Rust 二进制暂未打包前端，所有路径返回与基线一致的「admin UI 未构建」说明页（`200 text/html`），不读文件系统，因此路径穿越不会泄露主机文件。
- **未完成**：真正的 `dist` 资源嵌入（需要 `make admin-ui` 的静态导出与 build 脚本接入）；当前只保证路由可见与安全行为。

## D1 进程信号与优雅退出

复现：`sidekick-relay` 进程没有信号处理，SIGTERM 直接终止进程，既不停止接入也不等待连接收尾；bridge 的 ctl stop 有路径，但外部信号无效。

- Relay 收到 SIGINT 或 SIGTERM 后通过 watch 广播停止，所有处于 HTTP、L1 和已登记状态的连接都能收到。已升级连接尽力发送 1001。详见 B3。
- **bridge**：信号转到 `SocketServer::close()`，主线程的本地 socket 服务返回后 drop stop 通道，relay worker 退出；与 `ctl stop` 走同一收尾路径。
- **依赖**：新增 `signal-hook =0.3.18`（仅二进制用，库层不依赖），审查记录见 [依赖准入](tech-stack.md#d1-signal-hook-依赖审查2026-12-15)。
- **验收**：`tests/relay_signal.rs` 启动真实 relay 进程、等端口可用后 `kill -TERM`，断言 10 s 内以 0 退出。

## C4 在 nvim 中打开（第四部分）

复现：`OpenInNvim` 落到 `_ => unsupported`，App 的「在编辑器中打开」不可用。

- **契约**：`LocalBackend::open_in_nvim`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `OpenInNvimResp`。
- **行为**：先按 `validate_workspace` 校验 cwd；用 `matching_nvim_servers` 在 `state_dir` 里找匹配 server。没有实例时返回 `opened=false` + 提示文案（不是错误，客户端据此引导用户先开编辑器）。有实例时生成 resume 命令与 Lua 打开模板（`render_open_command`），执行 `nvim --server <sock> --remote-send`，失败按 `UNAVAILABLE` 上报。
- **未完成**：请求去重单飞（并发/重试共享一次打开）、`stop_remote_rpc` 的交接语义、nvim 返回结果的解析（当前只看进程退出码）。

## C4 添加工作区（第五部分）

复现：`AddWorkspace` 落到 `_ => unsupported`，App 无法创建新目录并把它加入工作区列表。

- **契约**：`LocalBackend::add_workspace`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `AddWorkspaceResp`。
- **目录**：`folder_name` 非空时按 `parent_path` + 名字创建（`..`/`.`/含 `/` 拒绝、已存在返回 `created_dir=false`）；只给 `path` 时必须是允许根下的现有目录。
- **登记**：`register_workspace` 且路径未登记时追加到运行时列表；`with_config_path` 设置的配置文件会写回（保留其他 TOML 字段），写回失败回滚内存并上报 `INTERNAL`。
- **运行时列表**：`validate_workspace` 改走动态 `workspaces` 快照，`AddWorkspace` 立即对新目录生效（含 `ListDir`/`ReadFile`/`ListFiles`/上下文/主机浏览）。
- **未完成**：Go 的并发单飞（同一目录并发登记）与审计动作未做；写回是整表重写。

## C3 PTY 字节流（第三部分）

复现：`STREAM_PTY` 之前直接返回 `UNSUPPORTED`，App 的原生终端渲染没有字节源。

- **契约**：`LocalBackend` 增加 `open_pty`/`read_pty`/`close_pty`（默认 `UNSUPPORTED`/空）；`BridgeService` 用 `PtyAttachment` 为每个 `session_id` 打开真实 PTY（cwd 来自 live Agent 或状态记录并校验工作区，shell 由 `resolve_default_shell` 决定）。
- **订阅**：`Subscribe` 的 `want_pty` 先 `open_pty`（失败回错误帧），再登记每会话一条 PTY 订阅；`Unsubscribe` 与连接 drop 都会 `close_pty`。
- **读取**：20 ms 轮询 `read_pty`（每次最多 64 KiB），读到数据即发 `SessionEvent::PtyOutput{data, cols, rows}`（经 `ChatSeqTracker` 盖戳与 V3 校验）；读失败丢弃订阅。
- **写入/尺寸**：`PtyWrite` 优先写 PTY（无 PTY 时回退到复用器字面粘贴）；`PtyResize` 优先 `PtyAttachment::resize`（`resolve_resize` 夹取），无 PTY 时回退 `resize-window`。
- **未完成**：多观察者/写入所有者模型、本地 attach 计数（`PtyAttachCounts`）与断线释放策略、shell 注入与终端模式细节。

## C3 会话交接（第四部分）

复现：`HandoverSession` 之前落到 `_ => unsupported`，App 无法把当前工作交给另一个工具会话。

- **契约**：`LocalBackend::handover_session`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `HandoverSessionResp`。
- **校验**：`source_session_id` 必填；`target_tool` 与 `target_session_id` 至少一个；目标不得等于源；备注上限 32 KiB。
- 以 SID 定位来源 Agent 或读取状态记录，校验工作区。默认发送来源工具、SID、工作区和备注，不读取对话内容。
- 开启 `include_context` 后，从来源尾页的 200 条记录中取最近 6 条用户或助手正文，按时间顺序发送，每条最多 600 字节。终端来源取最后 20 行。上下文共限 2400 字节，优先保留最新消息。
- 备注和上下文都为空，或组装结果超过输入上限时，在创建目标前拒绝。新目标使用独立实例号，已有目标必须是活跃 Agent。写入成功后返回目标快照及 `handed_over_prompt` 原文，未取到上下文时不生成该段。
- 模拟 Pi 验证了实际写入与回执一致。参考文件、请求重试去重和真实 Agent 端到端验收待完成。

## C2 Pi/OMP 原生驱动

复现：`start_session` 只识别 codex/claude/ACP，`pi`/`omp` 会话走到 `ACP driver unavailable`；App 的 Pi 会话无法启动。

- **命令行**：`pi --mode rpc [--session <resume>]`；`omp --mode rpc --approval-mode <yolo|write|always-ask-cached> [--resume <resume>]`，approval-mode 由本会话运行时模式映射（FullAccess→yolo、Auto*→write、其余 always-ask-cached）。
- **驱动**：`PiDriver` 翻译 RPC 事件——`agent_start/end`（Running + 草稿起止）、`message_start`（模型）、`message_update`（thinking/text 增量 → 草稿）、`message_end`（content blocks → 助手消息，`toolCall` 转工具部件、`errorMessage` 转 Error）、`available_commands_update`（命令目录）、`extension_ui_request`（confirm→审批、其余→用户输入）。
- **写入**：提示 `{"type":"prompt","message":…,"streamingBehavior":"steer"}`；中断 `{"type":"abort"}`；UI 答复 `{"type":"extension_ui_response","id":…,"confirmed"|"value"|"cancelled"}`（由通用 `respond_once` 调用）。
- **发现**：启动时依次发 `get_available_thinking_levels`、`get_available_models`、`get_state`，把思考级别、模型列表（含 provider/推理/efforts）与当前模型写回会话配置，`sessionId` 绑定为对话；请求通过 `response_key` 按 id 关联。
- **未完成**：stats/context usage 刷新、扩展注入（`pi-sidekick-rpc.ts`）、`/compact` 与旁白命令的特殊处理、工具结果块配对、idle settle；需要真实 `pi`/`omp` 进程验证。

## C3 切换到终端（第五部分）

复现：`SwitchToTerminal` 之前落到 `_ => unsupported`，App 无法把 headless RPC 会话变成可 attach 的原生终端。

- **契约**：`LocalBackend::switch_to_terminal`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `SwitchToTerminalResp`。
- **已是终端会话**：若 `list_sessions` 里存在同 id 的非 live 会话，直接返回现状，不重启。
- **热切换**：live Agent 正在运行 → `UNAVAILABLE`（切换会杀进程，不能静默丢弃本轮）；否则校验工具与工作区（错误原样透传），停止 RPC 进程、等待写锁释放（250 ms 宽限 + 最多 1.5 s 轮询 `writerlock::status`）、生成新随机 instance 的 sid，再用交互式命令（codex `resume`、claude `--resume`、pi `--session`、omp `--resume`）在 tmux 里重建会话并直接返回启动结果（不二次查询列表）。
- **未完成**：`waitWriterLockReleased` 的 etc/锁等待、`PtyAttachCounts` 本地 attach 计数、远端观察者与写入所有者模型、审计动作；tmux 端到端需要真实 tmux。

## D2 Docker 对比环境与 C1 Android 独立包

2026-12-16 从 Rust 3f0595b 和 Android 7c5c9d5 开始。旧 Android 发 V2，两个模块各发一次 Hello，并发拿到的请求号可能乱序。V3 包使用独立 applicationId、启动图标、回调 scheme、数据库及设备密钥。每条 Noise 会话串行建立一次 Hello，分配请求号和实际发送同序，等待回复在锁外。历史使用互斥游标、消息锚点和明确重置原因。PTY 操作等待 Ack。

使用独立 Docker 网络空间。Rust Relay 只听容器回环，单独存放数据库、JWT 和设备。Bridge 在单独的受限容器内，工作区仅含合成历史、模拟 Pi 和临时终端。两者不挂载宿主账号或项目。手机通过独立 TLS 入口访问，Android 仅对实验地址信任专用证书。禁止公开 dev/login 和管理员路由。实验注册只接受单次随机码和手机公钥，独立回环程序通过原有 Relay API 注册双方并固定公钥，旧码用后失效。注册限次、限时，失败不记录请求体。后续走 Noise KK。该快捷注册仅用于隔离演示，正式首次配对仍须 XXpsk3。

受限 make 负责构建，测试二进制在禁网 Docker 中运行，限制一核、无交换、只读源码和临时 HOME。验收检查编解码、容器注册、在线、消息和终端、旧版安装隔离、APK 签名。无真机时注明缺口。

联调发现首屏没有已知消息，原 A1 无条件要求锚点会导致空缓存无法开始同步。只有 before_seq=0 可以不带锚点。向前翻页若收到改写提示，丢弃旧页并重取首屏。首次登录前允许已创建的空白公钥表，KK 握手时重读本地表验证新登记设备。Pi 驱动使用 message_end 提交用户回显，并从 assistantMessageEvent 读取增量。

实验终端使用冒号分隔 tmux 元数据，避开新版 tmux 对控制字符的替换。工作目录排在末尾，解析只切前四处分隔，保留路径中的冒号。

### Pi 模型选择

实验目录以 Command Code 的 /provider/v1/models 为准，仅接纳明确以 :free 结尾且支持 Pi 所用接口的条目。保留上一次成功的本地配置，查询失败不切换收费模型。新会话发现目录，切换时不请求公网目录。

V3 中 Pi 的 ModelOption.id、SessionConfig.model 和选择请求都使用 provider/id。Bridge 从已发现的选项匹配完整标识，向 Pi 发送 provider 与原始 modelId，保留模型名内部的斜杠和冒号。每个会话同时只允许一次更新，拒绝未知选项。写操作等待 Pi 响应并回读状态，失败不能将目标型号作为已生效的配置返回。截止时间内不自动重发。

### 原生会话上下文占用

使用 SessionConfig.context_usage 下发同一份快照，首次拉取和 ConfigUpdated 推送语义相同。驱动只报告实际观测值，状态机在锁内替换用量并去重，轮次状态变化不能重建空配置。窗口未知时 percent 为 -1，缺少占用时不把未知写成零。上下文占用与账户额度分别计算。

- Pi、OMP 在启动、恢复和切换模型时使用有截止时间的 get_session_stats，读取 contextUsage；流式阶段只在 assistant 消息结束时更新用量。不能把会话累计 tokens 当成当前上下文。
- Codex 使用当前线程的 tokenUsage.last；Claude 使用最近 assistant 的输入与缓存，result 中的 modelUsage 提供窗口，不累加多个工具轮次。
- ACP 的 usage_update 经同一条路径推送，session/load 接受用量、跳过重复消息。恢复时只从已验证的历史句柄补缺，在线数据优先。模型目录推送可补齐已知计数的窗口，原生 usage.size 优先于目录与估算。JSONL 先读末尾 256 KiB，Codex、Agy 缺失时最多回看末尾 2 MiB。Agy 逆向读取遇到不同型号即停止，OpenCode 与 Devin 使用会话编号做只读查询。
- Agy、OpenCode 和 Devin 正常结束且没有原生计数时，在驱动锁外补读，缺失或仍为上轮计数时 1 秒后最多再读一次。之后前台 GetSessionConfig 可再次触发补读，同一会话最多一个任务，请求间隔至少 10 秒，不启用常驻轮询。切换模型、下一轮开始、会话关闭或收到原生计数后丢弃旧任务结果。型号缺失时须两次本地观测一致才补显示，仍需原生确认才能视为切换成功。

### Bridge 内存与流式路径

隔离 Docker 基线使用相同的 550 条 Pi 合成历史、每页 50 条、重复十轮。旧版每页重新构建 JSON 树，回溯用线性查重。改为有界逐行读取、立即转换节点、按父链移出节点，利用移除自然断环。树形历史共用 24 MiB 转录缓存和在途合并，文件变化就重建主链。列表缓存共享只读切片，仅复制请求页，按访问清理过期项并限制键数。

原生驱动每行只解码一次。Pi 文本与思考增量由会话累积，首段、状态翻转和提交边界可见，连续增量按时间合并，保持现有 V3 整体快照。订阅队列共享不可变事件和预先计算的大小，按逻辑大小分别计费；替换草稿同步更新字节数，超限发 Reset，保留终态。

Bridge 按活跃会话已用消息、订阅队列和在途恢复预留量做启动准入。软预算只限制新启动，不能丢弃在途消息或中断正在执行的 Agent，不把它作为进程 RSS 硬上限。独立会话的消息追加和原位更新使用相同字节限制。所有变更只在实验工作树与本地隔离 Docker 验证。

### Pi 文本工具标记与尾段推送

无工具时应返回源码，工作区工具启用条件见下一节。仅识别助手正文中独立出现的 DSML 调用块。展示时说明未执行，完整的 content 参数可作为代码复制，禁止根据文本执行命令、写文件、生成成功回执。流式、提交及树形历史共用处理逻辑。原始历史不变，用户引用、代码示例和结构化工具事件保持原样。

同类增量合并后，由全进程共享的有界定时队列补送最后一段。队列只保留弱引用，不保存正文。驱动锁串行化到期快照和终态取消，空闲时阻塞等待，不轮询。首段及状态变化仍立即推送。

### Pi Free 工作区工具

根据明确的工具使用要求，实验 RPC 启动后由只读 Pi 扩展安装路径检查，再激活 read、write、edit、ls。扩展加载失败时不开放内置工具。保持非 RPC 旁路无工具。模型仅通过 Pi 结构化调用操作 /workspace，拒绝越界路径、符号链接与项目配置目录。DSML 正文仍然只做显示处理。避免把旧对话中出现的路径和内容自动当成新写入指令。

### 会话进入与消息延迟

旧实现无订阅时等待网络输入最多 500 毫秒，异步完成的历史页也会等待。当前通过通知唤醒并按最早请求截止时间检查超时，只有终端与屏幕订阅保留 40 毫秒采样。单次每个对端最多发出 12 帧或累计达到 256 KiB 密文后让出，保留单写者和轮转。工作线程在队列锁内领取第一个可运行的任务并占用顺序键，同键请求不能堵住其它会话。连接析构回收排队字节、待发结果和未完成额度，已执行的任务仅在原请求仍有效时允许回送。

Android 前台订阅和首屏历史并行，历史晚到时沿用 Room 的锚点检查及仅补空缺策略。首个正文和思考片段立即显示，后续增量沿用时间窗口。

### 历史会话恢复与运行标识

Android 打开已有历史时先请求 attach_existing，只有该请求返回 NOT_FOUND 才发出携带原 conversation_id、tool、cwd 的 native 请求。严格挂接本身不创建会话。远端普通 native 新建和恢复都由 Bridge 分配独立实例后缀。即使还没有输入，关闭也只按原 sid 生效，同一目录下后续新建的会话不受影响。本地恢复历史时若未指定 instance，也会分配独立实例后缀。显式 instance 和没有历史目标的默认本地会话沿用原有规则。工作区校验、历史身份校验、按工具和对话 ID 防重复启动均保持有效。

### 手动压缩与待发输入

复现于 3f0595b 加当前工作树。CompactSession 只调用 begin_compact，子进程收不到请求。随后输入直接写成 turn/start 或 Pi prompt，且时间线无法正常结束压缩。

由同一 AgentSession 串行处理输入与压缩交接。Codex 以 thread/compact/start 发起，必须收到同一线程和回合的完成通知，thread/compacted 不能提前放行。手动压缩期间的 contextCompaction 原生条目不再生成工具、结果或草稿，自动压缩仍保留原生进度。Pi/OMP 以 compact 请求的对应成功响应为准。每会话至多一个临时等待任务，最长 180 秒，读线程继续收回包。待发上限 32 条、总计 256 KiB，仅存内存。更新同一条压缩分隔线。成功后按顺序合成一次输入，提交确认最长 30 秒。中断、失败、超时、进程关闭不自动重发，明确标识未发送或未确认。未接入的驱动返回不支持，避免永久等待。

### Rust 终端挂接修复

复现基线 3f0595b 加当前工作树。App 进入结构化终端请求 Pty 与 Messages，旧实现先创建空白 shell 再拒绝组合订阅。新建 tmux 会话无状态文件时会报 session not found。同步阻塞读会卡住同连接后续帧。

独立终端由工作站内置。新建使用 `tool=shell` 和 `PtyStart`，每次分配独立实例，挂接沿用会话编号。Agent 名单不控制 Shell。创建和挂接都检查起始目录。已配对设备可按 Bridge 运行账号的权限执行命令，工作区目录检查不提供文件系统隔离。

切换只接受已授权工作区、已启用工具、空闲 RPC。优先使用真实 tmux 会话的目录与精确目标，保留原对话标识。远端使用同一连接订阅，tmux 提供终端字节，历史通过消息分页获取。连接退订只释放 attach 客户端。读前确认可读，空闲不发空帧，断开回收。仅向 attach 客户端传必要的环境变量，保留容器的可执行路径与库路径。切换走慢请求队列。回归要求无状态文件、混合订阅、首屏、空闲后输入、退订重挂均可用。

## Codex 问答定位与恢复反馈

复现基线 3f0595b 加工作树。输入带 questions 的 agentMessage 完成事件，旧驱动只保留正文。item/tool/requestUserInput 只进临时请求队列，答复后时间线没有对应结果。App 在请求已消失时还可能把选项提交为新消息。断开会话恢复只记录日志。

用原始提问标识关联 ToolCall、RuntimeRequest 与 ToolResult。原生请求按原 RPC id 回复，异步问题按当前回合状态使用 turn/steer 或 turn/start，等待确认，不走普通用户气泡。答复失败保留请求，取消不发用户文本。回放按明确的关联标识还原，禁止根据“我的回答”前缀猜测。请求由 AgentSession 串行处理，不增加后台队列，异步响应等待有截止时间。App 只在成功恢复后提示，已在线的直接挂接保持安静。

## Pi 启动与终端回切

复现为新建空白 Pi，切到终端后立即切回流式。旧 App 回填已失效的旧 conversation id，并把最近三秒的终端重绘当作执行中。旧 Bridge 在 get_state 前等待两个可选目录，空会话没有落盘历史。离线 Docker 冷启动测得首个响应约 1.3 秒，目录请求正常时只占十余毫秒。

NativeStart.source_terminal_id 绑定实际终端。Pi Free 通过受控扩展按实例发布会话号、是否有记录及忙闲，禁止采集终端正文。Bridge 校验来源、工具、目录和活动状态，先准备 RPC，再核对来源，成功才关闭原终端。禁止自动按同目录猜测其他历史。空会话不复用不存在的历史。模型目录延后发现，保留首次身份确认；可选任务每个会话最多一个，共用启动截止时间，关闭会话中止等待。

Pi 扩展通知附带 id 但不要求回复。旧驱动把 notify 等通知当作问题，select 只读取对象选项且写入审批列表，自定义输入开头多出分隔符。验证必须覆盖字符串选项、纯文本回复、无响应通知以及确认对话框。仅按扩展明确的四个交互方法建立待答请求，复用现有卡片，保留工具自身的提问记录。

### 运行指标与工具详情

上下文属于会话，只从当前线程的最近一次用量或该会话的转录恢复。缺少窗口时传实际 token 数和未知百分比。单一来源的账户额度按工作站工具缓存，优先消费 Codex 主账户通知，按请求在后台复用已连接的 Agent 或已有 Provider，合并并发刷新并限制失败重试。失败保留最近的真实快照，不从模型名称推测套餐。只查询额度时跳过会话枚举。每次快照按观测时间合并，经 Config 更新会话并供列表读取。读取配置不应重置草稿或活跃状态。

展开状态由 App 用户交互控制。Codex 和 Claude 终态结果按调用 ID 更新原记录，空输出也能完成。ACP 增量结果保持运行直至显式完成。

| Agent | 会话上下文 | 额度与套餐 |
| --- | --- | --- |
| Codex | 当前线程最近请求和恢复记录 | 账户事件、按当前线程读取限额，缺套餐时只读查询账户 |
| Claude | assistant 用量和 modelUsage | 复用 CLI 现有访问令牌，过期时仅显示已知套餐，由 CLI 管理令牌轮换 |
| OpenCode | ACP 用量和会话历史 | 仅 OpenCode Go 额度源，套餐取服务显式返回的 plan |
| Pi | RPC 会话统计和消息结束事件 | 按当前模型的供应商编号读取 Pi OAuth 额度 |
| OMP | Pi RPC | 单次限时读取 omp usage --json --redact，按精确供应商编号索引 |
| Antigravity | ACP 用量和转录 | 限时读取 agy usage --json |
| Grok、Devin | ACP 用量 | 分别读取 ACP 账单和用户状态 |
| 其他 ACP 驱动 | 依赖 usage_update | 未提供账户接口时不显示套餐和额度 |

除 Pi 和 OMP 外，同工具在一个工作站内共享额度，默认有效期 60 秒。Bridge 失败至少退避 30 秒。新建面板的 quotas_only 请求对已启用并安装的 Devin、Claude、OpenCode Go、Agy 和 OMP 复用已有查询入口，即使没有活动会话也可刷新。Codex 和 Grok 等待活动会话。每次重试重新读取数据源，缺少凭据和未订阅不会永久关闭查询。账户查询不创建对话。其他按工具缓存的来源无法区分同工具并行账号。

Pi 与 OMP 共用有界请求合并逻辑。每个查询来源最多一个后台任务和 256 个等待会话，按会话 ID 去重。任务持弱引用，回写前在会话锁内核对模型和关闭状态。成功缓存 60 秒，失败退避 30 秒，查询失败或归属不明时移除会话额度。OMP 的查询限时 8 秒，报告上限 1 MiB。一次解析构建供应商索引和新建页汇总。同一供应商多份报告或存在未上报账户时跳过该供应商。

Pi 只处理活动模型指定的 openai-codex、anthropic、google-gemini-cli 和 github-copilot。后台从 PI_CODING_AGENT_DIR 或默认 ~/.pi/agent 读取 auth.json 中对应的 OAuth 登录项，按登录指纹隔离缓存，响应到达时再次核对。只请求固定服务地址，授权头经标准输入传递。无对应登录、API key、企业自定义域、缺失必要字段或已过期时不查询。凭据由 Pi 管理，Bridge 不刷新、不写回、不向手机发送凭据。

工作区上下文请求优先按会话 ID 读取运行时或单条状态记录中的目录，仅在没有记录时使用客户端目录。实际读取前仍校验工作区范围。

### 用户输入与回复的顺序

原 Codex 常规输入仅写入进程，忽略 userMessage，导致连续多轮被合成一条助手记录。Android 用这一条记录的尾序号排列临时气泡，新增工具会将气泡拉到历史之前。应以已存在记录的首序号为界。模型目录为空不能推断终端模式。

每个 Codex 进程在 input_gate 内只允许一个待确认输入。成功响应或匹配的新轮次先到者消费一次，读线程在后续助手内容之前写入用户记录，审批和问答沿用独立入口。失败撤销待确认项，超时不重发。Claude 在成功写入或观察到回复时消费一次。Pi 和 ACP 保留各自的原生回显。中途一段文字结束只清理草稿，最终空闲配置才结束执行提示。

### Agent 维护

V3 90/91 为 AgentMaintenanceRequest 和 AgentMaintenanceResponse。由已配对设备指定活动会话、对话 ID 和操作。检查返回已安装与可用版本，安装必须再次验证目标和本机安装源，不能执行客户端提供的命令。仅允许能确认来源的全局 npm 安装。查询和安装不占用输入的顺序键，主机级安装互斥。重启单独按会话排队，要求已有可恢复历史且 Agent 空闲、无待答。重用 SID 和 conversation ID，重建订阅，页面保持打开。更新成功才请求重启，失败保留手动重试。在线更新只针对 CLI。

### Codex 模型目录和轮次配置

b46652a 的驱动没有 model/list，配置仅写会话快照。隔离空目录下对已安装的 Codex app-server 请求两条目录，返回两项并带有 nextCursor。由 CodexSession 在后台按会话分页获取可见模型，单次最多八页、共八秒、512 项。只发布完整目录，失败后允许限频重试，关闭时停止。不扫描账户文件，不合并不同账号的结果。切换时验证目录，更新模型对应的推理选项。显式选择随下一次 turn/start 发送，包括压缩后的输入和新轮次问答。已有轮次的 turn/steer 不携带配置。

## 2026-12-17 异步传输改造

以 da7f404 的 V3、L1、Noise 和设备权限为不变边界。先用 64 个停在 HTTP 头阶段的连接验证线程数，再用配对模拟设备双向往返 512 B 和 64 KiB，逐条核对来源、顺序与载荷。旧版增加 64 个线程。以下设计替代 B3 的读写线程和出站超时轮询。

1. Relay 在 Tokio 上运行 Hyper HTTP/1、Axum 路由和 WebSocket 升级。限制接入数、HTTP 生命周期和请求大小。认证及 SQLite 在受限阻塞池执行。退出广播须覆盖半开连接、L1 和已登记设备。
2. 每台设备独占有序写队列，条数及字节双限，写超时或溢出关闭，销毁时按登记实例注销。在线路由复用收到的 Bytes，离线查库不持 Hub 锁。先写 L1 确认再上线。
3. Bridge 单一 Tokio 任务通过 tokio-tungstenite 收发，停止信号取消握手、传输和退避。回包与订阅通过 Notify 唤醒；仅 PTY 和屏幕需要定期采样。保留会话顺序、慢任务截止时间和有界分发。
4. 对比同一组回环负载，检查依赖边界，执行受限验证和隔离 Docker 测试。未获授权不部署。

## SQLx 迁移

Relay 与三个历史库改用 SQLx 0.9 的 bundled SQLite 驱动。Relay 保留单个持久连接、WAL、外键、5 秒忙等待以及原来的迁移编号。迁移在 BEGIN IMMEDIATE 后检查版本；认证相关多条写入使用 SQLx 事务，异常退出自动回滚，刷新令牌重放需要提交全族吊销再返回错误。外部参数全部绑定，数据库查询在现有受限工作池执行，网络任务不等待同步锁。Bridge 只读打开第三方库，禁止创建缺失文件或修改日志模式，忙等待 3 秒。测试使用合成数据，覆盖并发、回滚、缺失库、只读与 WAL，最后用 Docker 启动发布程序。

## 重连与职责边界（2026-12-17）

- 依赖方向为 Bridge 服务 → 进程驱动 → 会话。会话独占消息和订阅状态，压缩状态、上下文计算不依赖进程驱动。订阅在会话锁内完成快照和登记，保持原序号与事件顺序。
- Codex 的 item/completed 优先提交正式正文。仅当本轮成功完成且仍有未消费正文时补交一次，不把失败、打断、思考文本或其他线程的事件转成回答。迟到的同一条目通过 ID 排重。
- 手机的历史更新在 Room 事务内检查请求时的尾部。新推送抢先写入时仅补缺口。重置页为空或与现有记录重叠且同链但落后时保留缓存并重试。同链刷新保留更早分页，身份不同的重写仍可切换。压缩清理仅可移除末尾单个未完成的系统占位。真正回退到同链短前缀与主机临时落后无法仅凭序号区分，当前优先保护本地已提交回答。
- Relay 的 HTTP 请求体先领取字节配额，再读取，任务取消后仍在运行的阻塞工作持有对应配额。设备从 L1 查询前到发布在线状态共用一张握手票据。吊销在同一个 Hub 临界区内使旧票据失效，跨网络和 SQL 操作不持有 Hub 锁。
- 生产 SQL 只由 migrations/ 提供。已发布的两份初始脚本与 fixtures/migrations/ 冻结样本逐字节对照，新增变更追加迁移。认证、推送共用 net/outbound 的出站接口，不依赖 Agent 进程模块。

### 用户上传附件回放

实时与历史出站副本都只识别用户正文末尾独立成段的上传引用。路径必须在原会话目录的 .docklet/attachments 下，带 12 或 24 位十六进制前缀，不接受符号链接及子目录。卡片沿用媒体数量、大小限制及文件版本标识。保留正文、序号和消息 ID，文件缺失时仍能从原始引用识别文件名。

## 原生会话权限

Bridge 通过 Hello 的 native_access_v1 宣告支持原生权限核验。SessionConfig.runtime_mode 表示进程确认的当前模式，Unspecified 表示未知或自定义策略。supported_runtime_modes 为空时不接受设置。仅模型和推理强度请求须保持权限字段为 Unspecified。权限切换不持久化到默认模型，历史恢复和进程重启重新读取原生状态。

设置权限与提交输入、重启共享输入锁，忙碌、压缩、等待交互或已有批次时拒绝。读线程交付回执时不获取输入锁。更新只合并权限字段，保留并发到达的模型、额度与活动时间。权限只约束当前 Agent 的执行，不约束独立 Shell 或 Bridge 文件接口。

Codex 初始化启用 experimentalApi。新建与恢复从 approvalPolicy 和 sandbox.type 识别状态。thread/settings/update 需要成功响应及同一 threadId 的 thread/settings/updated 通知，顺序不限。审批策略与沙箱组合必须匹配，只有 never 加 dangerFullAccess 才显示完全访问。Claude 从 initialize 读取 current_permission_mode，切换核对 control_response 的请求编号、成功状态与返回的 mode。OMP 根据 --approval-mode 展示启动设置，Pi 和 ACP 驱动不推测权限。详见 [访问控制核查](access-mode-audit.md)。

## Agy 密钥环超时恢复

在启动 agy 或后台发起额度刷新时检查本机 Agy 缓存目录的 antigravity-keyring-unavailable。正常路径没有额外进程。只处理当前用户的私有单链接普通文件，内容须为最近一小时的 UTC 时间戳。拒绝符号链接、异常长度、未知格式和未来时间。进程内两次探测至少相隔 5 分钟，不启动定时任务。

通过 busctl 查询默认密钥集合的 Locked 属性，禁止自动激活和交互授权。只有已解锁且 agy login --status 明确返回未登录才尝试恢复。无密钥服务、超时、其他错误或已有登录均不改动标记。探测上限分别为 2 秒和 4 秒，超时后最多另等 1 秒强制终止。

用禁止覆盖的同目录重命名临时移开标记，再次检查登录。成功后清理备份，失败则还原。若 CLI 生成新标记，以新标记为准。不读取登录令牌，不自动登录，不修改 Agent 权限。进程在临时移开后异常终止可能留下 sidekick-probe 文件，后续探测拒绝覆盖它。

## 历史会话的来源

HistoryEntry 字段 10 parent_id 只传同一工具内的会话编号，字段 11 relation 区分无关系、子任务与 Fork。Conversation.resumable 独立表示恢复能力。子任务在列表与按编号恢复时都受只读约束，分叉不提升原有权限。标题、时间、目录相同不能证明存在关系。

Codex 读取 thread_spawn 或 forked_from_id，Claude 使用所属会话目录和子日志名生成独立标识，Agy 和 OpenCode 使用数据库父编号，Pi 和 OMP 从 parentSession 取原生编号，忽略消息级 parentId。原生来源缺失时才补充同工具、同提供方的 Sidekick 分叉记录。列表缓存未命中时建立索引，在分页前把祖先移到首个后代前。缺失上级、过滤条件和环路均不得导致记录丢失。

## 历史缓存和分页

同一工具与目录共享一次读取，清空列表后进行中的旧查询不能覆盖新快照。列表缓存最多 32 个键，按条目估算总预算 8 MiB。独立会话按时间和原始序号逐页选择并排序，存在父子关系时先确定完整来源顺序，避免跨页重排。每次未命中仍由原生解析器枚举候选，不能把旧索引当成当前会话清单。

Bridge 状态目录内的 .history-index/summary-v1.db 使用 SQLx，私有目录模式 0700，包含路径、标题、预览与关系等敏感摘要，无消息正文表。含文件大小及修改时间的匹配才可复用，索引按行数和页数限制。内存摘要最多 8192 行，估算预算 8 MiB，磁盘错误时退回原始文件。仅在需要历史时加载。清理本地缓存时可在 Bridge 停止后删除该目录，下一次枚举会重建。日志删除后索引中的过期摘要可能保留到淘汰，但不会直接出现在会话列表。

## ACP 输入与上下文

同一进程只允许一笔在途的 session/prompt。OpenCode 追加输入在进程内按先后排队，最多 16 条、正文合计 256 KiB。输入回执表示已写管道或已入队。仅匹配在途编号的成功响应能推进队列。会话读取线程先提交上一轮正文和草稿终态，再取得输入锁推进，管道写入时不占用驱动锁。取消、错误和关闭会清空尚未发送的队列，返回原文及未发送说明。队列随会话销毁，Bridge 异常退出没有持久重放。没有自动超时重发，避免对结果未知的操作执行两次。等待审批时使用原有审批入口。

上下文容量和计数分开合并。读取首次握手、运行通知与回合结果，已确认的模型变化使旧窗口失效。缺少上限时百分比为 -1。OpenCode 仅精确匹配本地模型目录中的提供商和模型，缓存一个目录，最多读取 12 MiB、保留 16384 个窗口。原生窗口优先。Devin 仅读取主链末端 16 个节点中的最近有效上下文输入及输出，不累加缓存或分支消耗。OpenCode 查询最近 8 条助手消息。补查使用只读 SQLite，锁等待上限 50 毫秒，无常驻轮询。

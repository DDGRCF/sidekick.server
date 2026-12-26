# 验证手册

## 运行中发送

使用 make verify 的合成管道用例。runtime_acp 的 acp_steering_is_advertised_only_with_native_support 检查 Agy 的重叠 prompt、扩展请求、重复和提前到达的回执不会释放显式队列。acp_followups_wait_for_matching_completion 继续覆盖没有握手能力的四种驱动。runtime_pi 覆盖 steer 与 followUp，runtime_claude 覆盖两次轮末依次释放。frames 保留原始输入样本，并新增显式 delivery 往返。不得用真实会话压测。

## Rig 工具循环

dispatch_waits_for_current_final_reply_and_blocks_overlap 核对旧回复、进度、运行中正文、重复委派、重复跟进和空闲后的新回复。dispatch_timeout_blocks_replacement_agent 使用已到期的截止时间验证本轮停止派工。reads_scoped_artifacts_and_delegates_again 覆盖先收回执、再查产物和再次派工。

`project_rig_and_shared_skills_follow_one_precedence_order` 检查名称去重、简介与正文来源一致、缺失时回退和链接拒绝。`initialization_only_creates_rig_directories_and_refuses_links` 检查初始化权限、重复创建和链接拒绝。`auto_skills_load_pages_only_on_demand` 以临时后端提供用户根，检查启动后目录、手机列表、索引与跨页读取。

回环测试 interrupted_sampling_keeps_history_and_discards_partial_calls 依次模拟不完整的工具调用、503、429 和正常答复，核对每次模型输入、已执行工具结果和草稿替换。retry_respects_server_delay_credentials_and_stop 检查认证、普通参数错误、过长的服务端等待和重试中取消。failed_tls_handshake_has_one_bounded_retry_budget 与 lost_model_reply_retries_only_sampling 检查四次请求的硬上限。Pi 在两次轮询之间结束、重试中间状态、工具失败、同成员返工、重启及产物过期分别由 runtime/pi.rs、rig/tests.rs 和 rig/tests/delivery.rs 验证。

使用 make rig-test 运行定向回归。gateway_matches_user_pin_and_only_exposes_model_names 使用合成配置检查私有目录、网关匹配、重复模型、OAuth 排除和撤销。model_import_requires_confirmation_and_persists_by_workspace 检查发现不等于导入、未授权推荐、跨目录隔离、协议往返、未知模型、忙时拒绝、重启恢复和移除失效记录。official_dialects_stream_offline 还覆盖自定义 Chat Completions 网关和含斜线的模型名。

rig_provider::tests 通过本地回环和合成密钥检查四种原生流式响应。DeepSeek 路径还核对工具声明、编号、消息顺序、分片、未完成的流、取消和 401。测试只在回环端口使用明文 HTTP，不覆盖公网 TLS 或真实认证。

native_stream_reads_once_and_replays_one_result 从 RigRequest 进入工作线程，在两次真实 SDK 请求之间读取临时项目文件。第二次请求核对 read 回执的原编号和合成内容，提示词不得重复包含结果。空策略和未知策略必须在发送前拒绝，手机只得到一次读取记录和最终回复。losing_model_access_does_not_lock_an_active_approval 模拟运行中撤下模型配置，已打开的工作区应能查看进度、拒绝审批和停止，不能批准新写入或发送下一轮。

compaction_accepts_only_bounded_summary_text 检查 Rig 摘要不会接纳空输出、超长文本、工具请求或 JSON 派工。context::tests 用中文、表情和嵌套 JSON 对照 rig-memory 的消息估算，核对官方阈值、短对话、恰好满预算、临界组超限、首份摘要和增量摘要。compacted_dialogue_and_tool_pairs_preserve_control_state 在 8192 Token 窗口下使用长合成消息触发压缩，要求旧摘要随请求传入、保留最新轮次和工具回执、错误派工转成受限摘录且无执行副作用。

failed_inference_reports_only_the_category_to_the_phone 通过回环服务产生 401、403、408、429、503 和 400，检查手机收到固定错误码，错误正文不进入聊天，也不启动工具。timeout_and_cancel_have_distinct_notices 使用零时限和显式取消核对不同失败分支。

every_tool_has_a_unique_name_and_decodable_schema 从每个模型声明生成最小参数及完整参数，分别执行 Rig 校验和 Rust 解码，核对名称唯一且路由回原工具。read_policy_and_parallel_contract_share_the_runtime_access_rules 比较只读可见性、执行权限与并行子工具列表。新增执行工具时，在 registry.rs 声明参数和分类，并按编译器报告补齐 runtime.rs 的分派和专用测试。

原生工具回归用模拟的模型响应，覆盖只读筛选、并行夹带写入、参数嵌套、多余字段、调用编号、纠错上限、派工与 MCP 白名单和失败回执。tests::sdk 直接调用 rig-core 的公开 validate 运行五组上游校验用例，并对实际 read 定义做 JSON 往返、合法参数和多余字段检查。私有 compare_literals 的任意精度字面量用例留在上游。测试不需要 Pi、真实账户或外部网络。

批次回归对照 [Pi 1.10.0](https://github.com/earendil-works/pi/blob/v1.10.0/packages/agent/src/agent-loop.ts#L496-L656)。three_reads_do_not_trigger_a_format_retry 要求三项读取只触发一次推理。tests::batches 通过实际工作线程和临时目录验证读写顺序、失败项不打乱编号、截断时无副作用、重复编号拒绝、预算耗尽、审批不可复用、拒绝后只读、停止与追加指令。compacted_batch_keeps_every_call_and_error 检查超大结果裁剪后仍保留每项编号与成败。

可选实测需要预设 DOCKLET_RIG_MODEL 和 DOCKLET_RIG_API_KEY_FILE，会使用指定服务商的额度。只在已获授权时运行，测试用例以临时工作区、随机构建编号和临时文件检查读取、拒绝和批准，校验旧审批已失效。通过 RemoteConnection 调用真实处理器，不读生产会话，不启动 Relay。授权样本仅允许编辑 flag.txt 的单处文字，其他审批会中止测试。

```sh
make -C server lab-build
env -u DOCKLET_RIG_MCP server/target/debug/examples/rig_provider
```

read 应为 checked，reject 应为 failed，approve 应为 done，三项均应显示 verified=true。

任务测试使用隔离假模型、临时状态目录和注入的 Unix 秒。task_book_survives_reconnect 覆盖计划版本冲突、重启、重复计时、纽约春季夏令时和取消。one_shot_and_late_weekdays 覆盖单次、周末和多日漏跑合并。interrupted_runs_do_not_repeat_writes_or_delegation 验证不确定任务不会重派，且只读可重查。task_alerts_require_opt_in_and_never_include_contents 比较新旧握手和重连通知，phone_gate_and_policy 检查提醒不携带审批令牌。

`project_skill_is_scoped_to_one_auto_turn` 用合成目录核对空闲快照、目录名与简介、软链接和非法路径拒绝、空策略与独立回答拒绝手动加载、重复提交和文件移除。`auto_skills_load_pages_only_on_demand` 用假 CLI 核对自动发现、`list_skills` 和两页 `read_skill`，并检查独立回答拿不到索引。

`make rig-eval` 检查原始记录和归纳的筛选、归纳来源完整性、遗忘级联、按类型划分的时间候选、证据加分，以及同一快照上的反思循环。固定合成输入先查单日事实，再让模型搜索归纳、回查原文，最终只回填本轮所见的编号。另测跨时间范围、重复查询、指令夹带、伪造编号和取消。反思用例的模型是回调，未访问真实模型服务。

`make verify` 覆盖假 CLI 和 Bridge。retention_review_and_forgetting_survive_reconnect 用两个已确认来源提出一个偏好和一个归纳，同时拒绝虚假来源。逐条确认、从磁盘重读、遗忘其中一条来源，核对另一个来源和独立偏好仍在。proposed_memories_are_bound_to_visible_sources_and_turn 验证未完成的任务或已移交的工作不产生经验，删除来源也取消待确认的归纳。

`make verify` 另测库文档示例和 Bridge 存储适配。bridge_snapshot_keeps_legacy_keys 要求 facts、stamps 和 transfers 保持旧格式，拒绝缺少事实列表或含空事实的文件。snapshot_and_limits 验证无 stamps 的旧快照、容量、重复更新和克隆后遗忘。

单独运行 `make rig-eval` 可验证 [docklet-hindsight](../crates/hindsight/README.md) 库，包含 1.4.1 排序和裁剪回归。固定输入来自同版发布包的函数调用。用 A、B 表示语义候选，B、C 表示关键词候选，图谱只命中 C，时间只命中 A。A 已过去 365 天且时间接近度为 1，B 提及时间为明天，C 无日期。融合后 A 先于同分的 B、C，直通重排后分数约为 1.012、0.605、0.1。另测同分稳定性、跨名次重排、300 条截断、单候选、空候选以及时间分桶。成本为 10、2、3，预算 5 应选后两条，预算 1 应仅选首条。这里固定成本，实际分词差异单独记录。

主仓执行 `./scripts/rig-eval`。只使用本地合成数据时加 `--offline`，重新启动隔离的 Hindsight 对照时加 `--live`。加 `--json` 可保存逐题结果。评分和复现实验边界见[评测说明](../crates/hindsight/fixtures/README.md)。命令成功表示评测执行完整，答错题数需单独看报告。

`recall_tool_matches_documented_io` 用同一组 Orion 合成事实，经 JSON 解码和 Worker 工具入口检查结构、排序、类型、日期、零预算与首条超预算、无结果和错误参数。假模型从三条证据中引用一条，核对 `based_on.memories` 与原结果逐字段一致。另测伪造编号、重复引用、类型筛选排除中间关系和重载后编号稳定性。预期按公开文档编写，没有调用线上 Hindsight 或采集实际对话。

使用空项目，依次确认 `2025-03-10 Orion uses Atlas`、`2025-03-11 Orion tested Cedar` 和 `2025-03-12 Orion uses Cygnus`。第二条为经验，其余为事实。以下是本地测试实际检查的部分输出。比对其他实现时按事实内容和日期关联记录，不要求不同实现生成相同的编号。命中路径、浮点分数和模型措辞允许变化。

| 查询 | 输入选项 | 本地预期 |
|---|---|---|
| Orion | 默认 | 共 3 条，首条是 Cygnus |
| Orion | `types=["experience"]` | 仅返回 Cedar |
| 昨天 | `query_timestamp="2025-03-12T08:00:00+08:00"` | 返回 Cedar，与上一行编号相同 |
| Orion | `temporal_window` 起止均为 3 月 10 日 UTC 零点 | 三条均有 BGE 相似度，Atlas 提至首条，保留其余两条 |
| Orion | 严格范围 3 月 10 日全天 UTC | 仅返回 Atlas |
| Project | 把三条合成事实中的 Orion 换为 Project，时间窗为 3 月 10 日 UTC 零点 | Atlas 提至首条，保留其余 2 条 |
| Orion | `max_tokens=1` 或 `0` | 前者保留完整首条，后者返回空数组 |
| Orion | 反思时 `include_facts=true`，假模型引用第 1 条 | evidence 有 3 条，based_on.memories 只有 Cygnus |
| Orion | 忘记 Cygnus 后重新查询 | 剩余 2 条，已删除的编号不再出现 |

长期记忆测试使用合成事实和固定修订的 BGE。先在主仓库运行 `./scripts/rig-model`。核对 10 组 SentenceTransformers 参考数据的 384 维分量和 100 个相似度，最大绝对误差均须低于 1e-5。核对无字面交集的中英文语义命中、未命中、目录隔离、重载和忘记。中英文关系链要能追溯两跳并带回原文，忘记中间记录或把它排除在查询时间窗外时路径应断开。检查事件日优先于确认时间、闰日、UTC 日期边界和时间范围左闭右开。复现权重时按[模型说明](../crates/hindsight/assets/README.md)核对输出摘要。

运行 `make verify`，核对合成 Pi 测试从列举受管任务、读取对话、查询文本附件到补派和最终回复的顺序。模拟模型拒收隐藏思考、跨目录附件和凭据文件名。移交后旧工具编号失效，未知参数和与其他请求混发的派工应被拒绝。自动协作反复申请同一工具时每轮最多二十次调用，独立回答不执行查询。只使用隔离的模拟模型和内存会话。

工作区测试使用临时目录。核对只读拒写、逐次批准、拒绝、错轮次、旧令牌重放、命令在自动编辑下仍需审批、停止与追加指令、审批期间源文件变化、符号链接、硬链接以及并行读中混入写请求。MCP 测试仅与临时模拟 stdio 子进程握手和列出合成工具，无需配置外部服务。通过主仓库 `./scripts/update bridge --build-only` 验证隔离容器和本地构建。

检查 Rig 工作记忆时，只用合成对话和工具对。验证切分不拆轮次、保留最新调用、使用上一版摘要、拒绝摘要混入任务以及控制状态不因清理旧行而丢失。项目记忆测试覆盖旧文件加载、损坏时拒绝覆盖且仍能移交、召回无关问题返回空、避免 iOS 与 BIOS 误匹配、确认经验、删除和反思。离线测试不得连接真实模型服务。

## 恢复后切换模型与历史改名

ACP 恢复测试通过模拟 Agy 管道发送占位型号、迟到的目录和单独的窗口。确认占位回包中的用量不会进入当前会话，备用目录可刷新且不会覆盖原生选项。用注入的时间点和用量检查轮末写入延迟、前台刷新间隔、重复本地观测和在途结果失效。runtime_usage 使用合成转录检查长工具输出和跨模型边界。

在 `make verify` 中核对模拟 ACP 推送先于旧值回包、失效模型重选、拒绝切换及旧式模型接口。Codex 测试使用临时 sessions 目录、模拟 JSONL 名称索引和只读查询的本地测试库。在保持 rollout 和摘要缓存不变时两次修改名称，验证目录匹配、旧索引回退以及半行输入。不要用真实会话发送探测问题。

## 短暂断线与临时内存

`make verify` 中的 `reconnect_releases_queue_and_recovers_running_turn` 在仍有积压时丢弃连接，检查队列归零、会话仍运行、离线消息和待答请求可在原会话补发，且没有触发停止或中断。主仓库 `python3 tests/standalone.py` 用模拟 Pi 在提问中断开订阅，离线答复后重新订阅并处理审批。

`runtime_moves_message_parts_into_history` 和 `media_cache_moves_payload_and_bounds_reads` 核对缓存接收原始分配及读取边界。`preview_long_reply_preserves_unicode_and_markup_boundaries` 使用约 2 MB 的合成文本，覆盖多字节字符、跨行链接和截断。比较峰值时用相同构建配置在受限 Make 入口内单独测量该测试进程，不包含编译器或生产进程。

## 本地 CLI 与附件传输

执行 `make verify`，核对离线命令表、非法参数、会话身份、上传交错提交、停止保护、超限输入和事件断线。主仓库执行 `python3 tests/standalone.py`。模拟 Pi 应收到带附件引用的文本、选项 B、拒绝审批和中断。重复答复和旧对话必须报错。校验三个分块的上传、下载、卡片回读、私有文件权限及拒绝覆盖。可指定 `DOCKLET_BRIDGE_BIN` 复测正式构建。均使用独立临时目录和 socket。

在主仓库运行 `python3 tests/standalone.py`，可用 DOCKLET_BRIDGE_BIN 指向已构建的 Bridge。测试通过隔离 socket、模拟 Pi 和真实 Skill 样例核对受管绑定、独立表单容量、更新与过期版本拒绝、重复答复、取消、事件内容及超时和等待结束后的清理。与 Android 测试样例逐字节对照。make verify 中的 cli_surface_replays_on_v3_and_returns_only_to_owner 验证 V3 编解码、断线重订阅、重复点击和关闭后的磁盘状态。真机另验配对、会话列表刷新与断网恢复，不用真实对话做测试。

## 会话列表

make verify 使用合成的 Codex 和 ACP 事件验证标题按会话隔离、空标题忽略、过程消息保留和回复预览。历史样例覆盖 Claude 手动命名优先级，绑定更换不沿用上一会话的自动标题。

## 2026-12-23　ACP 问答与中断

运行 `make verify`。检查四个模拟 Agent 初始化、表单选择、撤销问题和中断回执。单独检查 agy 原始工具标题、混合题目、自定义文本、错误选项与重复提交。模拟忽略中断的进程，验证会话关闭且状态清空。真实设备验收需新建 ACP 进程，分别确认选项提交不产生普通输入，正常中断后可继续提问，无回执时仅对应会话结束。

## 2026-12-23　macOS 工作进程

检查普通目录不声明投屏，应用包内的固定工作进程可被发现。测试仅查看、交互降级、锁屏和父进程退出。Swift 协议测试与真实投屏验收分开记录，Linux 的测试不能代替 Mac 构建。

## 2026-12-23　Ubuntu 与 AMD 回归

在已有 ubuntu:22.04 和 ubuntu:24.04 本地镜像的 Linux 构建机运行 `make lab-build`（关闭 DESKTOP_PREVIEW），再运行 `deploy/test-ubuntu.sh`。隔离容器仅挂载复制的调试程序，检查启动、状态、空会话列表查询和停止。此项不验证桌面、systemd 或显卡。

另在具备桌面依赖的机器执行 `DESKTOP_PREVIEW=1 make verify` 和 `DESKTOP_PREVIEW=1 make lab-build`。运行 `python3 deploy/test-preview.py` 验证合成单屏、双屏、VP8 及自动选择的协商和退出。有 VA 设备时加跑 `python3 deploy/test-preview.py va-system`。测试不读取实际桌面，不构造接收端。在仅 AMD 输出的机器上核对 `target/debug/sidekick-bridge desktop-status` 返回 display_gpu=amd。使用合成源测试默认选择及 SIDEKICK_VIDEO_PATH=va-system，确认工作进程输出路径与 H.264 offer。再用隔离桌面检查授权、首帧、切屏、退出和 VP8 回退。区分 DRM 输出与实际编码设备，不能以输出名称代替硬编验证。

## 2026-12-23　独立运行

默认 make verify 覆盖残留编辑器注册表、配置开关、原生绑定持久化、独立终端目录及重复恢复。主仓库执行 python3 tests/standalone.py 使用隔离环境和临时模拟 Pi，验证无编辑器和 tmux 时的创建、停止、重启及历史恢复。

## 2026-12-22　降低投屏开销

检查核显及软件缓存不遮挡 NVIDIA，核对 5 分钟边界和正常结束刷新。固定 1080p 120 Hz 双屏输入核对 VA 缩放前限帧。VP8 使用运动彩条和移动球分别比较相同帧数的进程 CPU 时间。所有路径都要验证首帧、控制通道、单像素变化、关闭输入退出。

## 2026-12-22　编码器预热

DESKTOP_PREVIEW=1 make verify 覆盖多帧预热、格式就绪后暂停、连接后恢复。用独立工作进程的 --test-pattern --trickle --pointer 分别测试 H.264 与 VP8 的 offer，确认无应答前不报告 live。合成画面不能代替真实桌面延迟验证。

## 2026-12-22　投屏授权和画面准备

用隔离会话总线模拟 Portal 拒绝重复请求路径，验证四个授权步骤的标识互异。模拟 Start 返回一个来源后让 OpenPipeWireRemote 失败，确认依次收到 preparing 1 与 portal。DESKTOP_PREVIEW=1 make verify 检查来源数量边界和提前到达的 ICE。另用 --test-pattern --trickle --pointer 验证视频协商和退出，不连接真实桌面。

## 2026-12-22　投屏显卡选择

启用 desktop-preview 运行 make verify。对照 /sys/class/drm 下连接器 status、enabled 和所属 card 的 device/vendor，核对 desktop-status 的 display_gpu。使用 --test-pattern --trickle --h264 在本机回环验证选择路径，再通过 SIDEKICK_VIDEO_CACHE 注入其他输出类型的缓存，确认旧缓存失效。输出为 va 时注入 va:vp8 和 va:va，若 NVIDIA 可用，两次均应选 CUDA 或 NVENC。禁止记录协商正文。

## 2026-12-22　核显多屏验证

本机安装完整 iHD 驱动后检查 vainfo 和 gst-inspect-1.0 va。合成双屏以 1280×720 或 2560×1440 横屏和 720×1280 竖屏切换，分别指定 va、valp、cuda 和 VP8，逐次确认接收端尺寸变化并检查无 gst_video_frame_copy 断言。另用 GStreamer 合成 1920×1080 的 XB24 DMA-BUF，经 videorate 和 vapostproc 输出 NV12 VA 表面到 vah264enc。此测试不覆盖真实 Portal 和 PipeWire 的缓冲类型。

## 2026-12-22　投屏 v5

启用 desktop-preview 执行 make verify，核对帧 92 和 93 的双向候选、先于 offer 的候选、候选边界、缓存过期与局部单像素变化。合成测试接收端以 --test-pattern --trickle 启动工作进程，按 BUNDLE 的第 0 条媒体线交换 ICE。只记录阶段时间、路径和尺寸，不记录 SDP 或候选。使用 SIDEKICK_TEST_MULTI=1，在横竖两个来源间切换四次，检查尺寸和退出。真机测试须另行确认实际解码器、输入时延、息屏影响、VA 驱动和内存类型。

## 2026-12-22　投屏锁屏提示和重连

断线宽限测试使用注入的 Instant 覆盖短断线、超时、恢复、再次断开和终止。验证仅查看授权不能恢复键鼠模式，恢复不能使用 choose_again，旧连接轮询仍然失败。Android 用虚拟时间验证恢复期限、退避、授权拒绝和循环保护。系统防休眠效果、网络切换和前后台切换需要另行真机验证。

启用 desktop-preview 验证 locked 错误区别于预览结束。Android 测试验证重连保持原模式，只在点按仅查看后关闭键鼠。

运行调试构建的 `target/debug/sidekick-bridge desktop-status`，对照 GNOME GetActive、已连接显示器的 DPMS 与 Portal 运行状态。使用不存在的临时 D-Bus 地址时屏保和 Portal 应返回 unknown。合成测试覆盖双屏关闭、部分开启、属性缺失及无输出。

## 2026-12-22　按模型查询额度

启用 desktop-preview 执行 make verify。模拟 Pi 四种响应，检查重置时间、使用比例、账号指纹、过期和不支持的登录。检查 OMP 同一快照服务不同会话、同名多账号、缺少用量的账号、未知供应商及迟到响应。Android 全量测试覆盖工具汇总与模型额度隔离、通知隐私和排序。所有样例均为合成数据。


## 2026-12-18　模型切换

验证 ACP 两种切换接口、拒绝和不匹配、窗口与用量分批到达，以及切回原模型只恢复容量。Pi 区分空会话和统计暂缺。


## 2026-12-18　Agy 模型回填

基线 63d5cd6 加 Grok 和 ACP 工作树。受限 make test 的 runtime_acp 覆盖历史带模型、恢复响应仅有档位。旧实现模型为空，修复后 20 项通过。目录测试覆盖去重、分组、直接模型编号、迟到结果、无默认项和已确认模型优先。日志位于 /tmp/oms-agy-resume.fJLI3hud 下的 red、green 和 full。Docker 继续使用临时管道传输同一测试清单。追加两个模型切换接口的成功、拒绝、返回其他模型测试后，final 记录本机 725 项、Docker 716 项和发布启动通过。没有读取手机真实会话日志，未验证截图对应的具体 ACP 报文或真实推理模型。

## 2026-12-18　Grok 命令别名

基线 63d5cd6 加当前工作树。受限 make test 的 runtime_quota_fetch 在仅有 ~/.grok/bin/agent 的模拟安装中复现 grok binary not found。回归场景包含双入口优先级、Cursor 同名链接和 PATH 中独立的 grok。通过空临时 HOME 检查本机 Grok 1.0.112 的两个入口，均支持 agent stdio --help。未发送真实消息或请求账号额度。本机 721 项、Docker 712 项和发布版 ec05022c 的隔离启动检查通过。常规容器暂存遇到 tmpfs 用户配额限制，改用 tar 管道将同一清单分批送入断网容器。记录见 /tmp/oms-grok-test.8F1mIm 的 red、full、stream.sh 和 docker。

先标记每一项为通过、失败、阻塞或未测。每个结论要有命令、输入规模、断言、原始结果位置和可复现的提交。V0 与 V1 的隔离验证已可运行，包含状态恢复、配置、日志与跨进程写锁。其余按阶段验收。

## 2026-12-18 ACP 首次运行反馈

基线 63d5cd6 加追加输入工作树。受限 make test 执行 runtime_acp。模拟进程返回握手后暂停事件，首次提交后立即检查运行状态、开始时间、订阅事件和消息序号。Agy 旧实现的运行状态断言失败，修复后 19 项通过。覆盖 Agy、OpenCode、Devin、Grok，追加不重置计时，关闭后迟到的事件不能重新激活。原始记录位于 /tmp/oms-first.5MW1se 的 red、green、full。本机 719 项、Docker 710 项和发布版 4d006ba1 隔离启动检查通过。未部署，未测量真实模型或移动网络耗时。

## 2026-12-18 ACP 追加输入

基线 63d5cd6。通过受限 make test 运行 runtime_acp 的 acp_followups_wait_for_matching_completion。修复前 Agy 第二条输入返回 Unsupported("ACP turn in progress")。修复后四种 ACP 握手分别提交三条消息，断言写入次序、前一条完成前无额外请求、重复完成不多发、最终空闲和用量更新。runtime_acp 共 19 项通过。本机 719 项和 Docker 710 项通过，发布版 86b36964 在隔离容器中启动检查通过。使用模拟管道，不向真实账号发送测试消息。原始记录见 /tmp/oms-agy.bQioK7 的 red、green 和 full。

## 2026-12-18 长会话回收与草稿延迟

基线 dc1e19b 加工作树。父仓库运行 `./scripts/update bridge --build-only`。结果位于本机 /tmp/oms-p0-1218 的 red、green、rust23。原用例中会话转分页仍占 989873 字节，结束的草稿占 65536 字节，相邻快照未合并。修复后通过本机 719 项、隔离 Docker 710 项。检查范围如下。

- 10000 条后再追加触发历史分页，正文计数归零。重新订阅能收到 Reset，最近用户序号及消息序号保持不变。
- 30 份从 1 至 30 KiB 的同轮草稿排队后保留 1 与 30 KiB 两份。取消订阅后队列计数归零。虚拟时钟在上一帧后 39 毫秒触发追加，剩余等待 1 毫秒。
- 注入时刻检查过期正文与热正文，读者的快照仍有效。最后一个读者退出后可回收缓存组。
- 首次发布构建中断。开始整批时 MemAvailable 3472812 KiB。10:45:57 内核记录 global_oom，rustc 收到 SIGKILL，systemd 报 sidekick-rust-build.scope 峰值 957 MiB，外层命令退出 1，退出后可用 1394348 KiB。
- 主机内存恢复后增加低内存停止保护，单独执行受限的 make release-build 和 OMS_TEST_IMAGE=oms-rust-tests:local deploy/test-release.sh。构建峰值 1074266112 字节，隔离启动检查通过，记录见 /tmp/oms-p0-1218/manual-release。11:09:55 用户服务 oms-switch-QOv6H48J 确认 Bridge 切换成功，运行文件摘要前缀 b28ee61d，健康检查通过。
- Android 基线 75baf66 加工作树，父仓库 update android 离线构建 0.3.23，使用 0.3.22 对照签名。app23 日志对应 446 项测试通过。未测真机端到端耗时和生产常驻内存。

## Codex 模型目录

- 以临时空 HOME、CODEX_HOME 和空工作目录启动 codex app-server，执行 initialize、initialized，再发送 model/list，limit 为 2，includeHidden 为 false。观察到两项和非空下一页游标。未发送对话。脚本和输出位于本机 /tmp/oms-link.Uc7xAUOu 下的 probe 和 probe.log。
- make verify 和 OMS_TEST_IMAGE=oms-rust-tests:local make docker-test 覆盖两页目录、隐藏项、重复项、游标环，以及新轮次携带模型和强度、追加输入不携带模型。分别用 make lab-build 和 make release-build 生成容器输入。OMS_TEST_IMAGE=oms-rust-tests:local deploy/test-release.sh 检查二进制启动。同目录保留 verify.log、docker-test.log 和 docker-release.log。未在真实账号验证模型可用权限及手机操作。

## 输入顺序及维护回归

- 对当前提交依次执行 make verify、make lab-build、OMS_TEST_IMAGE=oms-rust-tests:local make docker-test、make release-build 和 OMS_TEST_IMAGE=oms-rust-tests:local deploy/test-release.sh。核对输入确认早于回复且仅一次，问答不变成常规输入，维护帧在编解码与清单中一致。原始日志在本机 /tmp/oms033.yWVJQoP4 下的 verify.log、docker-test.log 和 docker-release.log。
- 只读预检通过。临时脚本 check 对当前 PATH 中 Codex、Pi、OpenCode、Gemini 的 npm 包路径、名称、三段版本号和 registry 最新版本响应逐项检查，结果见 registry.log。该检查未执行安装。
- 未测的端到端场景应在隔离工作站安装旧版 npm CLI，先验证运行中拒绝重启，再等待空闲，确认安装并检查原会话 ID、目录、草稿、历史和后续消息订阅。另模拟断网、目标版本变化及恢复失败。若原进程已关闭而新进程启动失败，应从历史恢复，当前没有自动降级。

## 账户和工具状态回归

从 `1fb198c` 开始，原先 `tool_quotas` 使用空实现，Codex 仅保存原始事件，命令无输出时未产生结果。用合成数据和管道替身验证以下行为。

- `tests/runtime_codex.rs` 验证冷启动调用、独立套餐、主副窗口、迟到通知、上下文窗口缺失、跨线程过滤和空结果重复通知。
- `tests/runtime_usage.rs` 在最近的用量后附加 300000 字节，验证有界恢复。
- `tests/runtime_quota_fetch.rs` 验证授权头不进入 GET 进程参数，OpenCode 未知窗口不会伪装为零用量。
- 依次执行 `make verify`、`make lab-build`、`make docker-test`、`make release-build` 和 `deploy/test-release.sh`，容器镜像由 OMS_TEST_IMAGE 指定。测试不读取工作站真实聊天或令牌，不调用真实计费接口。

## V0　每次交接

1. 确认分支和工作树。工作区有他人修改时只处理本任务文件。先读基线测试里的断言，补一个能失败的 Rust 测试。记录失败原因，确认它确实检测目标行为。
2. 用 `make check` 迭代。交接前串行运行 `make verify`，保留退出码、测试数、失败数、忽略数和峰值。检查当前阶段应执行的测试确实被发现，零测试不算功能通过。
3. 检查 `git diff --check`、`git diff --cached --check`、Cargo.lock、新增 feature、生成源码和所有新增 crate 根的 lint。核对隐私和资源清理。契约变更另行评审，不能自己改输入和预期来消除差异。
4. 更新阶段状态、Go 测试映射和帧覆盖表。所有待迁移项都须在 P7 前有测试或明确批准的豁免。未能执行的检查保留为未测。

### 基线与隔离

V3 已有意修改协议。以下 proto 差异用于逐项审查。对照 [V3 设计](design-v3.md) 检查字段号、保留字段、生成结果及 Android 实验分支的协议摘要。

```sh
BASE=a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3
git diff "$BASE" -- proto/sidekick/v1/remote.proto
git show "$BASE:internal/sid/testdata/vectors.json" | cmp - fixtures/sid/vectors.json
git show "$BASE:internal/noise/testdata/interop_vectors.json" | cmp - fixtures/noise/interop_vectors.json
git grep -n '^func Test' "$BASE" -- 'internal/sid/*_test.go'
```

对照程序仅在另一个临时目录构建。需要 Go 基线时用 `git worktree add --detach "$(mktemp -d /tmp/sk-go.XXXXXX)/baseline" "$BASE"`，记录输出路径。单独以同等资源限制运行目标包的离线测试，限制 Go 的并发为 GOMAXPROCS=1、-p=1、-parallel=1。不要运行带真实令牌的 Live 测试。使用现有的固定输入导出规范化预期。缺少缓存或管理端构建产物时记录阻塞，不更改基线来跳过验证。完成后只对该临时且干净的 worktree 使用 git worktree remove。

运行测试服务前创建权限 0700 的独立目录。分别给两版设置不同的 HOME、XDG_CONFIG_HOME、XDG_STATE_HOME、XDG_RUNTIME_DIR、数据库、socket、tmux 名称和回环临时端口。清除真实凭据环境变量，使用模拟子进程、临时密钥和本地推送接收器。禁止在实际的 ~/.codex、OpenCode 数据库或当前 Bridge socket 上做回放。

## V1　身份、持久化与锁

- 对每个固定输入比较完整字符串和错误类别。SID 对照使用样本的虚拟 home `/home/r` 和 nvim_cwd，不创建这些路径。单测另覆盖工具名长度 15、16、17、18，实例号非法大小写与空字段。
- 并发申请同一 writer lock，只允许一个写入者。模拟持有者正常退出、意外退出与重启。损坏配置必须可定位且不泄露值，失败写入后原文件保持可读。
- 同一 cwd 两个实例和同一会话重新绑定各跑一次。未明确匹配时不得回退到目录最新会话。

## V2　协议与历史差分

- 57 个 Frame.body 分支逐项填写 frames.md。V3 使用独立 Android 实验客户端与 Rust 双向编解码。Go 旧帧用于确认版本拒绝，未变的业务语义可单独差分。一般比较字段语义、oneof、枚举、空值、错误码。确定性锚点、分片头和固定密码学向量逐字节比较。V3 必填身份缺失时显式拒绝。
- 用 0、1、99、100、500、501、1201、10000 条消息测试。默认取尾部 100 条，上限 500。序列 1 到 1201 首次取 500 条应得 702 到 1201，before_seq=702 取 202 到 701，after_seq=1200 仅得 1201。V3 请求缺少游标、after_seq 为 0 或线缆重复给出互斥游标时必须拒绝。before_seq 为 0 表示首屏。核对 has_more 和严格升序。
- 逐页重组与完整解析逐项比较。覆盖缺号、同 seq 工具更新、历史重写、同长度替换、压缩、文件轮换和丢失锚点。reset 后客户端只替换目标会话。恢复后第一条新增消息不能复用已有序号。

## V3　消息不丢不重

用可控时钟在订阅快照前、快照与实时队列交界、输入确认前后、最终提交前后分别断开。每组固定种子重复 20 次。记录请求号、会话标识的散列、消息序号、事件号、轮次、草稿版本和最终计数。

| 输入 | 必须观察到 |
|---|---|
| 同文连续提交两次，各有独立请求 | 两条用户消息，分别匹配自己的确认 |
| 同一事件重放、旧订阅延迟返回 | 不重复渲染，不覆盖新会话 |
| event_seq 跳号，消息 seq 连续 | 触发有界补齐，不能把两种序号混用 |
| 旧 revision 在新草稿之后到达 | 草稿不回退，提交后不再复活 |
| 工具 edit 开始、局部更新、结束 | 工具名和输入不因缺省字段消失，结果只配对一次 |
| 慢订阅者、取消、重连 | 正常订阅者不被阻塞，队列受限，恢复后最终消息一致 |
| notify-only 和全量订阅并存 | 通知通道无聊天正文、草稿和 PTY 内容 |

首订阅 initial_tail_limit 仅在零游标时生效。非零游标从断点补齐。输入确认不等于最终提交，不明确是否送达时不能盲目再次提交。最终对比持久历史与客户端视图的角色、顺序、内容摘要和调用 ID。

## V4　Agent 行为矩阵

对每个 Provider 分别记录新建、恢复、流式、工具、提问、审批、停止、异常退出、命令、模型、上下文、额度和套餐。每格填写测试名、未支持原因或阻塞点。使用假进程逐帧回放，测试拆行、合帧、空行、非法 JSON、超时与关闭后迟到事件。不得按同一段文本判断去重。

专项覆盖 Codex 同步和异步提问、Pi 停止后迟到启动、Claude 工具终态、OMP 命令、OpenCode 恢复时零 token 快照、其他 ACP 的授权范围。错误选项必须允许重新回答，重复回答不能二次触发。额度并发查询合并，失败不清除有效缓存，不推测 Plus 或 Pro。

## V5　终端、文件和中继

- PTY 首次 attach 收到 reset，后续字节保序。跨包 UTF-8、ANSI、resize、断开、再 attach、接管和回收逐项比对。所有测试结束检查进程、文件描述符、临时目录和 socket。
- 文件按上限减一、等于、加一测试。内联 6 MiB，流式 48 MiB，单次上传 16 MiB，默认块 256 KiB，最大块 1 MiB。模拟乱序、越界、错误散列、跨设备续传和取消。第九个并发上传必须受限，空闲 10 分钟用模拟时钟触发清理。
- Noise 分片头 9 字节，最大载荷 60000 字节，整帧 8 MiB。覆盖零长度、分片边界、损坏、截断、认证失败、未完成分片堆积和重连。已知测试密钥只用于固定向量。
- Relay 校验 16 字节目标前缀及转发后的密文。设备撤销、路由禁止、背压关闭码分别为 4401、4404、4429。模拟无权用户、已撤销设备、过期授权与重复刷新。只在临时库测试迁移、重启、事务失败和恢复。

## V6　跨端集成

主验收使用 V3 App、Rust Bridge 与 Rust Relay。Go Bridge 配原客户端只作隔离对照。混合 Relay 仅验证 L1 和密文转发，不要求 Bridge 兼容旧应用协议。共用相同模拟输入，每轮全新测试身份。检查配对、冷启动、后台再进入、断网恢复、发送、审批、附件、终端、通知和退出。补 Android 与 Neovim 实测，记录客户端版本。无设备时标未测，模拟结果不能代替真机。管理端对照基线页面逐条验证授权、操作和审计。

## V7　性能与回退

先正确性后性能。相同机器、相同资源限制、同等优化级别、同一组输入和子进程。测量期间不编译。两个版本轮换顺序，各预热一次、测五轮。每轮独立进程。样本不足不报告 p99。下面是实验目标，可根据首轮基线另行评审。

| 场景 | 记录 |
|---|---|
| 空闲 10 分钟，分别保持 0、1、4 个模拟 Agent | 主进程 RSS、PSS、CPU、服务组 anon/file、子进程占用 |
| 1 万条历史取 100 条，分别冷读和热读 | 延迟、分配量、峰值、结果摘要 |
| OpenCode 1500 条固定消息，正文每条 512 字节 | 恢复耗时、数据库加载次数和内存峰值 |
| 10 分钟每秒 20 个草稿，穿插工具和最终提交 | 端到端 p50、p95、p99、队列峰值、丢重数 |
| 连续 100 次订阅、断开、重连，最后空闲 5 分钟 | 残余任务、FD、内存曲线、丢失与重复 |
| 已缓存依赖的独立首次构建，随后改一处函数再检查 | 时间、memory.peak、失败原因，分开记录构建与运行 |

每秒读取 /proc/PID/smaps_rollup 和对应 cgroup memory.stat，短任务另记 memory.peak。不能把文件缓存或整个 Agent 树记为 Bridge 堆，不能把累计分配当成 RSS。对比只用同口径数据。

建议替换门槛为全部关键断言通过、丢失与重复均为 0、没有未解释的持续增长，且主要负载下主进程 PSS 中位数下降至少 20%，端到端 p95 回退不超过 5%。低内存构建必须成功。不达标就保留实验分支，说明瓶颈。

回退演练先停止实验进程，确认写锁和端口释放，再用原版程序与测试前快照恢复，验证历史游标、配对、授权和消息补齐。两版禁止并发写同一库。不可逆迁移在演练成功前不得进入发布流程。

## Docker 与手机浏览验收

使用同架构的 Fedora 43 或兼容运行库，宿主机安装 jq。下列步骤在 Rust 根目录串行执行。测试镜像从标准输入读取构建文件，不向 Docker 传整个仓库。

```sh
docker build -t oms-rust-tests:43 - < deploy/Dockerfile.tests
make docker-test
```

受限 make 在宿主编译，测试清单由 Cargo JSON 生成。测试进程只在禁网、只读、单 CPU、768 MiB 内存的 Docker 中运行。临时副本保留编译时绝对路径，退出时清理。可通过 OMS_TEST_IMAGE 选择离线镜像。此次使用本地 Fedora 43 镜像加入 tmux 3.8、git、kill、terminfo 和对应动态库。doctest 在 make verify 中另验。

### 初版单模型实验记录

2026-12-16 实验 Bridge 已由样例程序切换到 Pi 1.10.0。启动时直接执行 serve，不再执行 pi --seed。以独立目录提供 Node 24、Pi 及启动脚本，优先放在 PATH 前端。只读挂载权限 0600 的单供应商 models.json，仅保留 commandcode 的 recursive/flint-v1.1:free。此版本显式指定 provider、model 和 session-dir，清除容器内指向宿主回环的代理变量。禁用工具、扩展、MCP、技能、上下文文件和提示模板。禁止把密钥写入镜像、仓库、日志或 APK。实验环境使用外部推理服务，请用非敏感内容试用。

Pi 1.10.0 恢复样例时需要版本 3 的 JSONL、ISO 时间、正确的父节点和助手消息用量。样例用量填零，保留模拟来源。请勿对真实历史执行转换。连接码、Relay 身份及应用均保留。旧 APK 登录页仍显示模拟说明，离线预览和预置消息为合成内容，连接后新回复由真实模型生成。

### 局域网试用

本次实验使用 Docker 网络 oms-rust-v3。Relay 只监听共享命名空间的 127.0.0.1:18093，TLS 入口仅在指定局域网地址和本机回环开放 18443。独立数据库、签名密钥、Bridge 身份、模拟工作区全部为临时数据，重启主机后不可依赖。禁止挂载真实用户目录或用生产凭据。Bridge 仅允许 pi。登录程序只监听回环 18094，最多接受 64 次请求，连接码有效 24 小时，成功后自行退出。登录后使用已固定公钥的 Noise KK。实验 Bridge 的访问令牌有效 7 天。

1. 保留原版，另装 OMS Rust。在同一局域网使用默认地址。USB 调试可执行 `adb reverse tcp:18443 tcp:18443` 并改填 `https://127.0.0.1:18443`。
2. 在 Docker 主机执行 `docker exec oms-rust-login cat /run/oms/code`，只在手机输入。需要新码时执行 `docker restart oms-rust-login` 再获取。换码不会吊销已登记的手机。
3. 打开 Rust 工作区的 Pi 历史，先检查两条消息的连接测试，再依次查看 10、120 和 550 条样本。验证首次打开、快速翻页、返回阅读位置、切后台重连和流式结束。相同机型和网络下记录冷开首屏耗时、分页耗时、掉帧与峰值内存。离线预览只验证界面。
4. 结束试用可单独停止 `docker stop oms-rust-login oms-rust-bridge oms-rust-tls oms-rust-relay`。不要停止生产服务或清理共享 Docker 数据。

### Command Code 免费模型实验

使用独立实验目录，保留原 Bridge、Pi 进程和手机配对。登记器启用 OMS_LAB_FREE=1 时使用名称 OMS Rust · Pi Free。每次只运行一个登记器。实验 Pi 禁用工具、扩展和 MCP。不要复制生产会话或输出密钥。

1. 以 0700 的实验目录准备 Pi 配置。执行 `deploy/pi-free-models.sh "$PI_SOURCE" "$LAB/home/.pi/agent/models.json"`。两个文件必须不同，源文件包含 Command Code 的 OpenAI 兼容配置。脚本无需账户令牌查询公开目录，只将免费条目及该供应商的配置写到目标文件，权限 0600。目录变更时重跑脚本，新建会话读取。不要将输出文件放进仓库。若单文件挂载，原子替换不会更新容器内旧 inode，应挂载实验目录。
2. 在实验 Docker 内运行 `pi --list-models`，核对所有 ID 都有 :free 后缀，与 https://api.commandcode.ai/provider/v1/models 的免费聊天目录一致。确认默认模型仍在列表。不能使用宿主回环代理地址。
3. 使用临时设备完成 TLS、Noise KK、V3 Hello。新建 Pi 会话，读取 SessionConfig。对每项依次通过 SetSessionConfig 设置 ModelOption.id，并核对响应中只有一项 current 且 id 与 model 相同。提交目录外模型应报错，重读配置保持原选择。
4. 用合成提示检查回包中的模型，确认每个免费模型均可真实推理。结束测试会话并撤销测试设备，清理临时配对记录。新的实验实例需要独立配对，旧端登录状态不会自动迁移。

### 上下文用量验收

1. 仅在 Pi Free 隔离实例中将 `deploy/pi-free.sh` 安装为 `/pi/bin/pi`。Node 位于 `/pi/node`，默认免费模型 ID 存在 `/pi/bin/model`。新建会话指定默认模型，恢复走 Pi 自带的模型选择。只配置免费模型，不挂载宿主 Agent 目录。
2. 新建 Pi 会话后 GetSessionConfig 应有初始用量和模型窗口，依次切换每个可用型号，对比公开目录 context_length。未知占用不能显示为已用 0。重复用量不触发额外广播。
3. 订阅 STREAM_MESSAGES 后发送合成输入。检查运行中和运行结束的 ConfigUpdated，结束后 GetSessionConfig 中的 used_tokens、max_tokens 一致。按原会话 ID 恢复，再核对模型与占用。上限较大时整数百分比可能为 0，需同时核对实际 token 数。
4. 运行 tests/runtime_pi.rs、runtime_acp.rs、runtime_codex.rs、runtime_claude.rs 与 runtime_session.rs 对应的受限测试。覆盖跨线程通知、累计用量与最后请求的区分、缓存统计、恢复时空占位和运行状态变更。ACP 未声明窗口时只显示 token 数。历史回填沿用已有解析器，Claude 和 Antigravity 历史上限可能是按模型推断值。

## Bridge 内存专项

2026-12-16 在 experiment/rust 的 3f0595b 加已有上下文改动上比较优化前后两个 dev 构建。运行 `make verify`、`make lab-build`、`OMS_TEST_IMAGE=oms-rust-tests:local make docker-test`。宿主 634 项通过，含 9 项文档测试，Docker 625 项通过。专项覆盖 Pi 树分支追加与循环、流式增量和终稿、事件共享、慢订阅合并与超限、会话预算和 Reset。

每版使用独立 Fedora 43 Docker 容器，1 CPU、192 MiB、禁用网络和交换，仅通过 Unix socket 调用。放入 10、120、550 条三份 Pi 合成历史。启动 1.5 秒后采样，循环十轮，每轮请求一次 history 并断言有三项，再对同一份 550 条历史按 after 为 0、50 至 500 请求 messages，每页断言返回 50 条。计时排除启动和最后等待，完成后等一秒再读取 /proc 下 smaps_rollup 的 Pss 和 status 的 VmHWM。新旧交替，各运行三次取中位数。

| 指标 | 优化前 | 优化后 |
| --- | ---: | ---: |
| 空闲 PSS（MiB） | 6.96 | 6.91 |
| 读取后 PSS（MiB） | 11.06 | 8.50 |
| 峰值 RSS（MiB） | 12.66 | 10.07 |
| 十轮总耗时（秒） | 1.657 | 0.209 |

空闲差异在采样波动内。结果只覆盖 Bridge 重复读取未变化的历史，不含 Agent 子进程、真实模型或手机。原始对照记录位于本机临时目录 /tmp/oms-memory.z0qodn/paired.log。

连续同类型增量按 40 毫秒间隔发送快照，后续已增加停顿补发，详见下节。新启动按活跃消息、草稿、订阅逻辑字节及每个在途恢复 8 MiB 预留做 96 MiB 软准入。该值不限制整个进程 RSS。单会话超限后分页依赖 Agent 已保存的历史。后续用真实 Agent 核对落盘晚于 Reset、重连和轮次结束时的可见性。

## Pi Free 文本调用与流式停顿

在 3f0595b 加已有内存优化的工作树先回放两项失败。将调用标签拆分后旧草稿显示半截标记，连续写入三个字后保持管道开启，订阅者一秒内未收到完整短句。复现只使用合成数据，不读取用户对话。

- 运行 runtime_pi 的 pi_dsml、pi_burst、pi_message_end_parses_tool_call_parts 和 rapid_pi_deltas 用例。确认用户没有收到伪造的工具执行结果，在 message_end 前即可收到最后一个突发片段，完整提交不会少字。
- history_pi 的 pi_history_preserves_examples 用例覆盖缺等号、空格分隔和用户引用，保留代码围栏内的原始示例。历史文件不做写回。旧 App 本地缓存仍可能保留已展示的文本。
- 禁网 Docker 使用 Pi 1.10.0、临时 HOME、离线模拟供应商与占位密钥。以 deploy/pi-free.sh --mode rpc 发送 get_state，核验返回 success 和预设模型。新增系统指令仅适用于无工具实验环境。没有供应商配置的空 HOME 会被 Pi 拒绝。
- 40 毫秒是 Bridge 内部补发定时，网络、模型首字耗时和 Android 渲染需独立测量。更新实验环境时应同步替换启动脚本及 Bridge 二进制。

## Pi Free 工作区工具验收

2026-12-16 依授权替换公网 Pi Free Bridge 并重启该容器一次。检查进程二进制 SHA-256、本地 status、已建立的 Bridge TCP 连接、身份及配对文件摘要、历史文件 inode 和其余容器的启动时间。随后仅替换目录挂载的 Pi 入口与扩展，无需再次重启。两文件必须一并发布，先放入 deploy/pi-workspace.mjs，再将 deploy/pi-free.sh 安装为 /pi/bin/pi。

使用禁网 Docker、独立临时 HOME 和工作区、Pi 1.10.0、回环模拟 OpenAI 流式响应。新建及恢复旧会话分别验证模型可见工具只含 read、write、edit、ls。按顺序创建 check.svg、回读、替换内容、列目录，断言最终内容与预期一致。检查上级目录、指向 /lab 的符号链接和模型配置文件访问均返回错误。注入扩展加载失败后 Pi 拒绝启动。测试使用合成响应，未调用公网模型，未写入用户工作区。

先前无工具实验只适用于旧配置。当前 RPC 禁用默认内置工具，通过显式加载的 Pi 扩展注册四个带路径检查的工具。非 RPC 场景继续禁用工具。工作区由同一实验 Bridge 的会话共享，不适用于多租户隔离。

## 会话进入与消息延迟验收

基于 3f0595b 加已有 Pi Free 变更。复现方法为向阻塞历史后端提交 6 个同会话请求，再提交另一个不阻塞的会话请求。旧版第二个会话 1 秒内未返回，断开旧连接后仍残留一个在途请求。修复后 bridge_dispatch 两项均通过，保留同一会话串行、排队上限、超时与迟到结果隔离测试。

- 运行 make verify、make lab-build、OMS_TEST_IMAGE=oms-rust-tests:local make docker-test。宿主 640 项，Docker 631 项，均 0 失败、0 忽略，测试编译峰值 1038024704 字节。测试记录在本机临时目录 /tmp/oms-latency-1797417331386。
- pending_history_never_uses_idle_wait 验证有异步请求时使用 8 毫秒读等待，空闲无订阅时仍为 500 毫秒。这是调度参数，不能换算为手机端的实际耗时。
- 已按授权只重启 oms-free-bridge。运行中进程与测试构建摘要一致。本地 status 正常，Bridge 已有 TCP 连接，配对及身份文件摘要、原 7 个历史文件 inode 和其它 OMS 容器启动时间检查通过。Pi 启动脚本及工作区扩展未改。没有读取会话正文。
- 仍需分别记录真实手机冷启动与热进入、模型首字、断线重连、大附件下载中的消息延迟。未用公网连接运行压测。

## 历史会话恢复验收

2026-12-16 在 3f0595b 加已有实验改动上运行 make verify、make lab-build、OMS_TEST_IMAGE=oms-rust-tests:local make docker-test，均返回 0。宿主 641 项、隔离 Docker 632 项均通过，测试编译峰值 1074122752 字节。

使用独立禁网容器、Pi 1.10.0、占位模型和同一目录下 10 条与 120 条的合成历史。通过本地控制接口先恢复第一段，核对读取 10 条，重复启动必须失败。保持第一段活跃，恢复第二段。旧版本运行 ID 冲突，新版本两段 ID 不同。分别停止并重复两次，缺失历史明确返回失败。Android 使用 Release 编译产物运行 18 项定向 JUnit 测试，涉及活跃复用、并发点击、恢复失败、权限拒绝、超时、取消、同步和媒体导出。未做手机端到端验证。

### 手动压缩期间发送验收

1. 使用 make verify，串行执行 make lab-build 和 OMS_TEST_IMAGE=oms-rust-tests:local make docker-test。检查 runtime_codex 的 compact_command_waits_for_native_completion 与 runtime_pi 的 native_compact_batches_or_reports_unsent_input。旧代码将 /compact 作为普通输入，前者在原生压缩状态断言失败。
2. 用隔离 Docker、无网络、合成历史启动 Bridge。Pi RPC 用临时测试扩展在 session_before_compact 处等待放行，返回合成摘要，由 input 事件记录模拟输入并拦截模型调用。Codex 用模拟 app-server 发 turn/started 和 thread/compacted，暂缓 turn/completed。均从本地 socket 发送 /compact 和两条不同输入。放行前没有模型输入，放行后仅一批，顺序一致。确认跨线程和过期回合完成不会提前释放输入。
3. 检查 Pi 拒绝、停止、队列字节超限和重复压缩。失败应保留可复制的原文，显示错误分隔条，不自动重发。关闭会话结束待发队列。队列不跨 Bridge 重启。
4. 本次验证仅覆盖手动压缩。Pi 支持传入关注点，Codex 的 thread/compact/start 只发送 threadId。自动压缩、真实 Codex 服务、OMP 实机、手机端显示需分别验证。

### Docker 终端挂接验收

- 回归用例为 tests/bridge_pty_subscribe.rs 的 mixed_subscription_attaches_existing_tmux_without_state。在独立 tmux socket 中创建没有状态文件的会话。按 Android 实际请求组合订阅 Pty 和 Messages，检查首屏目标标记、按键、退订、重新挂接。旧实现稳定返回 NotFound。
- 隔离复现要求探针进程为容器 PID 1，禁网、只读根目录、无额外 capabilities、普通 UID。使用实验环境的 Fedora 43、tmux 3.8、terminfo、setsid、Pi 1.10.0、独立临时 HOME 和合成历史。不得使用真实配对或凭据。以 BridgeService 启动 Pi RPC，分别从历史和空会话 switch_to_terminal，检查历史关联，连续两次 open_pty、读取 Pi 首屏、调整尺寸、写入无回车的测试标记、确认回显并 close_pty。最后 stop_session 回收进程。只记录通过状态，不保存终端内容。
- 宿主通过但容器初始失败时，检查打开 slave 的进程是否是会话首进程。未设置 O_NOCTTY 时，后续 setsid -c 可能收到 EPERM。禁止通过增加容器权限绕开。
- 测试时 tools 只列 codex 和 pi，用 start_remote 传 shell 和 PtyStart，在同一工作目录连续创建并挂接两个不同终端。确认未启用的 Agent 和工作区外的起始目录仍被拒绝。移动设备还需验证键盘、前后台切换与重连。

### Pi 回切与问答验收

在隔离环境运行 make verify、make lab-build、OMS_TEST_IMAGE=oms-rust-tests:local make docker-test。专项关注以下行为。

- tests/bridge_switch_terminal.rs 使用独立 tmux socket 和合成忙碌状态、过期 PID。回切必须报错，原终端仍在。
- 沿用 Docker 终端挂接验收的真实 Pi 探针，在两次挂接后用 StartSessionRequest 的 NativeStart.source_terminal_id 传入终端 SID。空会话必须获得非空的新会话编号，有历史时必须精确恢复原编号，旧 tmux 不再活动。容器挂载独立状态目录，Pi 扩展由 Bridge 写入该目录。探针只输出结果及字节数。
- 让 Pi 的目录请求保持未回应。get_state 返回空会话和上下文窗口后应能直接提交第一条输入。目录迟到时检查是否保留了当前模型、上下文和运行状态。验证 Pi 通知不产生待答，选择和输入回复保持原始选项或文本。
- 用合成管道驱动 Codex 原生提问和 agentMessage.questions。核对原生 RPC id、回合内 turn/steer 的 expectedTurnId、回合外 turn/start、重复提交拒绝、带关联号的历史重放。Android InlineAnswerTest 验证多题、乱序回答和插入普通消息，HistoryResumerTest 验证重复进入只产生一次恢复通知。
- 真机需验证前后台恢复、慢网重连、工具活动中拒绝切换、原位问答展开与复制。未在生产连接跑测试。既有缺少问题关联标识的旧文本不做推测性改写。

## Linux amd64 发布文件验收

串行运行 `make release-build`、`make verify`、`OMS_TEST_IMAGE=oms-rust-tests:local make docker-test`，最后运行 `OMS_TEST_IMAGE=oms-rust-tests:local deploy/test-release.sh`。前三者分别生成发布文件、执行质量检查和运行隔离测试。最后一项单独验证发布文件，比较输出摘要与待部署文件，确认容器内 Bridge status 和 stop 成功、Relay 对未知路由返回 404，两个进程正常退出。仅使用临时配置、回环地址、无外部网络的只读容器。以上不覆盖原设备授权迁移、手机续接和公网 TLS。

## 正式环境并行部署

Rust Relay 用独立账号和服务 oms-v3-relay，仅监听服务器回环 18083。工作站用户服务 oms-v3-link 经 SSH 将本机回环 18083 转发给该 Relay。oms-v3-bridge 通过独立控制套接字、状态目录和 tmux 名称启动，不与旧服务争用套接字。部署时核对发布摘要、systemd 运行状态及重启次数、Relay 登记时间和跨心跳的连接一致性。禁止用真实会话试发消息。

并行期间保留旧认证服务签发和轮换，Bridge 只读取现有身份、令牌和配对。Rust Relay 以系统凭据加载原签名密钥，设备表为独立快照，不含刷新令牌及待处理登录票据。撤销、新增设备与令牌刷新不由快照接管。公网入口切换前须处理设备状态同步，避免授权过期。不得把全部 HTTP 流量指向这份快照，也不得在此时关停旧版。回退先撤销新入口，再按 Bridge、隧道、Relay 顺序停用三个独立服务，保留原服务和数据。

## 2026-12-17 全量替换

本次以全量替换取代上述并行部署。恢复超过 8 MiB 的 Codex 合成历史，校验不提高全局准入上限，thread/resume 只返回元数据。测试结果见 /tmp/oms-031.9m3Rew68 下的 rust.log、docker.log 和 smoke.log。切换前停止旧 Relay 写入，SQLite backup 之后比较完整性和用户、设备、令牌、审计行数，沿用原签名密钥，旧数据库只作离线回退。切换后核对工作站状态、设备登记时间和服务状态。回退时应先停止新写入并迁回最新授权状态，避免重放旧刷新令牌。手机端真实恢复未自动验证。

## 2026-12-17 网络与 SQLx

从主仓库执行 `./scripts/update server --build-only`。基线为服务端 da7f404。在旧代码上仅加入新测试中的 idle_handshakes_share_workers_and_shutdown_promptly 和 ordered_relay_roundtrips 两个函数，用受限 make 的 test 目标构建同一回环负载，保留旧测试可执行文件。新版路径见 target/docker-tests.jsonl 的 relay_backpressure 项。均使用合成用户、设备、身份和密文。没有接入生产数据库或远端服务。

- 测试程序在隔离 Docker 内限 1 CPU、384 MiB，旧版和新版交替运行五轮。每轮连接两个设备并完成 L1，按 512 B、65536 B 各往返 200 次，每次核对 UUID、序号与载荷。取五轮统计量的中位数，测试程序为调试构建。数据包括模拟客户端掩码处理和回环开销。实际加密握手另由 bridge_and_relay_deliver_encrypted_worker_result_without_another_request 验证。
- 发布二进制使用相同 CPU 和内存上限，先调用一次 Bridge status 和 Relay HTTP，再测 64 个只连接不发头的 TCP 客户端。PSS 从容器内 smaps_rollup 读取。Bridge 无 Agent 和远程设备。线程包含信号和 SQLx 工作线程，计数口径与测试程序不同。内存为单次采样。

| 指标 | da7f404 | Tokio + SQLx |
|---|---:|---:|
| 两设备连接和上线通知 | 47.423 ms | 23.151 ms |
| 512 B 往返 P50 / P95 | 135 / 459 µs | 56 / 189 µs |
| 64 KiB 往返 P50 / P95 | 2087 / 2634 µs | 721 / 998 µs |
| Relay 空载 / 加 64 连接线程 | 2 / 66 | 4 / 4 |
| Relay 空载 / 加 64 连接 PSS | 3846 / 4794 KiB | 4751 / 5413 KiB |
| Bridge 空载 PSS | 3809 KiB | 3953 KiB |

本机临时目录 /tmp/oms-BNOI4d 下 roundtrips、rt、stats.py、measure、memory 为采样命令与结果。新增连接分摊的内存从 948 KiB 降至 662 KiB，两个负载下的 Relay 总内存均增加。上述数据不能外推到公网或带真实 Agent 的端到端延迟。

存储回归包含同一授权码两连接竞争、关闭重开后仍不可重用、恢复码冲突和刷新令牌冲突回滚、重放后吊销全族、WAL 写入可见性和历史库写入拒绝。验证未变更两份已发布迁移脚本和 App 协议。临时日志 sqlfull 记录全部门禁。

## 2026-12-17　重进会话与服务端拆分

用主仓库的 `./scripts/update android --release --offline --build-only` 与 `./scripts/update server --build-only` 依次验证。禁止用生产会话模拟漏帧。

| 回归 | 预期 |
|---|---|
| runtime_codex 的 completed_turn_commits、late_and_foreign | 缺少 item 终态时成功轮次只提交一次，外部线程、旧轮次和中断不产生虚假回答 |
| DatabaseTest 的 reopeningWithStaleTailKeepsCommittedAnswer | 同链空页、短页、误裁剪保护；正常刷新保留早期分页，异链重写可替换 |
| runtime_stdio 的 stalled_stdin | 子进程不读时限时失败，不在半行后继续拼接 |
| body_budget_reserved_before_buffering | 请求体预算耗尽后拒绝带正文的新请求，空握手不占用正文预算 |
| revoke_invalidates_pending_registrations | 设备撤销前申请的票据失效，其他设备和新代次不受影响 |
| shipped_migrations_match_frozen_schema | 生产内嵌的初始迁移与冻结样本一致 |

Android 344 项测试通过，签名包为 0.3.11（22）。Rust 本机 682 项（含 9 项 doctest），隔离容器 673 项。上述为合成测试，不代表已经在用户手机上复现同一个丢失事件。未重跑网络性能基准。

## 控制接口重构后对照

2026-12-17 在主仓库运行三次 `scripts/measure-services <基线目录> <候选目录>` 对应的容器流程。每个目录含两个可信的发布二进制。基线 Bridge 296d9d40、Relay 39b47a68，候选 Bridge 63d78fda、Relay df196dac。每轮新建断网只读容器，临时 HOME，1 CPU，内存 384 MiB。先运行基线再运行候选。原始输出在 /tmp/oms-session-jqjxsNEo/memory。

| 三次中位数 | 基线 | 候选 |
|---|---:|---:|
| 两进程启动至本地状态与 HTTP 404 响应均成功 | 54 ms | 55 ms |
| 空闲 Bridge PSS | 3887 KiB | 4052 KiB |
| 空闲 Relay PSS | 5084 KiB | 4716 KiB |
| Relay 保持 64 个未发送请求的 TCP 连接时 PSS | 5736 KiB | 5409 KiB |
| Bridge 与 Relay 线程数 | 2 和 4 | 2 和 4 |

就绪检查以 40 ms 间隔轮询，1 ms 差异不足以推断加速或退化。Relay 样本占用较低，Bridge 略高。冷启动、真实对话、手机耗电及高并发吞吐量均需另测。

## 跨工作区只读附件

在临时目录创建相邻的工作区和文件目录。仅登记工作区。运行 bridge_media、bridge_media_upload 和 bridge_workspace_browse 测试，确认绝对路径、空格编码、相对路径、版本变更、重复登记、大小和分块、目录越界与特殊文件均符合设计。

移动端验收使用自包含 HTML、SVG、PNG。助手回复显式附件和带目录裸路径时应显示卡片，普通链接只在点击时下载。重复进入同一会话应复用同一文件版本。验证脚本和外部资源在内联预览中均不运行，点开全屏后可以查看和复制源码。超限原图请用下载链接。

### Agy 临时回退

用独立临时目录和注入的登录回执运行 agy_keyring 测试。核对锁定、仍有登录、失败回滚、新超时标记不被覆盖、重试间隔、过期标记及成功恢复。禁止向真实 Agy 目录写入模拟标记。检查无标记时无额外 CLI，读取回执不输出账号或令牌。

## 历史来源回归

运行标准 Bridge 门禁，检查 frames 的字段 10、11 往返和无来源样本，history 各解析器的子任务、分叉、同名记录和分页排序。Android 执行 HistoryGroupsTest、AppUiTest 和 DatabaseTest，覆盖深链、环路、工具隔离、搜索、只读入口和迁移。真机复核时点击历史行右侧关联数量，在弹层中预览子任务并跳到上级，搜索时应直接列出匹配项。仅支持独立恢复的分支应显示恢复按钮。

历史性能回归覆盖一万条同时间戳混排记录连续分页、无重复扫描、文件大小或修改时间变化、索引重开、来源排序及缓存失效。用隔离测试目录验证，不读取真实用户会话。

## 2026-12-18　上下文、追加输入和历史索引

基线 dc1e19b 加工作树。先执行 make test 指定 runtime_acp，复现缺少首次窗口和 ACP turn in progress。再运行仓库根目录的 ./scripts/update bridge --build-only。使用模拟 ACP 双向管道验证首个窗口、分批计数、结果内用量、三次输入、重复回包、队列容量和取消。history_devin 使用临时 SQLite 及偏离主链的影子节点。历史索引覆盖一万条记录的分页、重开和失效。原始日志保存在本机 /tmp/oms-tree-2350 下的 oc-red、oc-green、oc-rust-slow 和 oc-rust。

开发模式单个 LLVM 单元约 5 分钟内 CPU 仅累计 22 秒，持续触发 MemoryHigh，主动终止本次编译。换用 16 个单元后，完整受限构建中测试编译阶段 48.23 秒，测试阶段内存峰值 1076183040 字节。两轮缓存状态不同，该观察只用于定位编译限速。最终本机 713 项、Docker 704 项和发布镜像启动检查通过，Bridge SHA-256 为 b2cdad9f39376dcccaeb325507c91b033133a0b0439deed7f6ad842b4a62b3e0。未重启运行中的服务，未使用真实会话和手机测量首屏延迟、内存和耗电。

## Linux 屏幕预览

用 `DESKTOP_PREVIEW=1 make verify` 验证授权参数、未握手拒绝、陈旧信令、连接归属、单次应答与停止释放。帧 92、93 除覆盖表外在 desktop_preview_signals_round_trip 独立往返。Android 全量测试包含 desktopPreviewOnlyOpensOnExplicitTrayTap。

媒体冒烟测试使用 build.md 中的 --test-pattern，禁止使用真实桌面或配对连接。用本地 WebRTC 测试接收端将解码后的 offer 设置为远端描述，创建并设置本地 answer，等待 ICE 收集完成后返回本地 SDP。检查 offer 只有 sendonly 视频，收到 live 后视频尺寸为 1280 × 720，播放时钟递增。关闭标准输入后工作进程须退出。模拟缺插件和不可用的会话总线分别检查 missing 与 portal。测试机的真实桌面选择、Android 原生 WebRTC 硬件解码和跨网可达性需要另外验收。

在启用 desktop-preview 的调试构建中，给上面的 --test-pattern 命令设置 SIDEKICK_TEST_LOSS=1，分别带和不带 --h264 测试。开播 3 到 8 秒之间在打包后、WebRTC 发送前随机丢弃约 10% 的 RTP 包，真实桌面与发布构建均不启用。查看播放器的 inbound-rtp 统计，确认 packetsLost 增长，观察合成画面专用的目标码率输出下降并恢复。该测试用于检查接收反馈及调速，丢失发生在重传缓存之前，不能证明真实 VPN 上的重传成功率。

仅在 --test-pattern 下增加 --pointer，使用本机 WebRTC 接收端检查唯一的 input-7 数据通道，依次发送 m 3 -4、l、r、s 1、d、u、k 1 99、t 你好、k 0 65293、p example，确认合成源仅记录十次事件且不连接桌面。只读模式不得出现数据通道。控制模式需安装 GStreamer 的 sctpenc 和 sctpdec。

用运动合成源分别测试 H.264 和 VP8。连接后向标准输入发单字节 C 和 A，各等待两秒左右。检查同一连接下 1280×720 降至 640×360 后直接恢复。另测 D 温控档、B 中间档。弱网可进一步降档。屏幕和鼠标的组合授权恢复需要在桌面另行验收。

多屏测试使用调试版合成源，设置 SIDEKICK_TEST_MULTI=1 和 SIDEKICK_TEST_SCENE=motion。收到 live 2 false 后，向工作进程标准输入先后写单字节 2、1，分别等待视频尺寸变为 720×1280 和 1280×720。确认使用同一条 WebRTC 连接，关闭标准输入后进程退出。工作进程仅在测试模式打印编码路径，不记录画面和授权信息。

开播测试分别用 H.264 与 VP8 合成运动画面，从首次收到媒体开始，每 50 ms 采集一次 inbound-rtp 的 bytesReceived、framesDecoded、keyFramesDecoded 和 packetsLost，持续至少 5 秒。比较首秒流量与首个 100 ms 内的关键帧数，同时用视频帧回调检查帧间隔。延迟提交应答时仍须能解码首帧。静态图必须能在连接后显示并刷新。回环结果不能替代真机弱网测量。

对比传输负载时，在 --test-pattern --h264 前分别设置 SIDEKICK_TEST_SCENE=still 与 SIDEKICK_TEST_SCENE=motion，使用相同的 2560 × 1440、30 帧每秒 BGRx 合成源。等播放器收到画面，读取 5 秒内工作进程的用户及内核 CPU 时间差，按单核百分比换算，并记录 VmRSS、浏览器解码帧数、丢包和 bytesReceived 差值。CPU 包含合成源生成开销，VmRSS 包含显卡库映射，不代表真实桌面空闲功耗或 GPU 显存。无单独参考帧时的第一次采样变化不能用于判定静帧。

连接建立的回归测试覆盖协商时只放行一个原始帧、协商期间不保留判重引用、首个实时帧不被判重丢弃。横向比较时对每个场景固定同一组 CPU，按新、旧、旧、新顺序运行相同的测试源。记录工作进程启动到视频可播放的时间及连接成功到可播放的时间。前者包含 GPU 初始化，合成输入不包含 Portal 的用户选择时间，不能外推真实手机首帧延迟。

在调试版使用 SIDEKICK_TEST_SCENE=settle 和 SIDEKICK_TEST_LOSS=1 运行 --test-pattern，分别测 H.264 和 VP8。合成画面在播放 11 秒后从动态彩条切换到静止彩条。记录浏览器 video 的 resize 事件、播放时钟和接收丢包计数。持续丢包时检查运动画面是否在目标码率持续低于门限后降档，停止运动后应在原连接恢复 720p。随机丢包每轮不同，是否降档以实际码率和运动判定为准。

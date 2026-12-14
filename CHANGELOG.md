# Changelog

## [Unreleased]

### Features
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

### Docs
- 记录 Rust 1.100.1 技术栈、分阶段依赖审查与受限 make tree 入口。
- 增加 AI 迁移任务、验证流程、进度模板及 328 个基线测试和 57 个协议帧的覆盖清单。

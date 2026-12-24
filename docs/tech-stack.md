# Rust 后端技术栈

## rig-memory 0.47.2 工作记忆

直接使用 [Rig 移植的 Pi 压缩模块](https://github.com/0xPlaygrounds/rig/blob/681638ff4d5d9dc84b115568947da9396a055a5c/crates/rig-memory/src/compaction/pi.rs)。新增一个 MIT 包，关闭默认特性，未启用 fs 和 test-utils。make tree 核对 rig-core、base64、memchr、serde、serde_json、thiserror 均复用已审查的锁定版本。检查包清单和源文件，未引入新的过程宏、build.rs、原生库或 unsafe 块。只在构建中额外编译该库，未启用会话文件写入。ModelSpec 仅用于构造摘要请求，认证和推理由下述 Rig 服务商模块负责。长期记忆由 docklet-hindsight 独立管理。

## Rig SDK 0.47.2 原生工具

模型调用直接使用官方注册表 ProviderId、ProviderConfig 和 CompletionResponse。使用内置 HTTPS 端点或由工作站固定地址的 Chat Completions 网关。认证来自私有密钥文件或本机账户主动开启的 Pi API 配置。手机只传模型标识。工作站 /usr/bin/curl 提供 TLS，禁用用户配置和重定向，清空子进程环境并通过标准输入传递地址、认证头和正文。Bridge 的当前线程运行时按需读取响应，取消和超时丢弃子进程。外部程序和系统 CA 属于工作站信任边界。

本轮 make tree 与 Cargo.lock 核对没有新增包版本、过程宏和原生链接库。httparse 1.10.1 为既有 HTTP 依赖，提升为直接依赖以解析响应头，MIT 或 Apache-2.0，build.rs 探测编译器与 SIMD 支持，第三方 unsafe 涉及字节解析与 SIMD。tokio 1.54.2 使用 MIT，增加 process 和 io-util，复用既有运行时，需重新编译其下游。Linux 进程管理启用已锁定的 signal-hook-registry 1.4.9，MIT 或 Apache-2.0，额外编译一个小型库。两者无 build.rs，第三方 unsafe 涉及 Unix 文件描述符、缓冲区和信号处理。

生产与测试统一依赖 [rig-core 0.47.2](https://github.com/0xPlaygrounds/rig/tree/681638ff4d5d9dc84b115568947da9396a055a5c/crates/rig-core)。工具目录直接使用 ToolName 和 ToolDefinition，校验交给 tool::validate::validate，随后仍由 Bridge 检查具体参数类型、权限和预算。关闭默认特性，未启用 Rig 的派生宏、TLS 和可选 HTTP 客户端。协调循环、审批及长期记忆由 Bridge 管理。升级时需运行工具定义往返和 JSON Schema 回归。

make tree 已审查以下依赖。引入可选 SDK 时锁定的 25 个包版本沿用至今，改为正式依赖未改变锁文件。均可使用 MIT 许可。没有新增原生库。

- rig-core、rig-http 提供工具定义、校验与传输抽象。futures、async-stream 及 async-stream-impl、futures-timer 提供异步组合和定时，第三方 unsafe 涉及生成器借用、唤醒、链表及共享定时器。
- schemars、schemars_derive、serde_derive_internals、serde_path_to_error、dyn-clone、ref-cast 和 ref-cast-impl 用于描述、反序列化与类型转换。审查过三个过程宏 async-stream-impl、schemars_derive、ref-cast-impl。dyn-clone 操作对象指针，ref-cast 生成布局转换，构建脚本探测编译器并生成私有模块。
- base64 0.23、const-oid 0.10、ordered-float、fastrand、glob、mime_guess、unicase、uuid、web-time 用于编码、数值、资源匹配、标识与计时。mime_guess 的构建脚本生成静态表。第三方 unsafe 涉及 SIMD、数值和标识表示等。
- gloo-timers、send_wrapper 与 uuid-rng-internal 为非当前目标依赖，涉及浏览器计时、线程封装和随机源。当前 Linux 构建未启用。

## 2026-12-24　Rig 计划的本地时间

直接依赖 jiff 0.2.38，关闭默认功能，启用 std 和 tzdb-zoneinfo。make tree 核对本机实际新增编译项为 jiff 与 jiff-core 0.1.1，均可选 MIT 或 Unlicense，均无 build.rs，不启用宏、网络或自动系统时区探测。使用系统 IANA zoneinfo 和显式地区名。缺失对应时区会拒绝计划，部署主机须备有 tzdata。

两包包含受审查的第三方 unsafe，涉及时区表示与引用计数、格式化缓冲区及日期计算。Windows、Android 系统检测和 WASM 平台接口未启用。锁文件还包含可选 defmt、defmt-parser、defmt-macros、bitflags 1.x 和 cfg(any()) 下的 jiff-static，当前构建图不编译这些过程宏或嵌入式格式化功能，未升级既有包。

## 2026-12-24　Rig 的本地归纳和多轮反思

继续维护自研的 docklet-hindsight。对照下文所列 [Hindsight 1.4.1](https://pypi.org/project/hindsight-api-slim/1.4.1/) 发布包，版本和摘要不变。没有新增依赖、服务、后台队列或模型权重。引入其他项目之前先检查存储依赖、模型和端到端结果，本次未引入第三方重写版。

| 实现 | 官方依据 | Docklet 适配 |
|---|---|---|
| retention.rs 和 bank.rs | engine/retain/fact_extraction.py 的 world、experience，engine/consolidation/consolidator.py 的 source_fact_ids | 和主回答一并提取，沿用手机确认卡片，最多三条候选。归纳只引用本次可见的 2 到 8 条原始证据，无后台合并与自动改写 |
| ranking.rs 和 coverage.rs | engine/search/reranking.py 的 apply_combined_scoring，engine/memories/pg/recall.py 的按类型选取时间入口 | 沿用 RRF 模式。归纳的 proof_count 为去重后的已确认来源数，归纳单独进入时间候选池。普通记录的证据系数为 1 |
| reflect.rs | engine/reflect/agent.py 的迭代上限、工具预算和结束规则，tools_schema.py 的 recall、search_observations、expand、done | 首轮已有检索结果，答复有效即结束。只展开已见归纳关联的已确认来源。每次反思总限时 15 秒，模型展示的证据总计最多 32 KiB。未实现独立模型路由、文档块、心智模型或页面 |

上游证据系数为 `1 + 0.1 × (clamp(0.5 + ln(n) / 10, 0, 1) - 0.5)`。无来源时中性，最大 1.05。原样运行上游函数取得参考值，测试覆盖本地允许的所有来源数及中性和封顶情况。未根据评测成绩更改权重。旧版的交叉编码器、区间事实和后台归纳限制仍适用。

## 2026-12-24　独立的 docklet-hindsight

[记忆库](../crates/hindsight/README.md) 是独立 Cargo 工作区成员。sidekick-core 单向依赖该库。分词、权重解析和矩阵计算只由库直接依赖，库不依赖 RPC、Tokio、会话或生成模型。原有 serde、serde_json、regex、base64 与 sha2 改用工作区统一版本。沿用下文列出的依赖审查与资源边界，锁文件仅增加本地包并调整依赖归属。开发构建保留记忆库和数值计算的优化设置，避免逐句推理在调试配置下占用过多时间。

库对外提供 MemoryBank、MemoryError、Recall、Window 与 reflection，向量、图、排序与索引在包内维护。调用方不能单独更新事实列表或索引，加载快照时重新校验容量和字节限制。模型文件、许可、固定输入输出和评分器在同一包内维护。权重由外部脚本校验和分发。

## 2026-12-24　Rig 的 BGE 编码器

按 Hindsight 1.4.1 的 config.py 与 engine/embeddings.py 中 LocalSTEmbeddings 的默认模型实现。模型、结构配置与分词器见[固定修订与校验步骤](../crates/hindsight/assets/README.md)。测试使用官方模型生成的公开合成样本，运行时无 Python、ONNX 服务或额外模型进程。每个 Bridge 进程只有一个只读模型，按需加载。权重约 127 MiB，加载时同时存在输入缓冲和解码权重，逐句计算，注意力矩阵最多 512×512 个浮点值并逐头复用空间。

| 直接依赖 | 特性、用途和成本 | 许可与边界 |
|---|---|---|
| tokenizers 0.23.2 | 关闭默认功能，仅 fancy-regex，复用官方 WordPiece、归一化、特殊符号与截断。新增依赖主要来自分词器通用实现 | Apache-2.0。只接收摘要固定的本地 JSON，不启用 hf-hub、Oniguruma、esaxx 的 C++ 或训练入口 |
| safetensors 0.8.0 | 仅 alloc，经安全接口解析只读字节并校验每个张量的维度和类型 | Apache-2.0。不映射文件，不加载可执行模型或 pickle |
| ndarray 0.17.2 | 仅 std，通过 matrixmultiply 的 CPU 内核完成线性层和注意力。未启用 BLAS、GPU 或并行矩阵运算 | MIT 或 Apache-2.0。通用数组和向量化内核增加编译量，矩阵切片使用安全接口 |
| libm 0.2.16 | 关闭默认功能，用 erff 实现配置指定的精确 GELU，未改用 tanh 近似 | MIT。与上两项数学内核在调试配置也做优化，以限制单核回放成本 |

离线生成锁后保持原有包版本，新增 56 个版本，按 make tree 复核目标与功能。以下按新增依赖的作用和审查边界记录，允许 MIT、Apache-2.0 或其双许可选项。

- 分词与容器涉及 ahash、base64、bit-set、bit-vec、castaway、compact_str、daachorse、dary_heap、esaxx-rs、fancy-regex、fnv、itertools、minimal-lexical、nom、once_cell、ryu、spm_precompiled、unicode-normalization-alignments、unicode-segmentation、unicode_categories。注意哈希探测、位图、UTF-8 切片和紧凑字符串的内部 unsafe。esaxx-rs 的构建脚本未启用 cpp，分词单句调用，不训练模型。
- 派生与宏涉及 darling 系列、derive_builder 系列、ident_case、macro_rules_attribute 及其过程宏、monostate 及其实现、paste、rustversion、strsim。过程宏在编译机执行，处理构建器、反序列化、属性和标识符，paste、rustversion 探测编译器特性。
- 数值、并发与平台支持含 matrixmultiply、num-complex、rawpointer、crossbeam-deque、crossbeam-epoch、rayon、rayon-cond、rayon-core、getrandom、portable-atomic 及 util、r-efi。底层向量化、原子操作、内存回收和指针步进含 unsafe。检查了 libm、matrixmultiply、ahash、getrandom、portable-atomic 系列及 rayon-core 构建脚本的目标探测与配置。未新增项目构建脚本。
- bumpalo、js-sys 和 wasm-bindgen 系列属于锁中的平台依赖，含生成绑定的宏及构建脚本，未进入 Linux 运行链。项目仍禁止 unsafe，第三方实现另有安全边界。

## 2026-12-24　Rig 离线召回排序

移植自 [hindsight-api-slim 1.4.1](https://pypi.org/project/hindsight-api-slim/1.4.1/) 发布包，wheel 的 SHA-256 为 `adcb80f7d28a234daa027c2b308b9200ad6b665b67d83d2b8600a95692160ebb`。保留 [Vectorize AI 的 MIT 许可](../crates/hindsight/fixtures/LICENSE)。排序、时间分桶、预算裁剪只用 Rust 标准库，无新增运行时、构建脚本、第三方依赖或协议字段。

| Rust 模块 | 上游 engine 内的实现 | 边界 |
|---|---|---|
| crates/hindsight/src/ranking.rs | search/fusion.py 的 reciprocal_rank_fusion、search/reranking.py 的 apply_combined_scoring 和 memory_engine.py 的 rrf 路径 | 使用默认线性衰减和单个时间点。没有交叉编码器、区间事实和自动归纳的观察 |
| crates/hindsight/src/coverage.rs | memories/pg/recall.py 的 _window_proximity、_select_with_temporal_coverage 和时间入口筛选 | 使用项目已有的向量及时间戳，不含 PostgreSQL 查询与因果边传播 |
| crates/hindsight/src/ranking.rs | fact_budget.py 的 select_facts_within_budget | 保留本地 Token 估计，按同等成本比较选取结果 |

上游的候选检索依赖、分词和模型仍与本地不同。服务端只在现有项目索引快照上同步处理，最多 64 条，不引入队列或后台任务。

## 2026-12-24　Rig 评测

评分器只进入测试构建，复用 serde、serde_json 与现有索引，未改变依赖或生产协议。合成用例取自 [Hindsight 固定修订](../crates/hindsight/fixtures/README.md)，随附上游 MIT 许可。主仓的实时对照模式把第三方 Hindsight、pg0、ONNX Runtime 与两个模型放在临时目录，只接收公开语料。该模式运行上游 Python 包和原生推理组件，uv 只装二进制发行包，模型和输入归档按 SHA-256 核验。外部依赖的传递版本没有锁定，不保证跨机器分数完全相同。默认对照读已记录的指标，无需启动第三方程序。

## 2026-12-24　Rig 离线向量与实体图

历史实现（已由 BGE 替换）通过 `include_bytes!` 内置 [potion-multilingual-128M 的中英文子集](https://huggingface.co/minishlab/potion-multilingual-128M)，上游标注 MIT。41,786 个词项各 256 维，逐行四位量化后约 5.52 MiB。编译时嵌入静态数据，运行时首次查表建立只读索引。Rust 生成器校验上游文件摘要，仅复现资源时使用。项目记忆向量和实体倒排表按目录保留在内存，用户内容不参与生成词表。复用现有 sha2 和 regex，未修改 Cargo 依赖、构建脚本或引入原生推理库。量化和裁剪会影响语义匹配，关系抽取仅覆盖有限句式。

## 2026-12-24　Rig 工作记忆算法

在 `src/bridge/remote_handler/rig/context/compaction.rs` 移植 [rig-memory 0.47.2 的文本压缩逻辑](https://github.com/0xPlaygrounds/rig/blob/v0.47.2/crates/rig-memory/src/compaction/pi.rs)，源提交 681638ff4d5d9dc84b115568947da9396a055a5c，保留 Playgrounds 和 Pi 的 MIT 许可。针对预分组的工作区 JSON 简化切分点检测，并增加多字节文本修正。直接依赖 rig-memory 与 rig-core 的方案即使关闭默认功能也新增 35 个包版本，测试编译持续触发 1 GiB 的软限制。该阶段只保留压缩策略。后续已直接接入 rig-core 和 rig-memory，移除本地算法副本。Hindsight 风格的长期记忆也只使用现有 Rust 依赖。未新增过程宏、构建脚本、原生代码或 unsafe。

## 2026-12-23　Unix 主机名

启用已锁定 rustix 1.1.6 的 system 功能，仅读取 uname 的 nodename。沿用 MIT 或 Apache-2.0 许可。Linux 使用 linux-raw-sys 的 system 定义，Apple 走 libc 封装。底层系统调用和初始化涉及依赖内部的 unsafe，项目代码只用安全接口。重编 rustix 与 linux-raw-sys，未增加包、过程宏、构建脚本或原生库。

2026-12-14 选型快照。工作区固定 [Rust 1.100.1](https://blog.rust-lang.org/releases/)、Edition 2024、Cargo 和同版 rustfmt、Clippy、rustdoc。P0 和 P1.1 只用标准库，P1.2 起按本表引入首批依赖（见进度记录的功能与安全审查）。下表是按阶段验证的候选版本，实际引入以 Cargo.lock 和功能树为准。禁止一次性添加整张表。

| 阶段 | 选择 | 采用条件 |
|---|---|---|
| P1.1 身份 | std::path、借用字符串 | 注入工作目录和 home，按 Unix 路径做词法规整，禁止查询文件系统或改变进程目录 |
| P1.2 向量 | sha2 0.11.3、serde_json 1.0.157 | 已引入并精确锁定：SHA-256 复用库实现（`default-features=false`，仅固定输出摘要），JSON 只启用默认的 `std` 功能，只在测试中读取 `serde_json::Value`，17 个向量全部逐项验证、未知 kind 失败 |
| P1.3 配置和日志 | toml 1.2.3、rustix 1.1.6（仅 `fs`）、serde_json 1.0.157（转生产） | 已引入并精确锁定：TOML 经通用表解析/编码（无派生宏），写锁经 rustix 安全 flock 接口。日志未引入 tracing：以标准库显式写入器复现基线的级别过滤、文本/JSON 格式与脱敏，属性仅限显式列出的元数据，避免全局状态与额外依赖面 |
| P2 事件与进程内通信 | Tokio 1.54.2 | 先用单线程运行时和有界通道，仅按需开启 rt、sync、time、net、io-util。每进程共享运行时，同会话事件串行，禁止每个 token 建任务 |
| P2 线协议 | Prost 0.14.6、prost-build、[protox](https://docs.rs/protox/latest/protox/) | 独立生成步骤用 protox 编译描述符，交给 compile_fds，固定生成器并复现零差异。生成代码通过工作区 lint。沿用现有帧，无需 gRPC |
| P3 历史 | std::io::BufRead、serde_json、SQLite | 读行设字节上限，分页与索引分离。同步磁盘操作通过限并发的阻塞任务执行，超时后仍计入并发配额直到实际退出 |
| P4 进程 | tokio::process 和有界管道 | 先启用 process，明确子进程所有者、标准流上限、取消和退出回收，使用本地模拟 Agent |
| P5 终端与命令 | rustix 1.1.6 安全接口、clap 4.6.10 | 先验证 PTY 和 tmux 生命周期。缺少安全接口时记录阻塞。CLI 参数和退出码与基线对照 |
| P6 网络与管理端 | [Axum](https://docs.rs/axum/latest/axum/) 0.8.9、Tower、tokio-tungstenite 0.29.0、rustls 0.23.49、Askama 0.16.1 | 服务端使用 Axum WebSocket，客户端单独验证重连。限制帧、请求体、连接队列和超时。管理页面由 Rust 渲染，保留自动转义 |
| P6 端到端加密 | [snow](https://docs.rs/snow/latest/snow/) 0.10.3 | XXpsk3 和 KK 均通过 Go 互操作向量后才能集成。Relay 只转发密文。令牌和双因素另审成熟实现 |
| P7 决策 | 受限 make 与隔离对比测试 | 同机同负载独立记录构建峰值、运行常驻内存、首屏与尾延迟，按验证手册决定是否替换 |

## 容易破坏全 Rust 边界的选择

- SQLite 优先验证纯 Rust 驱动。对 OpenCode 和 Devin 的只读副本测试 WAL 可见性、锁冲突和分页，对 Relay 测试两份迁移、并发事务和回滚。[rusqlite](https://docs.rs/rusqlite/latest/rusqlite/) 0.44.0 经由原生 SQLite 工作，仅作对照。未经明确批准禁止链接系统 SQLite 或打包 C 源码。没有通过验证的实现时标记对应任务阻塞。
- TLS 必须单独审查 [CryptoProvider](https://docs.rs/rustls/latest/rustls/crypto/index.html) 及其传递依赖。禁止默认带入未经批准的 C、汇编或外部构建工具。验证证书链、主机名和失败路径，禁止降级明文。TLS 和 Noise 分别验收。
- 工作区禁止 unsafe，覆盖测试、生成代码及构建工具。第三方库的内部实现单独审查，安全 API 不能证明整棵依赖树无 unsafe。

## P3 SQLite 早期依赖审查记录（驱动已由 SQLx 替换）

P3 的 Devin / Antigravity / OpenCode Provider 需要读 SQLite。基线规则是「SQLite 优先验证纯 Rust 驱动，未经明确批准禁止链接系统 SQLite 或打包 C 源码」。本轮已就该冲突向负责人提出选项（原生 `rusqlite`、纯 Rust `turso_core 0.9.0-pre.9`、或跳过三个 Provider），**负责人明确批准使用 `rusqlite` + `bundled`**，因此本轮引入原生 SQLite 打包源码，作为「经批准的例外」记录在此。

| 范围 | 功能和边界 |
|---|---|
| rusqlite 0.37.0（`default-features=false`，`features=["bundled"]`） | 只读打开用户会话库（`SQLITE_OPEN_READ_ONLY`），设置 `busy_timeout(3000ms)`，全部读取走普通 `SELECT` 与只读递归 CTE。业务层不建表、不写入、不执行 PRAGMA 变更 |
| libsqlite3-sys 0.35.0（bundled）、cc 1.14.0、pkg-config、vcpkg、find-msvc-tools、shlex | `bundled` 把 SQLite amalgamation 的 C 源码打包进产物，构建期由 `cc` 调用系统 C 编译器（已确认 `cc` 为 GCC 15.3.1）；`pkg-config`/`vcpkg` 在 bundled 模式下不真正探测系统库，仅参与构建脚本条件判断 |
| fallible-iterator、fallible-streaming-iterator、hashlink、hashbrown 0.15.5、foldhash、smallvec | rusqlite 的行迭代与语句缓存依赖，纯 Rust |
| unsafe 边界 | libsqlite3-sys 与 rusqlite 内部有 unsafe FFI 与 C 代码，业务层只使用安全 API。工作区的 `forbid(unsafe_code)` 不覆盖第三方源码，**不宣称依赖树零 unsafe** |
| 编译成本 | 打包 SQLite 增加一次单文件 C 编译，当时的构建组峰值在 1 GiB `MemoryHigh` / 1.5 GiB `MemoryMax` 之内（记录见 progress.md） |

若后续替换为纯 Rust 驱动（`turso_core` 等），只需替换 `src/history/devin.rs`、`antigravity.rs`、`opencode.rs` 的打开与查询层，解析逻辑与测试无需改动。

## 给下一位执行者

1. 每次仅处理当前任务所需的依赖。引入前核对上游稳定版本、最低 Rust 版本、维护与安全公告、许可证和功能开关。若有更新，记录选用或暂缓原因，禁止浮动工具链和预发布版本。
2. 按[低内存构建](build.md)更新锁，审查差异和 make tree 输出。检查目标平台、过程宏、构建脚本、原生库与 unsafe 边界。禁止为省事开启 full。
3. 串行运行 make verify 和[阶段验证](verification.md)。在[进度](progress.md)记录新增依赖数、构建时间与内存峰值，区分冷构建与缓存命中。触及上限先缩小功能集，禁止提高资源预算。

## P1.2 依赖审查记录

本轮按 Cargo.lock 和 Linux x86_64 的 make tree 核对。生产依赖使用 sha2 0.11.3，关闭默认功能。serde_json 1.0.157 仅用于固定样本测试。换目标平台、版本或功能集后重新审查。

| 范围 | 功能和边界 |
|---|---|
| sha2、cfg-if、cpufeatures | SHA-256 和处理器特性分派。cpufeatures 构建脚本调用 rustc 查询可用特性，在 OUT_DIR 生成配置。sha2 的硬件加速路径包含 unsafe，依赖内部负责检查 CPU 能力 |
| digest、crypto-common、block-buffer、hybrid-array、typenum | 摘要接口、分块、定长缓冲和类型级长度。block-buffer 和 hybrid-array 内部有 unsafe。业务层只通过固定输出的摘要 API 传入字节 |
| serde_json、serde_core、memchr、itoa、zmij | 测试期 JSON 读写、扫描和数值处理，内部有 unsafe。serde_json 和 serde_core 的构建脚本生成私有模块，serde_core、zmij 检查编译器版本 |
| 其余锁定项 | libc、serde、serde_derive、syn、quote、proc-macro2、unicode-ident 未进入本次目标的编译树。启用其他目标或派生宏前需复查 |

本次编译树中 zmij 为 MIT，memchr 为 Unlicense 或 MIT，其余为 MIT 或 Apache-2.0。未启用过程宏或外部 C 构建。以上记录限定在依赖用途、构建脚本与 unsafe 边界，不代表对依赖所有源码完成安全审计。

## P1.3 依赖审查记录

本轮按 Cargo.lock 和 Linux x86_64 的 make tree 核对，经 `make lock-update` 定向更新后锁定新增 15 个包。生产依赖新增 toml 1.2.3（默认功能，经通用 `toml::Table`/`Value` 解析与编码，不启用派生宏）与 rustix 1.1.6（`default-features=false`，启用 `fs`、`process` 与 `std`），serde_json 1.0.157 由仅测试转为生产依赖（状态 JSON、事件尾读与日志 JSON 转义），sha2 不变。日志未引入 tracing，以标准库实现基线的结构化输出与脱敏。换目标平台、版本或功能集后重新审查。

| 范围 | 功能和边界 |
|---|---|
| toml、toml_parser、toml_writer、toml_datetime、serde_spanned、winnow、serde_core | TOML 配置与工作区保存的解析/编码、日期时间值与跨度。五者均无构建脚本；toml_parser、winnow 等内部有 unsafe（字符串/字节扫描），业务层只经通用表 API 读写已知的字符串、整数、布尔、数组与表 |
| rustix、bitflags、linux-raw-sys | 安全接口的 flock（探测与持有写锁）、错误与位标志、Linux 原始系统调用类型。rustix 构建脚本读取 target 环境变量，允许通过 rustc 或其包装器探测编译功能；linux-raw-sys 与 rustix 大量内部使用 unsafe 与内联汇编封装系统调用，业务层使用安全接口完成文件锁、真实 UID 和信号 0 存活探测。未启用 `use-libc` 后端 |
| 锁内未进本次目标编译树项 | errno、libc、windows-sys、windows-link 为 rustix 的其他平台后端依赖；indexmap、hashbrown、equivalent 为 toml 的 `preserve_order` 可选依赖（默认关闭，经 `std` 的可选关联进入锁记录）。本次 Linux 目标未编译它们，启用其他目标或功能前需复查 |

本次编译树中 winnow 为 MIT，其余新增项为 MIT 或 Apache-2.0，rustix 与 linux-raw-sys 为 Apache-2.0 WITH LLVM exception 或 Apache-2.0 或 MIT。未启用过程宏或外部 C 构建。以上记录限定在依赖用途、构建脚本与 unsafe 边界，不代表对依赖所有源码完成安全审计；尤其 rustix/linux-raw-sys 的系统调用封装按「经审查的边界」对待，业务层不自写 unsafe。

## D1 signal-hook 依赖审查（2026-12-15）

- 版本：`signal-hook = "=0.3.18"`（精确锁定；传递依赖 `signal-hook-registry 1.4.9` 与 `libc`，均已在锁文件中）。
- 用途：只在 `src/bin/sidekick-relay.rs` 与 `src/bin/sidekick-bridge.rs` 注册 SIGINT/SIGTERM，把信号转成 `RelayState::shutdown()` / `socket server.close()`；库层不依赖它。
- unsafe 边界：`signal-hook` 内部有 `libc` FFI 与 unsafe（信号注册不可避免），业务层只调用安全的 `Signals::new`/`forever`；工作区仍 `forbid(unsafe_code)`。不宣称依赖树零 unsafe。
- 拒绝方案：直接用 `libc::signal` 需要 `unsafe` 与被禁 FFI；`rustix` 只提供 `Signal` 类型与 `kill`，不提供安全 handler 注册。缓存已在 `~/.cargo/registry`，`cargo add --offline` 命中，`make tree` 复核无过程宏与构建脚本。
- 限制：信号线程只在收到第一个信号时触发退出；仍在处理的子进程按各自超时结束（`wait_idle(5s)` 后进程退出，退出码 0）。

## 2026-12-17 异步网络依赖审查

Linux x86_64 用受限 make 定向离线更新 sidekick-core，锁新增 41 项，其中 40 项出现在本机构建树。直接依赖精确固定、关闭默认功能。Relay 选择 Axum 0.8.9 的 http1 和 ws，Hyper 1.13.1 的 server 和 http1，hyper-util 0.1.22 的 service 和 tokio。手动驱动 Hyper 连接以限制 HTTP 握手时间和连接总量。Bridge 直接复用 Axum 所用的 tokio-tungstenite 0.29.0，开启 handshake，futures-util 0.3.34 使用 std 和 sink。Tokio 1.54.2 使用 rt、net、sync、time、macros。两个进程分别运行单线程网络循环。此轮没有加入 TLS、ORM 或系统原生库。

| 新增依赖 | 用途和边界 |
|---|---|
| tokio、mio、socket2、slab、atomic-waker、pin-project-lite、sync_wrapper | 任务、定时器、套接字和唤醒。内部含原始指针、系统调用、固定地址投影和线程安全保证。业务只使用安全接口。 |
| futures-core、futures-task、futures-sink、futures-util | 流和写入适配，涉及唤醒器与 Pin 投影。 |
| axum、axum-core、tower、tower-layer、tower-service、matchit、mime、percent-encoding | 路由、中间件、请求提取和 URL。matchit 包含路由节点引用转换，百分号编码含 UTF-8 转换。 |
| hyper、hyper-util、http、http-body、http-body-util、httparse、httpdate、bytes | HTTP/1、升级与缓冲管理，含未初始化缓冲区、引用计数和字节解析。httparse 的构建脚本探测 rustc 与 SIMD。 |
| tokio-tungstenite、tungstenite、data-encoding、log | WebSocket 分片、掩码、握手、文本校验及日志接口。涉及 UTF-8 和切片转换，不开启帧内容日志。 |
| rand、rand_chacha、rand_core、ppv-lite86、zerocopy | WebSocket 握手与客户端掩码随机数，含 SIMD 和底层布局转换。zerocopy 构建脚本读取编译器版本。Noise 密钥生成路径不变。 |
| syn 3、tokio-macros、thiserror、thiserror-impl | 新增两组过程宏和语法树处理，thiserror 构建脚本探测编译器并写入 OUT_DIR。syn 含内部指针操作。 |
| zerocopy-derive | 锁内可选派生宏，本机功能树未激活，未编译。启用前需重新审查。 |

除 matchit 为 MIT AND BSD-3-Clause、sync_wrapper 为 Apache-2.0 外，本机新增构建项均提供 MIT 许可选项。检查范围为清单、特性、构建脚本和源码中的 unsafe 边界，无新增 C 构建。工作区继续禁止 unsafe，第三方内部实现仍包含 unsafe。新增宏与泛型会增加冷构建开销，继续使用单任务限额。

## 2026-12-17 SQLx 0.9.0

两端使用 SQLx 0.9.0 的 sqlite-bundled，复用已批准的 libsqlite3-sys 0.35.0 和内置 SQLite。移除 rusqlite、fallible-iterator、fallible-streaming-iterator。保留原来的两个迁移文件和 schema_migrations 表，避免引入第二套迁移记录。禁用 SQLx 默认特性，未启用查询宏、在线编译期数据库、扩展加载、MySQL、PostgreSQL、TLS。SQLx 的 SQLite 连接自带工作线程，认证和历史查询在已有阻塞工作池通过 futures-executor 0.3.34 驱动，不创建嵌套 Tokio 运行时。Relay 复用单连接，事务与普通查询共享入口。历史读取按需短连接。SQL 仅用静态字符串及绑定参数，缓存语句，不缓存授权结论。

定向更新锁文件后，新增或更新 61 项，Linux 功能树激活 55 项。审查包括许可证、构建脚本、过程宏、内部 unsafe 用途和目标特性。构建成本主要来自 SQLite、URL 和字符规范化数据。新增 Rust 依赖没有增加第二份 SQLite 或其他原生库。

| 功能 | 依赖及风险边界 |
|---|---|
| SQL 与解析 | sqlx、sqlx-core、sqlx-sqlite、atoi、crc、crc-catalog、either。SQLite 驱动内部经 FFI 操作连接、预编译语句和行，应用仅使用安全接口。 |
| 异步工作线程与通道 | futures-channel、futures-executor、futures-intrusive、futures-io、crossbeam-queue、crossbeam-utils、event-listener、flume、lock_api、parking、parking_lot、parking_lot_core、scopeguard、spin。内部包含线程同步、固定指针和唤醒逻辑。crossbeam-utils、parking_lot_core 有目标配置构建脚本。 |
| 语句缓存与日志 | allocator-api2、hashbrown、hashlink、foldhash、tracing、tracing-attributes、tracing-core。内部有哈希表分配、裸指针和全局分发。不开启 SQL 值日志。 |
| URL 与字符数据 | url、form_urlencoded、idna、idna_adapter、icu_collections、icu_locale_core、icu_normalizer、icu_normalizer_data、icu_properties、icu_properties_data、icu_provider、litemap、potential_utf、stable_deref_trait、tinystr、utf8_iter、utf_types、writeable、yoke、zerofrom、zerotrie、zerovec。内部涉及 UTF 解码、数据布局与借用转换。两个 ICU 数据包有构建脚本。历史文件路径直接传 filename。 |
| 编译期 | displaydoc、tracing-attributes、yoke-derive、zerofrom-derive、zerovec-derive 为过程宏，synstructure 负责语法树辅助，部分派生处理底层生命周期和布局。锁内 dotenvy、heck、hex、redox_syscall、sqlx-macros、sqlx-macros-core 未出现在本机构建树。 |

ICU、litemap、potential_utf、tinystr、writeable、yoke、zerofrom、zerotrie、zerovec 及对应派生包为 Unicode-3.0，foldhash 为 Zlib，其余新增激活项可使用 MIT。该审查限定在选定平台和特性，未对第三方所有实现作逐行审计。

### 2026-12-17 管道与控制连接

rustix 1.1.6 启用 event，复用现有 Linux 后端的 PollFd、Timespec 和 poll。用途是等待非阻塞管道可写及探测本地 watch 断开。沿用已有 rustix 许可与底层系统调用边界，调用方只借用受所有权保护的文件描述符，不引入手写 unsafe、过程宏或额外构建脚本。标准输入整行最多等待 5 秒，写失败关闭协议管道并回收子进程。普通 Unix 控制连接读空闲 30 秒、单次阻塞写 10 秒。长订阅继续按事件输出，不额外启动断开监听线程。

## 2026-12-21　Linux 预览依赖边界

新增 25 个锁定包，仅 desktop-preview 使用。工作区继续禁止 unsafe，第三方绑定和系统插件含原生代码。调试构建在单任务限制下额外编译约 40 秒，实测峰值约 1 GiB。按 Cargo 清单、源文件和构建脚本检查如下。

- gio、glib（MIT）负责 D-Bus、Variant 和文件描述符。gio-sys、glib-sys、gobject-sys（MIT）构建时探测系统库，内部存在原生指针与回调。
- gstreamer、gstreamer-sdp、gstreamer-webrtc（MIT 或 Apache-2.0）负责管线、会话描述和视频连接。对应三个 -sys 包（MIT）探测动态库。绑定内有 unsafe，插件、系统 GLib、GStreamer、libnice、PipeWire 在系统包信任边界内。媒体组件在子进程初始化，不向管线拼入外部文本。
- system-deps、cfg-expr（MIT 或 Apache-2.0）、target-lexicon（Apache-2.0 WITH LLVM-exception）和 version-compare（MIT）用于构建期目标与系统版本检查。system-deps 和 target-lexicon 有构建脚本。
- glib-macros（MIT）、futures-macro、pastey（后两者 MIT 或 Apache-2.0）为过程宏，前两者含内部 unsafe 或对应生成代码。itertools、kstring、static_assertions（MIT 或 Apache-2.0）用于迭代、字符串和静态检查，含 unsafe 相关实现或宏。muldiv（MIT）、num-integer、num-rational、option-operations（后三者 MIT 或 Apache-2.0）用于时钟、帧率及可选值运算。

屏幕预览传输优化未新增 Rust 依赖。H.264 通过系统 GStreamer 的 cudaupload、cudaconvertscale 处理可用的显存路径，使用 nvh264enc 和 rtph264pay，编码器与 NVIDIA 驱动由主机提供，不随 Bridge 分发。接收端不支持时使用 VP8。桌面进程通过现有 rustix 进程 API 在关闭超时后终止自身。

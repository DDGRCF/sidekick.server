# Rust 后端技术栈

2026-12-14 选型快照。工作区固定 [Rust 1.100.1](https://blog.rust-lang.org/releases/)、Edition 2024、Cargo 和同版 rustfmt、Clippy、rustdoc。P0 和 P1.1 只需标准库。下表是按阶段验证的候选版本，实际引入以 Cargo.lock 和功能树为准。禁止一次性添加整张表。

| 阶段 | 选择 | 采用条件 |
|---|---|---|
| P1.1 身份 | std::path、借用字符串 | 注入工作目录和 home，按 Unix 路径做词法规整，禁止查询文件系统或改变进程目录 |
| P1.2 向量 | sha2 0.11.3、serde_json 1.0.157 | SHA-256 复用库实现，JSON 先限测试依赖，17 个向量全部逐项验证 |
| P1.3 配置和日志 | serde 1.0.230、toml 1.2.3、tracing 0.1.44 | 先核对配置格式，按需启用派生。结构化日志只允许显式列出的元数据 |
| P2 事件与进程内通信 | Tokio 1.54.2 | 先用单线程运行时和有界通道，仅按需开启 rt、sync、time、net、io-util。每进程共享运行时，同会话事件串行，禁止每个 token 建任务 |
| P2 线协议 | Prost 0.14.6、prost-build、[protox](https://docs.rs/protox/latest/protox/) | 独立生成步骤用 protox 编译描述符，交给 compile_fds，固定生成器并复现零差异。生成代码通过工作区 lint。沿用现有帧，无需 gRPC |
| P3 历史 | std::io::BufRead、serde_json、SQLite | 读行设字节上限，分页与索引分离。同步磁盘操作通过限并发的阻塞任务执行，超时后仍计入并发配额直到实际退出 |
| P4 进程 | tokio::process 和有界管道 | 先启用 process，明确子进程所有者、标准流上限、取消和退出回收，使用本地模拟 Agent |
| P5 终端与命令 | rustix 1.1.6 安全接口、clap 4.6.10 | 先验证 PTY 和 tmux 生命周期。缺少安全接口时记录阻塞。CLI 参数和退出码与基线对照 |
| P6 网络与管理端 | [Axum](https://docs.rs/axum/latest/axum/) 0.8.9、Tower、tokio-tungstenite 0.30.0、rustls 0.23.49、Askama 0.16.1 | 服务端使用 Axum WebSocket，客户端单独验证重连。限制帧、请求体、连接队列和超时。管理页面由 Rust 渲染，保留自动转义 |
| P6 端到端加密 | [snow](https://docs.rs/snow/latest/snow/) 0.10.3 | XXpsk3 和 KK 均通过 Go 互操作向量后才能集成。Relay 只转发密文。令牌和双因素另审成熟实现 |
| P7 决策 | 受限 make 与隔离对比测试 | 同机同负载独立记录构建峰值、运行常驻内存、首屏与尾延迟，按验证手册决定是否替换 |

## 容易破坏全 Rust 边界的选择

- SQLite 优先验证纯 Rust 驱动。对 OpenCode 和 Devin 的只读副本测试 WAL 可见性、锁冲突和分页，对 Relay 测试两份迁移、并发事务和回滚。[rusqlite](https://docs.rs/rusqlite/latest/rusqlite/) 0.44.0 经由原生 SQLite 工作，仅作对照。未经明确批准禁止链接系统 SQLite 或打包 C 源码。没有通过验证的实现时标记对应任务阻塞。
- TLS 必须单独审查 [CryptoProvider](https://docs.rs/rustls/latest/rustls/crypto/index.html) 及其传递依赖。禁止默认带入未经批准的 C、汇编或外部构建工具。验证证书链、主机名和失败路径，禁止降级明文。TLS 和 Noise 分别验收。
- 工作区禁止 unsafe，覆盖测试、生成代码及构建工具。第三方库的内部实现单独审查，安全 API 不能证明整棵依赖树无 unsafe。

## 给下一位执行者

1. 每次仅处理当前任务所需的依赖。引入前核对上游稳定版本、最低 Rust 版本、维护与安全公告、许可证和功能开关。若有更新，记录选用或暂缓原因，禁止浮动工具链和预发布版本。
2. 按[低内存构建](build.md)更新锁，审查差异和 make tree 输出。检查目标平台、过程宏、构建脚本、原生库与 unsafe 边界。禁止为省事开启 full。
3. 串行运行 make verify 和[阶段验证](verification.md)。在[进度](progress.md)记录新增依赖数、构建时间与内存峰值，区分冷构建与缓存命中。触及上限先缩小功能集，禁止提高资源预算。

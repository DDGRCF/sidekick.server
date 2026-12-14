# Rust 实验分支执行规则

在仓库根目录工作。用中文写交接、说明和文档。临时数据放在独立的 /tmp 子目录。不得收集真实聊天、凭据和终端输出。先读 README.md 和 docs/progress.md。每轮交付一个有完整验收标准的模块。允许连续完成相关子任务，逐项测试，整批交由审查者复核，避免多人同时编辑。

## 编译纪律

- 先看 docs/build.md 和 docs/tech-stack.md。只用受限的 make 入口，禁止并行启动构建、后台自动 check、直接运行裸 cargo、自动重试 OOM 或擅自提高上限。耗时验证放后台，一个任务结束后再启动下一个。
- 当前 crate 为 sidekick-core。先用模块划分，出现真实的依赖隔离需求再拆 crate。新增成员必须继承 workspace 的 edition、rust-version、publish 和 lints，检查 Cargo.lock 差异。
- 程序、测试、生成器都用稳定版 Rust。每个 crate 根包含模块文档和 `#![forbid(unsafe_code)]`。禁止 unsafe 块、unsafe impl、FFI 逃生口、关闭 lint 或引入旧语言服务。生成的 Rust 同样受约束。禁止全局 allow。不能满足时记录阻塞。
- 依赖按最小功能集启用，逐项写明用途、许可证、编译成本和安全边界。工作区 forbid 不会检查第三方源码。逐项审查传递依赖、过程宏、build.rs、原生库和 unsafe 使用，未审查的依赖不能合入。不得宣称整个依赖树已零 unsafe。

## 实现与文档

- 遵循 rustfmt、Clippy 和 Rust API Guidelines。类型用 UpperCamelCase，函数与模块用 snake_case，常量用 SCREAMING_SNAKE_CASE。优先私有可见性、借用和有界集合。区分 SessionId、ConversationId、MessageSeq、EventSeq 与 Revision。
- 所有模块写 //!，公开项写 ///。公开函数说明输入、单位、返回值、边界和副作用。Result 补 # Errors，公开可用 API 提供能运行的 doctest。内部复杂逻辑记录不变量、锁顺序、取消及资源归属。改行为同步修改文档与测试。
- 错误使用具体枚举和 Result，保留来源，在接口边界转换协议错误。生产路径禁止 unwrap、expect、panic、todo、unimplemented 和 dbg。测试返回 Result，断言写明预期。禁止靠空成功、睡眠、忽略测试或硬编码样本过关。
- 每个任务定义所有者、取消路径、截止时间和队列上限。不能持锁跨 await，不能无限积压。只合并可替代的同轮草稿，提交消息、审批、关闭和重置必须可靠交付或显式触发恢复。
- 测试优先使用注入的时钟、文件系统根目录、模拟子进程和回环端口。日志限元数据，禁止正文、路径中的隐私、令牌、私钥与原始工具参数。仅使用维护中的标准算法实现。

## 完成定义

先记录可复现的失败，再提交最小实现。运行 make verify，按 docs/verification.md 补足专项验证。每轮更新 docs/progress.md 与 CHANGELOG.md 的 Unreleased。报告未测项、风险、基线版本和下一步。测试失败或资源超限时保留证据，状态写阻塞。禁止自行部署、推送、修改 Go 主线或用生产连接做测试。

# Sidekick Server · Rust 实验分支

目标是用 Rust 实现 Bridge、Relay 和开发工具，保持当前 Android 与 Neovim 的协议和用户行为。通过同一负载下的正确性、内存、延迟和构建成本对比，再决定是否替换 Go。

**已完成实验环境、会话 ID、状态/配置模块与 V2 帧编解码、单会话事件、本地 RPC 控制面（P0 至 P2）。目前仍没有可用的 Bridge 或 Relay，不能部署。** 下一步做 P3 历史与恢复。不要一次生成整个服务。

## 技术栈

固定 Rust 1.100.1 和 Edition 2024。已按阶段引入 `sha2`（SID 生成）、`serde_json`（状态 JSON 与事件尾读）、`toml`（配置）与`rustix`（文件锁和进程探测），后续按阶段验证 Tokio、Prost、Axum、rustls 和 snow。SQLite 与 TLS 后端须单独审查。详见[技术栈与依赖准入](docs/tech-stack.md)。

## 开始工作

1. 阅读 [AI 执行规则](AGENTS.md) 和 [低内存构建](docs/build.md)。
2. 查看 [进度与交接](docs/progress.md)，从 [分阶段迁移](docs/migration.md) 选择第一个依赖已满足的任务。
3. 在仓库根目录运行下列命令。默认检查不生成可执行程序。

```sh
git status --short --branch
make check
make verify
```

4. 按 [验证手册](docs/verification.md) 先写失败用例，再实现最小改动。更新 [Go 用例映射](docs/go-tests.md)、[V2 帧覆盖](docs/frames.md) 和进度。无关的表无需改动。

## 分支边界

- 后端仓库为 `sidekick.server`，实验分支为 `experiment/rust`。Go 对照提交固定为 `a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3`。使用完整 Git 历史，避免在实验目录切回 master。
- 当前树只使用 Rust 编写程序。保留 [原始协议](proto/sidekick/v1/remote.proto)、[SQL](migrations/)、[固定样本](fixtures/) 和构建配置。协议里的 go_package 是生成器元数据。Go、旧管理端和部署脚本仅在基线历史里。
- Android、Neovim 及外部 Agent 不迁移。管理端的功能和 Pi 扩展的行为仍须验收。无法纯 Rust 实现时记录阻塞，不能隐式调用旧服务。
- 本分支通过独立工作树开发。不要改父项目的子模块指针、生产服务、密钥或真实用户数据。

## 读取基线

```sh
BASE=a5dfe4673b1966ce2d8b747e2f1030dec99ef8a3
git cat-file -e "$BASE^{commit}"
git show "$BASE:internal/sid/sid.go"
git show "$BASE:internal/sid/sid_test.go"
git ls-tree -r --name-only "$BASE" -- internal/runtime
```

基线仅用于查阅和独立对照。Rust 构建、测试、运行不能依赖 Go。实验结果只对测过的工作负载有效。

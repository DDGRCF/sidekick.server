# Changelog

## [Unreleased]

### Features
- 建立独立 Rust 后端实验骨架，限制编译资源，强制安全 Rust、公开文档与代码质量检查。
- P1.1：新增 SID 路径规整与解析模块（`src/sid.rs`），显式注入虚拟 home 与当前目录，按词法规则处理相对路径、`~`、根目录、空格、Unicode 与尾斜线，不解析符号链接。
- P1.2：新增 SID 生成（`generate_sid`），复用标准 `sha2` 计算 SHA-256 后按工具名 UTF-8 字节长度截取并复现 Lua 下标，带/不带实例号均与 Go 基线逐项核对（生成时实例号原样透传、解析时校验）；固定向量改由仅测试依赖 `serde_json` 读取样本，未知 kind 失败。Makefile 增加同 guard 的定向 `lock-update` 目标用于索引缺失时更新 `sidekick-core`。

### Docs
- 记录 Rust 1.100.1 技术栈、分阶段依赖审查与受限 make tree 入口。
- 增加 AI 迁移任务、验证流程、进度模板及 328 个基线测试和 57 个协议帧的覆盖清单。

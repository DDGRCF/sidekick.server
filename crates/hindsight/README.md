# docklet-hindsight

Docklet 的本地长期记忆库，独立于 Bridge、Rig 会话和 RPC。项目在 `server` Cargo 工作区中维护，按模块移植 Hindsight 1.4.1 的部分检索算法。实现范围与上游差异见[技术栈](../../docs/tech-stack.md)。

## 在 Rust 中使用

调用方可以用 `MemoryBank::source_id` 取得原文编号，`observe` 在用户确认后保存有来源的归纳。归纳和普通记忆共享 64 条上限。来源必须是本库中 2 到 8 条不同的原始事实或经验，删除任一来源会一并撤销相关归纳。按类型查询可用 `Recall::observations` 和 `Recall::originals`。

`MemoryBank::reflect_with` 从同一个只读快照进行多轮检索。调用方提供模型回调和总截止，模型可以要求补查事实、搜索归纳，或按已见的来源编号展开原文。模型不能通过这一接口管理任务、写入记忆或执行项目工具。示例见 [reflect.rs](src/reflect.rs)。

从其他包添加路径依赖 `docklet-hindsight = { path = "../server/crates/hindsight" }`，相对路径以调用方的 Cargo.toml 为准。每个授权范围单独创建一个库，调用方先取得用户确认，再把原文交给库。

```rust
use docklet_hindsight::{MemoryBank, MemoryError, Recall};

fn example() -> Result<(), MemoryError> {
    let mut bank = MemoryBank::default();
    bank.remember("Orion uses Atlas", false)?;
    let evidence = bank.recall(&Recall::new("Orion"))?;
    assert_eq!(evidence[0]["text"], "Orion uses Atlas");
    bank.forget("Orion uses Atlas")?;
    Ok(())
}
```

- `remember` 的第二个参数为 true 时记录经验。每库最多 64 条，每条去除首尾空白后为 1 到 768 字节。重复确认更新记录，遗忘按完整原文匹配。
- `recall` 最多返回 8 条证据，支持用 `Recall::within(Window { since, until })` 限制 UTC 秒范围，含起点、不含终点。对话自动注入使用更严格的 `prompt`。反思由调用方请求模型，再用 `reflection` 校验引用。
- `MemoryBank` 通过 Serde 读写 `facts` 与 `stamps`，缺少时间与类型的旧记录按未知时间的事实加载。索引和向量只在内存中保留。调用方负责隔离工作区、原子保存、访问权限和任务调度。
- 本库同步执行 CPU 推理，异步应用应在阻塞任务里调用。首次语义查询加载[固定的 BGE 模型](assets/README.md)。独立运行时可设置 `DOCKLET_RIG_BGE_DIR` 指向资源目录。模型不可用时仍能查询关键词、实体和日期。

## 独立验证

在 Docklet 主仓库根目录运行以下命令。

```sh
./scripts/rig-model
make -C server rig-eval
./scripts/rig-eval --json
```

前两步准备权重并单独运行本包的库测试，无需启动 Bridge。第三步执行[召回与 SciFact 评测](fixtures/README.md)。仅复核内置合成用例可加 `--offline`。工作区验证还覆盖文档示例和 Bridge 的旧文件兼容。

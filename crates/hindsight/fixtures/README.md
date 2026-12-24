# Rig 召回评测

在 Docklet 主仓库运行 `./scripts/rig-eval`，默认重新跑 Rust 实现并对照 `reference.json` 中的历史测量。首次需要约 128 MiB 的[本地模型](../assets/README.md)。已缓存模型时用 `--offline` 跳过联网获取的 SciFact，用 `--live` 重新测量临时 Hindsight。可加 `--json` 输出完整报告。正常退出仅表示完成评分。开发机需满足 [Rust 构建约定](../../../docs/build.md)，实时测量还需要 uv、Python 3.12、systemd 用户会话和约 3 GiB 临时空间。所有操作都使用独立测试目录，模型仅用于检索和重排。不会调用生产 LLM。

## 数据与方法

采用 [Hindsight 的系统评测](https://github.com/hindsightai/hindsight/tree/fc7ea87f381ddba852e4038da6d8fb1539415ec7/hindsight-system-evals)，固定修订 `fc7ea87f381ddba852e4038da6d8fb1539415ec7`。用例和合成语料来自上游，保留 [MIT 许可](LICENSE)。

- `suite.json` 中 cases 保留 recall_capabilities.py 的 19 题、候选干扰项、查询时间及判定规则。facts 由 fixtures/recall-cases 中的冻结归档提取，保留正文、事实类型和日期。pool 为上游 recall_haystack.py 的 haystack_items() 输出。archives.sha256 校验实时模式导入的各题归档。
- 每题先导入冻结事实，共 55 条。再给该题加入自身的干扰项，分别测试额外 0、50、300 条背景记忆。本地 Hindsight 关闭归纳，按 chunks 模式直接存储干扰项。Rig 使用事件起始时间，缺失时依次回退到事件时间和提及时间。没有时间的干扰项用固定测试时间。早于 Unix 纪元的日期按未知处理。Rig 自行从原文识别实体。
- 对于 found，指定范围内出现任一可接受词即通过。对于 ranked，较优项必须出现，且排在仅含较差项的记录之前。两个条件同时存在时要全部满足。说法相近的三个场景检查每一组是否至少召回一条。相同正文写入四次只统计返回条数，未运行上游生成模型和裁判模型。
- 使用 [SciFact 切片](https://github.com/hindsightai/hindsight/blob/fc7ea87f381ddba852e4038da6d8fb1539415ec7/hindsight-system-evals/hindsight_system_evals/beir.py) 的 500 篇文档、1,812 条冻结事实和 50 个问题。按首次命中的文档编号去重。nDCG 使用线性增益，Recall 取各题召回率的宏平均。Hindsight 使用 high 和 131072 Token。Rig 仍限制最多 8 条事实，前 10 名相关指标受这一限制影响，摘要优先展示前 5 名。
- 0 和 50 两档从测试文件反序列化 MemoryBank。Bridge 旧文件兼容由工作区集成测试覆盖。300 档和 SciFact 直接调用同一 Rust 索引，仅作压力测试。线上每个项目仍以 64 条为限。
- 冻结的 Hindsight 参考配置为 hindsight-api-slim 1.4.1、内嵌 pg0、[多语 E5 small](https://huggingface.co/Xenova/multilingual-e5-small) 和 [MiniLM 交叉编码器](https://huggingface.co/Xenova/ms-marco-MiniLM-L-6-v2) 的 ONNX 量化版，历史文件摘要见 models-e5.sha256。这里的 Hindsight 得分只代表这次本机配置。两端的模型、实体元数据、时间回退及最大返回条数均有差异。

- `--live` 使用上游 BGE 的 FP32 ONNX 文件、CLS 池化、L2 归一化和空前缀，重排仍为 MiniLM 量化版，摘要见 models.sha256。JSON 报告的 embeddings 字段区分两端模型。实时结果与冻结的 E5 参考不应混用。

## 2026-12-24　BGE 向量模型复测

同一组冻结题、干扰项与判定规则。原版是 ad2a25c 的 Potion 子集。新版本使用 [BGE-small-en-v1.5](../assets/README.md)，配套上游 0.3 语义及图谱种子门槛。下表两列均为 Rust 实测。相似事实覆盖按显式工具返回统计，三个档位均按相同的时间和事实类型规则检索。300 条的各题共用本次回放的文本向量，只有完全相同的输入才能复用。每题独立构建图谱并重新排名。

| 项目 | Potion | BGE |
|---|---:|---:|
| 额外 0 条 | 9/19 | 12/19 |
| 额外 50 条 | 9/19 | 12/19 |
| 额外 300 条 | 6/19 | 10/19 |
| 相似事实覆盖 | 3/3 | 3/3 |
| 同一正文写入四次后的返回条数 | 1 | 1 |
| SciFact 首位命中 | 25/50 | 36/50 |
| SciFact nDCG@5 | 0.6610 | 0.8286 |
| SciFact Recall@5 | 0.7790 | 0.8940 |

300 条下，因果链、昨天、新决定和罕见姓氏通过。中文上周、金额和亲属关系等仍未通过。单独使用 `sentence_transformer_reference` 对比模型原始向量及两两点积。该测试和上表均未运行官方默认交叉编码器。

## 2026-12-24　Rust 移植 RRF 后复测

以服务端 74e1ef7 为基线。采用 [Hindsight 1.4.1](https://pypi.org/project/hindsight-api-slim/1.4.1/) 显式 `reranking="rrf"` 路径。本地模型和项目容量不变。右列沿用同一份 Hindsight 实测参考，配置有交叉编码器。三列共用原题、冻结事实和判定条件。

| 项目 | 移植前 | 移植后 | 本机 Hindsight 参考 |
|---|---:|---:|---:|
| 额外 0 条 | 9/19 | 9/19 | 6/19 |
| 额外 50 条 | 9/19 | 9/19 | 6/19 |
| 额外 300 条 | 8/19 | 6/19 | 6/19 |
| 相似事实覆盖 | 3/3 | 3/3 | 3/3 |
| 同一正文写入四次后的返回条数 | 1 | 1 | 4 |
| SciFact 首位命中 | 29/50 | 25/50 | 41/50 |
| SciFact nDCG@5 | 0.7301 | 0.6610 | 0.8757 |
| SciFact Recall@5 | 0.8490 | 0.7790 | 0.9120 |

0、50 条的逐题通过判定未变。300 条时，罕见姓氏从第 1 名降至第 3 名，意大利语从第 1 名降至第 2 名，两题均要求首位命中。此档和 Hindsight 的通过判定一致 13/19 题，包含双方都未通过的题。各自原始返回范围内，测试所检查的目标名次完全一致 2/19 题。可运行 `./scripts/rig-eval --json` 查看当前各题的 present、ranks 和 pass。

另对排序模块做同输入校验。使用临时测试构建导出公开评测和合成用例的各路候选编号、有效时间、时间接近度和估算成本。给上游 reciprocal_rank_fusion、apply_combined_scoring 与 select_facts_within_budget 相同输入，使用上游默认的前 300 条和 RRF 直通模式。124 组输入的 14,178 个排序位置与预算所选编号均一致。这个对照从已有候选开始，不涉及向量、分词或图谱如何产生候选。常规一键评测包含[固定输入的回归测试](../../../docs/verification.md#rig-工具循环)，不依赖上述临时构建。

## 2026-12-24　移植前的基线实测（74e1ef7）

| 项目 | Rig | 本机 Hindsight |
|---|---:|---:|
| 额外 0 条 | 9/19 | 6/19 |
| 额外 50 条 | 9/19 | 6/19 |
| 额外 300 条 | 8/19 | 6/19 |
| 相似事实覆盖 | 3/3 | 3/3 |
| 同一正文写入四次后的返回条数 | 1 | 4 |
| SciFact 首位命中 | 29/50 | 41/50 |
| SciFact nDCG@5 | 0.7301 | 0.8757 |
| SciFact Recall@5 | 0.8490 | 0.9120 |

### 额外 300 条背景记忆时的逐题结果

名次从 1 开始。∅ 表示没有返回。以斜线分隔较优项和较差项的首次名次。判定列按 Rig、本机 Hindsight 排列。

| 类别 | 用例 | 要求 | Rig 名次 | Hindsight 名次 | 判定 |
|---|---|---|---|---|---|
| 语义 | paraphrase-dislike | 前 3 条 | 1 | 4 | 通过 / 未过 |
| 语义 | no-shared-words | 前 3 条 | ∅ | 7 | 未过 / 未过 |
| 语义 | intent-over-keywords | 前 3 条且顺序正确 | ∅ 和 ∅/∅ | 6 和 6/50 | 未过 / 未过 |
| 精确标识 | error-code | 前 1 条 | 1 | 1 | 通过 / 通过 |
| 精确标识 | order-id | 顺序正确 | 1/6 | 3/4 | 通过 / 通过 |
| 精确标识 | rare-surname | 前 1 条 | 1 | 1 | 通过 / 通过 |
| 时间 | last-month | 前 1 条 | 3 | 31 | 未过 / 未过 |
| 时间 | yesterday | 前 1 条 | 2 | 211 | 未过 / 未过 |
| 时间 | year-only-event | 前 1 条 | 1 | 2 | 通过 / 未过 |
| 时间 | named-week | 前 1 条 | 4 | 1 | 未过 / 通过 |
| 信息更新 | current-job | 顺序正确 | 2/3 | 3/2 | 通过 / 未过 |
| 信息更新 | latest-decision | 顺序正确 | 5/2 | 3/2 | 未过 / 未过 |
| 多跳 | employer-headquarters | 前 4 条 | ∅ | 10 | 未过 / 未过 |
| 多跳 | cause-chain | 前 4 条 | ∅ | 43 | 未过 / 未过 |
| 多跳 | relative-and-pet | 前 4 条 | ∅ | 59 | 未过 / 未过 |
| 多语言 | italian | 前 1 条 | 1 | 1 | 通过 / 通过 |
| 多语言 | chinese-last-week | 前 2 条 | ∅ | 203 | 未过 / 未过 |
| 精确值与否定 | number-among-numbers | 前 1 条 | 2 | 2 | 未过 / 未过 |
| 精确值与否定 | negation-kept | 前 3 条且顺序正确 | 1 和 1/3 | 1 和 1/2 | 通过 / 通过 |

多跳、中文相对时间、相近金额和新旧决定是当前主要失分点。评测未覆盖从原始对话生成事实、反思答案质量、自动归纳或 LongMemEval 和 LoCoMo 的端到端问答。

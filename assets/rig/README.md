# Rig 离线向量模型

Bridge 使用 [BAAI/bge-small-en-v1.5 固定修订](https://huggingface.co/BAAI/bge-small-en-v1.5/tree/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a) 的 FP32 权重，模型标注 MIT。[许可证](LICENSE) 来自 [FlagEmbedding](https://github.com/FlagOpen/FlagEmbedding/blob/master/LICENSE)。对应 [Hindsight 1.4.1](https://pypi.org/project/hindsight-api-slim/1.4.1/) 的 `local` 嵌入配置。查询与事实共用同一编码器，两者均无附加前缀。

## 准备与校验

在 Docklet 主仓库运行 `./scripts/rig-model`，或由 `./scripts/rig-eval` 和 `./scripts/update bridge --build-only` 自动准备。脚本从固定修订获取 `tokenizer.json` 和 `model.safetensors`，使用 [SHA-256 清单](bge.sha256) 校验，保存在本目录的 `bge-small-en-v1.5-5c38ec7c/`。两份资源合计约 128 MiB，未纳入 Git。离线机可复制整份目录，执行 `./scripts/rig-model --offline` 校验。单独检出 server 时，将相同文件放入该目录并在目录内运行 `sha256sum -c ../bge.sha256`，再从 server 根目录运行 `make rig-eval`。

Linux 安装时模型目录和 Bridge 可执行文件同级，macOS 调试包位于 Contents/Resources 下。独立运行可用 `DOCKLET_RIG_BGE_DIR` 指定包含这两个文件的目录。该变量只覆盖位置，版本与摘要必须相同。源码树内 target 下的开发构建直接使用本目录。首次非空语义查询在本地读取一次，校验大小、哈希与张量形状。资源不可用时写入无正文的诊断，继续支持词法、图谱与日期范围检索。修复资源后需要重启 Bridge。手机无需保存权重。

## 输入与输出

使用上游 BertNormalizer 和 WordPiece，按 sentence_bert_config.json 在分词器中启用小写。最长 512 个 Token，含 CLS 与 SEP。BERT 的 12 层各有 12 个注意力头，隐藏层宽度 384，中间层宽度 1536。取最后一层首个 Token，按 modules.json 中的 Normalize 进行 L2 归一化。逐句推理无需补齐。模型主要面向英语，对中文与不常见概念可能给出偏高的相似度。检索按 Hindsight 默认门槛 0.3 选择语义候选，时间入口门槛仍为 0.1。

[固定输出](../../fixtures/rig-eval/bge.json) 使用同一修订的 SentenceTransformers 6.3.0、Transformers 5.27.1、PyTorch 2.15.0 CPU。对合成文本分别运行 encode_query 与 encode_document，确认输出相同后记录 FP32 数值。Rust 测试检查每一维和两两点积。该校验不需要 Python 或网络。

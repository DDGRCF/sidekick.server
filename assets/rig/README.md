# Rig 离线词向量

`potion.q4` 是 [MinishLab 的 potion-multilingual-128M](https://huggingface.co/minishlab/potion-multilingual-128M/tree/73908c3438cf03b6a01bcb9611d62b23d0726f08) 的裁剪量化版本。原模型标注 MIT，保留 [Model2Vec 许可](LICENSE)。本仓库只分发 41,786 个词项的子集。模型只读，运行时不联网，生成过程不使用 Docklet 工作区和对话数据。

## 复现

从上面的固定修订将 `vocab.txt` 和 `model.safetensors` 放入同一临时目录。进入 server，在安装好对应 Rust 工具链的机器上运行下列命令，将环境变量指向该临时目录。

```sh
POTION_DIR=/tmp/potion-input make gen-rig-vectors
sha256sum assets/rig/potion.q4
```

生成器核对两个输入的 SHA-256，按原模型的词表顺序筛选。保留 2 至 24 字节的汉字词，以及前 120000 行和补充软件术语表内带词首标记的 ASCII 小写词。相同拼写只保留首项。各行沿用原模型 256 维，按该行绝对值峰值缩放到有符号的 -7 至 7，量化误差及词表裁剪会改变相似度。每条记录依次为 1 字节的词长、UTF-8 词、4 字节小端浮点缩放系数和 128 字节向量。每个量化值加 7 后存入四位，低位在前。

| 文件 | SHA-256 |
|---|---|
| vocab.txt | `090a91cb4ec3969e9dd3bf9f0fb4bd88006a857737f4144c64acc03ed13db53b` |
| model.safetensors | `14b5eb39cb4ce5666da8ad1f3dc6be4346e9b2d601c073302fa0a31bf7943397` |
| potion.q4 | `b8a3ff0b05a4b1350bb46961a91a3d08ee494a64aba088c1ddcfc64e3bbd72f6` |

运行时使用中文最长匹配和英文整词查表。这里没有完整的上游分词器和所有语言的词表。不要套用原模型的公开基准结果。

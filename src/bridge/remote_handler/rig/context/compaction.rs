//! 适配自 rig-memory 0.47.2 的文本压缩策略，源版本 681638ff4d5d9dc84b115568947da9396a055a5c。
//! 只处理已分组的 JSON 文本。每个元素是完整的一轮或一组工具调用与结果。
//! 上游源文件为 crates/rig-memory/src/compaction/pi.rs。

// Copyright (c) 2024, Playgrounds Analytics Inc.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

// The design, prompts and logic of this module are ported from the pi coding agent's compaction
// (https://github.com/badlogic/pi-mono, packages/coding-agent/src/core/compaction), under its
// license:
//
// MIT License
//
// Copyright (c) 2025 Mario Zechner
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use serde_json::Value;

pub(super) struct CompactionSettings {
    pub(super) reserve_tokens: u64,
    pub(super) keep_recent_tokens: u64,
}
impl CompactionSettings {
    pub(super) fn new(window: u64) -> Self {
        Self {
            reserve_tokens: window / 4,
            keep_recent_tokens: (window * 2 / 5).min(20_000),
        }
    }
    pub(super) fn should_compact(&self, context_tokens: u64, context_window: u64) -> bool {
        context_tokens > context_window.saturating_sub(self.reserve_tokens)
    }
}

fn chars(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

// 在 Rig 的 UTF-16 四单元估计上，对中文等多字节文本取更保守的字节估计。
pub(super) fn units(value: &Value) -> u64 {
    let raw = value.to_string();
    chars(&raw).div_ceil(4).max((raw.len() as u64).div_ceil(3))
}

// 上游 find_cut_point 的倒序累加。预分组后所有索引都在工具交换之外，
// 对于预算边界上过大的分组，优先压缩它，始终至少保留最新的一个分组。
pub(super) fn split(items: &[Value], keep_recent_tokens: u64) -> usize {
    let mut accumulated = 0u64;
    for (at, item) in items.iter().enumerate().rev() {
        accumulated = accumulated.saturating_add(units(item));
        if accumulated >= keep_recent_tokens {
            return (at + usize::from(accumulated > keep_recent_tokens)).min(items.len() - 1);
        }
    }
    0
}

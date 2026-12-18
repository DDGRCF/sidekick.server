//! Provider 注册表：跨 Provider 聚合列表、定位会话与分页读取。
//!
//! 按查询合并并发读取，在短期内共享分页快照。原生文件索引独立校验。
use super::idle::IdleCache;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::frames::{HistoryEntry, Message};
use crate::history::antigravity::AntigravityParser;
use crate::history::claude::ClaudeParser;
use crate::history::codex::CodexParser;
use crate::history::devin::DevinParser;
use crate::history::grok::GrokParser;
use crate::history::opencode::OpenCodeParser;
use crate::history::tree::TreeJsonlParser;
use crate::history::{Handle, HistoryError, Parser, ToolCfg, normalize_tool};

/// 历史分页的带锚点结果（比元组多 cwd 与改写标记）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnchoredHistoryPage {
    /// 本页消息（改写时是当前尾窗）。
    pub messages: Vec<Message>,
    /// 是否还有更多消息。
    pub has_more: bool,
    /// 当前快照的最新序号。
    pub latest_seq: u64,
    /// 会话工作目录。
    pub cwd: String,
    /// 是否因锚点不匹配判定为历史改写。
    pub rewritten: bool,
}

/// 历史解析器注册表。
pub struct Registry {
    parsers: Vec<Box<dyn Parser>>,
    cfgs: HashMap<String, ToolCfg>,
    cache: std::sync::Arc<IdleCache>,
    state_dir: Option<std::path::PathBuf>,
}

impl Registry {
    /// 用默认 Provider 集合构造（覆盖基线全部 Provider：codex、claude、pi、omp、grok、devin、antigravity、opencode）。
    pub fn new(cfgs: HashMap<String, ToolCfg>) -> Self {
        Self::with_parsers(
            vec![
                Box::new(CodexParser),
                Box::new(ClaudeParser),
                Box::new(TreeJsonlParser::pi()),
                Box::new(TreeJsonlParser::omp()),
                Box::new(GrokParser),
                Box::new(DevinParser),
                Box::new(AntigravityParser),
                Box::new(OpenCodeParser),
            ],
            cfgs,
        )
    }

    /// 用指定 Provider 集合构造（顺序即聚合顺序）。
    pub fn with_parsers(parsers: Vec<Box<dyn Parser>>, cfgs: HashMap<String, ToolCfg>) -> Self {
        Self {
            parsers,
            cfgs,
            cache: Default::default(),
            state_dir: None,
        }
    }

    pub(crate) fn with_state_dir(mut self, path: std::path::PathBuf) -> Self {
        self.state_dir = Some(path);
        self
    }

    /// 清空列表缓存。
    pub fn invalidate_list_cache(&self) {
        self.cache.invalidate_list();
    }

    /// 该工具是否有结构化历史解析器（`agy` 按 `antigravity` 处理）。
    pub fn supports_structured(&self, tool: &str) -> bool {
        self.parser(tool).is_some()
    }

    fn parser(&self, tool: &str) -> Option<&dyn Parser> {
        let normalized = normalize_tool(tool);
        self.parsers
            .iter()
            .find(|parser| parser.provider() == normalized)
            .map(|parser| parser.as_ref())
    }

    fn cfg(&self, tool: &str) -> ToolCfg {
        self.cfgs
            .get(normalize_tool(tool))
            .cloned()
            .unwrap_or_default()
    }

    /// 聚合列表：按 `updated_unix_ms` 降序，返回（本页, 下一页游标）。
    ///
    /// `tool` 为空表示全部 Provider；`cwd` 非空时只保留同一工作目录的会话；
    /// `limit` 为 0 取 50、上限 200；`now_ms` 用于判断缓存 TTL。
    ///
    /// # Errors
    /// 当所有 Provider 都失败时不会报错——单个 Provider 或单个文件的失败
    /// 只跳过该条目（与基线一致）。
    pub fn list_history(
        &self,
        tool: &str,
        cwd: &str,
        limit: u32,
        page_token: &str,
        now_ms: i64,
    ) -> (Vec<HistoryEntry>, String) {
        let tool = normalize_tool(tool);
        let cache = self.cache.get();
        cache.lists.page(
            format!("{tool}\u{0}{cwd}"),
            limit,
            page_token,
            now_ms,
            || {
                if let Some(dir) = &self.state_dir {
                    cache.summary.warm(dir);
                }
                let mut all: Vec<HistoryEntry> = Vec::new();
                for parser in &self.parsers {
                    if !tool.is_empty() && parser.provider() != tool {
                        continue;
                    }
                    let cfg = self.cfg(parser.provider());
                    for root in parser.roots(&cfg) {
                        let Ok(entries) = parser.list(&root, &cache.summary) else {
                            continue;
                        };
                        for entry in entries {
                            if !cwd.is_empty() && entry.cwd != cwd {
                                continue;
                            }
                            all.push(entry);
                        }
                    }
                }

                if !all.is_empty()
                    && let Some(dir) = &self.state_dir
                    && let Ok(records) = crate::state::list(dir)
                {
                    super::relation::apply_forks(&mut all, records);
                }

                if let Some(dir) = &self.state_dir {
                    cache.summary.flush(dir);
                }
                all
            },
        )
    }

    /// 定位会话，返回句柄与所属 Provider。
    ///
    /// # Errors
    /// 工具无解析器时返回 [`HistoryError::UnsupportedTool`]，找不到时返回
    /// [`HistoryError::NotFound`]。
    pub fn find(&self, tool: &str, conv_id: &str) -> Result<(Handle, &dyn Parser), HistoryError> {
        let tool = normalize_tool(tool);
        let parser = self
            .parser(tool)
            .ok_or_else(|| HistoryError::UnsupportedTool(tool.to_owned()))?;
        let cfg = self.cfg(tool);
        let cache = self.cache.get();
        for root in parser.roots(&cfg) {
            if let Ok(handle) = parser.find(&root, conv_id, &cache.summary) {
                return Ok((handle, parser));
            }
        }
        Err(HistoryError::NotFound)
    }

    pub(crate) fn snapshot(
        &self,
        handle: &Handle,
    ) -> Result<std::sync::Arc<Vec<Message>>, HistoryError> {
        let parser = self
            .parser(&handle.provider)
            .ok_or_else(|| HistoryError::UnsupportedTool(handle.provider.clone()))?;
        parser.snapshot(handle, &self.cache.get().transcripts)
    }

    /// 读取消息窗口并返回会话最新序号与 cwd（用于 reset 检测与媒体补全）。
    ///
    /// # Errors
    /// 会话定位或解析失败时返回错误。
    pub fn get_messages_page(
        &self,
        tool: &str,
        conv_id: &str,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
    ) -> Result<(Vec<Message>, bool, u64, String), HistoryError> {
        let page =
            self.get_messages_page_anchored(tool, conv_id, after_seq, before_seq, limit, None)?;
        Ok((page.messages, page.has_more, page.latest_seq, page.cwd))
    }

    /// 带历史锚点的分页：同一快照上校验锚点并取窗口。
    ///
    /// 锚点不匹配时判定改写，返回当前尾窗与 `rewritten = true`，
    /// 分页游标（after/before）不再用于旧链。
    ///
    /// # Errors
    /// 会话定位或解析失败时返回错误。
    pub fn get_messages_page_anchored(
        &self,
        tool: &str,
        conv_id: &str,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
        anchor: Option<&super::MessageAnchor>,
    ) -> Result<AnchoredHistoryPage, HistoryError> {
        let (handle, parser) = self.find(tool, conv_id)?;
        let snapshot = parser.snapshot(&handle, &self.cache.get().transcripts)?;
        let latest_seq = snapshot.last().map_or(0, |message| message.seq);
        if let Some(anchor) = anchor
            && !super::anchor_matches(&snapshot, anchor)
        {
            let (messages, has_more) = super::tail_window(&snapshot, limit);
            return Ok(AnchoredHistoryPage {
                messages,
                has_more,
                latest_seq,
                cwd: handle.cwd,
                rewritten: true,
            });
        }
        let (messages, more) = super::paginate(&snapshot, after_seq, before_seq, limit);
        Ok(AnchoredHistoryPage {
            messages,
            has_more: more,
            latest_seq,
            cwd: handle.cwd,
            rewritten: false,
        })
    }

    /// 参与聚合的 Provider 名（注册顺序）。
    pub fn providers(&self) -> Vec<&'static str> {
        self.parsers
            .iter()
            .map(|parser| parser.provider())
            .collect()
    }

    /// 某个 Provider 的候选根目录（供桥接层展示与调试）。
    pub fn roots(&self, tool: &str) -> Vec<PathBuf> {
        match self.parser(tool) {
            Some(parser) => parser.roots(&self.cfg(tool)),
            None => Vec::new(),
        }
    }
}

/// base64url（无填充）游标解码；非法输入视为 0。
pub(super) fn decode_offset(token: &str) -> usize {
    if token.is_empty() {
        return 0;
    }
    let Some(bytes) = decode_base64url(token) else {
        return 0;
    };
    String::from_utf8(bytes)
        .ok()
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(0)
}

/// base64url（无填充）游标编码。
pub(super) fn encode_offset(offset: usize) -> String {
    encode_base64url(offset.to_string().as_bytes())
}

const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn encode_base64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut buffer = [0u8; 3];
        buffer[..chunk.len()].copy_from_slice(chunk);
        let triple =
            (u32::from(buffer[0]) << 16) | (u32::from(buffer[1]) << 8) | u32::from(buffer[2]);
        out.push(URL_SAFE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(URL_SAFE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(URL_SAFE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(URL_SAFE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn decode_base64url(token: &str) -> Option<Vec<u8>> {
    let mut values: Vec<u8> = Vec::with_capacity(token.len());
    for byte in token.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        values.push(value);
    }
    if values.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(values.len() / 4 * 3);
    for chunk in values.chunks(4) {
        let mut buffer = [0u8; 4];
        buffer[..chunk.len()].copy_from_slice(chunk);
        let triple = (u32::from(buffer[0]) << 18)
            | (u32::from(buffer[1]) << 12)
            | (u32::from(buffer[2]) << 6)
            | u32::from(buffer[3]);
        out.push((triple >> 16) as u8);
        if chunk.len() > 2 {
            out.push((triple >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(triple as u8);
        }
    }
    Some(out)
}

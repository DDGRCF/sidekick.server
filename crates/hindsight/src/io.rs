//! 查询参数校验、证据编号、日期输出和引用核对。
use super::{Stamp, Window, temporal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    World,
    Experience,
    Observation,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Period {
    start: String,
    end: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// 可从 JSON 反序列化的召回请求，支持类型、预算及时间筛选。
pub struct Recall {
    pub(super) query: String,
    since: Option<u64>,
    until: Option<u64>,
    types: Option<Vec<Kind>>,
    max_tokens: Option<u64>,
    query_timestamp: Option<String>,
    temporal_window: Option<Period>,
}

#[derive(Default, Copy, Clone)]
pub(super) struct Search {
    pub(super) bounds: Window,
    pub(super) prefer: Option<(u64, u64)>,
    pub(super) anchor: Option<u64>,
    pub(super) tokens: Option<u64>,
    pub(super) exclude_observation: bool,
    pub(super) exclude_world: bool,
    pub(super) exclude_experience: bool,
}

impl Recall {
    /// 创建使用默认预算和所有已支持类型的查询。时间与长度在召回时校验。
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            since: None,
            until: None,
            types: None,
            max_tokens: None,
            query_timestamp: None,
            temporal_window: None,
        }
    }
    /// 只查已确认的归纳。长度与时间限制和普通查询相同。
    pub fn observations(query: impl Into<String>) -> Self {
        Self {
            types: Some(vec![Kind::Observation]),
            ..Self::new(query)
        }
    }
    /// 只查原始事实与经验，不将归纳重复用作独立证据。
    pub fn originals(query: impl Into<String>) -> Self {
        Self {
            types: Some(vec![Kind::World, Kind::Experience]),
            ..Self::new(query)
        }
    }
    pub(super) fn with_budget(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }
    /// 替换严格时间范围，按 Unix 秒左闭右开。
    pub fn within(mut self, window: Window) -> Self {
        self.since = window.since;
        self.until = window.until;
        self
    }
    pub(super) fn search(&self) -> Option<Search> {
        let bounds = Window {
            since: self.since,
            until: self.until,
        };
        if self.query.len() > 512
            || (self.query.trim().is_empty() && !bounds.active())
            || matches!((self.since,self.until),(Some(a),Some(b)) if a>=b)
        {
            return None;
        }
        let mut search = Search {
            bounds,
            tokens: self.max_tokens,
            ..Default::default()
        };
        if let Some(t) = &self.query_timestamp {
            search.anchor = Some(temporal::timestamp(t)?);
        }
        if let Some(p) = &self.temporal_window {
            let (a, b) = (temporal::timestamp(&p.start)?, temporal::timestamp(&p.end)?);
            if a > b {
                return None;
            }
            search.prefer = Some((a, b));
        }
        if let Some(types) = &self.types {
            search.exclude_observation = !types.iter().any(|t| matches!(t, Kind::Observation));
            search.exclude_world = !types.iter().any(|t| matches!(t, Kind::World));
            search.exclude_experience = !types.iter().any(|t| matches!(t, Kind::Experience));
        }
        Some(search)
    }
}

impl Search {
    pub(super) fn allows(self, stamp: Option<&Stamp>, time: Option<u64>) -> bool {
        let excluded = if stamp.is_some_and(|s| !s.source_fact_ids.is_empty()) {
            self.exclude_observation
        } else if stamp.is_some_and(|s| s.experience) {
            self.exclude_experience
        } else {
            self.exclude_world
        };
        !excluded && self.bounds.includes(time)
    }
}

// 同一目录内事实正文唯一。用内容生成稳定引用，排序和重载不会改变引用。
pub(super) fn fact_id(text: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(&Sha256::digest(text.as_bytes())[..16])
}
pub(super) fn iso(seconds: u64) -> Option<String> {
    if seconds > 253402300799 {
        return None;
    }
    let (year, month, day) = civil_from_days((seconds / temporal::DAY) as i64);
    let (hour, minute, second) = ((seconds / 3600) % 24, (seconds / 60) % 60, seconds % 60);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

/// 天数（1970-01-01 起）转公元三元组（Howard Hinnant 算法，欧几里得除法适配负数）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 核对从 1 开始的引用编号，并从本次证据回填来源。越界或缺少必需引用时舍弃回答。
/// 返回证据全集和可选回答。include 为真时要求至少一个引用，并将引用原文去重写入 based_on.memories。
pub fn reflection(facts: Vec<Value>, answer: Option<(String, Vec<usize>)>, include: bool) -> Value {
    let mut cited = Vec::new();
    let answer = answer.and_then(|(reply, indices)| {
        if indices.iter().any(|&i| i == 0 || i > facts.len()) || (include && indices.is_empty()) {
            return None;
        }
        for index in indices {
            let row = &facts[index - 1];
            if !cited.contains(row) {
                cited.push(row.clone());
            }
        }
        Some(reply)
    });
    let mut result =
        json!({"text":answer.as_deref().unwrap_or_default(),"reflection":answer,"evidence":facts});
    if include {
        result["based_on"] = json!({"memories":cited});
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utc_boundaries_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        for value in [
            "1970-01-01T00:00:00Z",
            "2000-02-29T23:59:59Z",
            "9999-12-31T23:59:59Z",
        ] {
            let seconds = temporal::timestamp(value).ok_or("timestamp")?;
            assert_eq!(iso(seconds).as_deref(), Some(value));
        }
        assert!(iso(253_402_300_800).is_none());
        Ok(())
    }

    #[test]
    fn citations_use_only_selected_original_facts() {
        let facts = vec![json!({"id":"a"}), json!({"id":"b"})];
        let answer = reflection(facts.clone(), Some(("summary".into(), vec![2, 2])), true);
        assert_eq!(answer["based_on"]["memories"], json!([facts[1]]));
        for invalid in [vec![], vec![0], vec![1, 3]] {
            let rejected = reflection(facts.clone(), Some(("bad".into(), invalid)), true);
            assert_eq!(rejected["text"], "");
            assert_eq!(rejected["based_on"]["memories"], json!([]));
            assert_eq!(rejected["evidence"], json!(facts));
        }
    }
}

//! Rig 在已授权目录内处理 Hindsight 风格的查询。目录与记忆库由 Bridge 确定。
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
pub(in super::super) struct Recall {
    pub(in super::super) query: String,
    since: Option<u64>,
    until: Option<u64>,
    types: Option<Vec<Kind>>,
    max_tokens: Option<u64>,
    query_timestamp: Option<String>,
    temporal_window: Option<Period>,
}

#[derive(Default, Copy, Clone)]
pub(in super::super) struct Search {
    pub(in super::super) bounds: Window,
    pub(super) prefer: Option<(u64, u64)>,
    pub(super) anchor: Option<u64>,
    pub(super) tokens: Option<u64>,
    pub(super) exclude_world: bool,
    pub(super) exclude_experience: bool,
}

impl Recall {
    pub(in super::super) fn search(&self) -> Option<Search> {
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
            search.exclude_world = !types.iter().any(|t| matches!(t, Kind::World));
            search.exclude_experience = !types.iter().any(|t| matches!(t, Kind::Experience));
        }
        Some(search)
    }
}

impl Search {
    pub(super) fn allows(self, stamp: Option<&Stamp>, time: Option<u64>) -> bool {
        let excluded = if stamp.is_some_and(|s| s.experience) {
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
    (seconds <= 253402300799).then(|| crate::logging::format_rfc3339_utc(seconds as i64 * 1000))
}

// 证据全集和实际引用分开。模型只能引用这一轮提供的编号，来源正文始终由 Bridge 回填。
pub(super) fn reflection(
    facts: Vec<Value>,
    answer: Option<(String, Vec<usize>)>,
    include: bool,
) -> Value {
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

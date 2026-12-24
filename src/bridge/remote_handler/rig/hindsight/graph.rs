//! 从确认文本提取有出处的实体与关系。按共享实体扩展两跳，过滤被时间范围排除的中间节点。
use super::contains_phrase;
use regex::Regex;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::OnceLock,
};

#[derive(Serialize)]
pub(super) struct Relation {
    subject: String,
    predicate: String,
    object: String,
}
#[derive(Default)]
struct Document {
    names: BTreeSet<String>,
    edges: Vec<Relation>,
}
fn valid(word: &str) -> bool {
    (2..=64).contains(&word.len())
        && !matches!(
            word,
            "the"
                | "this"
                | "that"
                | "use"
                | "uses"
                | "an"
                | "we"
                | "our"
                | "and"
                | "project"
                | "team"
                | "owner"
                | "项目"
                | "系统"
                | "使用"
                | "服务"
                | "负责"
                | "团队"
        )
}
impl Document {
    fn extract(fact: &str) -> Self {
        static RELATIONS: OnceLock<Option<Regex>> = OnceLock::new();
        let pattern = RELATIONS.get_or_init(|| {
            Regex::new(concat!(
            r"([㐀-鿿a-z0-9_.+-]{1,48}?)[ \t]*(",
            r"(?-u:\b(?:is maintained by|is owned by|depends on|reports to|belongs to|works at|",
            r"uses?|manages|owns|maintains|implements|alias of|aka)\b)",
            r"|依赖于|依赖|由|属于|使用|负责|维护|又名|简称|部署在|位于|采用|隶属|基于|->|→)",
            r"[ \t]*([㐀-鿿a-z0-9_.+-]{1,48})"
        )).ok()
        });
        let mut doc = Self::default();
        if let Some(re) = pattern {
            for m in re.captures_iter(&fact.to_lowercase()).take(12) {
                let subject = m[1].trim_matches('.').to_lowercase();
                let mut predicate = m[2].to_lowercase();
                let mut object = m[3].trim_matches('.').to_lowercase();
                if predicate == "由" {
                    for suffix in ["维护", "负责", "管理", "开发"] {
                        if let Some(name) = object.strip_suffix(suffix) {
                            object = name.to_owned();
                            predicate.push_str(suffix);
                            break;
                        }
                    }
                }
                if subject != object && valid(&subject) && valid(&object) {
                    doc.names.insert(subject.clone());
                    doc.names.insert(object.clone());
                    doc.edges.push(Relation {
                        subject,
                        predicate,
                        object,
                    });
                }
            }
        }
        // 还识别英文专名、标识符和带引号的中文实体。共现本身不构造方向性结论。
        for word in fact.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))) {
            if doc.names.len() >= 24 {
                break;
            }
            if word.starts_with(|c: char| c.is_ascii_uppercase()) || word.contains('_') {
                let name = word.to_ascii_lowercase();
                if valid(&name) {
                    doc.names.insert(name);
                }
            }
        }
        for (open, close) in [('「', '」'), ('《', '》'), ('“', '”'), ('\x60', '\x60')] {
            for name in fact
                .split(open)
                .skip(1)
                .filter_map(|s| s.split_once(close))
                .map(|(s, _)| s.trim().to_lowercase())
            {
                if doc.names.len() < 24 && valid(&name) {
                    doc.names.insert(name);
                }
            }
        }
        doc
    }
}
#[derive(Default)]
pub(super) struct Graph {
    docs: Vec<Document>,
    postings: BTreeMap<String, Vec<usize>>,
}
#[derive(Clone, Default)]
pub(super) struct Path {
    pub(super) via: Vec<String>,
    pub(super) sources: Vec<usize>,
}
impl Graph {
    pub(super) fn build(facts: &[String]) -> Self {
        let mut graph = Self::default();
        for (i, fact) in facts.iter().enumerate() {
            let doc = Document::extract(fact);
            for name in &doc.names {
                graph.postings.entry(name.clone()).or_default().push(i);
            }
            graph.docs.push(doc);
        }
        graph
    }
    pub(super) fn entities(&self, i: usize) -> &BTreeSet<String> {
        &self.docs[i].names
    }
    pub(super) fn relations(&self, i: usize) -> &[Relation] {
        &self.docs[i].edges
    }
    pub(super) fn traverse(
        &self,
        query: &str,
        eligible: &[bool],
        seeds: &[usize],
    ) -> BTreeMap<usize, Path> {
        let query = query.to_lowercase();
        let mut paths = BTreeMap::new();
        let mut queue = VecDeque::new();
        for (id, doc) in self.docs.iter().enumerate() {
            if eligible[id] && doc.names.iter().any(|name| contains_phrase(&query, name)) {
                paths.insert(id, Path::default());
                queue.push_back(id);
            }
        }
        for &id in seeds.iter().take(3) {
            if eligible[id] && !paths.contains_key(&id) && !self.docs[id].names.is_empty() {
                paths.insert(id, Path::default());
                queue.push_back(id);
            }
        }
        while let Some(id) = queue.pop_front() {
            let path = paths[&id].clone();
            if path.via.len() >= 2 {
                continue;
            }
            for name in &self.docs[id].names {
                let links = &self.postings[name];
                if links.len() > 8 {
                    continue;
                }
                for &next in links {
                    if !eligible[next] || paths.contains_key(&next) {
                        continue;
                    }
                    let mut child = path.clone();
                    child.via.push(name.clone());
                    child.sources.push(id);
                    paths.insert(next, child);
                    queue.push_back(next);
                }
            }
        }
        paths
    }
}

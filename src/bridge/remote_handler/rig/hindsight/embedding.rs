//! 静态多语言词向量。只在本机解码 Potion 子集，词表只读，工作区从已确认的事实重建向量。
use super::han;
use std::{collections::HashMap, sync::OnceLock};

const WEIGHTS: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/rig/potion.q4"));
type Vector = [f32; 256];
type Table = HashMap<&'static str, &'static [u8]>;

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut raw = WEIGHTS;
        let mut table = HashMap::with_capacity(42000);
        while let Some((&len, rest)) = raw.split_first() {
            let Some((token, rest)) = rest.split_at_checked(len as usize) else {
                break;
            };
            let Some((weights, rest)) = rest.split_at_checked(132) else {
                break;
            };
            if let Ok(word) = std::str::from_utf8(token) {
                table.insert(word, weights);
            }
            raw = rest;
        }
        table
    })
}
fn lookup(token: &str) -> Option<Vector> {
    let row = table().get(token)?;
    let scale = f32::from_le_bytes(row[..4].try_into().ok()?);
    let mut out = [0.; 256];
    for (p, &v) in out.as_chunks_mut::<2>().0.iter_mut().zip(&row[4..]) {
        p[0] = ((v & 15) as f32 - 7.) * scale;
        p[1] = ((v >> 4) as f32 - 7.) * scale;
    }
    Some(out)
}
fn dot(x: &Vector, y: &Vector) -> f32 {
    x.iter().zip(y).map(|(a, b)| a * b).sum()
}
fn normalized(mut vector: Vector) -> Option<Vector> {
    let norm = dot(&vector, &vector).sqrt();
    if norm < 1e-6 || !norm.is_finite() {
        return None;
    }
    vector.iter_mut().for_each(|v| *v /= norm);
    Some(vector)
}

#[derive(Default)]
pub(super) struct Embedding {
    pooled: Option<Vector>,
    anchors: Vec<Vector>,
}
impl Embedding {
    pub(super) fn encode(text: &str) -> Self {
        let lower = text.to_lowercase();
        let mut rest = lower.as_str();
        let mut pooled = [0.; 256];
        let mut anchors = Vec::new();
        while let Some(c) = rest.chars().next() {
            let token = if han(c) {
                let end = rest
                    .chars()
                    .take(8)
                    .take_while(|c| han(*c))
                    .map(char::len_utf8)
                    .sum();
                let mut word = &rest[..end];
                while word.len() > c.len_utf8() && !table().contains_key(word) {
                    word = &word[..word.floor_char_boundary(word.len() - 1)];
                }
                word
            } else if c.is_ascii_alphabetic() {
                let n = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
                &rest[..n]
            } else {
                rest = &rest[c.len_utf8()..];
                continue;
            };
            rest = &rest[token.len()..];
            if matches!(
                token,
                "the"
                    | "what"
                    | "how"
                    | "for"
                    | "from"
                    | "and"
                    | "of"
                    | "is"
                    | "to"
                    | "in"
                    | "on"
                    | "can"
                    | "are"
                    | "的"
                    | "和"
                    | "了"
                    | "是"
                    | "在"
                    | "吗"
                    | "怎么"
                    | "如何"
                    | "什么"
            ) {
                continue;
            }
            if let Some(v) = lookup(token) {
                for (sum, x) in pooled.iter_mut().zip(v) {
                    *sum += x;
                }
                if anchors.len() < 12
                    && token.chars().count() >= 2
                    && let Some(unit) = normalized(v)
                {
                    anchors.push(unit);
                }
            }
        }
        Self {
            pooled: normalized(pooled),
            anchors,
        }
    }

    // 短查询同时比较局部概念，避免整段技术说明稀释单个匹配词。
    pub(super) fn similarity(&self, query: &Self) -> f32 {
        let (Some(x), Some(y)) = (&self.pooled, &query.pooled) else {
            return 0.;
        };
        let cosine = dot(x, y);
        if query.anchors.is_empty() || query.anchors.len() > 3 {
            return cosine;
        }
        let local = query
            .anchors
            .iter()
            .map(|q| self.anchors.iter().map(|v| dot(q, v)).fold(0f32, f32::max))
            .sum::<f32>()
            / query.anchors.len() as f32;
        cosine.max(0.8 * local + 0.2 * cosine)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pretrained_vectors_match_distinct_spellings() {
        assert_eq!(table().len(), 41786);
        let auto = Embedding::encode("汽车");
        for alias in ["轿车", "车辆", "car"] {
            assert!(
                auto.similarity(&Embedding::encode(alias)) > 0.52,
                "{alias} should match"
            );
        }
        assert!(auto.similarity(&Embedding::encode("权限管理")) < 0.45);
        assert_eq!(Embedding::encode("😀").similarity(&auto), 0.0);
    }
}

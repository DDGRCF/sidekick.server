//! 只在测试构建中回放冻结的合成事实。目录容量以内走真实记忆文件，超限语料只测索引。
use super::*;
use crate::{MemoryBank, Recall};
use serde::Deserialize;
use std::{error::Error, fs, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct Case {
    id: String,
    category: String,
    query: String,
    query_timestamp: Option<String>,
    found: Option<String>,
    within: usize,
    ranked: Option<[String; 2]>,
    decoys: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    #[serde(alias = "content")]
    text: String,
    #[serde(alias = "at")]
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}
#[derive(Deserialize)]
struct Suite {
    cases: Vec<Case>,
    facts: BTreeMap<String, Vec<Item>>,
    pool: Vec<Item>,
}

fn materialize<'a>(items: impl Iterator<Item = &'a Item>) -> Result<(Vec<String>, Vec<Stamp>)> {
    let mut texts = Vec::new();
    let mut stamps = Vec::new();
    for item in items {
        texts.push(item.text.clone());
        let at = match &item.timestamp {
            // SciFact 有 4 条早于 Unix 纪元的记录，沿用旧记忆的未知时间约定。
            Some(s) if s.get(..4).is_some_and(|year| year < "1970") => 0,
            Some(s) => temporal::timestamp(s).ok_or("invalid fixture timestamp")?,
            None => 1_793_188_800,
        };
        stamps.push(Stamp {
            source_fact_ids: Vec::new(),
            at,
            experience: item.kind.as_deref() == Some("experience"),
        });
    }
    Ok((texts, stamps))
}

// 名次从 1 开始。0 表示未返回。一个结果同时包含新旧信息时按较优项计。
fn grade(case: &Case, texts: &[String]) -> Value {
    let names = |s: &str, w: &str| {
        w.split('|')
            .any(|alt| s.to_lowercase().contains(&alt.to_lowercase()))
    };
    let pos = |word: &str, except: Option<&str>| {
        texts
            .iter()
            .position(|s| names(s, word) && !except.is_some_and(|e| names(s, e)))
            .map_or(0, |i| i + 1)
    };
    let present = case.found.as_ref().map(|word| pos(word, None));
    let ranks = case
        .ranked
        .as_ref()
        .map(|[a, b]| [pos(a, None), pos(b, Some(a))]);
    let pass = present.is_none_or(|n| (1..=case.within).contains(&n))
        && ranks.is_none_or(|[a, b]| a > 0 && (b == 0 || a < b));
    json!({"pass":pass,"present":present,"ranks":ranks})
}

fn replay(
    s: &Suite,
    c: &Case,
    n: usize,
    dir: Option<&Path>,
    cache: &mut BTreeMap<String, embedding::Embedding>,
) -> Result<Value> {
    let (texts, stamps) = materialize(
        s.facts[&c.id]
            .iter()
            .chain(s.pool.iter().take(n))
            .chain(&c.decoys),
    )?;
    let request: Recall =
        serde_json::from_value(json!({"query":c.query,"query_timestamp":c.query_timestamp}))?;
    let opts = request.search().ok_or("invalid query")?;
    let rows = if let Some(root) = dir
        && texts.len() <= 64
    {
        let path = root.join("bank.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({"facts":texts,"stamps":stamps}))?,
        )?;
        let bank: MemoryBank = serde_json::from_slice(&fs::read(&path)?)?;
        bank.recall(&request)?
    } else {
        let index = Index::build(&texts);
        // 300 条压测背景在多道题中完全相同。仅在本次公开语料回放内复用向量，不复用排名。
        if n == 300 {
            for (slot, text) in index.vectors.iter().zip(&texts) {
                let vector = cache
                    .entry(text.clone())
                    .or_insert_with(|| embedding::Embedding::encode(text));
                let _ = slot.set(vector.clone());
            }
        }
        index.evidence(&texts, &stamps, &c.query, opts)
    };
    let mut found = Vec::new();
    for row in rows {
        let text = row["text"].as_str().ok_or("missing text")?;
        assert!(texts.iter().any(|s| s == text));
        found.push(text.to_owned());
    }
    Ok(grade(c, &found))
}

#[derive(Deserialize)]
struct Pool {
    id: String,
    query: String,
    texts: Vec<String>,
    groups: Vec<Vec<String>>,
}
fn pools(reference: Option<&Path>) -> Result<Value> {
    let mut results = json!({});
    let groups: Vec<Pool> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/pools.json"
    )))?;
    for p in groups {
        let mut bank = MemoryBank::default();
        for t in &p.texts {
            bank.remember(t, false)?;
        }
        let stored: Vec<String>;
        let returned: Vec<&str> = if let Some(root) = reference {
            stored = serde_json::from_slice(&fs::read(root.join(format!("{}.results", p.id)))?)?;
            stored.iter().map(String::as_str).collect()
        } else {
            stored = bank
                .recall(&Recall::new(&p.query))?
                .into_iter()
                .map(|row| {
                    row["text"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or("missing evidence")
                })
                .collect::<std::result::Result<_, _>>()?;
            stored.iter().map(String::as_str).collect()
        };
        let covered = p
            .groups
            .iter()
            .all(|group| group.iter().any(|s| returned.contains(&s.as_str())));
        results[p.id] = json!({"returned":returned.len(),"covered":covered});
    }
    Ok(results)
}

#[derive(Deserialize)]
struct Question {
    text: String,
    relevant: BTreeMap<String, u32>,
}

fn scifact(dir: &Path, reference: Option<&Path>) -> Result<Value> {
    let corpus: Vec<Value> = serde_json::from_slice(&fs::read(dir.join("papers.json"))?)?;
    let items: Vec<Item> = serde_json::from_value(Value::Array(corpus.clone()))?;
    let queries: Vec<Question> = serde_json::from_slice(&fs::read(dir.join("queries.json"))?)?;
    let (texts, stamps) = materialize(items.iter())?;
    let ids: Vec<&str> = corpus
        .iter()
        .map(|f| f["doc"].as_str().ok_or("missing doc"))
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(ids.len(), 1812);
    assert_eq!(
        ids.iter().collect::<std::collections::BTreeSet<_>>().len(),
        500
    );
    assert_eq!(queries.len(), 50);
    let index = Index::build(&texts);
    let mut scores = [0.0; 6];
    for (i, q) in queries.iter().enumerate() {
        let stored: Vec<String>;
        let ranked: Vec<&str> = if let Some(root) = reference {
            stored = serde_json::from_slice(&fs::read(root.join(format!("resp{i}.json")))?)?;
            stored.iter().map(String::as_str).collect()
        } else {
            let hits = index.search(
                &texts,
                &stamps,
                &q.text,
                Search {
                    tokens: Some(131072),
                    ..Default::default()
                },
            );
            hits.iter().map(|m| ids[m.id]).collect()
        };
        let mut docs = Vec::new();
        for id in ranked {
            if !docs.contains(&id) {
                docs.push(id);
            }
        }
        let mut ideal: Vec<_> = q.relevant.values().copied().collect();
        ideal.sort_unstable_by(|a, b| b.cmp(a));
        let grades: Vec<_> = docs
            .iter()
            .map(|id| q.relevant.get(*id).copied().unwrap_or_default())
            .collect();
        assert!(ideal.first().is_some_and(|&n| n > 0));
        for (i, k) in [1, 5, 10].into_iter().enumerate() {
            let dcg = |a: &[u32]| {
                a.iter()
                    .take(k)
                    .enumerate()
                    .map(|(i, &v)| v as f64 / (i as f64 + 2.).log2())
                    .sum::<f64>()
            };
            scores[i] += dcg(&grades) / dcg(&ideal);
            scores[i + 3] +=
                grades.iter().take(k).filter(|&&v| v > 0).count() as f64 / ideal.len() as f64;
        }
    }
    let [n1, n5, n10, r1, r5, r10] = scores.map(|v| v / queries.len() as f64);
    Ok(json!({"n1":n1,"n5":n5,"n10":n10,"r1":r1,"r5":r5,"r10":r10}))
}

#[test]
fn recall_benchmark() -> Result<()> {
    let suite: Suite = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/suite.json"
    )))?;
    let mut results = json!({"pools":pools(None)?,"recall":{}});
    assert_eq!(suite.cases.len(), 19);
    assert_eq!(suite.pool.len(), 300);
    let dir = std::env::var_os("DOCKLET_RIG_EVAL_DIR").map(std::path::PathBuf::from);
    let mut cache = BTreeMap::new();
    for n in [0, 50, 300] {
        if dir.is_none() && n != 0 {
            continue;
        }
        let mut passed = 0;
        for c in &suite.cases {
            assert!(c.found.is_some() || c.ranked.is_some());
            let row = replay(&suite, c, n, dir.as_deref(), &mut cache)?;
            passed += usize::from(row["pass"] == true);
            if dir.is_none() && c.category == "keyword" {
                assert_eq!(row["pass"], true, "{}", c.id);
            }
            results["recall"][n.to_string()][&c.id] = row;
        }
        if dir.is_some() {
            println!("干扰记忆 {n} 条，Rig 通过 {passed}/19");
        }
    }
    if let Some(root) = dir {
        if root.join("queries.json").exists() {
            results["scifact"] = scifact(&root, None)?;
        }
        let live = root.join("live");
        if live.is_dir() {
            let mut reference = json!({"pools":pools(Some(&live))?,"recall":{},"scifact":scifact(&root,Some(&live))?});
            for n in [0, 50, 300] {
                for c in &suite.cases {
                    let texts: Vec<String> = serde_json::from_slice(&fs::read(
                        live.join(format!("{}-{n}.json", c.id)),
                    )?)?;
                    reference["recall"][n.to_string()][&c.id] = grade(c, &texts);
                }
            }
            fs::write(
                root.join("reference.json"),
                serde_json::to_vec_pretty(&reference)?,
            )?;
        }
        fs::write(
            root.join("measured.json"),
            serde_json::to_vec_pretty(&results)?,
        )?;
    }
    Ok(())
}

// Hindsight 1.4.1 engine/fact_budget.py，给两端相同的候选次序和成本。
#[test]
fn recall_benchmark_fact_budget() -> Result<()> {
    let facts = vec!["a".repeat(30), "b".repeat(6), "c".repeat(9)];
    let stamps: Vec<_> = [30, 20, 10]
        .into_iter()
        .map(|at| Stamp {
            source_fact_ids: Vec::new(),
            at,
            experience: false,
        })
        .collect();
    let index = Index::build(&facts);
    for (tokens, expected) in [(0, vec![]), (1, vec![0]), (5, vec![1, 2]), (10, vec![0])] {
        let search = Search {
            bounds: Window {
                since: Some(1),
                until: None,
            },
            anchor: Some(40),
            tokens: Some(tokens),
            ..Search::default()
        };
        let ids: Vec<_> = index
            .search(&facts, &stamps, "", search)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, expected, "max_tokens={tokens}");
    }
    Ok(())
}

#[test]
fn recall_benchmark_temporal_window() -> Result<()> {
    let facts = vec![
        "2025-03-10 Project uses Atlas".into(),
        "2025-03-11 Project tested Cedar".into(),
        "2025-03-12 Project uses Cygnus".into(),
    ];
    let index = Index::build(&facts);
    let request: Recall = serde_json::from_value(
        json!({"query":"Project","temporal_window":{"start":"2025-03-10T00:00:00Z","end":"2025-03-10T00:00:00Z"}}),
    )?;
    let opts = request.search().ok_or("invalid window")?;
    let plain = index.evidence(&facts, &[], &request.query, Search::default());
    let shifted = index.evidence(&facts, &[], &request.query, opts);
    assert_eq!(plain[0]["text"], facts[2]);
    assert_eq!(shifted.len(), 3);
    assert_eq!(shifted[0]["text"], facts[0]);
    Ok(())
}

#[test]
fn recall_benchmark_bge_query() -> Result<()> {
    let query = embedding::Embedding::encode("Orion");
    assert!(
        (query.similarity(&query) - 1.0).abs() < 1e-5,
        "BGE 对专名应生成单位向量"
    );
    Ok(())
}

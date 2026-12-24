//! Hindsight 默认本地编码器。固定权重，每进程首次非空检索时在 CPU 上初始化一次。
mod bert;
use bert::Bert;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
};

const DIR: &str = "bge-small-en-v1.5-5c38ec7c";
const DIGESTS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/bge.sha256"));

fn directory() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DOCKLET_RIG_BGE_DIR") {
        return Some(path.into());
    }
    let exe = std::env::current_exe().ok()?;
    let parent = exe.parent()?;
    let local = parent.join(DIR);
    if local.exists() {
        return Some(local);
    }
    if parent.ends_with("MacOS") {
        return Some(parent.parent()?.join("Resources").join(DIR));
    }
    // 在源码树内使用 make 构建的二进制与隔离测试都从同一份已验证的资源读取。
    if let Some(target) = parent.ancestors().find(|p| p.ends_with("target")) {
        return Some(target.parent()?.join("crates/hindsight/assets").join(DIR));
    }
    None
}

fn verified(dir: &Path, name: &str, length: usize) -> Option<Vec<u8>> {
    let file = std::fs::File::open(dir.join(name)).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() != length as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(length);
    file.take(length as u64).read_to_end(&mut bytes).ok()?;
    use std::fmt::Write;
    let mut hash = String::new();
    for b in Sha256::digest(&bytes) {
        write!(&mut hash, "{b:02x}").ok()?;
    }
    write!(&mut hash, "  {name}").ok()?;
    DIGESTS.lines().any(|s| s == hash).then_some(bytes)
}

fn load() -> Option<Bert> {
    let dir = directory()?;
    let tokenizer = verified(&dir, "tokenizer.json", 711396)?;
    let model = verified(&dir, "model.safetensors", 133466304)?;
    Bert::load(&model, &tokenizer)
}

fn model() -> Option<&'static Bert> {
    static MODEL: OnceLock<Option<Bert>> = OnceLock::new();
    MODEL
        .get_or_init(|| {
            let result = load();
            if result.is_none() {
                eprintln!("docklet-hindsight: BGE assets missing or invalid, semantic retrieval unavailable");
            }
            result
        })
        .as_ref()
}

#[derive(Clone)]
pub(super) struct Embedding(Option<Vec<f32>>);
impl Embedding {
    pub(super) fn encode(text: &str) -> Self {
        Self(model().and_then(|m| m.encode(text)))
    }
    pub(super) fn similarity(&self, query: &Self) -> f32 {
        match (&self.0, &query.0) {
            (Some(a), Some(b)) => a.iter().zip(b).map(|(x, y)| x * y).sum(),
            _ => 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(serde::Deserialize)]
    struct Example {
        text: String,
        vector: Vec<f32>,
    }

    #[test]
    fn sentence_transformer_reference() -> Result<(), Box<dyn std::error::Error>> {
        let cases: Vec<Example> = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixtures/bge.json"
        )))?;
        let mut actual = Vec::new();
        let mut max_error = 0.0f32;
        for row in &cases {
            let embedding = Embedding::encode(&row.text);
            let vector = embedding
                .0
                .as_ref()
                .ok_or("BGE unavailable, run ./scripts/rig-model from Docklet root")?;
            assert_eq!(vector.len(), 384);
            assert_eq!(row.vector.len(), 384);
            max_error = vector
                .iter()
                .zip(&row.vector)
                .map(|(x, y)| (x - y).abs())
                .fold(max_error, f32::max);
            actual.push(embedding);
        }
        let mut cos_error = 0.0f32;
        for (a, x) in cases.iter().zip(&actual) {
            for (b, y) in cases.iter().zip(&actual) {
                let expected: f32 = a.vector.iter().zip(&b.vector).map(|(l, r)| l * r).sum();
                cos_error = cos_error.max((x.similarity(y) - expected).abs());
            }
        }
        println!(
            "BGE 参考向量 {} 组，最大分量误差 {max_error}，最大相似度误差 {cos_error}",
            cases.len()
        );
        assert_eq!(cases.len(), 10);
        assert!(max_error < 1e-5 && cos_error < 1e-5);
        Ok(())
    }
}

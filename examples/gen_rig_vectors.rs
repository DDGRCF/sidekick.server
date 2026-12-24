//! 从固定版本 Potion 静态词向量生成 Bridge 离线使用的中英文子集。详见 assets/rig/README.md。
#![forbid(unsafe_code)]
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    error::Error,
    fs::{self, File},
    io::{BufReader, Read, Write},
    path::PathBuf,
};

const EXTRA: &str = "abbreviation accessibility account administrator android api application approval archive artifact assistant authentication authorization automatic automation backend backup binary branch bridge browser build cache cancel certificate change chat check cli client cloud command commit compile compiler compression configuration connection context conversation crash database debug delegate delegation deploy deployment developer device directory disable document documentation download edit editor embedding enable endpoint environment error execute execution experience export failure feature file fix folder frontend function gateway git graph history import index install instruction integration interface ios issue job key language library local log login machine maintenance management markdown memory merge message mobile model module network notification offline online operation output package patch permission platform policy preference preview privacy production project prompt protocol provider publish query queue recall reflect release remote repository request response restart result retrieve retrieval review rollback runtime rust sandbox screen search security server service session shell skill source storage summary sync synchronization task terminal test testing thread timeout token tool transfer update upload user validation vector version web workflow workspace write";
const ROWS: usize = 500353;
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|b| {
            [
                DIGITS[(b >> 4) as usize] as char,
                DIGITS[(b & 15) as usize] as char,
            ]
        })
        .collect()
}
fn main() -> Result<(), Box<dyn Error>> {
    let dir = PathBuf::from(std::env::var_os("POTION_DIR").ok_or("set POTION_DIR")?);
    let vocab = fs::read(dir.join("vocab.txt"))?;
    let hash = Sha256::digest(&vocab);
    if hex(&hash) != "090a91cb4ec3969e9dd3bf9f0fb4bd88006a857737f4144c64acc03ed13db53b" {
        return Err("unexpected vocabulary".into());
    }
    let mut file = BufReader::new(File::open(dir.join("model.safetensors"))?);
    let mut hasher = Sha256::new();
    let mut header = [0; 88];
    file.read_exact(&mut header)?;
    hasher.update(header);
    let mut output = Vec::new();
    let mut words = BTreeSet::new();
    let extra: BTreeSet<_> = EXTRA.split_whitespace().collect();
    for (id, token) in std::str::from_utf8(&vocab)?
        .split_terminator('\n')
        .enumerate()
    {
        let mut bytes = [0; 1024];
        file.read_exact(&mut bytes)?;
        hasher.update(bytes);
        let key = token.strip_prefix('▁').unwrap_or(token);
        let cjk = key.chars().all(|c| ('\u{3400}'..='\u{9fff}').contains(&c));
        let latin = token.starts_with('▁')
            && (id < 120_000 || extra.contains(key))
            && key.bytes().all(|b| b.is_ascii_lowercase());
        if key.len() < 2 || key.len() > 24 || !(latin || cjk) || !words.insert(key) {
            continue;
        }
        let mut values = [0f32; 256];
        for (x, b) in values.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *x = f32::from_le_bytes(*b);
        }
        let scale = values.iter().map(|v| v.abs()).fold(0.0f32, f32::max) / 7.0;
        if !scale.is_finite() || scale <= 0.0 {
            continue;
        }
        output.push(key.len().try_into()?);
        output.extend(key.as_bytes());
        output.extend(scale.to_le_bytes());
        let q = |x: f32| ((x / scale).round() as i8 + 7) as u8;
        for pair in values.as_chunks::<2>().0 {
            output.push(q(pair[0]) | (q(pair[1]) << 4));
        }
    }
    if file.get_ref().metadata()?.len() != (88 + ROWS * 1024) as u64
        || hex(&hasher.finalize())
            != "14b5eb39cb4ce5666da8ad1f3dc6be4346e9b2d601c073302fa0a31bf7943397"
    {
        return Err("unexpected weights".into());
    }
    let mut out = File::create("assets/rig/potion.q4")?;
    out.write_all(&output)?;
    println!("{} tokens, {} bytes", words.len(), output.len());
    Ok(())
}

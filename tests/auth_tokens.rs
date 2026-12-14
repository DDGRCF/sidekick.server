//! 认证原语：Ed25519 JWT、PEM 密钥、不透明令牌与限流。
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64URL};
use sidekick_core::auth::ratelimit::{
    BUCKET_IDLE_TTL_MS, MAX_RATE_LIMIT_KEYS, RateLimiter, SWEEP_INTERVAL_MASK,
};
use sidekick_core::auth::tokens::{
    generate_opaque_token, hash_token, issue_access_token, load_or_create_ed25519_key, random_code,
    verify_access_token,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_path(tag: &str) -> PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-auth-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("jwt.pem")
}

#[test]
fn signs_and_verifies_access_tokens() -> TResult {
    let signing = load_or_create_ed25519_key(&temp_path("jwt"))?;
    let verifying = signing.verifying_key();
    let (token, expires_at_ms) = issue_access_token(&signing, "user-1", "dev-9", 600, 1_000)?;
    assert_eq!(expires_at_ms, 600 * 1000 + 1_000 * 1000);
    let segments: Vec<&str> = token.split('.').collect();
    assert_eq!(segments.len(), 3);
    // 头部固定 alg/typ。
    let header = B64URL.decode(segments[0])?;
    let header: serde_json::Value = serde_json::from_slice(&header)?;
    assert_eq!(header["alg"], "EdDSA");
    assert_eq!(header["typ"], "JWT");

    let claims = verify_access_token(&verifying, &token, 1_500)?;
    assert_eq!(claims.subject, "user-1");
    assert_eq!(claims.device_id, "dev-9");
    assert_eq!(claims.issued_at, 1_000);
    assert_eq!(claims.expires_at, 1_600);
    assert_eq!(claims.token_id.len(), 36, "应是 UUID 形状");

    // 过期。
    let error = verify_access_token(&verifying, &token, 2_000)
        .err()
        .ok_or("应拒绝")?;
    assert!(error.to_string().contains("expired"));
    // 篡改 payload。
    let tampered = format!("{}.{}.{}", segments[0], segments[1], segments[2]);
    assert!(verify_access_token(&verifying, &tampered, 1_500).is_ok());
    let bad_payload = format!(
        "{}.{}.{}",
        segments[0],
        B64URL.encode(br#"{"sub":"evil","exp":9999}"#),
        segments[2]
    );
    assert!(verify_access_token(&verifying, &bad_payload, 1_500).is_err());
    // 其它密钥验证失败。
    let other = load_or_create_ed25519_key(&temp_path("other"))?;
    assert!(verify_access_token(&other.verifying_key(), &token, 1_000).is_err());
    // 结构错误。
    assert!(verify_access_token(&verifying, "a.b", 0).is_err());
    assert!(verify_access_token(&verifying, "!!!.???.$$$", 0).is_err());
    Ok(())
}

#[test]
fn keypair_persists_as_private_pem() -> TResult {
    let path = temp_path("persist");
    let first = load_or_create_ed25519_key(&path)?;
    let pem = std::fs::read_to_string(&path)?;
    assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----\n"));
    assert!(pem.trim_end().ends_with("-----END PRIVATE KEY-----"));
    // 每行不超过 64 字符（除首尾标记）。
    for line in pem.lines() {
        assert!(line.len() <= 64, "行长 {}：{line}", line.len());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // 再次读取得到同一密钥。
    let second = load_or_create_ed25519_key(&path)?;
    assert_eq!(first.to_bytes(), second.to_bytes());
    assert_eq!(
        first.verifying_key().to_bytes(),
        second.verifying_key().to_bytes()
    );

    // 坏 PEM 报错。
    std::fs::write(&path, "not a pem")?;
    assert!(load_or_create_ed25519_key(&path).is_err());
    Ok(())
}

#[test]
fn opaque_tokens_and_random_codes() -> TResult {
    let (raw, hash) = generate_opaque_token()?;
    assert_eq!(raw.len(), 43, "32 字节 base64url 无填充");
    assert!(!raw.contains('='));
    assert_eq!(hash.len(), 64);
    assert_eq!(hash, hash_token(&raw));
    assert!(
        hash.chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    );
    let (other_raw, other_hash) = generate_opaque_token()?;
    assert_ne!(raw, other_raw);
    assert_ne!(hash, other_hash);

    let code = random_code(8, "ABCDEFGHJKLMNPQRSTUVWXYZ23456789")?;
    assert_eq!(code.chars().count(), 8);
    assert!(
        code.chars()
            .all(|ch| "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(ch))
    );
    assert!(random_code(4, "").is_err());
    Ok(())
}

#[test]
fn rate_limiter_bucket_semantics() {
    let mut limiter = RateLimiter::new(60, 2); // 每秒 1 个，突发 2
    // 空键始终放行。
    assert!(limiter.allow("", 0));
    // 前两个立即放行，第三个被拒。
    assert!(limiter.allow("k", 0));
    assert!(limiter.allow("k", 0));
    assert!(!limiter.allow("k", 0));
    // 500ms 回 0.5 个 token：仍不足。
    assert!(!limiter.allow("k", 500));
    // 再 500ms 累计 1 个：放行。
    assert!(limiter.allow("k", 1_000));
    assert!(!limiter.allow("k", 1_000));
    assert_eq!(limiter.tracked(), 1);
}

#[test]
fn rate_limiter_prunes_and_bounds_memory() {
    let mut limiter = RateLimiter::new(60, 5);
    assert!(limiter.allow("old", 1_000));
    // 掩码命中时触发扫描：老桶过期后被清理。
    let mut now = BUCKET_IDLE_TTL_MS + 2_000;
    let mut allowed = 0;
    // 推进 operations 到掩码边界以触发一次扫描。
    for _ in 0..=SWEEP_INTERVAL_MASK {
        if limiter.allow("warm", now) {
            allowed += 1;
        }
        now += 10;
    }
    assert!(allowed > 0);
    assert_eq!(limiter.tracked(), 1, "过期桶应在扫描中清理");

    // 超过上限时淘汰最旧桶。
    let mut limiter = RateLimiter::new(60, 5);
    for index in 0..MAX_RATE_LIMIT_KEYS + 8 {
        let _ = limiter.allow(&format!("k{index}"), 5_000);
    }
    assert!(
        limiter.tracked() <= MAX_RATE_LIMIT_KEYS,
        "桶数不应超过上限：{}",
        limiter.tracked()
    );
}

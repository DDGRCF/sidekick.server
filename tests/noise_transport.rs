//! Noise 传输：分块/重组、对端固定、XXpsk3 与 KK 握手互通。
#![forbid(unsafe_code)]

use std::path::PathBuf;

use std::sync::atomic::{AtomicU32, Ordering};
use x25519_dalek::{PublicKey, StaticSecret};

use sidekick_core::noise::chunk::{
    CHUNK_HEADER_LEN, ChunkError, MAX_CHUNK_PAYLOAD, MAX_FRAME_SIZE, Reassembler, chunk,
    decode_header,
};
use sidekick_core::noise::peers::{ERR_NOT_PINNED, ERR_PIN_MISMATCH, PeerStore};
use sidekick_core::noise::session::{
    PACKET_KK, PACKET_TRANSPORT, PACKET_XXPSK3, Session, generate_psk,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_path(tag: &str) -> PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-noise-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("peers.json")
}

/// 由 seed 生成 X25519 私钥。
fn private_key(seed: u8) -> [u8; 32] {
    let mut key = [seed; 32];
    key[0] &= 248;
    key[31] &= 127;
    key[31] |= 64;
    key
}

fn public_key(private: &[u8; 32]) -> [u8; 32] {
    let secret = StaticSecret::from(*private);
    *PublicKey::from(&secret).as_bytes()
}

#[test]
fn chunk_roundtrip_and_limits() -> TResult {
    // 空帧：单块 + LAST。
    let packets = chunk(7, b"")?;
    assert_eq!(packets.len(), 1);
    let (msg_id, flags, len) = decode_header(&packets[0])?;
    assert_eq!((msg_id, flags, len), (7, 1, 0));

    // 跨越两块边界。
    let payload: Vec<u8> = (0..MAX_CHUNK_PAYLOAD + 10)
        .map(|index| index as u8)
        .collect();
    let packets = chunk(9, &payload)?;
    assert_eq!(packets.len(), 2);
    assert_eq!(decode_header(&packets[0])?.1, 0);
    assert_eq!(decode_header(&packets[1])?.1, 1);
    assert_eq!(decode_header(&packets[1])?.2, 10);
    // msg_id 编解码对称。
    assert_eq!(decode_header(&packets[0])?.0, 9);

    let reasm = Reassembler::new();
    assert!(reasm.feed(&packets[0])?.is_none());
    let full = reasm.feed(&packets[1])?.ok_or("最后一块应拼出整帧")?;
    assert_eq!(full, payload);

    // 超限帧与其他错误。
    let too_large = vec![0u8; MAX_FRAME_SIZE + 1];
    assert_eq!(chunk(1, &too_large).err(), Some(ChunkError::FrameTooLarge));
    assert_eq!(decode_header(b"short").err(), Some(ChunkError::Malformed));
    let mut bad = packets[0].clone();
    bad[7] = 0xff;
    bad[8] = 0xff;
    assert_eq!(decode_header(&bad).err(), Some(ChunkError::Malformed));
    Ok(())
}

#[test]
fn peers_pin_verify_and_persist() -> TResult {
    let path = temp_path("peers");
    let store = PeerStore::load(Some(&path))?;
    assert!(store.list().is_empty());
    assert!(store.get("dev-1").is_none());

    let pubkey = [9u8; 32];
    store.pin("dev-1", &pubkey)?;
    assert_eq!(store.get("dev-1"), Some(pubkey.to_vec()));
    assert!(store.verify("dev-1", &pubkey).is_ok());
    let mismatch = store.verify("dev-1", &[1u8; 32]).err().ok_or("应不匹配")?;
    assert_eq!(mismatch, ERR_PIN_MISMATCH);
    let unknown = store.verify("dev-2", &pubkey).err().ok_or("应未固定")?;
    assert_eq!(unknown, ERR_NOT_PINNED);
    assert!(store.pin("dev-1", &[0u8; 31]).is_err());

    // 重新加载后仍在，且权限 0600。
    let reloaded = PeerStore::load(Some(&path))?;
    assert_eq!(reloaded.get("dev-1"), Some(pubkey.to_vec()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // 坏 JSON 报错。
    std::fs::write(&path, "not json")?;
    assert!(PeerStore::load(Some(&path)).is_err());
    // 无路径：拒绝固定（配对必须持久化，不能只写内存）。
    let memory = PeerStore::load(None)?;
    assert!(memory.pin("dev-3", &[3u8; 32]).is_err());
    assert!(memory.get("dev-3").is_none());
    Ok(())
}

fn handshake_pair(session_a: &Session, session_b: &Session) -> TResult {
    // XXpsk3 是 3 条消息、KK 是 2 条：一直来回直到双方就绪。
    for _ in 0..4 {
        if session_a.is_ready() && session_b.is_ready() {
            assert!(session_a.is_ready() && session_b.is_ready());
            return Ok(());
        }
        if !session_a.is_ready() {
            let (message, _) = session_a.write_handshake(b"")?;
            session_b.read_handshake(&message)?;
        }
        if !session_b.is_ready() {
            let (message, _) = session_b.write_handshake(b"")?;
            session_a.read_handshake(&message)?;
        }
    }
    Err("握手未在预期步数内完成".into())
}

#[test]
fn xxpsk3_handshake_and_transport() -> TResult {
    let psk = generate_psk()?;
    let private_a = private_key(1);
    let private_b = private_key(2);
    let a = Session::new_xxpsk3(true, &private_a, &psk)?;
    let b = Session::new_xxpsk3(false, &private_b, &psk)?;
    assert_eq!(a.packet_type(), PACKET_XXPSK3);
    handshake_pair(&a, &b)?;

    // 双方互相看到对端静态公钥。
    assert_eq!(a.remote_static(), public_key(&private_b).to_vec());
    assert_eq!(b.remote_static(), public_key(&private_a).to_vec());
    assert!(!a.remote_static_base64().is_empty());

    // 小帧：单包往返。
    let packets = a.encrypt_frame(b"hello noise")?;
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0][0], PACKET_TRANSPORT);
    let frame = b.decrypt_chunk(&packets[0])?.ok_or("应还原整帧")?;
    assert_eq!(frame, b"hello noise".to_vec());

    // 大帧：多包，乱序前必须先到齐。
    let payload: Vec<u8> = (0..MAX_CHUNK_PAYLOAD + 5)
        .map(|index| index as u8)
        .collect();
    let mut packets = a.encrypt_frame(&payload)?;
    assert_eq!(packets.len(), 2);
    assert!(b.decrypt_chunk(&packets[0])?.is_none());
    let frame = b.decrypt_chunk(&packets.remove(1))?.ok_or("应还原大帧")?;
    assert_eq!(frame, payload);

    // 双向：B → A。
    let packets = b.encrypt_frame(b"reverse")?;
    assert_eq!(
        a.decrypt_chunk(&packets[0])?.ok_or("应还原")?,
        b"reverse".to_vec()
    );
    Ok(())
}

#[test]
fn kk_handshake_requires_pinned_peer() -> TResult {
    let private_a = private_key(3);
    let private_b = private_key(4);
    let public_b = public_key(&private_b);
    let public_a = public_key(&private_a);
    let a = Session::new_kk(true, &private_a, &public_b)?;
    let b = Session::new_kk(false, &private_b, &public_a)?;
    assert_eq!(a.packet_type(), PACKET_KK);
    handshake_pair(&a, &b)?;

    let packets = a.encrypt_frame(b"kk frame")?;
    assert_eq!(
        b.decrypt_chunk(&packets[0])?.ok_or("应还原")?,
        b"kk frame".to_vec()
    );
    // 对端公钥只允许 32 字节。
    assert!(Session::new_kk(true, &private_a, &public_a[..31]).is_err());
    // PSK 只允许 32 字节。
    assert!(Session::new_xxpsk3(true, &private_a, &[0u8; 31]).is_err());
    Ok(())
}

#[test]
fn transport_and_handshake_guards() -> TResult {
    // 未完成握手就加密。
    let private = private_key(5);
    let peer = public_key(&private_key(6));
    let session = Session::new_kk(true, &private, &peer)?;
    assert!(!session.is_ready());
    assert!(session.encrypt_frame(b"x").is_err());
    assert!(session.chunk_frame(b"x").is_err());
    assert!(session.decrypt_chunk(&[PACKET_TRANSPORT, 1, 2]).is_err());

    // 包类型不符。
    let error = session
        .read_handshake(&[PACKET_TRANSPORT])
        .err()
        .ok_or("应拒绝")?;
    assert!(error.to_string().contains("unexpected noise packet type"));
    let error = session.read_handshake(&[]).err().ok_or("应拒绝")?;
    assert!(error.to_string().contains("unexpected noise packet type"));

    // 握手完成后不再接受握手消息。
    let psk = generate_psk()?;
    let a = Session::new_xxpsk3(true, &private_key(7), &psk)?;
    let b = Session::new_xxpsk3(false, &private_key(8), &psk)?;
    handshake_pair(&a, &b)?;
    assert!(a.write_handshake(b"").is_err());
    assert!(a.read_handshake(&[PACKET_XXPSK3]).is_err());
    // 传输包类型校验。
    assert!(a.decrypt_chunk(&[PACKET_XXPSK3]).is_err());
    // 头长常量与基线一致（9 字节）。
    assert_eq!(CHUNK_HEADER_LEN, 9);
    Ok(())
}

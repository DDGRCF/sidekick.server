//! 配对公钥持久化：缺少存储、写盘失败、长度错误、重启与一次性凭据。
#![forbid(unsafe_code)]

use std::time::Duration;

use sidekick_core::noise::peers::PeerStore;
use sidekick_core::noise::session::{Session, generate_psk};
use sidekick_core::relayclient::client::{SessionEvent, SessionManager};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn keypair(seed: u8) -> ([u8; 32], [u8; 32]) {
    use x25519_dalek::{PublicKey, StaticSecret};
    let secret = StaticSecret::from([seed; 32]);
    let public = PublicKey::from(&secret);
    (secret.to_bytes(), public.to_bytes())
}

fn temp_path(tag: &str) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("sk-pin-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("peers.json"))
}

struct Pairing {
    manager: SessionManager,
    initiator: Session,
}

fn start_pairing(seed: u8, psk: &[u8]) -> Result<Pairing, Box<dyn std::error::Error>> {
    let (phone_priv, _) = keypair(seed);
    let (bridge_priv, _) = keypair(seed.wrapping_add(1));
    let mut manager = SessionManager::new(bridge_priv);
    manager.set_enroll_psk(psk, Duration::from_secs(60));
    let initiator = Session::new_xxpsk3(true, &phone_priv, psk).map_err(|e| e.to_string())?;
    Ok(Pairing { manager, initiator })
}

/// 跑到第三条消息（配对完成）。
fn finish_pairing(
    pairing: &mut Pairing,
    peers: Option<&PeerStore>,
) -> Result<SessionEvent, Box<dyn std::error::Error>> {
    let (msg1, _) = pairing
        .initiator
        .write_handshake(&[])
        .map_err(|e| e.to_string())?;
    let first = pairing.manager.handle_xxpsk3("phone-1", &msg1, peers);
    assert_eq!(first.event, SessionEvent::None);
    let reply = first.reply.ok_or("缺少握手回包")?;
    let _ = pairing
        .initiator
        .read_handshake(&reply)
        .map_err(|e| e.to_string())?;
    let (msg3, _) = pairing
        .initiator
        .write_handshake(&[])
        .map_err(|e| e.to_string())?;
    Ok(pairing.manager.handle_xxpsk3("phone-1", &msg3, peers).event)
}

#[test]
fn missing_store_rejects_pairing_and_clears_psk() -> TResult {
    let psk = generate_psk().map_err(|e| e.to_string())?;
    let mut pairing = start_pairing(71, &psk)?;
    let event = finish_pairing(&mut pairing, None)?;
    match event {
        SessionEvent::Rejected(message) => {
            assert!(message.contains("peer store"), "{message}");
        }
        other => return Err(format!("期望 Rejected(peer store)，得到 {other:?}").into()),
    }
    assert_eq!(pairing.manager.session_count(), 0, "半建立会话必须清理");
    assert!(
        !pairing.manager.has_active_psk(),
        "失败也必须消费一次性凭据"
    );
    Ok(())
}

#[test]
fn persist_failure_rejects_and_discards_session() -> TResult {
    let psk = generate_psk().map_err(|e| e.to_string())?;
    let mut pairing = start_pairing(72, &psk)?;
    // 不可写路径：create_dir_all 必然失败。
    let store = PeerStore::load(Some(std::path::Path::new(
        "/proc/sidekick-pin-test/peers.json",
    )))?;
    let event = finish_pairing(&mut pairing, Some(&store))?;
    match event {
        SessionEvent::Rejected(message) => {
            assert!(message.contains("could not persist peer pin"), "{message}");
        }
        other => return Err(format!("期望 Rejected(persist)，得到 {other:?}").into()),
    }
    assert_eq!(pairing.manager.session_count(), 0);
    assert!(!pairing.manager.has_active_psk());
    assert!(store.list().is_empty(), "写盘失败不得留下内存固定");
    Ok(())
}

#[test]
fn pin_rejects_wrong_length() -> TResult {
    let path = temp_path("length")?;
    let store = PeerStore::load(Some(&path))?;
    assert!(store.pin("phone-1", &[0u8; 31]).is_err());
    assert!(store.pin("phone-1", &[0u8; 33]).is_err());
    assert!(store.get("phone-1").is_none());
    assert!(store.pin("phone-1", &[7u8; 32]).is_ok());
    Ok(())
}

#[test]
fn pairing_persists_and_survives_restart() -> TResult {
    let psk = generate_psk().map_err(|e| e.to_string())?;
    let path = temp_path("restart")?;
    let store = PeerStore::load(Some(&path))?;
    let (phone_priv, phone_pub) = keypair(73);
    let mut pairing = start_pairing(73, &psk)?;
    let event = finish_pairing(&mut pairing, Some(&store))?;
    let SessionEvent::Paired(remote) = event else {
        return Err(format!("期望 Paired，得到 {event:?}").into());
    };
    assert!(!remote.is_empty());
    assert_eq!(store.get("phone-1"), Some(phone_pub.to_vec()));
    assert_eq!(pairing.manager.session_count(), 1);

    // 重启：新加载的存储仍固定了该公钥。
    let reloaded = PeerStore::load(Some(&path))?;
    assert_eq!(reloaded.get("phone-1"), Some(phone_pub.to_vec()));
    assert!(reloaded.verify("phone-1", &phone_pub).is_ok());
    // 重启后 KK 重连成功，错误身份被拒。
    let (_, bridge_pub) = {
        let (_, public) = keypair(74);
        ([0u8; 32], public)
    };
    let mut manager = SessionManager::new([74u8; 32]);
    let initiator = Session::new_kk(true, &phone_priv, &bridge_pub).map_err(|e| e.to_string())?;
    let (msg1, _) = initiator.write_handshake(&[]).map_err(|e| e.to_string())?;
    let connected = manager.handle_kk("phone-1", &msg1, &reloaded);
    assert_eq!(connected.event, SessionEvent::Connected);
    let (wrong_priv, _) = keypair(99);
    let wrong = Session::new_kk(true, &wrong_priv, &bridge_pub).map_err(|e| e.to_string())?;
    let (bad, _) = wrong.write_handshake(&[]).map_err(|e| e.to_string())?;
    assert!(matches!(
        manager.handle_kk("phone-1", &bad, &reloaded).event,
        SessionEvent::PinMismatch(_)
    ));
    let _ = std::fs::remove_file(&path);
    Ok(())
}

#[test]
fn expired_enroll_psk_is_rejected_and_cleared() -> TResult {
    let psk = generate_psk().map_err(|e| e.to_string())?;
    let (phone_priv, _) = keypair(75);
    let mut manager = SessionManager::new([76u8; 32]);
    manager.set_enroll_psk(&psk, Duration::ZERO);
    assert!(!manager.has_active_psk());
    let initiator = Session::new_xxpsk3(true, &phone_priv, &psk).map_err(|e| e.to_string())?;
    let (msg1, _) = initiator.write_handshake(&[]).map_err(|e| e.to_string())?;
    let outcome = manager.handle_xxpsk3("phone-1", &msg1, None);
    match outcome.event {
        SessionEvent::Rejected(message) => assert_eq!(message, "no active enroll psk"),
        other => return Err(format!("期望 Rejected，得到 {other:?}").into()),
    }
    assert_eq!(manager.session_count(), 0);
    Ok(())
}

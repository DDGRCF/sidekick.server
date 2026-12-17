//! Relay 存储：迁移、用户、一次性令牌、刷新令牌族、设备、配对与审计。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use sidekick_core::store::{Device, DeviceCode, Enrollment, Store, StoreError};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn store() -> Result<(Store, Arc<AtomicI64>), Box<dyn std::error::Error>> {
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let store = Store::open(
        std::path::Path::new(":memory:"),
        Arc::new({
            let clock = Arc::clone(&clock);
            move || clock.load(Ordering::SeqCst)
        }),
    )?;
    store.migrate()?;
    Ok((store, clock))
}

fn user(
    store: &Store,
    id: &str,
    ghid: i64,
) -> Result<sidekick_core::store::User, Box<dyn std::error::Error>> {
    Ok(store.upsert_github_user(id, ghid, "octocat", "Octo Cat", "https://a/x.png")?)
}

#[test]
fn migrations_and_users() -> TResult {
    let (store, clock) = store()?;
    // 重复迁移是幂等的。
    store.migrate()?;

    let created = user(&store, "u1", 42)?;
    assert_eq!(created.id, "u1");
    assert_eq!(created.created_at, 1_000_000);
    assert!(!created.totp_enabled);
    assert!(created.disabled_at.is_none());
    // 同 gh_id 覆盖资料而不新增。
    let updated = store.upsert_github_user("ignored", 42, "rename", "New", "https://a/y.png")?;
    assert_eq!(updated.id, "u1", "按 gh_id 去重");
    assert_eq!(updated.login, "rename");
    assert_eq!(updated.display_name, "New");
    assert_eq!(store.list_users()?.len(), 1);

    // 禁用/启用。
    store.set_user_disabled("u1", true)?;
    assert_eq!(store.get_user_by_id("u1")?.disabled_at, Some(1_000_000));
    store.set_user_disabled("u1", false)?;
    assert!(store.get_user_by_id("u1")?.disabled_at.is_none());
    assert_eq!(
        store.set_user_disabled("missing", true).err(),
        Some(StoreError::NotFound)
    );

    // TOTP：待确认 → 启用 → 恢复码。
    store.set_user_totp_secret("u1", "secret")?;
    assert_eq!(store.get_user_by_id("u1")?.totp_secret, "secret");
    assert!(!store.get_user_by_id("u1")?.totp_enabled);
    assert_eq!(
        store.set_user_totp_secret("missing", "x").err(),
        Some(StoreError::NotFound)
    );
    store.set_user_totp_secret("u1", "secret2")?;
    store.enable_user_totp("u1", &["h1".to_owned(), "h2".to_owned()])?;
    assert!(store.get_user_by_id("u1")?.totp_enabled);
    assert_eq!(
        store.set_user_totp_secret("u1", "again").err(),
        Some(StoreError::Used),
        "已启用后不能再改待确认密钥"
    );
    let mut hashes = store.list_unused_recovery_hashes("u1")?;
    hashes.sort();
    assert_eq!(hashes, vec!["h1".to_owned(), "h2".to_owned()]);
    store.mark_recovery_code_used("u1", "h1")?;
    assert_eq!(
        store.mark_recovery_code_used("u1", "h1").err(),
        Some(StoreError::Used)
    );
    assert_eq!(
        store.list_unused_recovery_hashes("u1")?,
        vec!["h2".to_owned()]
    );

    clock.store(1_500_000, Ordering::SeqCst);
    Ok(())
}

#[test]
fn oauth_state_and_auth_code_are_single_use() -> TResult {
    let (store, clock) = store()?;
    store.create_oauth_state("st", "https://dash/cb", 2_000_000)?;
    assert_eq!(store.consume_oauth_state("st")?, "https://dash/cb");
    assert_eq!(
        store.consume_oauth_state("st").err(),
        Some(StoreError::Used)
    );
    assert_eq!(
        store.consume_oauth_state("nope").err(),
        Some(StoreError::NotFound)
    );

    // 过期。
    store.create_oauth_state("late", "r", 999_999)?;
    assert_eq!(
        store.consume_oauth_state("late").err(),
        Some(StoreError::Expired)
    );

    // 外键要求用户已存在。
    user(&store, "u1", 5)?;
    store.create_auth_code("code", "u1", 2_000_000)?;
    assert_eq!(store.consume_auth_code("code")?, "u1");
    assert_eq!(
        store.consume_auth_code("code").err(),
        Some(StoreError::Used)
    );
    store.create_auth_code("old", "u1", 0)?;
    clock.store(1_000_001, Ordering::SeqCst);
    assert_eq!(
        store.consume_auth_code("old").err(),
        Some(StoreError::Expired)
    );
    Ok(())
}

#[test]
fn mfa_ticket_peek_and_consume() -> TResult {
    let (store, _) = store()?;
    user(&store, "u1", 6)?;
    store.create_mfa_ticket("t1", "u1", 2_000_000)?;
    assert_eq!(store.get_mfa_ticket("t1")?, "u1");
    // 读取不消费。
    assert_eq!(store.get_mfa_ticket("t1")?, "u1");
    assert_eq!(store.consume_mfa_ticket("t1")?, "u1");
    assert_eq!(store.get_mfa_ticket("t1").err(), Some(StoreError::Used));
    assert_eq!(
        store.consume_mfa_ticket("missing").err(),
        Some(StoreError::NotFound)
    );
    Ok(())
}

#[test]
fn device_code_approval_flow() -> TResult {
    let (store, clock) = store()?;
    user(&store, "u1", 7)?;
    store.create_device_code("dc", "UC", 5, 2_000_000)?;
    let code: DeviceCode = store.get_device_code("dc")?;
    assert_eq!(code.user_code, "UC");
    assert_eq!(code.interval_s, 5);
    assert!(code.approved_at.is_none());

    store.approve_device_code("UC", "u1")?;
    let approved = store.get_device_code("dc")?;
    assert_eq!(approved.user_id, "u1");
    assert_eq!(approved.approved_at, Some(1_000_000));
    assert_eq!(
        store.approve_device_code("UC", "u1").err(),
        Some(StoreError::Used)
    );

    // 消费已批准记录（删除）。
    let consumed = store.consume_approved_device_code("dc")?;
    assert_eq!(consumed.user_id, "u1");
    assert_eq!(
        store.consume_approved_device_code("dc").err(),
        Some(StoreError::NotFound)
    );

    // 过期与未知。
    store.create_device_code("late", "UC2", 5, 999_999)?;
    clock.store(1_000_001, Ordering::SeqCst);
    assert_eq!(
        store.approve_device_code("UC2", "u1").err(),
        Some(StoreError::Expired)
    );
    assert_eq!(
        store.approve_device_code("nope", "u1").err(),
        Some(StoreError::NotFound)
    );
    // 未批准时不消费。
    store.create_device_code("pending", "UC3", 5, 3_000_000)?;
    assert_eq!(
        store.consume_approved_device_code("pending")?.approved_at,
        None
    );
    Ok(())
}

#[test]
fn refresh_token_rotation_and_replay() -> TResult {
    let (store, clock) = store()?;
    user(&store, "u1", 11)?;
    store.create_refresh_token("t1", "u1", "fam", "h1", "dev", 2_000_000)?;
    let (user_id, device_id, family) = store.rotate_refresh_token("h1", "t2", "h2", 2_500_000)?;
    assert_eq!(
        (user_id.as_str(), device_id.as_str(), family.as_str()),
        ("u1", "dev", "fam")
    );

    // 旧哈希重放：吊销整族并报错。
    assert_eq!(
        store
            .rotate_refresh_token("h1", "t3", "h3", 2_600_000)
            .err(),
        Some(StoreError::TokenReplay)
    );
    // 族内新令牌也被吊销。
    assert_eq!(
        store
            .rotate_refresh_token("h2", "t4", "h4", 2_700_000)
            .err(),
        Some(StoreError::TokenReplay)
    );

    // 过期与未知。
    store.create_refresh_token("t5", "u1", "fam2", "h5", "", 999_999)?;
    clock.store(1_000_001, Ordering::SeqCst);
    assert_eq!(
        store
            .rotate_refresh_token("h5", "t6", "h6", 3_000_000)
            .err(),
        Some(StoreError::Expired)
    );
    assert_eq!(
        store
            .rotate_refresh_token("missing", "t7", "h7", 3_000_000)
            .err(),
        Some(StoreError::NotFound)
    );

    // 按哈希吊销族（不存在的哈希静默成功）。
    store.revoke_refresh_family_by_token_hash("nope")?;
    Ok(())
}

#[test]
fn devices_and_push_targets() -> TResult {
    let (store, _) = store()?;
    user(&store, "u1", 21)?;
    let phone = store.create_device(Device {
        id: "d1".to_owned(),
        user_id: "u1".to_owned(),
        kind: "phone".to_owned(),
        name: "Pixel".to_owned(),
        pubkey: "pk1".to_owned(),
        ..Default::default()
    })?;
    assert_eq!(phone.enroll_state, "registered");
    assert_eq!(phone.created_at, 1_000_000);
    let bridge = store.create_device(Device {
        id: "d2".to_owned(),
        user_id: "u1".to_owned(),
        kind: "bridge".to_owned(),
        name: "Laptop".to_owned(),
        pubkey: "pk2".to_owned(),
        ..Default::default()
    })?;
    assert_eq!(bridge.kind, "bridge");

    assert_eq!(store.get_device("d1")?.name, "Pixel");
    assert_eq!(store.list_devices_by_user("u1")?.len(), 2);

    // 推送端点只能给手机设备。
    store.set_device_push("u1", "d1", "https://push", "apns")?;
    assert_eq!(
        store
            .set_device_push("u1", "d2", "https://push", "fcm")
            .err(),
        Some(StoreError::NotFound)
    );
    let targets = store.list_push_targets_for_user("u1")?;
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].push_kind, "apns");
    store.clear_device_push("u1", "d1")?;
    assert!(store.list_push_targets_for_user("u1")?.is_empty());

    store.touch_device("d1")?;
    store.revoke_device("u1", "d1")?;
    assert!(store.get_device("d1")?.revoked_at.is_some());
    assert_eq!(store.list_devices_by_user("u1")?.len(), 1);
    assert_eq!(
        store.revoke_device("u1", "missing").err(),
        Some(StoreError::NotFound)
    );
    assert_eq!(
        store.get_device("missing").err(),
        Some(StoreError::NotFound)
    );
    Ok(())
}

#[test]
fn enrollment_pairing() -> TResult {
    let (store, clock) = store()?;
    user(&store, "u1", 31)?;
    store.create_device(Device {
        id: "bridge-1".to_owned(),
        user_id: "u1".to_owned(),
        kind: "bridge".to_owned(),
        name: "Laptop".to_owned(),
        pubkey: "bpk".to_owned(),
        ..Default::default()
    })?;
    store.create_enrollment(Enrollment {
        id: "e1".to_owned(),
        bridge_device_id: "bridge-1".to_owned(),
        user_code: "UCODE".to_owned(),
        poll_token: "poll".to_owned(),
        user_id: String::new(),
        expires_at: 2_000_000,
        ..Default::default()
    })?;
    let enrollment = store.get_enrollment_by_poll_token("poll")?;
    assert_eq!(enrollment.user_code, "UCODE");
    assert!(enrollment.approved_at.is_none());

    let phone = Device {
        id: "phone-1".to_owned(),
        user_id: "u1".to_owned(),
        kind: "phone".to_owned(),
        name: "Pixel".to_owned(),
        pubkey: "ppk".to_owned(),
        ..Default::default()
    };
    store.create_device(phone.clone())?;
    let approved = store.approve_enrollment("", "UCODE", "u1", &phone)?;
    assert_eq!(approved.user_id, "u1");
    assert_eq!(approved.phone_device_id, "phone-1");
    assert_eq!(approved.approved_at, Some(1_000_000));
    // 双方设备标记为已配对。
    assert_eq!(store.get_device("bridge-1")?.enroll_state, "paired");
    assert_eq!(store.get_device("phone-1")?.enroll_state, "paired");
    // 重复批准。
    assert_eq!(
        store.approve_enrollment("e1", "", "u1", &phone).err(),
        Some(StoreError::Used)
    );

    // 按 id 批准、外部用户拒绝、过期。
    user(&store, "u2", 32)?;
    store.create_enrollment(Enrollment {
        id: "e2".to_owned(),
        bridge_device_id: "bridge-1".to_owned(),
        user_code: "U2".to_owned(),
        poll_token: "poll2".to_owned(),
        user_id: "u2".to_owned(),
        expires_at: 2_000_000,
        ..Default::default()
    })?;
    assert_eq!(
        store.approve_enrollment("e2", "", "u1", &phone).err(),
        Some(StoreError::NotFound)
    );
    store.create_enrollment(Enrollment {
        id: "e3".to_owned(),
        bridge_device_id: "bridge-1".to_owned(),
        user_code: "U3".to_owned(),
        poll_token: "poll3".to_owned(),
        user_id: String::new(),
        expires_at: 999_999,
        ..Default::default()
    })?;
    clock.store(1_000_001, Ordering::SeqCst);
    assert_eq!(
        store.approve_enrollment("", "U3", "u1", &phone).err(),
        Some(StoreError::Expired)
    );
    assert_eq!(
        store.get_enrollment_by_poll_token("missing").err(),
        Some(StoreError::NotFound)
    );
    Ok(())
}

#[test]
fn audit_events_paginate() -> TResult {
    let (store, _) = store()?;
    for index in 0..5 {
        store.add_audit_event(
            if index % 2 == 0 { "u1" } else { "" },
            "d1",
            "login",
            &format!("detail-{index}"),
            "10.0.0.1",
        )?;
    }
    let events = store.list_audit_events(0, 0)?;
    assert_eq!(events.len(), 5, "默认 limit 50 覆盖全部");
    assert_eq!(events[0].detail, "detail-4", "新到旧");
    assert_eq!(events[0].user_id, "u1");
    assert_eq!(events[1].user_id, "");
    assert_eq!(events[0].ts, 1_000_000);

    let page = store.list_audit_events(2, 1)?;
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].detail, "detail-3");
    // 负偏移按 0 处理、超大 limit 夹到 50。
    assert_eq!(store.list_audit_events(10_000, -5)?.len(), 5);
    Ok(())
}

#[test]
fn failed_transactions_restore_recovery_codes_and_refresh_tokens() -> TResult {
    let (store, _) = store()?;
    user(&store, "u1", 23)?;
    store.enable_user_totp("u1", &["old".to_owned()])?;
    let duplicates = ["duplicate".to_owned(), "duplicate".to_owned()];
    assert!(matches!(
        store.enable_user_totp("u1", &duplicates),
        Err(StoreError::Sql(_))
    ));
    assert_eq!(store.list_unused_recovery_hashes("u1")?, ["old"]);
    store.create_refresh_token("id", "u1", "family", "hash", "", 2_000_000)?;
    assert!(matches!(
        store.rotate_refresh_token("hash", "id", "hash2", 2_000_000),
        Err(StoreError::Sql(_))
    ));
    assert_eq!(
        store
            .rotate_refresh_token("hash", "new-id", "hash2", 2_000_000)?
            .2,
        "family"
    );
    Ok(())
}

#[test]
fn concurrent_connections_consume_a_code_once_and_reopen() -> TResult {
    let dir = std::env::temp_dir().join(format!("relay-sqlx-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let path = dir.join("relay.db");
    let open = || Store::open(&path, Arc::new(|| 100));
    let first = open()?;
    first.migrate()?;
    user(&first, "u1", 1)?;
    first.create_auth_code("only-once", "u1", 200)?;
    let second = open()?;
    second.migrate()?;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let run = |store: Store| {
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            barrier.wait();
            store.consume_auth_code("only-once")
        })
    };
    let workers = [run(first), run(second)];
    let mut successes = 0;
    for worker in workers {
        match worker.join().map_err(|_| "worker failed")? {
            Ok(id) => {
                assert_eq!(id, "u1");
                successes += 1;
            }
            Err(StoreError::Used) => {}
            Err(error) => return Err(error.into()),
        }
    }
    assert_eq!(successes, 1);
    let reopened = open()?;
    reopened.migrate()?;
    assert_eq!(
        reopened.consume_auth_code("only-once"),
        Err(StoreError::Used)
    );
    drop(reopened);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn shipped_migrations_match_frozen_schema() -> TResult {
    use sidekick_core::store::MIGRATIONS;
    assert_eq!(
        MIGRATIONS[0],
        (
            "0001_init.sql",
            include_str!("../fixtures/migrations/0001_init.sql")
        )
    );
    assert_eq!(
        MIGRATIONS[1],
        (
            "0002_device_push.sql",
            include_str!("../fixtures/migrations/0002_device_push.sql")
        )
    );
    Ok(())
}

#[test]
fn shared_connection_returns_after_failed_claims() -> TResult {
    let (store, _) = store()?;
    store.create_oauth_state("race", "callback", 2_000_000)?;
    let start = std::sync::Barrier::new(4);
    std::thread::scope(|scope| -> TResult {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    store.consume_oauth_state("race")
                })
            })
            .collect();
        let mut accepted = 0;
        for worker in workers {
            match worker.join().map_err(|_| "竞争线程异常退出")? {
                Ok(callback) => {
                    assert_eq!(callback, "callback");
                    accepted += 1;
                }
                Err(StoreError::Used) => {}
                Err(error) => return Err(error.into()),
            }
        }
        assert_eq!(accepted, 1, "同一授权只能成功消费一次");
        Ok(())
    })?;
    store.create_oauth_state("next", "callback", 2_000_000)?;
    assert_eq!(store.consume_oauth_state("next")?, "callback");
    Ok(())
}

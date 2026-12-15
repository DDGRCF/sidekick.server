//! Relay 进程：SIGTERM 触发停止接入并以 0 退出。
#![forbid(unsafe_code)]

use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn free_port() -> Result<u16, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

#[test]
fn relay_exits_cleanly_on_sigterm() -> TResult {
    let dir = std::env::temp_dir().join(format!("sk-relay-signal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let port = free_port()?;
    let config = dir.join("relay.toml");
    std::fs::write(
        &config,
        format!(
            "listen = \"127.0.0.1:{port}\"\npublic_url = \"http://127.0.0.1:{port}\"\ndb_path = \"{}\"\njwt_key_path = \"{}\"\n",
            dir.join("relay.db").display(),
            dir.join("jwt.pem").display()
        ),
    )?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_sidekick-relay"))
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    // 等端口可连接（进程已完成迁移与密钥创建）。
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut up = false;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !up {
        let _ = child.kill();
        return Err("relay 未在 10s 内监听".into());
    }

    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(killed.success(), "kill -TERM 失败");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(exit) = child.try_wait()? {
            assert!(exit.success(), "SIGTERM 后应以 0 退出: {exit:?}");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err("SIGTERM 后 10s 未退出".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

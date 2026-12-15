//! Relay 服务进程入口。
#![forbid(unsafe_code)]

use std::error::Error;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::auth::tokens::load_or_create_ed25519_key;
use sidekick_core::cli::parse_relay_args;
use sidekick_core::config::load_relay;
use sidekick_core::relay::server::{RelayState, serve};
use sidekick_core::store::{Clock, Store};

fn main() {
    if let Err(error) = run() {
        eprintln!("sidekick-relay: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let options = parse_relay_args(&args)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
    if options.version {
        println!("sidekick-relay {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let config = load_relay(Some(Path::new(&options.config)))?;
    if let Some(parent) = Path::new(&config.db_path).parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let clock: Clock = Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or_default()
    });
    let store = Store::open(Path::new(&config.db_path), clock)?;
    store.migrate()?;
    let signing = load_or_create_ed25519_key(Path::new(&config.jwt_key_path))?;
    let listener = TcpListener::bind(&config.listen)?;
    let state = RelayState::new(AuthServer::new(config, store, signing));
    install_shutdown_signals(Arc::clone(&state));
    serve(listener, state)?;
    Ok(())
}

/// SIGINT/SIGTERM → 停止接入并等待连接退出；信号处理不触碰信号处理器内的锁。
fn install_shutdown_signals(state: Arc<RelayState>) {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGINT, SIGTERM]) else {
        eprintln!("sidekick-relay: could not install signal handlers");
        return;
    };
    std::thread::spawn(move || {
        if signals.forever().next().is_some() {
            state.shutdown();
        }
    });
}

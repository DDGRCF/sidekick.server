//! Bridge 本地控制进程入口。
#![forbid(unsafe_code)]

use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::cli::{
    BridgeCommand, parse_bridge_command, parse_ctl_flags, parse_serve_flags, parse_socket_flags,
};
use sidekick_core::config::{default_bridge_config_path, default_bridge_socket_path, load_bridge};
use sidekick_core::local_rpc::{ControlRequest, SocketServer, call_socket};

#[cfg(all(target_os = "linux", feature = "desktop-preview"))]
#[path = "../desktop/mod.rs"]
mod desktop;

fn main() {
    if let Err(error) = run() {
        eprintln!("sidekick-bridge: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    #[cfg(all(target_os = "linux", feature = "desktop-preview"))]
    {
        if args.as_slice() == ["desktop-status"] {
            return desktop::status();
        }
        if args.first().is_some_and(|s| s == "desktop-preview-worker") {
            return desktop::run(
                args.iter().any(|s| s == "--test-pattern"),
                args.iter().any(|s| s == "--h264"),
            );
        }
    }
    match parse_bridge_command(&args) {
        BridgeCommand::Version => {
            println!("sidekick-bridge {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        BridgeCommand::Serve => serve_bridge(&args[1..]),
        BridgeCommand::Stop => request_control(&args[1..], "stop"),
        BridgeCommand::Status => request_control(&args[1..], "status"),
        BridgeCommand::Ctl => ctl(&args[1..]),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "supported commands are serve, stop, status, ctl, and version",
        )
        .into()),
    }
}

fn serve_bridge(args: &[String]) -> Result<(), Box<dyn Error>> {
    let flags = parse_serve_flags(args).map_err(invalid_input)?;
    let config_path = if flags.config.is_empty() {
        Some(default_bridge_config_path()?)
    } else {
        Some(PathBuf::from(flags.config))
    };
    let config = load_bridge(config_path.as_deref())?;
    let socket_path = if flags.socket.is_empty() {
        default_bridge_socket_path()
    } else {
        PathBuf::from(flags.socket)
    };

    let server_slot: Arc<Mutex<Option<Weak<SocketServer>>>> = Arc::default();
    let stop_slot = Arc::clone(&server_slot);
    let on_stop = Arc::new(move || {
        if let Ok(slot) = stop_slot.lock()
            && let Some(server) = slot.as_ref().and_then(Weak::upgrade)
        {
            server.close();
        }
    });
    let url = config.relay_url.clone();
    let service = Arc::new(
        BridgeService::new(config)?
            .with_ui_socket(std::path::absolute(&socket_path)?)
            .with_config_path(
                config_path
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("bridge.toml")),
            ),
    );
    let relay = if flags.relay_dir.is_empty() {
        None
    } else {
        let handler = Arc::new(sidekick_core::bridge::remote_handler::RemoteHandler::new(
            concat!("sidekick-bridge/", env!("CARGO_PKG_VERSION")),
            service.clone(),
        ));
        Some(sidekick_core::relayclient::transport::RelayClient::load(
            flags.relay_dir.into(),
            &url,
            handler,
        )?)
    };
    let server = Arc::new(SocketServer::new(service, socket_path, Some(on_stop)));
    if let Ok(mut slot) = server_slot.lock() {
        *slot = Some(Arc::downgrade(&server));
    }
    install_stop_signals(Arc::clone(&server_slot));
    if let Some(relay) = relay {
        let (start, ready) = std::sync::mpsc::sync_channel(1);
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("relay".into())
            .spawn(move || {
                if ready.recv().is_ok() {
                    return relay.run(shutdown);
                }
                Ok(())
            })?;
        let result = server.serve_when_ready(move || {
            let _ = start.send(());
        });
        drop(stop);
        worker
            .join()
            .map_err(|_| std::io::Error::other("relay worker failed"))??;
        result?;
    } else {
        server.listen_and_serve()?;
    }
    Ok(())
}

/// SIGINT/SIGTERM → 关闭本地 socket 服务（relay worker 随 stop 通道退出）。
fn install_stop_signals(slot: Arc<Mutex<Option<Weak<SocketServer>>>>) {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGINT, SIGTERM]) else {
        eprintln!("sidekick-bridge: could not install signal handlers");
        return;
    };
    std::thread::spawn(move || {
        if signals.forever().next().is_some()
            && let Ok(slot) = slot.lock()
            && let Some(server) = slot.as_ref().and_then(Weak::upgrade)
        {
            server.close();
        }
    });
}

fn request_control(args: &[String], command: &str) -> Result<(), Box<dyn Error>> {
    let socket = parse_socket_flags(args).map_err(invalid_input)?;
    let path = if socket.is_empty() {
        default_bridge_socket_path()
    } else {
        PathBuf::from(socket)
    };
    let response = call_socket(
        &path,
        &ControlRequest {
            cmd: command.to_owned(),
            ..Default::default()
        },
    )?;
    if !response.ok {
        return Err(std::io::Error::other(response.error).into());
    }
    if let Some(status) = response.status {
        println!("{}", serde_json::Value::Object(status));
    } else {
        println!("ok");
    }
    Ok(())
}

fn docklet(args: &[String]) -> Result<(), Box<dyn Error>> {
    if !sidekick_core::cli::run_control(
        args,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
    ) {
        std::process::exit(1);
    }
    Ok(())
}

fn ctl(args: &[String]) -> Result<(), Box<dyn Error>> {
    if let [mode, rest @ ..] = args
        && mode == "--json"
    {
        return docklet(rest);
    }
    if !args.first().is_some_and(|name| {
        matches!(
            name.as_str(),
            "status"
                | "sessions"
                | "start"
                | "capture"
                | "input"
                | "keys"
                | "stop"
                | "messages"
                | "history"
        )
    }) {
        return docklet(args);
    }
    let flags = parse_ctl_flags(args).map_err(invalid_input)?;
    match flags.cmd.as_str() {
        "status" => return request_control(&args[1..], "status"),
        "input" | "stop" | "keys" | "capture" if flags.id.trim().is_empty() => {
            return Err(invalid_input("session id required".into()).into());
        }
        _ => {}
    }
    let path = if flags.socket.is_empty() {
        default_bridge_socket_path()
    } else {
        PathBuf::from(flags.socket)
    };
    let request = ControlRequest {
        cmd: flags.cmd,
        id: flags.id,
        tool: flags.tool,
        cwd: flags.cwd,
        resume: flags.resume,
        instance: flags.instance,
        text: flags.text,
        submit: flags.submit,
        keys: flags.keys,
        lines: flags.lines,
        conv: flags.conv,
        after: flags.after,
        limit: flags.limit,
        ..Default::default()
    };
    let response = call_socket(&path, &request)?;
    if !response.ok {
        return Err(std::io::Error::other(response.error).into());
    }
    if request.cmd == "capture" {
        print!("{}", response.ansi);
    } else {
        println!("{}", response.to_json());
    }
    Ok(())
}

fn invalid_input(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

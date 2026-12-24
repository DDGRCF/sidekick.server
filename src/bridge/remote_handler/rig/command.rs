//! 主机命令逐次确认。清空继承环境，限时、限输出，取消时由 StdChild 回收进程组。
use super::{Worker, lock, tools::Query};
use crate::runtime::standard::StdChild;
use serde_json::{Value, json};
use std::{
    io::Read,
    sync::mpsc,
    time::{Duration, Instant},
};

impl Worker {
    pub(super) fn command(&self, epoch: u64, q: &Query) -> Result<Value, &'static str> {
        let mut args = vec![
            "-i",
            "PATH=/usr/bin:/bin:/usr/local/bin",
            "GIT_OPTIONAL_LOCKS=0",
            "GIT_CONFIG_GLOBAL=/dev/null",
            "GIT_CONFIG_NOSYSTEM=1",
        ];
        let script;
        let preview = match q {
            Query::Shell { command }
                if !command.trim().is_empty()
                    && command.len() <= 4096
                    && !command.contains('\0') =>
            {
                script = format!("exec 2>&1\n{command}");
                args.extend(["/bin/sh", "-c", &script]);
                command.to_owned()
            }
            Query::GitStatus {} | Query::GitDiff { .. } => {
                args.extend([
                    "git",
                    "--no-pager",
                    "--literal-pathspecs",
                    "-c",
                    "core.fsmonitor=false",
                ]);
                if let Query::GitDiff { path } = q {
                    super::workspace::check_path(&self.cwd, path)?;
                    args.extend(["diff", "--no-ext-diff", "--no-textconv", "--", path]);
                } else {
                    args.extend(["status", "--short"]);
                }
                args[5..].join(" ")
            }
            _ => return Err("invalid command"),
        };
        self.approve(epoch, format!("{}\n\n{preview}", self.cwd))?;
        let args: Vec<_> = args.into_iter().map(String::from).collect();
        let mut child = {
            let room = lock(&self.room);
            if room.state.epoch != epoch || room.state.stopped {
                return Err("cancelled");
            }
            StdChild::spawn("/usr/bin/env", &args, &self.cwd, &[]).map_err(|_| "spawn failed")?
        };
        child.finish_input();
        let mut stdout = child.take_stdout().ok_or("missing stdout")?;
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("rig-command".into())
            .spawn(move || {
                let mut buf = Vec::new();
                if stdout.by_ref().take(8193).read_to_end(&mut buf).is_ok() {
                    let _ = tx.send(buf);
                    let _ = std::io::copy(&mut stdout, &mut std::io::sink());
                }
            })
            .map_err(|_| "worker busy")?;
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if lock(&self.room).state.epoch != epoch || Instant::now() >= until {
                return Err("command stopped or timed out; check effects before continuing");
            }
            if let Some(status) = child.try_exit().map_err(|_| "wait failed")? {
                let buf = rx
                    .recv_timeout(Duration::from_millis(500))
                    .map_err(|_| "output unavailable")?;
                return Ok(
                    json!({"exit":status.code(),"success":status.success(),"output":String::from_utf8_lossy(&buf[..buf.len().min(8192)]),"truncated":buf.len()>8192}),
                );
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

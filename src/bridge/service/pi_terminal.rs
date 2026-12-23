//! Pi 终端到 RPC 的单次交接。按 tmux 实例和进程核对状态，拒绝复用过期历史。
use super::{BridgeService, LocalError, Session, SessionBackend, random_instance_hex};
use crate::mux::Backend;
use std::path::PathBuf;

#[derive(PartialEq)]
struct Snapshot {
    path: PathBuf,
    id: String,
    saved: bool,
    pid: i64,
    revision: u64,
}

impl BridgeService {
    fn pi_terminal_files(&self, instance: &str) -> Result<(PathBuf, PathBuf), LocalError> {
        if instance.len() != 8 || !instance.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(LocalError::invalid("终端实例编号无效"));
        }
        let dir = self.state_dir.join("pi-terminal");
        Ok((
            dir.join("status.mjs"),
            dir.join(format!("{instance}.status")),
        ))
    }

    pub(super) fn prepare_pi_terminal(
        &self,
        instance: &str,
        cmd: &mut Vec<String>,
        env: &mut Vec<(String, Option<String>)>,
    ) -> Result<(), LocalError> {
        let (script, path) = self.pi_terminal_files(instance)?;
        let failed = |_| LocalError::internal("无法准备 Pi 终端状态");
        std::fs::create_dir_all(self.state_dir.join("pi-terminal")).map_err(failed)?;
        crate::atomic::replace(&script, include_bytes!("../../../deploy/pi-terminal.mjs"))
            .map_err(failed)?;
        cmd.extend(["--extension".into(), script.to_string_lossy().into_owned()]);
        env.push((
            "SIDEKICK_PI_STATUS".into(),
            Some(path.to_string_lossy().into_owned()),
        ));
        Ok(())
    }

    fn pi_snapshot(&self, sid: &str, cwd: &str) -> Result<Snapshot, LocalError> {
        let pane = self
            .mux
            .list()
            .map_err(Self::map_mux_error)?
            .into_iter()
            .find(|s| s.id == sid && !s.dead)
            .ok_or_else(|| LocalError::not_found("Pi 终端已关闭"))?;
        if pane.tool != "pi" || pane.cwd != cwd || pane.windows > 1 || pane.attached_count > 1 {
            return Err(LocalError::forbidden("终端目录、类型或连接数已变化"));
        }
        let (_, path) = self.pi_terminal_files(&pane.instance_id)?;
        let missing = || LocalError::unavailable("Pi 终端尚未报告状态，请稍后重试");
        // Pi 首屏可能早于 session_start。只在首次状态还未落盘时短暂等待。
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let info = loop {
            match std::fs::symlink_metadata(&path) {
                Ok(info) => break info,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && std::time::Instant::now() < until =>
                {
                    std::thread::park_timeout(std::time::Duration::from_millis(40));
                }
                Err(_) => return Err(missing()),
            }
        };
        if !info.is_file() || info.len() > 4096 {
            return Err(missing());
        }
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).map_err(|_| missing())?)
                .map_err(|_| missing())?;
        if pane.pane_pid <= 0 || data["pid"].as_i64() != Some(pane.pane_pid) {
            return Err(missing());
        }
        if data["busy"].as_bool().ok_or_else(missing)? {
            return Err(LocalError::unavailable("Pi 正在执行任务，结束后可切换流式"));
        }
        Ok(Snapshot {
            path,
            id: data["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(missing)?
                .into(),
            saved: data["saved"].as_bool().ok_or_else(missing)?,
            pid: pane.pane_pid,
            revision: data["revision"].as_u64().ok_or_else(missing)?,
        })
    }

    pub(super) fn take_over_pi(&self, sid: &str, cwd: &str) -> Result<Session, LocalError> {
        let _guard = self.reserve_start(sid, "pi", "", false)?;
        let original = self.pi_snapshot(sid, cwd)?;
        let resume = if original.saved {
            original.id.as_str()
        } else {
            ""
        };
        let rpc = super::sessions::start_native(
            self,
            "pi",
            cwd,
            resume,
            &random_instance_hex(),
            None,
            Some(sid),
        )?;
        let finish = || {
            let actual = rpc
                .conversation
                .as_ref()
                .map(|c| c.id.as_str())
                .unwrap_or_default();
            if actual.is_empty()
                || (original.saved && actual != resume)
                || self.pi_snapshot(sid, cwd)? != original
            {
                return Err(LocalError::unavailable("会话状态已变化，保留原终端"));
            }
            self.stop_session(sid)
        };
        if let Err(error) = finish() {
            let _ = self.stop_session(&rpc.id);
            return Err(error);
        }
        let _ = std::fs::remove_file(original.path);
        Ok(rpc)
    }
}

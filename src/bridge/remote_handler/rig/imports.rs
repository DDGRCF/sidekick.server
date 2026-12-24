//! 发现只产生候选项，受信任手机明确确认后才能用于本工作区。磁盘只记模型引用。
use super::{LocalError, RigRequest, RigResponse, Room, failed, stale};
use crate::frames::ModelOption;
use std::{collections::BTreeSet, io::Read, path::Path};

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Imports {
    approved: BTreeSet<String>,
    pub(super) selected: String,
}
impl Imports {
    pub(super) fn load(file: &Path) -> Result<Self, LocalError> {
        use rustix::fs::{Mode, OFlags, open};
        let fd = match open(
            file.with_extension("models.json"),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(Self::default()),
            Err(_) => return Err(failed()),
        };
        let f = std::fs::File::from(fd);
        let meta = f.metadata().map_err(|_| failed())?;
        if !meta.is_file() || meta.len() > 96 * 1024 {
            return Err(failed());
        }
        let state: Self = serde_json::from_reader(std::io::BufReader::new(f.take(96 * 1024)))
            .map_err(|_| failed())?;
        if state.approved.len() > 256
            || (!state.selected.is_empty() && !state.approved.contains(&state.selected))
            || state.approved.iter().any(|id| {
                id.len() > 320
                    || !id.contains('/')
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._/:".contains(&b))
            })
        {
            return Err(failed());
        }
        Ok(state)
    }

    pub(super) fn permits(&self, expected: &str, options: &[ModelOption]) -> bool {
        (expected.is_empty() || expected == self.selected)
            && self.approved.contains(&self.selected)
            && options.iter().any(|m| m.id == self.selected)
    }

    pub(super) fn fill(&self, snapshot: &mut RigResponse, options: Vec<ModelOption>) {
        let mut catalog = crate::frames::RigModelCatalog::default();
        let mut missing = self.approved.clone();
        for mut m in options {
            if missing.remove(&m.id) {
                m.current = m.id == self.selected;
                catalog.models.push(m)
            } else {
                // 候选项的 current 只用于将来源的默认项排在前面，不授予执行权限。
                catalog.importable_models.push(m)
            }
        }
        catalog.unavailable_model_ids = missing.into_iter().collect();
        snapshot.model_catalog = Some(Box::new(catalog));
    }
}

impl Room {
    pub(super) fn change_model(
        &mut self,
        req: &RigRequest,
        options: Vec<ModelOption>,
    ) -> Result<RigResponse, LocalError> {
        if self.data.phase != "idle" || req.turn_id != self.data.turn_id {
            return Err(stale());
        }
        let mut next = self.imports.clone();
        let id = &req.model_id;
        let available = options.iter().any(|m| m.id == *id);
        match req.action.as_str() {
            "import_model"
                if available && next.approved.len() < 256 && !next.approved.contains(id) =>
            {
                next.approved.insert(id.clone());
                next.selected = id.clone();
            }
            "select_model" if available && next.approved.contains(id) => next.selected = id.clone(),
            "remove_model" if next.approved.remove(id) => {
                if next.selected == *id {
                    next.selected.clear()
                }
            }
            _ => return Err(stale()),
        }
        let bytes = serde_json::to_vec(&next).map_err(|_| failed())?;
        crate::atomic::replace(&self.file.with_extension("models.json"), &bytes)
            .map_err(|_| failed())?;
        self.imports = next;
        if self.data.notice.starts_with("model_") || self.data.notice == "inference_failed" {
            self.data.notice.clear();
        }
        self.state.epoch += 1;
        let mut data = self.snapshot();
        self.imports.fill(&mut data, options);
        Ok(data)
    }
}

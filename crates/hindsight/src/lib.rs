//! 独立的本地记忆库，支持确认事实、遗忘、语义召回和反思引用校验。
//! 不提供网络服务。调用方持有记忆文件、权限及模型调用的生命周期。
//!
//! ```
//! use docklet_hindsight::{MemoryBank, Recall, Window, reflection};
//! let mut bank = MemoryBank::default();
//! bank.remember("Orion uses Atlas", false)?;
//! let request = Recall::new("Orion").within(Window { since: Some(0), until: None });
//! let rows = bank.recall(&request)?;
//! assert_eq!(rows[0]["text"], "Orion uses Atlas");
//! let reply = reflection(rows, Some(("Atlas".into(), vec![1])), true);
//! assert_eq!(reply["based_on"]["memories"][0]["text"], "Orion uses Atlas");
//! bank.forget("Orion uses Atlas")?;
//! assert!(bank.facts().is_empty());
//! # Ok::<(), docklet_hindsight::MemoryError>(())
//! ```
#![forbid(unsafe_code)]

mod bank;
mod coverage;
mod embedding;
mod graph;
mod index;
mod io;
mod ranking;
pub mod reflect;
mod temporal;

use bank::Stamp;
pub use bank::{MemoryBank, MemoryError};
use index::contains_phrase;
use io::Search;
pub use io::{Recall, reflection};

/// UTC 秒的严格时间范围。未设置的端点不限制相应方向。
#[derive(Default, Copy, Clone)]
pub struct Window {
    /// 含此起点。
    pub since: Option<u64>,
    /// 不含此终点。
    pub until: Option<u64>,
}
impl Window {
    fn active(self) -> bool {
        self.since.is_some() || self.until.is_some()
    }
    fn includes(self, at: Option<u64>) -> bool {
        !self.active()
            || at.is_some_and(|t| {
                self.since.is_none_or(|s| t >= s) && self.until.is_none_or(|end| t < end)
            })
    }
}

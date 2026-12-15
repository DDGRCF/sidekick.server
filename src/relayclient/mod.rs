//! Bridge 侧出站 relay 连接（对照基线 `internal/relayclient`）。
//!
//! 负责 L1 握手、每对端 Noise 会话（XXpsk3/KK）、帧的线缆压缩与重连退避。
//! transport 维护物理连接，router 管理每个配对设备的应用连接。

pub mod client;
pub mod compress;

mod router;
pub mod transport;

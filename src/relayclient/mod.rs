//! Bridge 侧出站 relay 连接（对照基线 `internal/relayclient`）。
//!
//! 负责 L1 握手、每对端 Noise 会话（XXpsk3/KK）、帧的线缆压缩与重连退避。
//! WebSocket 收发由服务层接线，这里保持纯状态机以便离线测试。

pub mod client;
pub mod compress;

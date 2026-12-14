//! L2 传输：Noise_XXpsk3（首次配对）/ Noise_KK（重连）+ 分块与对端固定。
//!
//! 线上与 Android 端共享同一套参数：X25519 + ChaChaPoly + BLAKE2s。分块头为
//! 9 字节（u48 msg_id | u8 flags | u15 chunk_len），单帧上限 8 MiB。

pub mod chunk;
pub mod peers;
pub mod session;

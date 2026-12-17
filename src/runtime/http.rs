//! Agent 用量换算和出站 HTTP 接口。
pub use crate::net::outbound::{CurlTransport, HttpRequest, HttpResponse, HttpTransport};

/// 把百分比夹到 0..=100（基线 `clampPercent`）。
pub fn clamp_percent(percent: i32) -> i32 {
    percent.clamp(0, 100)
}

/// 四舍五入成百分比（基线 `int32(v + 0.5)`）。
pub fn round_to_percent(value: f64) -> i32 {
    let rounded = value + 0.5;
    // 超出 i32 范围时先夹住，避免溢出。
    clamp_percent(rounded.clamp(i32::MIN as f64, i32::MAX as f64) as i32)
}

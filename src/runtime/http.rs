//! 额度抓取用的最小 HTTP 抽象（对照基线里直接用 `http.DefaultClient` 的地方）。
//!
//! 本项目没有引入 HTTP 栈依赖：额度查询只需要「一次 GET/POST + 有界响应体」，
//! 所以这里定义 `HttpTransport` 供各 Provider 注入，默认实现走系统 `curl`。
//! 测试用桩实现，不联网。

use std::io::Write;
use std::process::{Command, Stdio};

/// 一次 HTTP 请求。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpRequest {
    /// `GET` 或 `POST`。
    pub method: String,
    /// 完整 URL。
    pub url: String,
    /// 请求头（按顺序发送）。
    pub headers: Vec<(String, String)>,
    /// 请求体（`None` 表示无）。
    pub body: Option<Vec<u8>>,
    /// 超时。
    pub timeout_secs: u64,
    /// 响应体上限；超出即视为失败（基线用 `io.LimitReader` 截断，这里直接拒绝）。
    pub max_body_bytes: usize,
}

/// 一次 HTTP 响应。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpResponse {
    /// 状态码；传输层无法拿到状态码时为 0。
    pub status: u16,
    /// 响应体（已按上限截断）。
    pub body: Vec<u8>,
}

/// HTTP 传输层。
pub trait HttpTransport {
    /// 执行请求。
    ///
    /// # Errors
    /// 网络、进程或超时失败时返回错误描述。
    fn request(&self, request: &HttpRequest) -> Result<HttpResponse, String>;
}

/// 默认实现：调用系统 `curl`。
///
/// 之所以不用 Rust HTTP 依赖：额度查询是低频只读操作，`curl` 在桌面端一定存在，
/// 而且它自带 TLS 与证书处理。
#[derive(Clone, Debug, Default)]
pub struct CurlTransport {
    /// `curl` 可执行文件。
    pub binary: String,
}

impl CurlTransport {
    /// 用给定二进制构造。
    pub fn new(binary: &str) -> Self {
        Self {
            binary: binary.to_owned(),
        }
    }

    /// 生成 curl 参数（单独暴露便于测试）。
    pub fn args(request: &HttpRequest) -> Vec<String> {
        let mut args = vec![
            "--disable".to_owned(),
            "-sS".to_owned(),
            "--max-filesize".to_owned(),
            request.max_body_bytes.to_string(),
            "--max-time".to_owned(),
            request.timeout_secs.max(1).to_string(),
            "--write-out".to_owned(),
            "\\n%{http_code}".to_owned(),
            "-X".to_owned(),
            request.method.to_uppercase(),
        ];
        if request.body.is_none() {
            args.extend(["--header".to_owned(), "@-".to_owned()]);
        } else {
            for (name, value) in &request.headers {
                args.push("-H".to_owned());
                args.push(format!("{name}: {value}"));
            }
            args.push("--data-binary".to_owned());
            args.push("@-".to_owned());
        }
        args.push(request.url.clone());
        args
    }
}

impl HttpTransport for CurlTransport {
    fn request(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        let binary = if self.binary.trim().is_empty() {
            "curl"
        } else {
            self.binary.trim()
        };
        let mut command = Command::new(binary);
        command
            .args(Self::args(request))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // GET 的授权头与 POST 的凭据正文只经 stdin 传递。
        let payload = if let Some(body) = &request.body {
            body.clone()
        } else {
            let mut headers = Vec::new();
            for (name, value) in &request.headers {
                if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
                    return Err("invalid header".to_owned());
                }
                writeln!(&mut headers, "{name}: {value}").map_err(|e| e.to_string())?;
            }
            headers
        };
        command.stdin(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("{binary}: {error}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&payload);
        }
        let output = child
            .wait_with_output()
            .map_err(|error| format!("{binary}: {error}"))?;
        // `--write-out` 把状态码追加在最后一行。
        let combined = output.stdout;
        let split_at = combined
            .iter()
            .rposition(|byte| *byte == b'\n')
            .ok_or_else(|| "curl: missing status line".to_owned())?;
        let status_text = String::from_utf8_lossy(&combined[split_at + 1..])
            .trim()
            .to_owned();
        let status: u16 = status_text
            .parse()
            .map_err(|_| format!("curl: bad status {status_text}"))?;
        if status == 0 {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(if stderr.is_empty() {
                "curl: request failed".to_owned()
            } else {
                format!("curl: {stderr}")
            });
        }
        let mut body = combined[..split_at].to_vec();
        if body.len() > request.max_body_bytes {
            body.truncate(request.max_body_bytes);
        }
        Ok(HttpResponse { status, body })
    }
}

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

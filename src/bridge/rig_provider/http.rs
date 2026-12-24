//! Rig 的流式 HTTPS 适配。沿用工作站 curl，凭据、URL 和正文只通过标准输入传输。
use super::Failure;
use crate::net::outbound::{HttpRequest, post_config};
use rig_core::http_client::{
    BoxedStream, Bytes, Error, HttpClientExt, LazyBody, Method, MultipartForm, Request, Response,
    Result, StreamingResponse, Uri,
};
use std::process::Stdio;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdout, Command},
};

const MAX_WIRE: usize = 2 * 1024 * 1024;
const MAX_HEAD: usize = 16 * 1024;
pub(super) struct Transport(pub(super) Uri);

fn failed() -> Error {
    Error::Permanent("Rig transport unavailable".into())
}

fn exit_failure(code: Option<i32>) -> Error {
    if code == Some(28) {
        Error::transient(std::io::Error::from(std::io::ErrorKind::TimedOut))
    } else {
        failed()
    }
}

pub(super) fn classify(error: &Error) -> Failure {
    match error {
        Error::Transient(source)
            if source
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut) =>
        {
            Failure::Timeout
        }
        Error::Protocol(_) | Error::InvalidContentType(_) | Error::StreamEnded => Failure::Invalid,
        _ => Failure::Network,
    }
}

// curl 的 DNS、建连、超时、TLS 握手错误。计数缺失、非零或包含其他输出均拒绝重放。
fn before_post(code: Option<i32>, counters: &[u8]) -> bool {
    matches!(code, Some(6 | 7 | 28 | 35)) && counters == b"0:0"
}

// 只在收到首字节前允许重新建连。两次尝试共享外层推理截止时间和取消信号。
async fn connect(
    url: &str,
    protocol: &str,
    config: &[u8],
    buffer: &mut [u8],
) -> Result<(Child, ChildStdout, usize)> {
    let mut first = true;
    loop {
        let mut command = Command::new("/usr/bin/curl");
        command
            .env_clear()
            .args([
                "--disable",
                "--http1.1",
                "--silent",
                "--globoff",
                "--no-buffer",
                "--include",
                "--suppress-connect-headers",
                "--proto",
                protocol,
                "--write-out",
                "%{stderr}%{size_request}:%{size_upload}",
                "--connect-timeout",
                if first { "10" } else { "90" },
                "--max-time",
                "90",
                "--header",
                "Expect:",
                "--config",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|_| failed())?;
        let mut stdin = child.stdin.take().ok_or_else(failed)?;
        stdin
            .write_all(format!("url = \"{url}\"\n").as_bytes())
            .await
            .map_err(|_| failed())?;
        stdin.write_all(config).await.map_err(|_| failed())?;
        drop(stdin);
        let mut stdout = child.stdout.take().ok_or_else(failed)?;
        let n = stdout.read(buffer).await.map_err(|_| failed())?;
        if n > 0 {
            return Ok((child, stdout, n));
        }
        let code = child.wait().await.map_err(|_| failed())?.code();
        let mut counters = Vec::new();
        if first && let Some(stderr) = child.stderr.take() {
            stderr
                .take(4)
                .read_to_end(&mut counters)
                .await
                .map_err(|_| failed())?;
            if before_post(code, &counters) {
                first = false;
                continue;
            }
        }
        return Err(exit_failure(code));
    }
}

impl HttpClientExt for Transport {
    fn send(
        &self,
        _: Request<Bytes>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        std::future::ready(Err(failed()))
    }
    fn send_multipart(
        &self,
        _: Request<MultipartForm>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        std::future::ready(Err(failed()))
    }
    async fn send_streaming(&self, req: Request<Bytes>) -> Result<StreamingResponse> {
        let (parts, body) = req.into_parts();
        if parts.method != Method::POST
            || body.len() > MAX_WIRE
            || parts.uri.authority() != self.0.authority()
            || parts.uri.scheme() != self.0.scheme()
        {
            return Err(failed());
        }
        let headers = parts
            .headers
            .iter()
            .map(|(k, v)| Ok((k.to_string(), v.to_str().map_err(|_| failed())?.to_owned())))
            .collect::<Result<_>>()?;
        let config = post_config(
            &HttpRequest {
                headers,
                ..Default::default()
            },
            &body,
        )
        .map_err(|_| failed())?;
        let url = parts.uri.to_string();
        if url.contains(['"', '\\']) || url.chars().any(char::is_control) {
            return Err(failed());
        }
        let protocol = if cfg!(test) && parts.uri.scheme_str() == Some("http") {
            "=http"
        } else {
            "=https"
        };
        let mut buffer = vec![0; MAX_HEAD];
        let (child, mut stdout, mut filled) = connect(&url, protocol, &config, &mut buffer).await?;
        let (head, status, content_type) = loop {
            let mut headers = [httparse::EMPTY_HEADER; 64];
            let mut parsed = httparse::Response::new(&mut headers);
            if let httparse::Status::Complete(end) =
                parsed.parse(&buffer[..filled]).map_err(|_| failed())?
            {
                let status = parsed.code.ok_or_else(failed)?;
                if !(200..300).contains(&status) {
                    // 只保留 HTTP 状态。服务商正文和头可能含用户内容或账户标识。
                    return Err(Error::non_success_with_details(
                        rig_core::http_client::StatusCode::from_u16(status)
                            .map_err(|_| failed())?,
                        Default::default(),
                        String::new(),
                    ));
                }
                let kind = parsed
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case("content-type"))
                    .ok_or_else(failed)?;
                break (end, status, kind.value.to_vec());
            }
            if filled == MAX_HEAD {
                return Err(failed());
            }
            let n = stdout
                .read(&mut buffer[filled..])
                .await
                .map_err(|_| failed())?;
            if n == 0 {
                return Err(failed());
            }
            filled += n;
        };
        let initial = Bytes::copy_from_slice(&buffer[head..filled]);
        // 请求取消或解析报错时一并丢弃子进程。按消费速度读取，禁止无限积压 SSE。
        let stream: BoxedStream = Box::pin(futures_util::stream::try_unfold(
            (child, stdout, initial, MAX_WIRE),
            |(mut child, mut stdout, mut chunk, left)| async move {
                if chunk.is_empty() {
                    let mut bytes = vec![0; 8192];
                    let n = stdout.read(&mut bytes).await.map_err(|_| failed())?;
                    if n == 0 {
                        let status = child.wait().await.map_err(|_| failed())?;
                        if !status.success() {
                            return Err(exit_failure(status.code()));
                        }
                        return Ok(None);
                    }
                    bytes.truncate(n);
                    chunk = Bytes::from(bytes);
                }
                let left = left.checked_sub(chunk.len()).ok_or_else(failed)?;
                Ok(Some((chunk, (child, stdout, Bytes::new(), left))))
            },
        ));
        Ok(Response::builder()
            .status(status)
            .header("content-type", content_type)
            .body(stream)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_requires_positive_proof_of_no_request() {
        for code in [6, 7, 28, 35] {
            assert!(before_post(Some(code), b"0:0"));
            for counters in ["", "0", "0:1", "1:0", "0:00", "0:0\n"] {
                assert!(!before_post(Some(code), counters.as_bytes()));
            }
        }
        for code in [None, Some(0), Some(52), Some(56), Some(60)] {
            assert!(!before_post(code, b"0:0"));
        }
        let timeout = rig_core::ProviderError::from(exit_failure(Some(28)));
        assert_eq!(Failure::from(timeout), Failure::Timeout);
    }
}

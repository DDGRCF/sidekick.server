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

#[derive(Debug)]
struct LocalFailure(Failure);
impl std::fmt::Display for LocalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.notice())
    }
}
impl std::error::Error for LocalFailure {}
fn failed() -> Error {
    Error::permanent(LocalFailure(Failure::Config))
}
fn invalid() -> Error {
    Error::permanent(LocalFailure(Failure::Invalid))
}

fn exit_failure(code: Option<i32>) -> Error {
    // 只记录数字类别，不采集 curl 的诊断正文、请求或响应。
    eprintln!("rig transport curl_exit={}", code.unwrap_or(-1));
    match code {
        Some(6 | 7 | 35 | 52 | 55 | 56) => Error::transient("model transport interrupted"),
        Some(18) => Error::StreamEnded,
        Some(28) => Error::transient(std::io::Error::from(std::io::ErrorKind::TimedOut)),
        _ => failed(),
    }
}

pub(super) fn classify(error: &Error) -> Failure {
    match error {
        Error::Permanent(source) => source
            .downcast_ref::<LocalFailure>()
            .map_or(Failure::Config, |e| e.0),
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

// 每次只做一次传输。重试、退避、取消及总时限统一由模型调用层控制。
async fn connect(
    url: &str,
    protocol: &str,
    config: &[u8],
    buffer: &mut [u8],
) -> Result<(Child, ChildStdout, usize)> {
    let mut child = Command::new("/usr/bin/curl")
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
            "--connect-timeout",
            "10",
            "--max-time",
            "90",
            "--header",
            "Expect:",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failed())?;
    let mut stdin = child.stdin.take().ok_or_else(failed)?;
    let url_line = format!("url = \"{url}\"\n");
    let wrote =
        stdin.write_all(url_line.as_bytes()).await.is_ok() && stdin.write_all(config).await.is_ok();
    drop(stdin);
    let mut stdout = child.stdout.take().ok_or_else(failed)?;
    let n = stdout.read(buffer).await.map_err(Error::transient)?;
    if n == 0 {
        return Err(exit_failure(
            child.wait().await.map_err(|_| failed())?.code(),
        ));
    }
    if !wrote {
        return Err(failed());
    }
    Ok((child, stdout, n))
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
        if body.len() > MAX_WIRE {
            return Err(Error::permanent(LocalFailure(Failure::Request)));
        }
        if parts.method != Method::POST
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
                parsed.parse(&buffer[..filled]).map_err(|_| invalid())?
            {
                let status = parsed.code.ok_or_else(invalid)?;
                if !(200..300).contains(&status) {
                    // 只保留状态和重试时间。服务商正文和其他头可能含身份信息。
                    let mut hints = rig_core::http_client::HeaderMap::new();
                    for name in ["retry-after", "retry-after-ms"] {
                        if let Some(value) = parsed
                            .headers
                            .iter()
                            .find(|h| h.name.eq_ignore_ascii_case(name) && h.value.len() <= 128)
                            && let Ok(v) =
                                rig_core::http_client::HeaderValue::from_bytes(value.value)
                        {
                            hints.insert(name, v);
                        }
                    }
                    return Err(Error::non_success_with_details(
                        rig_core::http_client::StatusCode::from_u16(status)
                            .map_err(|_| failed())?,
                        hints,
                        String::new(),
                    ));
                }
                let kind = parsed
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case("content-type"))
                    .ok_or_else(invalid)?;
                break (end, status, kind.value.to_vec());
            }
            if filled == MAX_HEAD {
                return Err(invalid());
            }
            let n = stdout
                .read(&mut buffer[filled..])
                .await
                .map_err(Error::transient)?;
            if n == 0 {
                return Err(Error::StreamEnded);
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
                    let n = stdout.read(&mut bytes).await.map_err(Error::transient)?;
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
                let left = left.checked_sub(chunk.len()).ok_or_else(invalid)?;
                Ok(Some((chunk, (child, stdout, Bytes::new(), left))))
            },
        ));
        Ok(Response::builder()
            .status(status)
            .header("content-type", content_type)
            .body(stream)?)
    }
}

#[test]
fn interrupted_stream_is_not_a_connect_failure() {
    assert_eq!(classify(&exit_failure(Some(18))), Failure::Invalid);
    assert_eq!(classify(&exit_failure(Some(60))), Failure::Config);
}

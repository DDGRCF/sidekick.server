//! Rig 的流式 HTTPS 适配。沿用工作站 curl，凭据、URL 和正文只通过标准输入传输。
use crate::net::outbound::{HttpRequest, post_config};
use rig_core::http_client::{
    BoxedStream, Bytes, Error, HttpClientExt, LazyBody, Method, MultipartForm, Request, Response,
    Result, StreamingResponse, Uri,
};
use std::process::Stdio;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const MAX_WIRE: usize = 2 * 1024 * 1024;
const MAX_HEAD: usize = 16 * 1024;
pub(super) struct Transport(pub(super) Uri);

fn failed() -> Error {
    Error::Permanent("Rig transport unavailable".into())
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
        stdin
            .write_all(format!("url = \"{url}\"\n").as_bytes())
            .await
            .map_err(|_| failed())?;
        stdin.write_all(&config).await.map_err(|_| failed())?;
        drop(stdin);
        let mut stdout = child.stdout.take().ok_or_else(failed)?;
        let mut buffer = vec![0; MAX_HEAD];
        let mut filled = 0;
        let (head, status, content_type) = loop {
            let n = stdout
                .read(&mut buffer[filled..])
                .await
                .map_err(|_| failed())?;
            if n == 0 {
                return Err(failed());
            }
            filled += n;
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
                        if !child.wait().await.map_err(|_| failed())?.success() {
                            return Err(failed());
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

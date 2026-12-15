//! 极简 HTTP/1.1 请求解析与响应渲染。

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;

/// 解析后的请求头与路由信息（请求体由 [`HttpRequest::body`] 承载）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpRequest {
    /// 方法（`GET`、`POST`…）。
    pub method: String,
    /// 不含查询串的路径。
    pub path: String,
    /// 查询串（不含 `?`）。
    pub query: String,
    /// 头（键统一小写）。
    pub headers: BTreeMap<String, String>,
    /// 请求体。
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// 读取指定请求头（自动转小写）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// 解析查询串为键值对（不做百分号解码）。
    pub fn query_params(&self) -> Vec<(String, String)> {
        self.query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| match pair.split_once('=') {
                Some((key, value)) => (key.to_owned(), value.to_owned()),
                None => (pair.to_owned(), String::new()),
            })
            .collect()
    }

    /// 从原始字节解析（头部用 CRLF 分隔，第一行为 `METHOD TARGET VERSION`）。
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let split = raw.windows(4).position(|window| window == b"\r\n\r\n");
        let (head_bytes, body) = match split {
            Some(index) => (&raw[..index], raw[index + 4..].to_vec()),
            None => (raw, Vec::new()),
        };
        let head = std::str::from_utf8(head_bytes).ok()?;
        let mut lines = head.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split(' ');
        let method = parts.next()?.to_owned();
        let target = parts.next()?;
        let _version = parts.next()?;
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path.to_owned(), query.to_owned()),
            None => (target.to_owned(), String::new()),
        };
        let mut headers = BTreeMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let (name, value) = line.split_once(':')?;
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
        Some(Self {
            method,
            path,
            query,
            headers,
            body,
        })
    }
}

/// 响应状态与正文。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpResponse {
    /// 状态码。
    pub status: u16,
    /// 额外响应头（`Content-Type` 自动补）。
    pub headers: Vec<(String, String)>,
    /// 正文。
    pub body: Vec<u8>,
}

/// 状态码 → 原因短语。
pub fn status_text(status: u16) -> &'static str {
    match status {
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Unknown",
    }
}

impl HttpResponse {
    /// JSON 响应。
    ///
    /// # Errors
    /// 序列化失败时返回错误。
    pub fn json<T: serde::Serialize>(status: u16, value: &T) -> Result<Self, serde_json::Error> {
        Ok(Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: serde_json::to_vec(value)?,
        })
    }

    /// 纯文本响应。
    pub fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: vec![(
                "Content-Type".to_owned(),
                "text/plain; charset=utf-8".to_owned(),
            )],
            body: body.as_bytes().to_vec(),
        }
    }

    /// 渲染为线上字节。
    pub fn render(&self) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {} {}\r\n", self.status, status_text(self.status));
        let has_type = self
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
        for (name, value) in &self.headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        if !has_type && !self.body.is_empty() {
            out.push_str("Content-Type: application/octet-stream\r\n");
        }
        if self.status == 101 {
            out.push_str("\r\n");
            return out.into_bytes();
        }
        out.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        out.push_str("Connection: close\r\n\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

/// 从连接读取一个完整 HTTP 请求（按 `Content-Length` 读体）。
///
/// # Errors
/// 头部超限、连接异常时返回 `io::Error`。
pub fn read_request(stream: &mut TcpStream) -> io::Result<HttpRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before headers",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        if buffer.len() > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
    };
    let head = std::str::from_utf8(&buffer[..head_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8 headers"))?;
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    if content_length > 8 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP body too large",
        ));
    }
    while buffer.len() < head_end + content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    HttpRequest::parse(&buffer)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed request"))
}

/// 写出一个响应并刷新。
///
/// # Errors
/// 写入失败时返回 `io::Error`。
pub fn write_response(stream: &mut TcpStream, response: &HttpResponse) -> io::Result<()> {
    stream.write_all(&response.render())?;
    stream.flush()
}

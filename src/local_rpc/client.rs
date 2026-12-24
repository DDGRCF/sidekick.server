//! 控制客户端的有界单行传输。watch 首帧之后允许长时间空闲。
use super::{LocalError, MAX_REQUEST_LINE_BYTES, MAX_RESPONSE_LINE_BYTES};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub(crate) fn connect(path: &Path, request: &Value) -> Result<BufReader<UnixStream>, LocalError> {
    let mut data =
        serde_json::to_vec(request).map_err(|_| LocalError::invalid("invalid request"))?;
    data.push(b'\n');
    if data.len() > MAX_REQUEST_LINE_BYTES {
        return Err(LocalError::invalid("request line too large"));
    }
    let mut conn = UnixStream::connect(path)
        .map_err(|e| LocalError::unavailable(format!("connect bridge socket: {e}")))?;
    conn.set_write_timeout(Some(Duration::from_secs(10)))
        .and_then(|()| conn.set_read_timeout(Some(Duration::from_secs(60))))
        .and_then(|()| conn.write_all(&data))
        .map_err(|e| LocalError::unavailable(format!("write request: {e}")))?;
    Ok(BufReader::new(conn))
}

pub(crate) fn read_frame(reader: &mut impl BufRead) -> Result<Option<Value>, LocalError> {
    let mut line = Vec::new();
    let n = reader
        .take(MAX_RESPONSE_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| LocalError::unavailable(format!("read response: {e}")))?;
    if n == 0 {
        return Ok(None);
    }
    if n > MAX_RESPONSE_LINE_BYTES || !line.ends_with(b"\n") {
        return Err(LocalError::internal("oversized or incomplete response"));
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|_| LocalError::internal("invalid response"))
}

// 空闲时不占用轮询 CPU。下游关闭管道时也及时结束订阅，无须等下一条事件。
pub(crate) fn wait_for_event(reader: &BufReader<UnixStream>) -> Result<bool, LocalError> {
    use rustix::event::{PollFd, PollFlags, poll};
    if !reader.buffer().is_empty() {
        return Ok(true);
    }
    let stdout = std::io::stdout();
    let mut fds = [
        PollFd::new(reader.get_ref(), PollFlags::IN),
        PollFd::new(&stdout, PollFlags::empty()),
    ];
    loop {
        match poll(&mut fds, None) {
            Ok(_) => return Ok(fds[1].revents().is_empty()),
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return Err(LocalError::unavailable("watch disconnected")),
        }
    }
}

//! 本地附件传输。文件只由 CLI 打开，Bridge 只处理已有的媒体分块帧。
use super::{Fields, LocalError, Result};
use crate::bridge::media::{
    DEFAULT_MEDIA_CHUNK_BYTES, MAX_STREAM_MEDIA_BYTES, MAX_UPLOAD_MEDIA_BYTES, entry_sha_id,
};
use crate::frames::{GetMediaRequest, GetMediaResponse, UploadMediaRequest, UploadMediaResponse};
use crate::local_rpc::{ControlRequest, call_socket};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;

fn transfer(socket: &Path, cmd: &str, fields: &Fields, bytes: Vec<u8>) -> Result<Vec<u8>> {
    let request = ControlRequest {
        cmd: cmd.into(),
        id: fields
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        conv: fields
            .get("conv")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        chunk: STANDARD.encode(bytes),
        ..Default::default()
    };
    let response = call_socket(socket, &request)?;
    if !response.ok {
        return Err(match response.code.as_str() {
            "ERROR_CODE_NOT_FOUND" => LocalError::not_found(response.error),
            "ERROR_CODE_FORBIDDEN" => LocalError::forbidden(response.error),
            "ERROR_CODE_INVALID_ARGUMENT" => LocalError::invalid(response.error),
            "ERROR_CODE_INTERNAL" => LocalError::internal(response.error),
            "INVALID_ARGUMENT" | "ERROR_CODE_UNSUPPORTED" => {
                LocalError::unsupported("update Bridge for attachments")
            }
            _ => LocalError::unavailable(response.error),
        });
    }
    response
        .status
        .as_ref()
        .and_then(|status| status.get("chunk"))
        .and_then(Value::as_str)
        .and_then(|data| STANDARD.decode(data).ok())
        .ok_or_else(|| LocalError::internal("invalid media frame"))
}

pub(super) fn upload(socket: &Path, fields: &Fields) -> Result<Value> {
    let source = Path::new(fields["file"].as_str().unwrap_or_default());
    let filename = source
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| LocalError::invalid("filename required"))?;
    let path = source
        .canonicalize()
        .map_err(|_| LocalError::not_found("source file unavailable"))?;
    let mut file = crate::bridge::workspace_browse::open_regular(&path)
        .map_err(|_| LocalError::invalid("expected regular file"))?;
    let meta = file
        .metadata()
        .map_err(|_| LocalError::invalid("file unavailable"))?;
    if !(1..=MAX_UPLOAD_MEDIA_BYTES).contains(&meta.len()) {
        return Err(LocalError::invalid("expected 1 byte to 16 MiB"));
    }
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| LocalError::internal("upload id unavailable"))?;
    let mut chunk = UploadMediaRequest {
        upload_id: entry_sha_id(&nonce),
        session_id: fields["id"].as_str().unwrap_or_default().into(),
        total_size: meta.len(),
        filename: filename.into(),
        ..Default::default()
    };
    let mut digest = Sha256::new();
    loop {
        let size = (chunk.total_size - chunk.offset).min(DEFAULT_MEDIA_CHUNK_BYTES);
        chunk.data.resize(size as usize, 0);
        file.read_exact(&mut chunk.data)
            .map_err(|_| LocalError::invalid("file changed or unavailable"))?;
        digest.update(&chunk.data);
        let next = chunk.offset + size;
        chunk.eof = next == chunk.total_size;
        if chunk.eof {
            let current = file
                .metadata()
                .map_err(|_| LocalError::invalid("file unavailable"))?;
            if current.len() != meta.len() || current.modified().ok() != meta.modified().ok() {
                return Err(LocalError::invalid("source file changed"));
            }
            chunk.sha256_plain = digest.finalize_reset().to_vec();
        }
        let raw = transfer(socket, "media_upload", fields, chunk.encode())?;
        let ack = UploadMediaResponse::decode(&raw)
            .map_err(|_| LocalError::internal("invalid upload response"))?;
        if ack.upload_id != chunk.upload_id || ack.next_offset != next || ack.committed != chunk.eof
        {
            return Err(LocalError::internal("unexpected upload acknowledgement"));
        }
        if chunk.eof {
            if ack.sha256_plain != chunk.sha256_plain
                || !ack
                    .rel_path
                    .strip_prefix(".docklet/attachments/")
                    .is_some_and(|name| !name.is_empty() && !name.contains(['/', '\\', '\n', '\r']))
            {
                return Err(LocalError::internal("upload verification failed"));
            }
            return Ok(
                json!({"ok":true,"rel_path":ack.rel_path,"media_id":entry_sha_id(&ack.sha256_plain),"size_bytes":next}),
            );
        }
        chunk.offset = next;
    }
}

fn receive(socket: &Path, fields: &Fields, file: &mut std::fs::File) -> Result<u64> {
    let mut request = GetMediaRequest {
        media_id: fields["media_id"].as_str().unwrap_or_default().into(),
        offset: 0,
        limit: DEFAULT_MEDIA_CHUNK_BYTES as u32,
    };
    let mut digest = Sha256::new();
    let mut identity = None;
    loop {
        let raw = transfer(socket, "media_get", fields, request.encode())?;
        let part = GetMediaResponse::decode(&raw)
            .map_err(|_| LocalError::internal("invalid download response"))?;
        let next = request.offset + part.data.len() as u64;
        let signature = (part.total_size, part.sha256_plain.as_slice());
        if part.media_id != request.media_id
            || part.total_size > MAX_STREAM_MEDIA_BYTES
            || part.data.is_empty()
            || part.data.len() > request.limit as usize
            || part.next_offset != next
            || next > part.total_size
            || part.eof != (next == part.total_size)
            || part.sha256_plain.len() != 32
            || identity
                .as_ref()
                .is_some_and(|(size, hash): &(u64, Vec<u8>)| (*size, hash.as_slice()) != signature)
        {
            return Err(LocalError::internal("invalid or inconsistent media chunk"));
        }
        identity.get_or_insert_with(|| (part.total_size, part.sha256_plain.clone()));
        file.write_all(&part.data)
            .map_err(|_| LocalError::internal("cannot write download"))?;
        digest.update(&part.data);
        if part.eof {
            if digest.finalize()[..] != part.sha256_plain {
                return Err(LocalError::internal("download digest mismatch"));
            }
            return Ok(next);
        }
        request.offset = next;
    }
}

pub(super) fn download(socket: &Path, fields: &Fields) -> Result<Value> {
    let output = Path::new(fields["output"].as_str().unwrap_or_default());
    if output.file_name().is_none() || output.symlink_metadata().is_ok() {
        return Err(LocalError::invalid("output must be a new file"));
    }
    let (temp, mut file) = crate::atomic::staging_file(output)
        .map_err(|_| LocalError::internal("cannot create temporary download"))?;
    let result = receive(socket, fields, &mut file).and_then(|size| {
        file.sync_all()
            .and_then(|()| std::fs::hard_link(&temp, output))
            .map_err(|_| LocalError::internal("cannot publish download without overwriting"))?;
        Ok(json!({"ok":true,"size_bytes":size,"output":fields["output"]}))
    });
    let _ = std::fs::remove_file(temp);
    result
}

pub(super) fn list(frame: &mut Value) {
    let mut files = Vec::new();
    let mut last = 0;
    for message in frame["messages"].as_array().into_iter().flatten() {
        last = message["seq"].as_u64().unwrap_or(last);
        for part in message["parts"].as_array().into_iter().flatten() {
            if let Some(mut media) = part["media"].as_object().cloned() {
                media.remove("thumbnail");
                media.remove("path");
                media.insert("seq".into(), last.into());
                files.push(media);
            }
        }
    }
    *frame =
        json!({"ok":true,"attachments":files,"last_seq":last,"has_more":frame["has_more"]==true});
}

//! 单行 JSON 请求、响应与消息的双向转换。
use super::{
    ControlRequest, ControlResponse, Conversation, HistoryEntry, MediaKind, MediaPart, Message,
    Part, Role, Session, SessionActivity, SystemEventPart, TextPart, ThinkingPart, ToolCallPart,
    ToolCallStatus, ToolResultPart,
};

pub(super) fn parse_control_request(line: &str) -> Result<ControlRequest, String> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "request must be a JSON object".to_owned())?;
    Ok(ControlRequest {
        anchor: json_string(object, "anchor")?,
        server: json_string(object, "server")?,
        cmd: json_string(object, "cmd")?,
        id: json_string(object, "id")?,
        tool: json_string(object, "tool")?,
        cwd: json_string(object, "cwd")?,
        resume: json_string(object, "resume")?,
        instance: json_string(object, "instance")?,
        text: json_string(object, "text")?,
        submit: json_bool(object, "submit")?,
        keys: json_string_array(object, "keys")?,
        lines: json_i64(object, "lines")?,
        conv: json_string(object, "conv")?,
        after: json_u64(object, "after")?,
        limit: u32::try_from(json_u64(object, "limit")?)
            .map_err(|_| "field limit out of range".to_owned())?,
        chunk: json_string(object, "chunk")?,
        query: json_string(object, "query")?,
        ui: object.get("ui").cloned(),
        reply: object.get("reply").cloned(),
        psk: json_string(object, "psk")?,
    })
}

fn json_string(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<String, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("field {key} must be a string")),
    }
}

fn json_bool(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<bool, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("field {key} must be a boolean")),
    }
}

fn json_u64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<u64, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| format!("field {key} must be a non-negative integer")),
        Some(_) => Err(format!("field {key} must be a number")),
    }
}

fn json_i64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<i64, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| format!("field {key} must be an integer")),
        Some(_) => Err(format!("field {key} must be a number")),
    }
}

fn json_string_array(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Vec<String>, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => out.push(s.to_owned()),
                    None => return Err(format!("field {key} must contain strings")),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("field {key} must be an array")),
    }
}

pub(super) fn request_to_value(request: &ControlRequest) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    insert_str(&mut map, "anchor", &request.anchor);
    insert_str(&mut map, "server", &request.server);
    map.insert(
        "cmd".to_owned(),
        serde_json::Value::String(request.cmd.clone()),
    );
    insert_str(&mut map, "id", &request.id);
    insert_str(&mut map, "tool", &request.tool);
    insert_str(&mut map, "cwd", &request.cwd);
    insert_str(&mut map, "resume", &request.resume);
    insert_str(&mut map, "instance", &request.instance);
    insert_str(&mut map, "text", &request.text);
    if request.submit {
        map.insert("submit".to_owned(), serde_json::Value::Bool(true));
    }
    if !request.keys.is_empty() {
        map.insert(
            "keys".to_owned(),
            serde_json::Value::Array(
                request
                    .keys
                    .iter()
                    .map(|k| serde_json::Value::String(k.clone()))
                    .collect(),
            ),
        );
    }
    if request.lines != 0 {
        map.insert(
            "lines".to_owned(),
            serde_json::Value::Number(request.lines.into()),
        );
    }
    insert_str(&mut map, "conv", &request.conv);
    if request.after != 0 {
        map.insert(
            "after".to_owned(),
            serde_json::Value::Number(request.after.into()),
        );
    }
    if request.limit != 0 {
        map.insert(
            "limit".to_owned(),
            serde_json::Value::Number(request.limit.into()),
        );
    }
    insert_str(&mut map, "chunk", &request.chunk);
    insert_str(&mut map, "query", &request.query);
    if let Some(ui) = &request.ui {
        map.insert("ui".into(), ui.clone());
    }
    if let Some(reply) = &request.reply {
        map.insert("reply".into(), reply.clone());
    }
    insert_str(&mut map, "psk", &request.psk);
    serde_json::Value::Object(map)
}

fn insert_str(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: &str) {
    if !value.is_empty() {
        map.insert(key.to_owned(), serde_json::Value::String(value.to_owned()));
    }
}

pub(super) fn response_to_value(response: &ControlResponse) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("ok".to_owned(), serde_json::Value::Bool(response.ok));
    insert_str(&mut map, "code", &response.code);
    insert_str(&mut map, "error", &response.error);
    if !response.sessions.is_empty() {
        map.insert(
            "sessions".to_owned(),
            serde_json::Value::Array(response.sessions.iter().map(session_to_json).collect()),
        );
    }
    if let Some(session) = &response.session {
        map.insert("session".to_owned(), session_to_json(session));
    }
    insert_str(&mut map, "ansi", &response.ansi);
    if response.cols != 0 {
        map.insert(
            "cols".to_owned(),
            serde_json::Value::Number(response.cols.into()),
        );
    }
    if response.rows != 0 {
        map.insert(
            "rows".to_owned(),
            serde_json::Value::Number(response.rows.into()),
        );
    }
    if let Some(status) = &response.status {
        map.insert(
            "status".to_owned(),
            serde_json::Value::Object(status.clone()),
        );
    }
    if !response.messages.is_empty() {
        map.insert(
            "messages".to_owned(),
            serde_json::Value::Array(response.messages.iter().map(message_to_json).collect()),
        );
    }
    if !response.history.is_empty() {
        map.insert(
            "history".to_owned(),
            serde_json::Value::Array(response.history.iter().map(history_to_json).collect()),
        );
    }
    if response.has_more {
        map.insert("has_more".to_owned(), serde_json::Value::Bool(true));
    }
    if response.reset {
        map.insert("reset".to_owned(), serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(map)
}

pub(super) fn response_from_value(value: &serde_json::Value) -> Result<ControlResponse, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "response must be a JSON object".to_owned())?;
    let mut sessions = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("sessions") {
        for item in items {
            sessions.push(session_from_json(item)?);
        }
    }
    let session = match object.get("session") {
        None | Some(serde_json::Value::Null) => None,
        Some(item) => Some(session_from_json(item)?),
    };
    let mut messages = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("messages") {
        for item in items {
            messages.push(message_from_json(item)?);
        }
    }
    let mut history = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("history") {
        for item in items {
            history.push(history_from_json(item)?);
        }
    }
    let status = match object.get("status") {
        Some(serde_json::Value::Object(map)) => Some(map.clone()),
        _ => None,
    };
    Ok(ControlResponse {
        ok: object.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
        code: json_string(object, "code")?,
        error: json_string(object, "error")?,
        sessions,
        session,
        ansi: json_string(object, "ansi")?,
        cols: u32::try_from(json_u64(object, "cols")?).unwrap_or(0),
        rows: u32::try_from(json_u64(object, "rows")?).unwrap_or(0),
        status,
        messages,
        history,
        has_more: json_bool(object, "has_more")?,
        reset: json_bool(object, "reset")?,
    })
}

fn obj_str<'a>(object: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> &'a str {
    object.get(key).and_then(|v| v.as_str()).unwrap_or_default()
}

fn obj_u64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> u64 {
    object.get(key).and_then(|v| v.as_u64()).unwrap_or(0)
}

fn obj_i64(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> i64 {
    object.get(key).and_then(|v| v.as_i64()).unwrap_or(0)
}

fn obj_bool(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    object.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn put_str(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: &str) {
    insert_str(map, key, value);
}

fn put_u64(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: u64) {
    if value != 0 {
        map.insert(key.to_owned(), serde_json::Value::Number(value.into()));
    }
}

fn put_i64(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: i64) {
    if value != 0 {
        map.insert(key.to_owned(), serde_json::Value::Number(value.into()));
    }
}

fn put_bool(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: bool) {
    if value {
        map.insert(key.to_owned(), serde_json::Value::Bool(true));
    }
}

fn put_enum(map: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: i32) {
    if value != 0 {
        map.insert(key.to_owned(), serde_json::Value::Number(value.into()));
    }
}

fn conversation_to_json(conversation: &Conversation) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "id", &conversation.id);
    put_str(&mut map, "provider", &conversation.provider);
    put_bool(&mut map, "resumable", conversation.resumable);
    serde_json::Value::Object(map)
}

fn conversation_from_json(value: &serde_json::Value) -> Option<Box<Conversation>> {
    let object = value.as_object()?;
    Some(Box::new(Conversation {
        id: obj_str(object, "id").to_owned(),
        provider: obj_str(object, "provider").to_owned(),
        resumable: obj_bool(object, "resumable"),
    }))
}

/// Session 的 JSON 形状与基线 Go 结构体 json tag 对齐（蛇形键、省略零值）。
pub fn session_to_json(session: &Session) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "id", &session.id);
    put_str(&mut map, "tool", &session.tool);
    put_str(&mut map, "cwd", &session.cwd);
    put_str(&mut map, "instance_id", &session.instance_id);
    put_str(&mut map, "title", &session.title);
    if let Some(conversation) = &session.conversation {
        map.insert(
            "conversation".to_owned(),
            conversation_to_json(conversation),
        );
    }
    put_enum(&mut map, "backend", session.backend.value());
    put_bool(&mut map, "live", session.live);
    put_bool(&mut map, "attached_locally", session.attached_locally);
    put_i64(
        &mut map,
        "last_activity_unix_ms",
        session.last_activity_unix_ms,
    );
    put_enum(&mut map, "activity", session.activity.value());
    put_str(&mut map, "status_text", &session.status_text);
    put_i64(
        &mut map,
        "activity_since_unix_ms",
        session.activity_since_unix_ms,
    );
    put_str(&mut map, "last_reply_preview", &session.last_reply_preview);
    serde_json::Value::Object(map)
}

fn session_from_json(value: &serde_json::Value) -> Result<Session, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "session must be an object".to_owned())?;
    Ok(Session {
        id: obj_str(object, "id").to_owned(),
        tool: obj_str(object, "tool").to_owned(),
        cwd: obj_str(object, "cwd").to_owned(),
        instance_id: obj_str(object, "instance_id").to_owned(),
        title: obj_str(object, "title").to_owned(),
        conversation: object.get("conversation").and_then(conversation_from_json),
        backend: crate::frames::Backend::from_value(obj_i64(object, "backend") as i32),
        live: obj_bool(object, "live"),
        attached_locally: obj_bool(object, "attached_locally"),
        last_activity_unix_ms: obj_i64(object, "last_activity_unix_ms"),
        activity: SessionActivity::from_value(obj_i64(object, "activity") as i32),
        status_text: obj_str(object, "status_text").to_owned(),
        activity_since_unix_ms: obj_i64(object, "activity_since_unix_ms"),
        last_reply_preview: obj_str(object, "last_reply_preview").to_owned(),
    })
}

fn text_part_to_json(text: &str) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "text", text);
    serde_json::Value::Object(map)
}

fn part_to_json(part: &Part) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    match part {
        Part::Empty => {}
        Part::Text(text) => {
            map.insert("text".to_owned(), text_part_to_json(&text.text));
        }
        Part::Thinking(text) => {
            map.insert("thinking".to_owned(), text_part_to_json(&text.text));
        }
        Part::ToolCall(call) => {
            let mut inner = serde_json::Map::new();
            put_str(&mut inner, "call_id", &call.call_id);
            put_str(&mut inner, "name", &call.name);
            put_str(&mut inner, "input_json", &call.input_json);
            put_enum(&mut inner, "status", call.status.value());
            map.insert("tool_call".to_owned(), serde_json::Value::Object(inner));
        }
        Part::ToolResult(result) => {
            let mut inner = serde_json::Map::new();
            put_str(&mut inner, "call_id", &result.call_id);
            put_str(&mut inner, "output", &result.output);
            put_bool(&mut inner, "is_error", result.is_error);
            put_bool(&mut inner, "truncated", result.truncated);
            map.insert("tool_result".to_owned(), serde_json::Value::Object(inner));
        }
        Part::Media(media) => {
            map.insert("media".to_owned(), media_to_json(media));
        }
        Part::SystemEvent(event) => {
            map.insert("system_event".to_owned(), system_event_to_json(event));
        }
    }
    serde_json::Value::Object(map)
}

fn media_to_json(media: &MediaPart) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "media_id", &media.media_id);
    put_enum(&mut map, "kind", media.kind.value());
    put_str(&mut map, "mime_type", &media.mime_type);
    put_str(&mut map, "filename", &media.filename);
    put_u64(&mut map, "size_bytes", media.size_bytes);
    if media.width != 0 {
        map.insert(
            "width".to_owned(),
            serde_json::Value::Number(media.width.into()),
        );
    }
    if media.height != 0 {
        map.insert(
            "height".to_owned(),
            serde_json::Value::Number(media.height.into()),
        );
    }
    put_u64(&mut map, "duration_ms", media.duration_ms);
    if !media.sha256_plain.is_empty() {
        map.insert(
            "sha256_plain".to_owned(),
            serde_json::Value::String(base64_encode(&media.sha256_plain)),
        );
    }
    if !media.thumbnail.is_empty() {
        map.insert(
            "thumbnail".to_owned(),
            serde_json::Value::String(base64_encode(&media.thumbnail)),
        );
    }
    put_str(&mut map, "path", &media.path);
    serde_json::Value::Object(map)
}

fn system_event_to_json(event: &SystemEventPart) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_str(&mut map, "kind", &event.kind);
    put_str(&mut map, "title", &event.title);
    put_str(&mut map, "detail", &event.detail);
    put_bool(&mut map, "is_error", event.is_error);
    serde_json::Value::Object(map)
}

/// Message 的 JSON 形状与基线 Go 结构体 json tag 对齐；Part 为单键对象。
pub fn message_to_json(message: &Message) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    put_u64(&mut map, "seq", message.seq);
    put_str(&mut map, "id", &message.id);
    put_enum(&mut map, "role", message.role.value());
    if !message.parts.is_empty() {
        map.insert(
            "parts".to_owned(),
            serde_json::Value::Array(message.parts.iter().map(part_to_json).collect()),
        );
    }
    put_i64(&mut map, "created_unix_ms", message.created_unix_ms);
    put_str(&mut map, "model", &message.model);
    put_str(&mut map, "conversation_id", &message.conversation_id);
    serde_json::Value::Object(map)
}

fn part_from_json(value: &serde_json::Value) -> Option<Part> {
    let object = value.as_object()?;
    if let Some(inner) = object.get("text").and_then(|v| v.as_object()) {
        return Some(Part::Text(TextPart {
            text: obj_str(inner, "text").to_owned(),
        }));
    }
    if let Some(inner) = object.get("thinking").and_then(|v| v.as_object()) {
        return Some(Part::Thinking(ThinkingPart {
            text: obj_str(inner, "text").to_owned(),
        }));
    }
    if let Some(inner) = object.get("tool_call").and_then(|v| v.as_object()) {
        return Some(Part::ToolCall(ToolCallPart {
            call_id: obj_str(inner, "call_id").to_owned(),
            name: obj_str(inner, "name").to_owned(),
            input_json: obj_str(inner, "input_json").to_owned(),
            status: ToolCallStatus::from_value(obj_i64(inner, "status") as i32),
        }));
    }
    if let Some(inner) = object.get("tool_result").and_then(|v| v.as_object()) {
        return Some(Part::ToolResult(ToolResultPart {
            call_id: obj_str(inner, "call_id").to_owned(),
            output: obj_str(inner, "output").to_owned(),
            is_error: obj_bool(inner, "is_error"),
            truncated: obj_bool(inner, "truncated"),
        }));
    }
    if let Some(inner) = object.get("media").and_then(|v| v.as_object()) {
        return Some(Part::Media(MediaPart {
            media_id: obj_str(inner, "media_id").to_owned(),
            kind: MediaKind::from_value(obj_i64(inner, "kind") as i32),
            mime_type: obj_str(inner, "mime_type").to_owned(),
            filename: obj_str(inner, "filename").to_owned(),
            size_bytes: obj_u64(inner, "size_bytes"),
            width: u32::try_from(obj_u64(inner, "width")).unwrap_or(0),
            height: u32::try_from(obj_u64(inner, "height")).unwrap_or(0),
            duration_ms: obj_u64(inner, "duration_ms"),
            sha256_plain: bytes_from_json(inner.get("sha256_plain")),
            thumbnail: bytes_from_json(inner.get("thumbnail")),
            path: obj_str(inner, "path").to_owned(),
        }));
    }
    if let Some(inner) = object.get("system_event").and_then(|v| v.as_object()) {
        return Some(Part::SystemEvent(SystemEventPart {
            kind: obj_str(inner, "kind").to_owned(),
            title: obj_str(inner, "title").to_owned(),
            detail: obj_str(inner, "detail").to_owned(),
            is_error: obj_bool(inner, "is_error"),
        }));
    }
    None
}

fn message_from_json(value: &serde_json::Value) -> Result<Message, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "message must be an object".to_owned())?;
    let mut parts = Vec::new();
    if let Some(serde_json::Value::Array(items)) = object.get("parts") {
        for item in items {
            if let Some(part) = part_from_json(item) {
                parts.push(part);
            }
        }
    }
    Ok(Message {
        seq: obj_u64(object, "seq"),
        id: obj_str(object, "id").to_owned(),
        role: Role::from_value(obj_i64(object, "role") as i32),
        parts,
        created_unix_ms: obj_i64(object, "created_unix_ms"),
        model: obj_str(object, "model").to_owned(),
        conversation_id: obj_str(object, "conversation_id").to_owned(),
    })
}

fn history_to_json(entry: &HistoryEntry) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(conversation) = &entry.conversation {
        map.insert(
            "conversation".to_owned(),
            conversation_to_json(conversation),
        );
    }
    put_str(&mut map, "tool", &entry.tool);
    put_str(&mut map, "cwd", &entry.cwd);
    put_str(&mut map, "title", &entry.title);
    put_i64(&mut map, "created_unix_ms", entry.created_unix_ms);
    put_i64(&mut map, "updated_unix_ms", entry.updated_unix_ms);
    if entry.message_count != 0 {
        map.insert(
            "message_count".to_owned(),
            serde_json::Value::Number(entry.message_count.into()),
        );
    }
    put_str(&mut map, "parent_id", &entry.parent_id);
    if entry.relation.value() != 0 {
        map.insert("relation".into(), entry.relation.value().into());
    }
    put_str(&mut map, "preview", &entry.preview);
    put_str(&mut map, "session_id", &entry.session_id);
    serde_json::Value::Object(map)
}

fn history_from_json(value: &serde_json::Value) -> Result<HistoryEntry, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "history entry must be an object".to_owned())?;
    Ok(HistoryEntry {
        parent_id: obj_str(object, "parent_id").to_owned(),
        relation: crate::frames::HistoryRelation::from_value(
            i32::try_from(obj_i64(object, "relation")).unwrap_or_default(),
        ),
        conversation: object.get("conversation").and_then(conversation_from_json),
        tool: obj_str(object, "tool").to_owned(),
        cwd: obj_str(object, "cwd").to_owned(),
        title: obj_str(object, "title").to_owned(),
        created_unix_ms: obj_i64(object, "created_unix_ms"),
        updated_unix_ms: obj_i64(object, "updated_unix_ms"),
        message_count: u32::try_from(obj_u64(object, "message_count")).unwrap_or(0),
        preview: obj_str(object, "preview").to_owned(),
        session_id: obj_str(object, "session_id").to_owned(),
    })
}

fn bytes_from_json(value: Option<&serde_json::Value>) -> Vec<u8> {
    match value {
        Some(serde_json::Value::String(s)) => base64_decode(s).unwrap_or_default(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect(),
        _ => Vec::new(),
    }
}

const BASE64_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64_ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(BASE64_ALPHABET[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            BASE64_ALPHABET[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64_ALPHABET[triple as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(byte - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let mut vals = [0u32; 4];
        let mut pad = 0usize;
        for (i, byte) in chunk.iter().enumerate() {
            if *byte == b'=' {
                pad += 1;
            } else {
                vals[i] = value(*byte)?;
            }
        }
        let triple = (vals[0] << 18) | (vals[1] << 12) | (vals[2] << 6) | vals[3];
        out.push((triple >> 16) as u8);
        if pad < 2 {
            out.push((triple >> 8) as u8);
        }
        if pad < 1 {
            out.push(triple as u8);
        }
    }
    Some(out)
}

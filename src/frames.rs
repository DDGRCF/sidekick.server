//! V3 帧类型与 protobuf wire 编解码（生成文件，勿手工编辑生成区）。
//!
//! 由 `examples/gen_frames.rs` 从 `proto/sidekick/v1/remote.proto` 生成：
//! 运行受限的 `make gen-frames` 重新生成。标准库实现 proto3 线格式，
//! 与 Go 基线 `proto.Marshal` 的字段号、packed 重复、oneof 存在性一致；
//! 未知字段跳过、未知枚举保留数值。生成区代码不使用任何 lint 豁免。
//!
//! 校验入口见 [`Frame::validate_v3`](crate::frames::Frame::validate_v3)：V3 身份字段缺失时显式拒绝。

use std::error::Error as StdError;
use std::fmt;

/// 编解码错误。接口边界把这些错误转换成协议 Error 帧或本地 RPC 错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    /// 输入在声明完整前结束。
    Truncated,
    /// varint 超出 64 位或超过 10 字节。
    VarintOverflow,
    /// 不支持的 wire type（含 group）。
    InvalidWireType(u32),
    /// 已知字段 wire type 与 proto 定义不符。
    WrongWireType {
        /// proto 字段号。
        field: u32,
        /// 期望的 wire type。
        expected: u32,
        /// 实际的 wire type。
        actual: u32,
    },
    /// 字符串字段不是合法 UTF-8。
    InvalidUtf8,
    /// LEN 长度超出剩余字节。
    InvalidLength,
    /// 字段号为 0（非法 tag）。
    InvalidFieldNumber(u32),
    /// tag 的字段号超过 protobuf 上限 2^29-1（携带未截断的原始值）。
    FieldNumberOverflow(u64),
    /// 同一互斥字段出现多次。
    DuplicateChoice,
    /// Frame.version 不是 PROTOCOL_VERSION_3（携带实际数值）。
    VersionNotV3(i32),
    /// SessionEvent / Subscribe 缺 session_id。
    SessionIdMissing,
    /// SessionEvent 缺 event_seq。
    EventSeqMissing,
    /// Message 缺 conversation_id。
    ConversationIdMissing,
    /// Message 缺 seq。
    MessageSeqMissing,
    /// StreamingDraft 缺 turn_id。
    DraftTurnMissing,
    /// StreamingDraft 缺 revision。
    DraftRevisionMissing,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "truncated protobuf input"),
            Self::VarintOverflow => write!(f, "varint overflow"),
            Self::InvalidWireType(wire) => write!(f, "invalid wire type {wire}"),
            Self::WrongWireType {
                field,
                expected,
                actual,
            } => write!(
                f,
                "wrong wire type for field {field}: expected {expected}, got {actual}"
            ),
            Self::InvalidUtf8 => write!(f, "string field is not valid UTF-8"),
            Self::InvalidLength => write!(f, "length exceeds remaining input"),
            Self::InvalidFieldNumber(field) => write!(f, "invalid field number {field}"),
            Self::FieldNumberOverflow(field) => {
                write!(f, "field number {field} exceeds protobuf maximum")
            }
            Self::DuplicateChoice => write!(f, "multiple values for oneof"),
            Self::VersionNotV3(value) => write!(f, "protocol version {value} is not V3"),
            Self::SessionIdMissing => write!(f, "session_id is required"),
            Self::EventSeqMissing => write!(f, "event_seq is required"),
            Self::ConversationIdMissing => write!(f, "message conversation_id is required"),
            Self::MessageSeqMissing => write!(f, "message seq is required"),
            Self::DraftTurnMissing => write!(f, "streaming draft turn_id is required"),
            Self::DraftRevisionMissing => write!(f, "streaming draft revision is required"),
        }
    }
}

impl StdError for CodecError {}

/// 解码中间的字段值视图（借用输入）。
#[derive(Clone, Copy, Debug)]
enum FieldValue<'a> {
    /// wire type 0
    Varint(u64),
    /// wire type 2
    Len(&'a [u8]),
    /// wire type 1
    Fixed64(u64),
    /// wire type 5（payload 不参与本协议任何字段，仅用于跳过未知字段）
    Fixed32,
}

impl FieldValue<'_> {
    fn wire_type(self) -> u32 {
        match self {
            Self::Varint(_) => 0,
            Self::Fixed64(_) => 1,
            Self::Len(_) => 2,
            Self::Fixed32 => 5,
        }
    }
}

fn wrong_wire_type(field: u32, expected: u32, value: FieldValue<'_>) -> CodecError {
    CodecError::WrongWireType {
        field,
        expected,
        actual: value.wire_type(),
    }
}

// 同一份字段逻辑负责计数和编码。计数器不构造载荷，写入时直接在父缓冲区回填长度。
trait WireOutput: Sized {
    fn push(&mut self, byte: u8);
    fn extend_from_slice(&mut self, data: &[u8]);
    fn nested(&mut self, field: u32, emit: impl FnOnce(&mut Self));
}

impl WireOutput for usize {
    fn push(&mut self, _: u8) {
        *self += 1;
    }
    fn extend_from_slice(&mut self, data: &[u8]) {
        *self += data.len();
    }
    fn nested(&mut self, field: u32, emit: impl FnOnce(&mut Self)) {
        encode_tag(self, field, 2);
        let mut size = 0;
        emit(&mut size);
        encode_varint(self, size as u64);
        *self += size;
    }
}

impl WireOutput for Vec<u8> {
    fn push(&mut self, byte: u8) {
        Vec::push(self, byte);
    }
    fn extend_from_slice(&mut self, data: &[u8]) {
        Vec::extend_from_slice(self, data);
    }
    fn nested(&mut self, field: u32, emit: impl FnOnce(&mut Self)) {
        encode_tag(self, field, 2);
        let prefix = self.len();
        self.push(0);
        emit(self);
        let end = self.len();
        let mut size = end - prefix - 1;
        let extra = (usize::BITS - size.leading_zeros()).saturating_sub(1) as usize / 7;
        if extra > 0 {
            self.resize(end + extra, 0);
            self.copy_within(prefix + 1..end, prefix + 1 + extra);
        }
        for byte in &mut self[prefix..prefix + extra] {
            *byte = (size as u8 & 0x7f) | 0x80;
            size >>= 7;
        }
        self[prefix + extra] = size as u8;
    }
}

fn encode_varint(out: &mut impl WireOutput, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn read_varint(bytes: &[u8], mut pos: usize) -> Result<(u64, usize), CodecError> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    for _ in 0..10 {
        let byte = *bytes.get(pos).ok_or(CodecError::Truncated)?;
        pos += 1;
        if shift == 63 && (byte & 0x7e) != 0 {
            return Err(CodecError::VarintOverflow);
        }
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok((result, pos));
        }
        shift += 7;
        if shift >= 64 {
            return Err(CodecError::VarintOverflow);
        }
    }
    Err(CodecError::VarintOverflow)
}

/// protobuf 允许的最大字段号（2^29-1），超出说明 tag 已被截断，必须拒绝。
const MAX_FIELD_NUMBER: u32 = 536_870_911;

fn encode_tag(out: &mut impl WireOutput, field_number: u32, wire_type: u32) {
    encode_varint(out, (u64::from(field_number) << 3) | u64::from(wire_type));
}

fn put_len_field(out: &mut impl WireOutput, field_number: u32, bytes: &[u8]) {
    encode_tag(out, field_number, 2);
    encode_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn decode_fields(
    bytes: &[u8],
    mut visit: impl FnMut(u32, FieldValue<'_>) -> Result<(), CodecError>,
) -> Result<(), CodecError> {
    let mut pos = 0usize;
    while pos < bytes.len() {
        let (tag, next) = read_varint(bytes, pos)?;
        pos = next;
        let raw_field = tag >> 3;
        let wire_type = (tag & 0x7) as u32;
        if raw_field > u64::from(MAX_FIELD_NUMBER) {
            return Err(CodecError::FieldNumberOverflow(raw_field));
        }
        let field_number = raw_field as u32;
        if field_number == 0 {
            return Err(CodecError::InvalidFieldNumber(field_number));
        }
        match wire_type {
            0 => {
                let (value, next) = read_varint(bytes, pos)?;
                pos = next;
                visit(field_number, FieldValue::Varint(value))?;
            }
            1 => {
                let end = pos.checked_add(8).ok_or(CodecError::InvalidLength)?;
                let slice = bytes.get(pos..end).ok_or(CodecError::Truncated)?;
                let mut raw = [0u8; 8];
                raw.copy_from_slice(slice);
                visit(field_number, FieldValue::Fixed64(u64::from_le_bytes(raw)))?;
                pos = end;
            }
            5 => {
                let end = pos.checked_add(4).ok_or(CodecError::InvalidLength)?;
                bytes.get(pos..end).ok_or(CodecError::Truncated)?;
                visit(field_number, FieldValue::Fixed32)?;
                pos = end;
            }
            2 => {
                let (len, next) = read_varint(bytes, pos)?;
                pos = next;
                let len = usize::try_from(len).map_err(|_| CodecError::InvalidLength)?;
                let end = pos.checked_add(len).ok_or(CodecError::InvalidLength)?;
                let slice = bytes.get(pos..end).ok_or(CodecError::Truncated)?;
                visit(field_number, FieldValue::Len(slice))?;
                pos = end;
            }
            other => return Err(CodecError::InvalidWireType(other)),
        }
    }
    Ok(())
}

fn decode_string(bytes: &[u8]) -> Result<String, CodecError> {
    String::from_utf8(bytes.to_vec()).map_err(|_| CodecError::InvalidUtf8)
}

// ===================== 生成区开始（勿手工编辑） =====================

/// Proto 枚举 `ProtocolVersion`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProtocolVersion {
    /// PROTOCOL_VERSION_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// PROTOCOL_VERSION_1 = 1。
    V1,
    /// PROTOCOL_VERSION_2 = 2。
    V2,
    /// PROTOCOL_VERSION_3 = 3。
    V3,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl ProtocolVersion {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::V1 => 1,
            Self::V2 => 2,
            Self::V3 => 3,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::V1,
            2 => Self::V2,
            3 => Self::V3,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `ErrorCode`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// ERROR_CODE_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// ERROR_CODE_INVALID_ARGUMENT = 1。
    InvalidArgument,
    /// ERROR_CODE_NOT_FOUND = 2。
    NotFound,
    /// ERROR_CODE_FORBIDDEN = 3。
    Forbidden,
    /// ERROR_CODE_UNAVAILABLE = 4。
    Unavailable,
    /// ERROR_CODE_UNSUPPORTED = 5。
    Unsupported,
    /// ERROR_CODE_INTERNAL = 6。
    Internal,
    /// ERROR_CODE_TIMED_OUT = 7。
    TimedOut,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl ErrorCode {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::InvalidArgument => 1,
            Self::NotFound => 2,
            Self::Forbidden => 3,
            Self::Unavailable => 4,
            Self::Unsupported => 5,
            Self::Internal => 6,
            Self::TimedOut => 7,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::InvalidArgument,
            2 => Self::NotFound,
            3 => Self::Forbidden,
            4 => Self::Unavailable,
            5 => Self::Unsupported,
            6 => Self::Internal,
            7 => Self::TimedOut,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `Backend`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Backend {
    /// BACKEND_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// BACKEND_TMUX = 1。
    Tmux,
    /// BACKEND_ZELLIJ = 2。
    Zellij,
    /// BACKEND_RPC = 3。
    Rpc,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl Backend {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Tmux => 1,
            Self::Zellij => 2,
            Self::Rpc => 3,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Tmux,
            2 => Self::Zellij,
            3 => Self::Rpc,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `SessionActivity`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SessionActivity {
    /// SESSION_ACTIVITY_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// SESSION_ACTIVITY_IDLE = 1。
    Idle,
    /// SESSION_ACTIVITY_WORKING = 2。
    Working,
    /// SESSION_ACTIVITY_WAITING_APPROVAL = 3。
    WaitingApproval,
    /// SESSION_ACTIVITY_WAITING_INPUT = 4。
    WaitingInput,
    /// SESSION_ACTIVITY_ERROR = 5。
    Error,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl SessionActivity {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Idle => 1,
            Self::Working => 2,
            Self::WaitingApproval => 3,
            Self::WaitingInput => 4,
            Self::Error => 5,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Idle,
            2 => Self::Working,
            3 => Self::WaitingApproval,
            4 => Self::WaitingInput,
            5 => Self::Error,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `HistoryRelation`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HistoryRelation {
    /// HISTORY_RELATION_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// HISTORY_RELATION_SUBAGENT = 1。
    Subagent,
    /// HISTORY_RELATION_FORK = 2。
    Fork,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl HistoryRelation {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Subagent => 1,
            Self::Fork => 2,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Subagent,
            2 => Self::Fork,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `Role`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Role {
    /// ROLE_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// ROLE_USER = 1。
    User,
    /// ROLE_ASSISTANT = 2。
    Assistant,
    /// ROLE_SYSTEM = 3。
    System,
    /// ROLE_TOOL = 4。
    Tool,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl Role {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::User => 1,
            Self::Assistant => 2,
            Self::System => 3,
            Self::Tool => 4,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::User,
            2 => Self::Assistant,
            3 => Self::System,
            4 => Self::Tool,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `ToolCallStatus`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ToolCallStatus {
    /// TOOL_CALL_STATUS_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// TOOL_CALL_STATUS_PENDING = 1。
    Pending,
    /// TOOL_CALL_STATUS_RUNNING = 2。
    Running,
    /// TOOL_CALL_STATUS_COMPLETED = 3。
    Completed,
    /// TOOL_CALL_STATUS_FAILED = 4。
    Failed,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl ToolCallStatus {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Pending => 1,
            Self::Running => 2,
            Self::Completed => 3,
            Self::Failed => 4,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Pending,
            2 => Self::Running,
            3 => Self::Completed,
            4 => Self::Failed,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `MediaKind`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MediaKind {
    /// MEDIA_KIND_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// MEDIA_KIND_IMAGE = 1。
    Image,
    /// MEDIA_KIND_VIDEO = 2。
    Video,
    /// MEDIA_KIND_AUDIO = 3。
    Audio,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl MediaKind {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Image => 1,
            Self::Video => 2,
            Self::Audio => 3,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Image,
            2 => Self::Video,
            3 => Self::Audio,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `ResetReason`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ResetReason {
    /// RESET_REASON_NONE = 0。
    #[default]
    None,
    /// RESET_REASON_CURSOR_AHEAD = 1。
    CursorAhead,
    /// RESET_REASON_HISTORY_REWRITE = 2。
    HistoryRewrite,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl ResetReason {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::None => 0,
            Self::CursorAhead => 1,
            Self::HistoryRewrite => 2,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::None,
            1 => Self::CursorAhead,
            2 => Self::HistoryRewrite,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `Stream`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Stream {
    /// STREAM_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// STREAM_MESSAGES = 1。
    Messages,
    /// STREAM_SCREEN = 2。
    Screen,
    /// STREAM_NOTIFY = 3。
    Notify,
    /// STREAM_PTY = 4。
    Pty,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl Stream {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Messages => 1,
            Self::Screen => 2,
            Self::Notify => 3,
            Self::Pty => 4,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Messages,
            2 => Self::Screen,
            3 => Self::Notify,
            4 => Self::Pty,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `Key`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Key {
    /// KEY_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// KEY_ENTER = 1。
    Enter,
    /// KEY_ESCAPE = 2。
    Escape,
    /// KEY_TAB = 3。
    Tab,
    /// KEY_SHIFT_TAB = 4。
    ShiftTab,
    /// KEY_BACKSPACE = 5。
    Backspace,
    /// KEY_UP = 6。
    Up,
    /// KEY_DOWN = 7。
    Down,
    /// KEY_LEFT = 8。
    Left,
    /// KEY_RIGHT = 9。
    Right,
    /// KEY_CTRL_C = 10。
    CtrlC,
    /// KEY_CTRL_D = 11。
    CtrlD,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl Key {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Enter => 1,
            Self::Escape => 2,
            Self::Tab => 3,
            Self::ShiftTab => 4,
            Self::Backspace => 5,
            Self::Up => 6,
            Self::Down => 7,
            Self::Left => 8,
            Self::Right => 9,
            Self::CtrlC => 10,
            Self::CtrlD => 11,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Enter,
            2 => Self::Escape,
            3 => Self::Tab,
            4 => Self::ShiftTab,
            5 => Self::Backspace,
            6 => Self::Up,
            7 => Self::Down,
            8 => Self::Left,
            9 => Self::Right,
            10 => Self::CtrlC,
            11 => Self::CtrlD,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `PresenceSource`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PresenceSource {
    /// PRESENCE_SOURCE_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// PRESENCE_SOURCE_LOCAL = 1。
    Local,
    /// PRESENCE_SOURCE_REMOTE = 2。
    Remote,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl PresenceSource {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Local => 1,
            Self::Remote => 2,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Local,
            2 => Self::Remote,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `SlashCommandSource`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SlashCommandSource {
    /// SLASH_COMMAND_SOURCE_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// SLASH_COMMAND_SOURCE_BUILTIN = 1。
    Builtin,
    /// SLASH_COMMAND_SOURCE_SKILL = 2。
    Skill,
    /// SLASH_COMMAND_SOURCE_PROJECT = 3。
    Project,
    /// SLASH_COMMAND_SOURCE_USER = 4。
    User,
    /// SLASH_COMMAND_SOURCE_PLUGIN = 5。
    Plugin,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl SlashCommandSource {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Builtin => 1,
            Self::Skill => 2,
            Self::Project => 3,
            Self::User => 4,
            Self::Plugin => 5,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Builtin,
            2 => Self::Skill,
            3 => Self::Project,
            4 => Self::User,
            5 => Self::Plugin,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `RuntimeMode`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RuntimeMode {
    /// RUNTIME_MODE_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// RUNTIME_MODE_APPROVAL_REQUIRED = 1。
    ApprovalRequired,
    /// RUNTIME_MODE_AUTO_ACCEPT_EDITS = 2。
    AutoAcceptEdits,
    /// RUNTIME_MODE_AUTO = 3。
    Auto,
    /// RUNTIME_MODE_FULL_ACCESS = 4。
    FullAccess,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl RuntimeMode {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::ApprovalRequired => 1,
            Self::AutoAcceptEdits => 2,
            Self::Auto => 3,
            Self::FullAccess => 4,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::ApprovalRequired,
            2 => Self::AutoAcceptEdits,
            3 => Self::Auto,
            4 => Self::FullAccess,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `RuntimeRequestKind`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RuntimeRequestKind {
    /// RUNTIME_REQUEST_KIND_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// RUNTIME_REQUEST_KIND_APPROVAL = 1。
    Approval,
    /// RUNTIME_REQUEST_KIND_USER_INPUT = 2。
    UserInput,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl RuntimeRequestKind {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Approval => 1,
            Self::UserInput => 2,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Approval,
            2 => Self::UserInput,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 枚举 `AgentAction`。未知数值保留为 `Unknown`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AgentAction {
    /// AGENT_ACTION_UNSPECIFIED = 0。
    #[default]
    Unspecified,
    /// AGENT_ACTION_CHECK = 1。
    Check,
    /// AGENT_ACTION_INSTALL = 2。
    Install,
    /// AGENT_ACTION_RESTART = 3。
    Restart,
    /// proto 中未定义的枚举数值。
    Unknown(i32),
}

impl AgentAction {
    /// 返回 proto 数值。
    pub fn value(self) -> i32 {
        match self {
            Self::Unspecified => 0,
            Self::Check => 1,
            Self::Install => 2,
            Self::Restart => 3,
            Self::Unknown(value) => value,
        }
    }

    /// 从 proto 数值构造；未定义值保留为 `Unknown`。
    pub fn from_value(value: i32) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Check,
            2 => Self::Install,
            3 => Self::Restart,
            _ => Self::Unknown(value),
        }
    }
}

/// Proto 消息 `Frame`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    /// 字段 `version`（1）。
    pub version: ProtocolVersion,
    /// 字段 `id`（2）。
    pub id: u64,
    /// 字段 `reply_to`（3）。
    pub reply_to: u64,
    /// oneof `body`。
    pub body: Option<FrameBody>,
}

/// `Frame` 的 oneof `body`。
#[derive(Clone, Debug, PartialEq)]
pub enum FrameBody {
    /// 字段 `hello`（10）。
    Hello(Hello),
    /// 字段 `error`（11）。
    Error(Error),
    /// 字段 `ack`（12）。
    Ack(Ack),
    /// 字段 `list_sessions`（20）。
    ListSessions(ListSessionsRequest),
    /// 字段 `sessions`（21）。
    Sessions(ListSessionsResponse),
    /// 字段 `list_history`（22）。
    ListHistory(ListHistoryRequest),
    /// 字段 `history`（23）。
    History(ListHistoryResponse),
    /// 字段 `get_messages`（24）。
    GetMessages(GetMessagesRequest),
    /// 字段 `messages`（25）。
    Messages(GetMessagesResponse),
    /// 字段 `subscribe`（30）。
    Subscribe(SubscribeRequest),
    /// 字段 `unsubscribe`（31）。
    Unsubscribe(UnsubscribeRequest),
    /// 字段 `event`（32）。
    Event(SessionEvent),
    /// 字段 `input`（40）。
    Input(InputRequest),
    /// 字段 `keys`（41）。
    Keys(KeysRequest),
    /// 字段 `start_session`（42）。
    StartSession(StartSessionRequest),
    /// 字段 `session_started`（43）。
    SessionStarted(StartSessionResponse),
    /// 字段 `stop_session`（44）。
    StopSession(StopSessionRequest),
    /// 字段 `presence`（50）。
    Presence(Presence),
    /// 字段 `get_media`（51）。
    GetMedia(GetMediaRequest),
    /// 字段 `media`（52）。
    Media(GetMediaResponse),
    /// 字段 `list_files`（53）。
    ListFiles(ListFilesRequest),
    /// 字段 `files`（54）。
    Files(ListFilesResponse),
    /// 字段 `list_commands`（55）。
    ListCommands(ListCommandsRequest),
    /// 字段 `commands`（56）。
    Commands(ListCommandsResponse),
    /// 字段 `upload_media`（57）。
    UploadMedia(UploadMediaRequest),
    /// 字段 `upload_media_resp`（58）。
    UploadMediaResp(UploadMediaResponse),
    /// 字段 `handover_session`（59）。
    HandoverSession(HandoverSessionRequest),
    /// 字段 `handover_session_resp`（60）。
    HandoverSessionResp(HandoverSessionResponse),
    /// 字段 `get_session_config`（61）。
    GetSessionConfig(GetSessionConfigRequest),
    /// 字段 `session_config`（62）。
    SessionConfig(SessionConfig),
    /// 字段 `set_session_config`（63）。
    SetSessionConfig(SetSessionConfigRequest),
    /// 字段 `respond_runtime_request`（64）。
    RespondRuntimeRequest(RespondRuntimeRequest),
    /// 字段 `interrupt_turn`（65）。
    InterruptTurn(InterruptTurnRequest),
    /// 字段 `get_workspace_context`（66）。
    GetWorkspaceContext(GetWorkspaceContextRequest),
    /// 字段 `workspace_context`（67）。
    WorkspaceContext(WorkspaceContext),
    /// 字段 `open_in_nvim`（68）。
    OpenInNvim(OpenInNvimRequest),
    /// 字段 `open_in_nvim_resp`（69）。
    OpenInNvimResp(OpenInNvimResponse),
    /// 字段 `list_dir`（70）。
    ListDir(ListDirRequest),
    /// 字段 `list_dir_resp`（71）。
    ListDirResp(ListDirResponse),
    /// 字段 `read_file`（72）。
    ReadFile(ReadFileRequest),
    /// 字段 `read_file_resp`（73）。
    ReadFileResp(ReadFileResponse),
    /// 字段 `btw_query`（74）。
    BtwQuery(BtwQueryRequest),
    /// 字段 `btw_query_resp`（75）。
    BtwQueryResp(BtwQueryResponse),
    /// 字段 `compact_session`（76）。
    CompactSession(CompactSessionRequest),
    /// 字段 `compact_session_resp`（77）。
    CompactSessionResp(CompactSessionResponse),
    /// 字段 `browse_host_dirs`（78）。
    BrowseHostDirs(BrowseHostDirsRequest),
    /// 字段 `browse_host_dirs_resp`（79）。
    BrowseHostDirsResp(BrowseHostDirsResponse),
    /// 字段 `add_workspace`（80）。
    AddWorkspace(AddWorkspaceRequest),
    /// 字段 `add_workspace_resp`（81）。
    AddWorkspaceResp(AddWorkspaceResponse),
    /// 字段 `pty_write`（82）。
    PtyWrite(PtyWriteRequest),
    /// 字段 `pty_resize`（83）。
    PtyResize(PtyResizeRequest),
    /// 字段 `switch_to_terminal`（84）。
    SwitchToTerminal(SwitchToTerminalRequest),
    /// 字段 `switch_to_terminal_resp`（85）。
    SwitchToTerminalResp(SwitchToTerminalResponse),
    /// 字段 `get_agent_default`（86）。
    GetAgentDefault(GetAgentDefaultRequest),
    /// 字段 `agent_default_resp`（87）。
    AgentDefaultResp(AgentDefaultResponse),
    /// 字段 `set_agent_default`（88）。
    SetAgentDefault(SetAgentDefaultRequest),
    /// 字段 `clear_agent_default`（89）。
    ClearAgentDefault(ClearAgentDefaultRequest),
    /// 字段 `agent_maintenance`（90）。
    AgentMaintenance(AgentMaintenanceRequest),
    /// 字段 `agent_maintenance_resp`（91）。
    AgentMaintenanceResp(AgentMaintenanceResponse),
    /// 字段 `desktop_preview`（92）。
    DesktopPreview(DesktopPreviewRequest),
    /// 字段 `desktop_preview_resp`（93）。
    DesktopPreviewResp(DesktopPreviewResponse),
    /// 字段 `rig`（94）。
    Rig(RigRequest),
    /// 字段 `rig_resp`（95）。
    RigResp(RigResponse),
}

impl FrameBody {
    /// 返回该 body 变体在 Frame 中的 proto 字段号。
    pub fn field_number(&self) -> u32 {
        match self {
            Self::Hello(_) => 10,
            Self::Error(_) => 11,
            Self::Ack(_) => 12,
            Self::ListSessions(_) => 20,
            Self::Sessions(_) => 21,
            Self::ListHistory(_) => 22,
            Self::History(_) => 23,
            Self::GetMessages(_) => 24,
            Self::Messages(_) => 25,
            Self::Subscribe(_) => 30,
            Self::Unsubscribe(_) => 31,
            Self::Event(_) => 32,
            Self::Input(_) => 40,
            Self::Keys(_) => 41,
            Self::StartSession(_) => 42,
            Self::SessionStarted(_) => 43,
            Self::StopSession(_) => 44,
            Self::Presence(_) => 50,
            Self::GetMedia(_) => 51,
            Self::Media(_) => 52,
            Self::ListFiles(_) => 53,
            Self::Files(_) => 54,
            Self::ListCommands(_) => 55,
            Self::Commands(_) => 56,
            Self::UploadMedia(_) => 57,
            Self::UploadMediaResp(_) => 58,
            Self::HandoverSession(_) => 59,
            Self::HandoverSessionResp(_) => 60,
            Self::GetSessionConfig(_) => 61,
            Self::SessionConfig(_) => 62,
            Self::SetSessionConfig(_) => 63,
            Self::RespondRuntimeRequest(_) => 64,
            Self::InterruptTurn(_) => 65,
            Self::GetWorkspaceContext(_) => 66,
            Self::WorkspaceContext(_) => 67,
            Self::OpenInNvim(_) => 68,
            Self::OpenInNvimResp(_) => 69,
            Self::ListDir(_) => 70,
            Self::ListDirResp(_) => 71,
            Self::ReadFile(_) => 72,
            Self::ReadFileResp(_) => 73,
            Self::BtwQuery(_) => 74,
            Self::BtwQueryResp(_) => 75,
            Self::CompactSession(_) => 76,
            Self::CompactSessionResp(_) => 77,
            Self::BrowseHostDirs(_) => 78,
            Self::BrowseHostDirsResp(_) => 79,
            Self::AddWorkspace(_) => 80,
            Self::AddWorkspaceResp(_) => 81,
            Self::PtyWrite(_) => 82,
            Self::PtyResize(_) => 83,
            Self::SwitchToTerminal(_) => 84,
            Self::SwitchToTerminalResp(_) => 85,
            Self::GetAgentDefault(_) => 86,
            Self::AgentDefaultResp(_) => 87,
            Self::SetAgentDefault(_) => 88,
            Self::ClearAgentDefault(_) => 89,
            Self::AgentMaintenance(_) => 90,
            Self::AgentMaintenanceResp(_) => 91,
            Self::DesktopPreview(_) => 92,
            Self::DesktopPreviewResp(_) => 93,
            Self::Rig(_) => 94,
            Self::RigResp(_) => 95,
        }
    }
}

impl Frame {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.version.value() != 0 {
            encode_tag(out, 1, 0);
            encode_varint(out, (self.version.value() as i64) as u64);
        }
        if self.id != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, self.id);
        }
        if self.reply_to != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, self.reply_to);
        }
        if let Some(kind) = &self.body {
            match kind {
                FrameBody::Hello(value) => out.nested(10, |child| value.encode_to(child)),
                FrameBody::Error(value) => out.nested(11, |child| value.encode_to(child)),
                FrameBody::Ack(value) => out.nested(12, |child| value.encode_to(child)),
                FrameBody::ListSessions(value) => out.nested(20, |child| value.encode_to(child)),
                FrameBody::Sessions(value) => out.nested(21, |child| value.encode_to(child)),
                FrameBody::ListHistory(value) => out.nested(22, |child| value.encode_to(child)),
                FrameBody::History(value) => out.nested(23, |child| value.encode_to(child)),
                FrameBody::GetMessages(value) => out.nested(24, |child| value.encode_to(child)),
                FrameBody::Messages(value) => out.nested(25, |child| value.encode_to(child)),
                FrameBody::Subscribe(value) => out.nested(30, |child| value.encode_to(child)),
                FrameBody::Unsubscribe(value) => out.nested(31, |child| value.encode_to(child)),
                FrameBody::Event(value) => out.nested(32, |child| value.encode_to(child)),
                FrameBody::Input(value) => out.nested(40, |child| value.encode_to(child)),
                FrameBody::Keys(value) => out.nested(41, |child| value.encode_to(child)),
                FrameBody::StartSession(value) => out.nested(42, |child| value.encode_to(child)),
                FrameBody::SessionStarted(value) => out.nested(43, |child| value.encode_to(child)),
                FrameBody::StopSession(value) => out.nested(44, |child| value.encode_to(child)),
                FrameBody::Presence(value) => out.nested(50, |child| value.encode_to(child)),
                FrameBody::GetMedia(value) => out.nested(51, |child| value.encode_to(child)),
                FrameBody::Media(value) => out.nested(52, |child| value.encode_to(child)),
                FrameBody::ListFiles(value) => out.nested(53, |child| value.encode_to(child)),
                FrameBody::Files(value) => out.nested(54, |child| value.encode_to(child)),
                FrameBody::ListCommands(value) => out.nested(55, |child| value.encode_to(child)),
                FrameBody::Commands(value) => out.nested(56, |child| value.encode_to(child)),
                FrameBody::UploadMedia(value) => out.nested(57, |child| value.encode_to(child)),
                FrameBody::UploadMediaResp(value) => out.nested(58, |child| value.encode_to(child)),
                FrameBody::HandoverSession(value) => out.nested(59, |child| value.encode_to(child)),
                FrameBody::HandoverSessionResp(value) => {
                    out.nested(60, |child| value.encode_to(child))
                }
                FrameBody::GetSessionConfig(value) => {
                    out.nested(61, |child| value.encode_to(child))
                }
                FrameBody::SessionConfig(value) => out.nested(62, |child| value.encode_to(child)),
                FrameBody::SetSessionConfig(value) => {
                    out.nested(63, |child| value.encode_to(child))
                }
                FrameBody::RespondRuntimeRequest(value) => {
                    out.nested(64, |child| value.encode_to(child))
                }
                FrameBody::InterruptTurn(value) => out.nested(65, |child| value.encode_to(child)),
                FrameBody::GetWorkspaceContext(value) => {
                    out.nested(66, |child| value.encode_to(child))
                }
                FrameBody::WorkspaceContext(value) => {
                    out.nested(67, |child| value.encode_to(child))
                }
                FrameBody::OpenInNvim(value) => out.nested(68, |child| value.encode_to(child)),
                FrameBody::OpenInNvimResp(value) => out.nested(69, |child| value.encode_to(child)),
                FrameBody::ListDir(value) => out.nested(70, |child| value.encode_to(child)),
                FrameBody::ListDirResp(value) => out.nested(71, |child| value.encode_to(child)),
                FrameBody::ReadFile(value) => out.nested(72, |child| value.encode_to(child)),
                FrameBody::ReadFileResp(value) => out.nested(73, |child| value.encode_to(child)),
                FrameBody::BtwQuery(value) => out.nested(74, |child| value.encode_to(child)),
                FrameBody::BtwQueryResp(value) => out.nested(75, |child| value.encode_to(child)),
                FrameBody::CompactSession(value) => out.nested(76, |child| value.encode_to(child)),
                FrameBody::CompactSessionResp(value) => {
                    out.nested(77, |child| value.encode_to(child))
                }
                FrameBody::BrowseHostDirs(value) => out.nested(78, |child| value.encode_to(child)),
                FrameBody::BrowseHostDirsResp(value) => {
                    out.nested(79, |child| value.encode_to(child))
                }
                FrameBody::AddWorkspace(value) => out.nested(80, |child| value.encode_to(child)),
                FrameBody::AddWorkspaceResp(value) => {
                    out.nested(81, |child| value.encode_to(child))
                }
                FrameBody::PtyWrite(value) => out.nested(82, |child| value.encode_to(child)),
                FrameBody::PtyResize(value) => out.nested(83, |child| value.encode_to(child)),
                FrameBody::SwitchToTerminal(value) => {
                    out.nested(84, |child| value.encode_to(child))
                }
                FrameBody::SwitchToTerminalResp(value) => {
                    out.nested(85, |child| value.encode_to(child))
                }
                FrameBody::GetAgentDefault(value) => out.nested(86, |child| value.encode_to(child)),
                FrameBody::AgentDefaultResp(value) => {
                    out.nested(87, |child| value.encode_to(child))
                }
                FrameBody::SetAgentDefault(value) => out.nested(88, |child| value.encode_to(child)),
                FrameBody::ClearAgentDefault(value) => {
                    out.nested(89, |child| value.encode_to(child))
                }
                FrameBody::AgentMaintenance(value) => {
                    out.nested(90, |child| value.encode_to(child))
                }
                FrameBody::AgentMaintenanceResp(value) => {
                    out.nested(91, |child| value.encode_to(child))
                }
                FrameBody::DesktopPreview(value) => out.nested(92, |child| value.encode_to(child)),
                FrameBody::DesktopPreviewResp(value) => {
                    out.nested(93, |child| value.encode_to(child))
                }
                FrameBody::Rig(value) => out.nested(94, |child| value.encode_to(child)),
                FrameBody::RigResp(value) => out.nested(95, |child| value.encode_to(child)),
            }
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if out.body.is_some()
                && matches!(field_number, 10..=12 | 20..=25 | 30..=32 | 40..=44 | 50..=95)
            {
                return Err(CodecError::DuplicateChoice);
            }
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => {
                        out.version = ProtocolVersion::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.id = raw,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.reply_to = raw,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Hello(Hello::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Error(Error::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(11, 2, value)),
                },
                12 => match value {
                    FieldValue::Len(bytes) => out.body = Some(FrameBody::Ack(Ack::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(12, 2, value)),
                },
                20 => match value {
                    FieldValue::Len(bytes) => {
                        out.body =
                            Some(FrameBody::ListSessions(ListSessionsRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(20, 2, value)),
                },
                21 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Sessions(ListSessionsResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(21, 2, value)),
                },
                22 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::ListHistory(ListHistoryRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(22, 2, value)),
                },
                23 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::History(ListHistoryResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(23, 2, value)),
                },
                24 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::GetMessages(GetMessagesRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(24, 2, value)),
                },
                25 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Messages(GetMessagesResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(25, 2, value)),
                },
                30 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Subscribe(SubscribeRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(30, 2, value)),
                },
                31 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Unsubscribe(UnsubscribeRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(31, 2, value)),
                },
                32 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Event(SessionEvent::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(32, 2, value)),
                },
                40 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Input(InputRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(40, 2, value)),
                },
                41 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Keys(KeysRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(41, 2, value)),
                },
                42 => match value {
                    FieldValue::Len(bytes) => {
                        out.body =
                            Some(FrameBody::StartSession(StartSessionRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(42, 2, value)),
                },
                43 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::SessionStarted(StartSessionResponse::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(43, 2, value)),
                },
                44 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::StopSession(StopSessionRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(44, 2, value)),
                },
                50 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Presence(Presence::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(50, 2, value)),
                },
                51 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::GetMedia(GetMediaRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(51, 2, value)),
                },
                52 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Media(GetMediaResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(52, 2, value)),
                },
                53 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::ListFiles(ListFilesRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(53, 2, value)),
                },
                54 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Files(ListFilesResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(54, 2, value)),
                },
                55 => match value {
                    FieldValue::Len(bytes) => {
                        out.body =
                            Some(FrameBody::ListCommands(ListCommandsRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(55, 2, value)),
                },
                56 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Commands(ListCommandsResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(56, 2, value)),
                },
                57 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::UploadMedia(UploadMediaRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(57, 2, value)),
                },
                58 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::UploadMediaResp(UploadMediaResponse::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(58, 2, value)),
                },
                59 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::HandoverSession(HandoverSessionRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(59, 2, value)),
                },
                60 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::HandoverSessionResp(
                            HandoverSessionResponse::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(60, 2, value)),
                },
                61 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::GetSessionConfig(
                            GetSessionConfigRequest::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(61, 2, value)),
                },
                62 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::SessionConfig(SessionConfig::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(62, 2, value)),
                },
                63 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::SetSessionConfig(
                            SetSessionConfigRequest::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(63, 2, value)),
                },
                64 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::RespondRuntimeRequest(
                            RespondRuntimeRequest::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(64, 2, value)),
                },
                65 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::InterruptTurn(InterruptTurnRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(65, 2, value)),
                },
                66 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::GetWorkspaceContext(
                            GetWorkspaceContextRequest::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(66, 2, value)),
                },
                67 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::WorkspaceContext(WorkspaceContext::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(67, 2, value)),
                },
                68 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::OpenInNvim(OpenInNvimRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(68, 2, value)),
                },
                69 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::OpenInNvimResp(OpenInNvimResponse::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(69, 2, value)),
                },
                70 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::ListDir(ListDirRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(70, 2, value)),
                },
                71 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::ListDirResp(ListDirResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(71, 2, value)),
                },
                72 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::ReadFile(ReadFileRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(72, 2, value)),
                },
                73 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::ReadFileResp(ReadFileResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(73, 2, value)),
                },
                74 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::BtwQuery(BtwQueryRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(74, 2, value)),
                },
                75 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::BtwQueryResp(BtwQueryResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(75, 2, value)),
                },
                76 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::CompactSession(CompactSessionRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(76, 2, value)),
                },
                77 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::CompactSessionResp(
                            CompactSessionResponse::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(77, 2, value)),
                },
                78 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::BrowseHostDirs(BrowseHostDirsRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(78, 2, value)),
                },
                79 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::BrowseHostDirsResp(
                            BrowseHostDirsResponse::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(79, 2, value)),
                },
                80 => match value {
                    FieldValue::Len(bytes) => {
                        out.body =
                            Some(FrameBody::AddWorkspace(AddWorkspaceRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(80, 2, value)),
                },
                81 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::AddWorkspaceResp(AddWorkspaceResponse::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(81, 2, value)),
                },
                82 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::PtyWrite(PtyWriteRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(82, 2, value)),
                },
                83 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::PtyResize(PtyResizeRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(83, 2, value)),
                },
                84 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::SwitchToTerminal(
                            SwitchToTerminalRequest::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(84, 2, value)),
                },
                85 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::SwitchToTerminalResp(
                            SwitchToTerminalResponse::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(85, 2, value)),
                },
                86 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::GetAgentDefault(GetAgentDefaultRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(86, 2, value)),
                },
                87 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::AgentDefaultResp(AgentDefaultResponse::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(87, 2, value)),
                },
                88 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::SetAgentDefault(SetAgentDefaultRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(88, 2, value)),
                },
                89 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::ClearAgentDefault(
                            ClearAgentDefaultRequest::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(89, 2, value)),
                },
                90 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::AgentMaintenance(
                            AgentMaintenanceRequest::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(90, 2, value)),
                },
                91 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::AgentMaintenanceResp(
                            AgentMaintenanceResponse::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(91, 2, value)),
                },
                92 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::DesktopPreview(DesktopPreviewRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(92, 2, value)),
                },
                93 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::DesktopPreviewResp(
                            DesktopPreviewResponse::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(93, 2, value)),
                },
                94 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::Rig(RigRequest::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(94, 2, value)),
                },
                95 => match value {
                    FieldValue::Len(bytes) => {
                        out.body = Some(FrameBody::RigResp(RigResponse::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(95, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigRequest {
    /// 字段 `cwd`（1）。
    pub cwd: String,
    /// 字段 `action`（2）。
    pub action: String,
    /// 字段 `text`（3）。
    pub text: String,
    /// 字段 `turn_id`（4）。
    pub turn_id: String,
    /// 字段 `session_id`（5）。
    pub session_id: String,
    /// 字段 `conversation_id`（6）。
    pub conversation_id: String,
    /// 字段 `mode`（7）。
    pub mode: String,
    /// 字段 `tool_policy`（8）。
    pub tool_policy: String,
    /// 字段 `approval_id`（9）。
    pub approval_id: String,
    /// 字段 `skill`（10）。
    pub skill: String,
    /// 字段 `plan`（11）。
    pub plan: Option<Box<RigPlan>>,
    /// 字段 `task_key`（12）。
    pub task_key: String,
    /// 字段 `model_id`（13）。
    pub model_id: String,
}

impl RigRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.cwd.is_empty() {
            put_len_field(out, 1, self.cwd.as_bytes());
        }
        if !self.action.is_empty() {
            put_len_field(out, 2, self.action.as_bytes());
        }
        if !self.text.is_empty() {
            put_len_field(out, 3, self.text.as_bytes());
        }
        if !self.turn_id.is_empty() {
            put_len_field(out, 4, self.turn_id.as_bytes());
        }
        if !self.session_id.is_empty() {
            put_len_field(out, 5, self.session_id.as_bytes());
        }
        if !self.conversation_id.is_empty() {
            put_len_field(out, 6, self.conversation_id.as_bytes());
        }
        if !self.mode.is_empty() {
            put_len_field(out, 7, self.mode.as_bytes());
        }
        if !self.tool_policy.is_empty() {
            put_len_field(out, 8, self.tool_policy.as_bytes());
        }
        if !self.approval_id.is_empty() {
            put_len_field(out, 9, self.approval_id.as_bytes());
        }
        if !self.skill.is_empty() {
            put_len_field(out, 10, self.skill.as_bytes());
        }
        if let Some(item) = &self.plan {
            out.nested(11, |child| item.encode_to(child));
        }
        if !self.task_key.is_empty() {
            put_len_field(out, 12, self.task_key.as_bytes());
        }
        if !self.model_id.is_empty() {
            put_len_field(out, 13, self.model_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.action = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.turn_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.mode = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.tool_policy = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => out.approval_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => out.skill = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Len(bytes) => out.plan = Some(Box::new(RigPlan::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(11, 2, value)),
                },
                12 => match value {
                    FieldValue::Len(bytes) => out.task_key = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(12, 2, value)),
                },
                13 => match value {
                    FieldValue::Len(bytes) => out.model_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(13, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigPlan`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigPlan {
    /// 字段 `id`（1）。
    pub id: String,
    /// 字段 `goal`（2）。
    pub goal: String,
    /// 字段 `cadence`（3）。
    pub cadence: String,
    /// 字段 `next_at`（4）。
    pub next_at: i64,
    /// 字段 `zone`（5）。
    pub zone: String,
    /// 字段 `policy`（6）。
    pub policy: String,
    /// 字段 `paused`（7）。
    pub paused: bool,
    /// 字段 `revision`（8）。
    pub revision: String,
    /// 字段 `skill`（9）。
    pub skill: String,
    /// 字段 `anchor`（10）。
    pub anchor: i64,
}

impl RigPlan {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.id.is_empty() {
            put_len_field(out, 1, self.id.as_bytes());
        }
        if !self.goal.is_empty() {
            put_len_field(out, 2, self.goal.as_bytes());
        }
        if !self.cadence.is_empty() {
            put_len_field(out, 3, self.cadence.as_bytes());
        }
        if self.next_at != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.next_at as u64);
        }
        if !self.zone.is_empty() {
            put_len_field(out, 5, self.zone.as_bytes());
        }
        if !self.policy.is_empty() {
            put_len_field(out, 6, self.policy.as_bytes());
        }
        if self.paused {
            encode_tag(out, 7, 0);
            encode_varint(out, u64::from(self.paused));
        }
        if !self.revision.is_empty() {
            put_len_field(out, 8, self.revision.as_bytes());
        }
        if !self.skill.is_empty() {
            put_len_field(out, 9, self.skill.as_bytes());
        }
        if self.anchor != 0 {
            encode_tag(out, 10, 0);
            encode_varint(out, self.anchor as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.goal = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.cadence = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.next_at = raw as i64,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.zone = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.policy = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.paused = raw != 0,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.revision = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => out.skill = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Varint(raw) => out.anchor = raw as i64,
                    _ => return Err(wrong_wire_type(10, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigTask`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigTask {
    /// 字段 `key`（1）。
    pub key: String,
    /// 字段 `turn_id`（2）。
    pub turn_id: String,
    /// 字段 `goal`（3）。
    pub goal: String,
    /// 字段 `status`（4）。
    pub status: String,
    /// 字段 `summary`（5）。
    pub summary: String,
    /// 字段 `started_at`（6）。
    pub started_at: i64,
    /// 字段 `plan_id`（7）。
    pub plan_id: String,
    /// 字段 `steps`（8）。
    pub steps: Vec<String>,
    /// 字段 `policy`（9）。
    pub policy: String,
    /// 字段 `skill`（10）。
    pub skill: String,
    /// 字段 `recovered`（11）。
    pub recovered: bool,
}

impl RigTask {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.key.is_empty() {
            put_len_field(out, 1, self.key.as_bytes());
        }
        if !self.turn_id.is_empty() {
            put_len_field(out, 2, self.turn_id.as_bytes());
        }
        if !self.goal.is_empty() {
            put_len_field(out, 3, self.goal.as_bytes());
        }
        if !self.status.is_empty() {
            put_len_field(out, 4, self.status.as_bytes());
        }
        if !self.summary.is_empty() {
            put_len_field(out, 5, self.summary.as_bytes());
        }
        if self.started_at != 0 {
            encode_tag(out, 6, 0);
            encode_varint(out, self.started_at as u64);
        }
        if !self.plan_id.is_empty() {
            put_len_field(out, 7, self.plan_id.as_bytes());
        }
        for item in &self.steps {
            put_len_field(out, 8, item.as_bytes());
        }
        if !self.policy.is_empty() {
            put_len_field(out, 9, self.policy.as_bytes());
        }
        if !self.skill.is_empty() {
            put_len_field(out, 10, self.skill.as_bytes());
        }
        if self.recovered {
            encode_tag(out, 11, 0);
            encode_varint(out, u64::from(self.recovered));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.key = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.turn_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.goal = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.status = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.summary = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.started_at = raw as i64,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.plan_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.steps.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => out.policy = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => out.skill = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Varint(raw) => out.recovered = raw != 0,
                    _ => return Err(wrong_wire_type(11, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigAlert`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigAlert {
    /// 字段 `key`（1）。
    pub key: String,
    /// 字段 `kind`（2）。
    pub kind: String,
    /// 字段 `event_id`（3）。
    pub event_id: String,
}

impl RigAlert {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.key.is_empty() {
            put_len_field(out, 1, self.key.as_bytes());
        }
        if !self.kind.is_empty() {
            put_len_field(out, 2, self.kind.as_bytes());
        }
        if !self.event_id.is_empty() {
            put_len_field(out, 3, self.event_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.key = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.kind = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.event_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigSkill`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigSkill {
    /// 字段 `name`（1）。
    pub name: String,
    /// 字段 `description`（2）。
    pub description: String,
}

impl RigSkill {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.name.is_empty() {
            put_len_field(out, 1, self.name.as_bytes());
        }
        if !self.description.is_empty() {
            put_len_field(out, 2, self.description.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.description = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigCall`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigCall {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `conversation_id`（2）。
    pub conversation_id: String,
    /// 字段 `tool`（3）。
    pub tool: String,
    /// 字段 `instruction`（4）。
    pub instruction: String,
    /// 字段 `status`（5）。
    pub status: String,
    /// 字段 `preview`（6）。
    pub preview: String,
    /// 字段 `turn_id`（7）。
    pub turn_id: String,
}

impl RigCall {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.conversation_id.is_empty() {
            put_len_field(out, 2, self.conversation_id.as_bytes());
        }
        if !self.tool.is_empty() {
            put_len_field(out, 3, self.tool.as_bytes());
        }
        if !self.instruction.is_empty() {
            put_len_field(out, 4, self.instruction.as_bytes());
        }
        if !self.status.is_empty() {
            put_len_field(out, 5, self.status.as_bytes());
        }
        if !self.preview.is_empty() {
            put_len_field(out, 6, self.preview.as_bytes());
        }
        if !self.turn_id.is_empty() {
            put_len_field(out, 7, self.turn_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.instruction = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.status = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.preview = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.turn_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigLine`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigLine {
    /// 字段 `turn_id`（1）。
    pub turn_id: String,
    /// 字段 `role`（2）。
    pub role: String,
    /// 字段 `text`（3）。
    pub text: String,
}

impl RigLine {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.turn_id.is_empty() {
            put_len_field(out, 1, self.turn_id.as_bytes());
        }
        if !self.role.is_empty() {
            put_len_field(out, 2, self.role.as_bytes());
        }
        if !self.text.is_empty() {
            put_len_field(out, 3, self.text.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.turn_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.role = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigResponse {
    /// 字段 `turn_id`（1）。
    pub turn_id: String,
    /// 字段 `phase`（2）。
    pub phase: String,
    /// 字段 `lines`（3）。
    pub lines: Vec<RigLine>,
    /// 字段 `calls`（4）。
    pub calls: Vec<RigCall>,
    /// 字段 `suggestions`（5）。
    pub suggestions: Vec<String>,
    /// 字段 `memories`（6）。
    pub memories: Vec<String>,
    /// 字段 `tools`（7）。
    pub tools: Vec<String>,
    /// 字段 `notice`（8）。
    pub notice: String,
    /// 字段 `tool_policy`（9）。
    pub tool_policy: String,
    /// 字段 `active_tool`（10）。
    pub active_tool: String,
    /// 字段 `approval_id`（11）。
    pub approval_id: String,
    /// 字段 `approval_preview`（12）。
    pub approval_preview: String,
    /// 字段 `skills`（13）。
    pub skills: Vec<RigSkill>,
    /// 字段 `tasks_supported`（14）。
    pub tasks_supported: bool,
    /// 字段 `plans`（15）。
    pub plans: Vec<RigPlan>,
    /// 字段 `tasks`（16）。
    pub tasks: Vec<RigTask>,
    /// 字段 `alert`（17）。
    pub alert: Option<Box<RigAlert>>,
    /// 字段 `task_cwd`（18）。
    pub task_cwd: String,
    /// 字段 `current_key`（19）。
    pub current_key: String,
    /// 字段 `model_catalog`（20）。
    pub model_catalog: Option<Box<RigModelCatalog>>,
    /// 字段 `model_id`（21）。
    pub model_id: String,
}

impl RigResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.turn_id.is_empty() {
            put_len_field(out, 1, self.turn_id.as_bytes());
        }
        if !self.phase.is_empty() {
            put_len_field(out, 2, self.phase.as_bytes());
        }
        for item in &self.lines {
            out.nested(3, |child| item.encode_to(child));
        }
        for item in &self.calls {
            out.nested(4, |child| item.encode_to(child));
        }
        for item in &self.suggestions {
            put_len_field(out, 5, item.as_bytes());
        }
        for item in &self.memories {
            put_len_field(out, 6, item.as_bytes());
        }
        for item in &self.tools {
            put_len_field(out, 7, item.as_bytes());
        }
        if !self.notice.is_empty() {
            put_len_field(out, 8, self.notice.as_bytes());
        }
        if !self.tool_policy.is_empty() {
            put_len_field(out, 9, self.tool_policy.as_bytes());
        }
        if !self.active_tool.is_empty() {
            put_len_field(out, 10, self.active_tool.as_bytes());
        }
        if !self.approval_id.is_empty() {
            put_len_field(out, 11, self.approval_id.as_bytes());
        }
        if !self.approval_preview.is_empty() {
            put_len_field(out, 12, self.approval_preview.as_bytes());
        }
        for item in &self.skills {
            out.nested(13, |child| item.encode_to(child));
        }
        if self.tasks_supported {
            encode_tag(out, 14, 0);
            encode_varint(out, u64::from(self.tasks_supported));
        }
        for item in &self.plans {
            out.nested(15, |child| item.encode_to(child));
        }
        for item in &self.tasks {
            out.nested(16, |child| item.encode_to(child));
        }
        if let Some(item) = &self.alert {
            out.nested(17, |child| item.encode_to(child));
        }
        if !self.task_cwd.is_empty() {
            put_len_field(out, 18, self.task_cwd.as_bytes());
        }
        if !self.current_key.is_empty() {
            put_len_field(out, 19, self.current_key.as_bytes());
        }
        if let Some(item) = &self.model_catalog {
            out.nested(20, |child| item.encode_to(child));
        }
        if !self.model_id.is_empty() {
            put_len_field(out, 21, self.model_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.turn_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.phase = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.lines.push(RigLine::decode(bytes)?),
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.calls.push(RigCall::decode(bytes)?),
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.suggestions.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.memories.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.tools.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.notice = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => out.tool_policy = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => out.active_tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Len(bytes) => out.approval_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(11, 2, value)),
                },
                12 => match value {
                    FieldValue::Len(bytes) => out.approval_preview = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(12, 2, value)),
                },
                13 => match value {
                    FieldValue::Len(bytes) => out.skills.push(RigSkill::decode(bytes)?),
                    _ => return Err(wrong_wire_type(13, 2, value)),
                },
                14 => match value {
                    FieldValue::Varint(raw) => out.tasks_supported = raw != 0,
                    _ => return Err(wrong_wire_type(14, 0, value)),
                },
                15 => match value {
                    FieldValue::Len(bytes) => out.plans.push(RigPlan::decode(bytes)?),
                    _ => return Err(wrong_wire_type(15, 2, value)),
                },
                16 => match value {
                    FieldValue::Len(bytes) => out.tasks.push(RigTask::decode(bytes)?),
                    _ => return Err(wrong_wire_type(16, 2, value)),
                },
                17 => match value {
                    FieldValue::Len(bytes) => out.alert = Some(Box::new(RigAlert::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(17, 2, value)),
                },
                18 => match value {
                    FieldValue::Len(bytes) => out.task_cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(18, 2, value)),
                },
                19 => match value {
                    FieldValue::Len(bytes) => out.current_key = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(19, 2, value)),
                },
                20 => match value {
                    FieldValue::Len(bytes) => {
                        out.model_catalog = Some(Box::new(RigModelCatalog::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(20, 2, value)),
                },
                21 => match value {
                    FieldValue::Len(bytes) => out.model_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(21, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RigModelCatalog`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigModelCatalog {
    /// 字段 `models`（1）。
    pub models: Vec<ModelOption>,
    /// 字段 `importable_models`（2）。
    pub importable_models: Vec<ModelOption>,
    /// 字段 `unavailable_model_ids`（3）。
    pub unavailable_model_ids: Vec<String>,
}

impl RigModelCatalog {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        for item in &self.models {
            out.nested(1, |child| item.encode_to(child));
        }
        for item in &self.importable_models {
            out.nested(2, |child| item.encode_to(child));
        }
        for item in &self.unavailable_model_ids {
            put_len_field(out, 3, item.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.models.push(ModelOption::decode(bytes)?),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => {
                        out.importable_models.push(ModelOption::decode(bytes)?)
                    }
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.unavailable_model_ids.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Hello`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hello {
    /// 字段 `agent`（1）。
    pub agent: String,
    /// 字段 `capabilities`（2）。
    pub capabilities: Vec<String>,
    /// 字段 `tools`（3）。
    pub tools: Vec<ToolInfo>,
    /// 字段 `workspaces`（4）。
    pub workspaces: Vec<Workspace>,
}

impl Hello {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.agent.is_empty() {
            put_len_field(out, 1, self.agent.as_bytes());
        }
        for item in &self.capabilities {
            put_len_field(out, 2, item.as_bytes());
        }
        for item in &self.tools {
            out.nested(3, |child| item.encode_to(child));
        }
        for item in &self.workspaces {
            out.nested(4, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.agent = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.capabilities.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.tools.push(ToolInfo::decode(bytes)?),
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.workspaces.push(Workspace::decode(bytes)?),
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ToolInfo`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolInfo {
    /// 字段 `name`（1）。
    pub name: String,
    /// 字段 `installed`（2）。
    pub installed: bool,
    /// 字段 `structured_history`（3）。
    pub structured_history: bool,
    /// 字段 `quota`（4）。
    pub quota: Option<Box<QuotaInfo>>,
}

impl ToolInfo {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.name.is_empty() {
            put_len_field(out, 1, self.name.as_bytes());
        }
        if self.installed {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.installed));
        }
        if self.structured_history {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.structured_history));
        }
        if let Some(item) = &self.quota {
            out.nested(4, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.installed = raw != 0,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.structured_history = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.quota = Some(Box::new(QuotaInfo::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Workspace`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Workspace {
    /// 字段 `cwd`（1）。
    pub cwd: String,
    /// 字段 `name`（2）。
    pub name: String,
}

impl Workspace {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.cwd.is_empty() {
            put_len_field(out, 1, self.cwd.as_bytes());
        }
        if !self.name.is_empty() {
            put_len_field(out, 2, self.name.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Error`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Error {
    /// 字段 `code`（1）。
    pub code: ErrorCode,
    /// 字段 `message`（2）。
    pub message: String,
}

impl Error {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.code.value() != 0 {
            encode_tag(out, 1, 0);
            encode_varint(out, (self.code.value() as i64) as u64);
        }
        if !self.message.is_empty() {
            put_len_field(out, 2, self.message.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.code = ErrorCode::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.message = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Ack`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ack {}

impl Ack {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        let _ = out;
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        decode_fields(bytes, |_field_number, _value| Ok(()))?;
        Ok(Self::default())
    }
}

/// Proto 消息 `Conversation`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conversation {
    /// 字段 `id`（1）。
    pub id: String,
    /// 字段 `provider`（2）。
    pub provider: String,
    /// 字段 `resumable`（3）。
    pub resumable: bool,
}

impl Conversation {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.id.is_empty() {
            put_len_field(out, 1, self.id.as_bytes());
        }
        if !self.provider.is_empty() {
            put_len_field(out, 2, self.provider.as_bytes());
        }
        if self.resumable {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.resumable));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.provider = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.resumable = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Session`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    /// 字段 `id`（1）。
    pub id: String,
    /// 字段 `tool`（2）。
    pub tool: String,
    /// 字段 `cwd`（3）。
    pub cwd: String,
    /// 字段 `instance_id`（4）。
    pub instance_id: String,
    /// 字段 `title`（5）。
    pub title: String,
    /// 字段 `conversation`（6）。
    pub conversation: Option<Box<Conversation>>,
    /// 字段 `backend`（7）。
    pub backend: Backend,
    /// 字段 `live`（8）。
    pub live: bool,
    /// 字段 `attached_locally`（9）。
    pub attached_locally: bool,
    /// 字段 `last_activity_unix_ms`（10）。
    pub last_activity_unix_ms: i64,
    /// 字段 `activity`（11）。
    pub activity: SessionActivity,
    /// 字段 `status_text`（12）。
    pub status_text: String,
    /// 字段 `activity_since_unix_ms`（13）。
    pub activity_since_unix_ms: i64,
    /// 字段 `last_reply_preview`（14）。
    pub last_reply_preview: String,
}

impl Session {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.id.is_empty() {
            put_len_field(out, 1, self.id.as_bytes());
        }
        if !self.tool.is_empty() {
            put_len_field(out, 2, self.tool.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 3, self.cwd.as_bytes());
        }
        if !self.instance_id.is_empty() {
            put_len_field(out, 4, self.instance_id.as_bytes());
        }
        if !self.title.is_empty() {
            put_len_field(out, 5, self.title.as_bytes());
        }
        if let Some(item) = &self.conversation {
            out.nested(6, |child| item.encode_to(child));
        }
        if self.backend.value() != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, (self.backend.value() as i64) as u64);
        }
        if self.live {
            encode_tag(out, 8, 0);
            encode_varint(out, u64::from(self.live));
        }
        if self.attached_locally {
            encode_tag(out, 9, 0);
            encode_varint(out, u64::from(self.attached_locally));
        }
        if self.last_activity_unix_ms != 0 {
            encode_tag(out, 10, 0);
            encode_varint(out, self.last_activity_unix_ms as u64);
        }
        if self.activity.value() != 0 {
            encode_tag(out, 11, 0);
            encode_varint(out, (self.activity.value() as i64) as u64);
        }
        if !self.status_text.is_empty() {
            put_len_field(out, 12, self.status_text.as_bytes());
        }
        if self.activity_since_unix_ms != 0 {
            encode_tag(out, 13, 0);
            encode_varint(out, self.activity_since_unix_ms as u64);
        }
        if !self.last_reply_preview.is_empty() {
            put_len_field(out, 14, self.last_reply_preview.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.instance_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.title = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => {
                        out.conversation = Some(Box::new(Conversation::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.backend = Backend::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Varint(raw) => out.live = raw != 0,
                    _ => return Err(wrong_wire_type(8, 0, value)),
                },
                9 => match value {
                    FieldValue::Varint(raw) => out.attached_locally = raw != 0,
                    _ => return Err(wrong_wire_type(9, 0, value)),
                },
                10 => match value {
                    FieldValue::Varint(raw) => out.last_activity_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(10, 0, value)),
                },
                11 => match value {
                    FieldValue::Varint(raw) => {
                        out.activity = SessionActivity::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(11, 0, value)),
                },
                12 => match value {
                    FieldValue::Len(bytes) => out.status_text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(12, 2, value)),
                },
                13 => match value {
                    FieldValue::Varint(raw) => out.activity_since_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(13, 0, value)),
                },
                14 => match value {
                    FieldValue::Len(bytes) => out.last_reply_preview = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(14, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListSessionsRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListSessionsRequest {
    /// 字段 `quotas_only`（1）。
    pub quotas_only: bool,
}

impl ListSessionsRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.quotas_only {
            encode_tag(out, 1, 0);
            encode_varint(out, u64::from(self.quotas_only));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Varint(raw) => out.quotas_only = raw != 0,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListSessionsResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListSessionsResponse {
    /// 字段 `sessions`（1）。
    pub sessions: Vec<Session>,
    /// 字段 `tool_quotas`（2）。
    pub tool_quotas: Vec<(String, QuotaInfo)>,
}

impl ListSessionsResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        for item in &self.sessions {
            out.nested(1, |child| item.encode_to(child));
        }
        for (key, value) in &self.tool_quotas {
            out.nested(2, |entry| {
                if !key.is_empty() {
                    put_len_field(entry, 1, key.as_bytes());
                }
                entry.nested(2, |child| value.encode_to(child));
            });
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.sessions.push(Session::decode(bytes)?),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => {
                        let (key, value) = decode_map_entry_quotainfo(bytes)?;
                        out.tool_quotas.push((key, value));
                    }
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `HistoryEntry`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HistoryEntry {
    /// 字段 `conversation`（1）。
    pub conversation: Option<Box<Conversation>>,
    /// 字段 `tool`（2）。
    pub tool: String,
    /// 字段 `cwd`（3）。
    pub cwd: String,
    /// 字段 `title`（4）。
    pub title: String,
    /// 字段 `created_unix_ms`（5）。
    pub created_unix_ms: i64,
    /// 字段 `updated_unix_ms`（6）。
    pub updated_unix_ms: i64,
    /// 字段 `message_count`（7）。
    pub message_count: u32,
    /// 字段 `preview`（8）。
    pub preview: String,
    /// 字段 `session_id`（9）。
    pub session_id: String,
    /// 字段 `parent_id`（10）。
    pub parent_id: String,
    /// 字段 `relation`（11）。
    pub relation: HistoryRelation,
}

impl HistoryEntry {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if let Some(item) = &self.conversation {
            out.nested(1, |child| item.encode_to(child));
        }
        if !self.tool.is_empty() {
            put_len_field(out, 2, self.tool.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 3, self.cwd.as_bytes());
        }
        if !self.title.is_empty() {
            put_len_field(out, 4, self.title.as_bytes());
        }
        if self.created_unix_ms != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, self.created_unix_ms as u64);
        }
        if self.updated_unix_ms != 0 {
            encode_tag(out, 6, 0);
            encode_varint(out, self.updated_unix_ms as u64);
        }
        if self.message_count != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, u64::from(self.message_count));
        }
        if !self.preview.is_empty() {
            put_len_field(out, 8, self.preview.as_bytes());
        }
        if !self.session_id.is_empty() {
            put_len_field(out, 9, self.session_id.as_bytes());
        }
        if !self.parent_id.is_empty() {
            put_len_field(out, 10, self.parent_id.as_bytes());
        }
        if self.relation.value() != 0 {
            encode_tag(out, 11, 0);
            encode_varint(out, (self.relation.value() as i64) as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => {
                        out.conversation = Some(Box::new(Conversation::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.title = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.created_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.updated_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.message_count = raw as u32,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.preview = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => out.parent_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Varint(raw) => {
                        out.relation = HistoryRelation::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(11, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListHistoryRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListHistoryRequest {
    /// 字段 `tool`（1）。
    pub tool: String,
    /// 字段 `cwd`（2）。
    pub cwd: String,
    /// 字段 `limit`（3）。
    pub limit: u32,
    /// 字段 `page_token`（4）。
    pub page_token: String,
}

impl ListHistoryRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.tool.is_empty() {
            put_len_field(out, 1, self.tool.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 2, self.cwd.as_bytes());
        }
        if self.limit != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.limit));
        }
        if !self.page_token.is_empty() {
            put_len_field(out, 4, self.page_token.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.limit = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.page_token = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListHistoryResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListHistoryResponse {
    /// 字段 `entries`（1）。
    pub entries: Vec<HistoryEntry>,
    /// 字段 `next_page_token`（2）。
    pub next_page_token: String,
}

impl ListHistoryResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        for item in &self.entries {
            out.nested(1, |child| item.encode_to(child));
        }
        if !self.next_page_token.is_empty() {
            put_len_field(out, 2, self.next_page_token.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.entries.push(HistoryEntry::decode(bytes)?),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.next_page_token = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `TextPart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextPart {
    /// 字段 `text`（1）。
    pub text: String,
}

impl TextPart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.text.is_empty() {
            put_len_field(out, 1, self.text.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ThinkingPart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThinkingPart {
    /// 字段 `text`（1）。
    pub text: String,
}

impl ThinkingPart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.text.is_empty() {
            put_len_field(out, 1, self.text.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ToolCallPart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolCallPart {
    /// 字段 `call_id`（1）。
    pub call_id: String,
    /// 字段 `name`（2）。
    pub name: String,
    /// 字段 `input_json`（3）。
    pub input_json: String,
    /// 字段 `status`（4）。
    pub status: ToolCallStatus,
}

impl ToolCallPart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.call_id.is_empty() {
            put_len_field(out, 1, self.call_id.as_bytes());
        }
        if !self.name.is_empty() {
            put_len_field(out, 2, self.name.as_bytes());
        }
        if !self.input_json.is_empty() {
            put_len_field(out, 3, self.input_json.as_bytes());
        }
        if self.status.value() != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, (self.status.value() as i64) as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.call_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.input_json = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.status = ToolCallStatus::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ToolResultPart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolResultPart {
    /// 字段 `call_id`（1）。
    pub call_id: String,
    /// 字段 `output`（2）。
    pub output: String,
    /// 字段 `is_error`（3）。
    pub is_error: bool,
    /// 字段 `truncated`（4）。
    pub truncated: bool,
}

impl ToolResultPart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.call_id.is_empty() {
            put_len_field(out, 1, self.call_id.as_bytes());
        }
        if !self.output.is_empty() {
            put_len_field(out, 2, self.output.as_bytes());
        }
        if self.is_error {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.is_error));
        }
        if self.truncated {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.truncated));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.call_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.output = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.is_error = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.truncated = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `MediaPart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaPart {
    /// 字段 `media_id`（1）。
    pub media_id: String,
    /// 字段 `kind`（2）。
    pub kind: MediaKind,
    /// 字段 `mime_type`（3）。
    pub mime_type: String,
    /// 字段 `filename`（4）。
    pub filename: String,
    /// 字段 `size_bytes`（5）。
    pub size_bytes: u64,
    /// 字段 `width`（6）。
    pub width: u32,
    /// 字段 `height`（7）。
    pub height: u32,
    /// 字段 `duration_ms`（8）。
    pub duration_ms: u64,
    /// 字段 `sha256_plain`（9）。
    pub sha256_plain: Vec<u8>,
    /// 字段 `thumbnail`（10）。
    pub thumbnail: Vec<u8>,
    /// 字段 `path`（11）。
    pub path: String,
}

impl MediaPart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.media_id.is_empty() {
            put_len_field(out, 1, self.media_id.as_bytes());
        }
        if self.kind.value() != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, (self.kind.value() as i64) as u64);
        }
        if !self.mime_type.is_empty() {
            put_len_field(out, 3, self.mime_type.as_bytes());
        }
        if !self.filename.is_empty() {
            put_len_field(out, 4, self.filename.as_bytes());
        }
        if self.size_bytes != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, self.size_bytes);
        }
        if self.width != 0 {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.width));
        }
        if self.height != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, u64::from(self.height));
        }
        if self.duration_ms != 0 {
            encode_tag(out, 8, 0);
            encode_varint(out, self.duration_ms);
        }
        if !self.sha256_plain.is_empty() {
            put_len_field(out, 9, &self.sha256_plain);
        }
        if !self.thumbnail.is_empty() {
            put_len_field(out, 10, &self.thumbnail);
        }
        if !self.path.is_empty() {
            put_len_field(out, 11, self.path.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.media_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.kind = MediaKind::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.mime_type = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.filename = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.size_bytes = raw,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.width = raw as u32,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.height = raw as u32,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Varint(raw) => out.duration_ms = raw,
                    _ => return Err(wrong_wire_type(8, 0, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => out.sha256_plain = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => out.thumbnail = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Len(bytes) => out.path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(11, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SystemEventPart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemEventPart {
    /// 字段 `kind`（1）。
    pub kind: String,
    /// 字段 `title`（2）。
    pub title: String,
    /// 字段 `detail`（3）。
    pub detail: String,
    /// 字段 `is_error`（4）。
    pub is_error: bool,
}

impl SystemEventPart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.kind.is_empty() {
            put_len_field(out, 1, self.kind.as_bytes());
        }
        if !self.title.is_empty() {
            put_len_field(out, 2, self.title.as_bytes());
        }
        if !self.detail.is_empty() {
            put_len_field(out, 3, self.detail.as_bytes());
        }
        if self.is_error {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.is_error));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.kind = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.title = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.detail = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.is_error = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Part`（仅 oneof `kind`，直接以枚举表示）。
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Part {
    /// 空消息（无 oneof 分支）。
    #[default]
    Empty,
    /// 字段 `text`（1）。
    Text(TextPart),
    /// 字段 `thinking`（2）。
    Thinking(ThinkingPart),
    /// 字段 `tool_call`（3）。
    ToolCall(ToolCallPart),
    /// 字段 `tool_result`（4）。
    ToolResult(ToolResultPart),
    /// 字段 `media`（5）。
    Media(MediaPart),
    /// 字段 `system_event`（6）。
    SystemEvent(SystemEventPart),
}

impl Part {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        match self {
            Self::Empty => {}
            Part::Text(value) => out.nested(1, |child| value.encode_to(child)),
            Part::Thinking(value) => out.nested(2, |child| value.encode_to(child)),
            Part::ToolCall(value) => out.nested(3, |child| value.encode_to(child)),
            Part::ToolResult(value) => out.nested(4, |child| value.encode_to(child)),
            Part::Media(value) => out.nested(5, |child| value.encode_to(child)),
            Part::SystemEvent(value) => out.nested(6, |child| value.encode_to(child)),
        }
    }

    /// 从 protobuf wire 字节解码；空输入对应 Empty。
    ///
    /// # Errors
    /// 输入截断或 wire type 错误时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out: Option<Self> = None;
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out = Some(Part::Text(TextPart::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => {
                        out = Some(Part::Thinking(ThinkingPart::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => {
                        out = Some(Part::ToolCall(ToolCallPart::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => {
                        out = Some(Part::ToolResult(ToolResultPart::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out = Some(Part::Media(MediaPart::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => {
                        out = Some(Part::SystemEvent(SystemEventPart::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out.unwrap_or_default())
    }
}

/// Proto 消息 `GetMediaRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetMediaRequest {
    /// 字段 `media_id`（1）。
    pub media_id: String,
    /// 字段 `offset`（2）。
    pub offset: u64,
    /// 字段 `limit`（3）。
    pub limit: u32,
}

impl GetMediaRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.media_id.is_empty() {
            put_len_field(out, 1, self.media_id.as_bytes());
        }
        if self.offset != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, self.offset);
        }
        if self.limit != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.limit));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.media_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.offset = raw,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.limit = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `GetMediaResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetMediaResponse {
    /// 字段 `media_id`（1）。
    pub media_id: String,
    /// 字段 `mime_type`（2）。
    pub mime_type: String,
    /// 字段 `data`（3）。
    pub data: Vec<u8>,
    /// 字段 `total_size`（4）。
    pub total_size: u64,
    /// 字段 `next_offset`（5）。
    pub next_offset: u64,
    /// 字段 `eof`（6）。
    pub eof: bool,
    /// 字段 `sha256_plain`（7）。
    pub sha256_plain: Vec<u8>,
}

impl GetMediaResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.media_id.is_empty() {
            put_len_field(out, 1, self.media_id.as_bytes());
        }
        if !self.mime_type.is_empty() {
            put_len_field(out, 2, self.mime_type.as_bytes());
        }
        if !self.data.is_empty() {
            put_len_field(out, 3, &self.data);
        }
        if self.total_size != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.total_size);
        }
        if self.next_offset != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, self.next_offset);
        }
        if self.eof {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.eof));
        }
        if !self.sha256_plain.is_empty() {
            put_len_field(out, 7, &self.sha256_plain);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.media_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.mime_type = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.data = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.total_size = raw,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.next_offset = raw,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.eof = raw != 0,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.sha256_plain = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `UploadMediaRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UploadMediaRequest {
    /// 字段 `upload_id`（1）。
    pub upload_id: String,
    /// 字段 `session_id`（2）。
    pub session_id: String,
    /// 字段 `kind`（3）。
    pub kind: MediaKind,
    /// 字段 `mime_type`（4）。
    pub mime_type: String,
    /// 字段 `filename`（5）。
    pub filename: String,
    /// 字段 `total_size`（6）。
    pub total_size: u64,
    /// 字段 `offset`（7）。
    pub offset: u64,
    /// 字段 `data`（8）。
    pub data: Vec<u8>,
    /// 字段 `eof`（9）。
    pub eof: bool,
    /// 字段 `sha256_plain`（10）。
    pub sha256_plain: Vec<u8>,
}

impl UploadMediaRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.upload_id.is_empty() {
            put_len_field(out, 1, self.upload_id.as_bytes());
        }
        if !self.session_id.is_empty() {
            put_len_field(out, 2, self.session_id.as_bytes());
        }
        if self.kind.value() != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, (self.kind.value() as i64) as u64);
        }
        if !self.mime_type.is_empty() {
            put_len_field(out, 4, self.mime_type.as_bytes());
        }
        if !self.filename.is_empty() {
            put_len_field(out, 5, self.filename.as_bytes());
        }
        if self.total_size != 0 {
            encode_tag(out, 6, 0);
            encode_varint(out, self.total_size);
        }
        if self.offset != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, self.offset);
        }
        if !self.data.is_empty() {
            put_len_field(out, 8, &self.data);
        }
        if self.eof {
            encode_tag(out, 9, 0);
            encode_varint(out, u64::from(self.eof));
        }
        if !self.sha256_plain.is_empty() {
            put_len_field(out, 10, &self.sha256_plain);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.upload_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.kind = MediaKind::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.mime_type = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.filename = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.total_size = raw,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.offset = raw,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.data = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Varint(raw) => out.eof = raw != 0,
                    _ => return Err(wrong_wire_type(9, 0, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => out.sha256_plain = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `UploadMediaResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UploadMediaResponse {
    /// 字段 `upload_id`（1）。
    pub upload_id: String,
    /// 字段 `next_offset`（2）。
    pub next_offset: u64,
    /// 字段 `committed`（3）。
    pub committed: bool,
    /// 字段 `rel_path`（4）。
    pub rel_path: String,
    /// 字段 `sha256_plain`（5）。
    pub sha256_plain: Vec<u8>,
}

impl UploadMediaResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.upload_id.is_empty() {
            put_len_field(out, 1, self.upload_id.as_bytes());
        }
        if self.next_offset != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, self.next_offset);
        }
        if self.committed {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.committed));
        }
        if !self.rel_path.is_empty() {
            put_len_field(out, 4, self.rel_path.as_bytes());
        }
        if !self.sha256_plain.is_empty() {
            put_len_field(out, 5, &self.sha256_plain);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.upload_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.next_offset = raw,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.committed = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.rel_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.sha256_plain = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `HandoverSessionRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HandoverSessionRequest {
    /// 字段 `source_session_id`（1）。
    pub source_session_id: String,
    /// 字段 `target_tool`（2）。
    pub target_tool: String,
    /// 字段 `target_session_id`（3）。
    pub target_session_id: String,
    /// 字段 `cwd`（4）。
    pub cwd: String,
    /// 字段 `handover_note`（5）。
    pub handover_note: String,
    /// 字段 `include_context`（6）。
    pub include_context: bool,
}

impl HandoverSessionRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.source_session_id.is_empty() {
            put_len_field(out, 1, self.source_session_id.as_bytes());
        }
        if !self.target_tool.is_empty() {
            put_len_field(out, 2, self.target_tool.as_bytes());
        }
        if !self.target_session_id.is_empty() {
            put_len_field(out, 3, self.target_session_id.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 4, self.cwd.as_bytes());
        }
        if !self.handover_note.is_empty() {
            put_len_field(out, 5, self.handover_note.as_bytes());
        }
        if self.include_context {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.include_context));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.source_session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.target_tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.target_session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.handover_note = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.include_context = raw != 0,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `HandoverSessionResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HandoverSessionResponse {
    /// 字段 `target_session`（1）。
    pub target_session: Option<Box<Session>>,
    /// 字段 `handed_over_prompt`（2）。
    pub handed_over_prompt: String,
}

impl HandoverSessionResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if let Some(item) = &self.target_session {
            out.nested(1, |child| item.encode_to(child));
        }
        if !self.handed_over_prompt.is_empty() {
            put_len_field(out, 2, self.handed_over_prompt.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => {
                        out.target_session = Some(Box::new(Session::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.handed_over_prompt = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Message`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Message {
    /// 字段 `seq`（1）。
    pub seq: u64,
    /// 字段 `id`（2）。
    pub id: String,
    /// 字段 `role`（3）。
    pub role: Role,
    /// 字段 `parts`（4）。
    pub parts: Vec<Part>,
    /// 字段 `created_unix_ms`（5）。
    pub created_unix_ms: i64,
    /// 字段 `model`（6）。
    pub model: String,
    /// 字段 `conversation_id`（7）。
    pub conversation_id: String,
}

impl Message {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.seq != 0 {
            encode_tag(out, 1, 0);
            encode_varint(out, self.seq);
        }
        if !self.id.is_empty() {
            put_len_field(out, 2, self.id.as_bytes());
        }
        if self.role.value() != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, (self.role.value() as i64) as u64);
        }
        for item in &self.parts {
            out.nested(4, |child| item.encode_to(child));
        }
        if self.created_unix_ms != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, self.created_unix_ms as u64);
        }
        if !self.model.is_empty() {
            put_len_field(out, 6, self.model.as_bytes());
        }
        if !self.conversation_id.is_empty() {
            put_len_field(out, 7, self.conversation_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.seq = raw,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.role = Role::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.parts.push(Part::decode(bytes)?),
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.created_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.model = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `MessageAnchor`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageAnchor {
    /// 字段 `seq`（1）。
    pub seq: u64,
    /// 字段 `message_id`（2）。
    pub message_id: String,
}

impl MessageAnchor {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.seq != 0 {
            encode_tag(out, 1, 0);
            encode_varint(out, self.seq);
        }
        if !self.message_id.is_empty() {
            put_len_field(out, 2, self.message_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.seq = raw,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.message_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `GetMessagesRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetMessagesRequest {
    /// 字段 `tool`（1）。
    pub tool: String,
    /// 字段 `conversation_id`（2）。
    pub conversation_id: String,
    /// 字段 `limit`（4）。
    pub limit: u32,
    /// 字段 `anchor`（6）。
    pub anchor: Option<Box<MessageAnchor>>,
    /// oneof `cursor`。
    pub cursor: Option<GetMessagesRequestCursor>,
}

/// `GetMessagesRequest` 的 oneof `cursor`。
#[derive(Clone, Debug, PartialEq)]
pub enum GetMessagesRequestCursor {
    /// 字段 `after_seq`（3）。
    AfterSeq(u64),
    /// 字段 `before_seq`（5）。
    BeforeSeq(u64),
}

impl GetMessagesRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.tool.is_empty() {
            put_len_field(out, 1, self.tool.as_bytes());
        }
        if !self.conversation_id.is_empty() {
            put_len_field(out, 2, self.conversation_id.as_bytes());
        }
        if self.limit != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.limit));
        }
        if let Some(item) = &self.anchor {
            out.nested(6, |child| item.encode_to(child));
        }
        if let Some(kind) = &self.cursor {
            match kind {
                GetMessagesRequestCursor::AfterSeq(value) => {
                    encode_tag(out, 3, 0);
                    encode_varint(out, (*value as i64) as u64);
                }
                GetMessagesRequestCursor::BeforeSeq(value) => {
                    encode_tag(out, 5, 0);
                    encode_varint(out, (*value as i64) as u64);
                }
            }
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if out.cursor.is_some() && matches!(field_number, 3 | 5) {
                return Err(CodecError::DuplicateChoice);
            }
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.limit = raw as u32,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => {
                        out.anchor = Some(Box::new(MessageAnchor::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => {
                        out.cursor = Some(GetMessagesRequestCursor::AfterSeq(raw))
                    }
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => {
                        out.cursor = Some(GetMessagesRequestCursor::BeforeSeq(raw))
                    }
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `GetMessagesResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetMessagesResponse {
    /// 字段 `messages`（1）。
    pub messages: Vec<Message>,
    /// 字段 `has_more`（2）。
    pub has_more: bool,
    /// 字段 `latest_seq`（4）。
    pub latest_seq: u64,
    /// 字段 `reset_reason`（5）。
    pub reset_reason: ResetReason,
}

impl GetMessagesResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        for item in &self.messages {
            out.nested(1, |child| item.encode_to(child));
        }
        if self.has_more {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.has_more));
        }
        if self.latest_seq != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.latest_seq);
        }
        if self.reset_reason.value() != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, (self.reset_reason.value() as i64) as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.messages.push(Message::decode(bytes)?),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.has_more = raw != 0,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.latest_seq = raw,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => {
                        out.reset_reason = ResetReason::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SubscribeRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubscribeRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `streams`（2）。
    pub streams: Vec<Stream>,
    /// 字段 `after_seq`（3）。
    pub after_seq: u64,
    /// 字段 `initial_tail_limit`（4）。
    pub initial_tail_limit: u32,
}

impl SubscribeRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.streams.is_empty() {
            out.nested(2, |payload| {
                for item in &self.streams {
                    encode_varint(payload, (item.value() as i64) as u64);
                }
            });
        }
        if self.after_seq != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, self.after_seq);
        }
        if self.initial_tail_limit != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.initial_tail_limit));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => {
                        let mut pos = 0usize;
                        while pos < bytes.len() {
                            let (raw, next) = read_varint(bytes, pos)?;
                            out.streams.push(Stream::from_value(raw as i32));
                            pos = next;
                        }
                    }
                    FieldValue::Varint(raw) => out.streams.push(Stream::from_value(raw as i32)),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.after_seq = raw,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.initial_tail_limit = raw as u32,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `UnsubscribeRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnsubscribeRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
}

impl UnsubscribeRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Screen`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Screen {
    /// 字段 `revision`（1）。
    pub revision: u64,
    /// 字段 `cols`（2）。
    pub cols: u32,
    /// 字段 `rows`（3）。
    pub rows: u32,
    /// 字段 `ansi`（4）。
    pub ansi: Vec<u8>,
    /// 字段 `cursor_row`（5）。
    pub cursor_row: u32,
    /// 字段 `cursor_col`（6）。
    pub cursor_col: u32,
}

impl Screen {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.revision != 0 {
            encode_tag(out, 1, 0);
            encode_varint(out, self.revision);
        }
        if self.cols != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.cols));
        }
        if self.rows != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.rows));
        }
        if !self.ansi.is_empty() {
            put_len_field(out, 4, &self.ansi);
        }
        if self.cursor_row != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.cursor_row));
        }
        if self.cursor_col != 0 {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.cursor_col));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.revision = raw,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.cols = raw as u32,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.rows = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.ansi = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.cursor_row = raw as u32,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.cursor_col = raw as u32,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SessionClosed`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionClosed {
    /// 字段 `reason`（1）。
    pub reason: String,
}

impl SessionClosed {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.reason.is_empty() {
            put_len_field(out, 1, self.reason.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.reason = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `StreamingDraft`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamingDraft {
    /// 字段 `active`（1）。
    pub active: bool,
    /// 字段 `text`（2）。
    pub text: String,
    /// 字段 `model`（3）。
    pub model: String,
    /// 字段 `thinking`（4）。
    pub thinking: String,
    /// 字段 `status`（5）。
    pub status: String,
    /// 字段 `turn_id`（6）。
    pub turn_id: String,
    /// 字段 `revision`（7）。
    pub revision: u64,
}

impl StreamingDraft {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.active {
            encode_tag(out, 1, 0);
            encode_varint(out, u64::from(self.active));
        }
        if !self.text.is_empty() {
            put_len_field(out, 2, self.text.as_bytes());
        }
        if !self.model.is_empty() {
            put_len_field(out, 3, self.model.as_bytes());
        }
        if !self.thinking.is_empty() {
            put_len_field(out, 4, self.thinking.as_bytes());
        }
        if !self.status.is_empty() {
            put_len_field(out, 5, self.status.as_bytes());
        }
        if !self.turn_id.is_empty() {
            put_len_field(out, 6, self.turn_id.as_bytes());
        }
        if self.revision != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, self.revision);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.active = raw != 0,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.model = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.thinking = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.status = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.turn_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.revision = raw,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `InteractiveDialogOption`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InteractiveDialogOption {
    /// 字段 `label`（1）。
    pub label: String,
    /// 字段 `description`（2）。
    pub description: String,
    /// 字段 `selected`（3）。
    pub selected: bool,
    /// 字段 `current`（4）。
    pub current: bool,
}

impl InteractiveDialogOption {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.label.is_empty() {
            put_len_field(out, 1, self.label.as_bytes());
        }
        if !self.description.is_empty() {
            put_len_field(out, 2, self.description.as_bytes());
        }
        if self.selected {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.selected));
        }
        if self.current {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.current));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.label = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.description = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.selected = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.current = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `InteractiveDialog`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InteractiveDialog {
    /// 字段 `open`（1）。
    pub open: bool,
    /// 字段 `kind`（2）。
    pub kind: String,
    /// 字段 `title`（3）。
    pub title: String,
    /// 字段 `subtitle`（4）。
    pub subtitle: String,
    /// 字段 `query`（5）。
    pub query: String,
    /// 字段 `options`（6）。
    pub options: Vec<InteractiveDialogOption>,
    /// 字段 `selected_index`（7）。
    pub selected_index: i32,
    /// 字段 `hint`（8）。
    pub hint: String,
    /// 字段 `searchable`（9）。
    pub searchable: bool,
}

impl InteractiveDialog {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.open {
            encode_tag(out, 1, 0);
            encode_varint(out, u64::from(self.open));
        }
        if !self.kind.is_empty() {
            put_len_field(out, 2, self.kind.as_bytes());
        }
        if !self.title.is_empty() {
            put_len_field(out, 3, self.title.as_bytes());
        }
        if !self.subtitle.is_empty() {
            put_len_field(out, 4, self.subtitle.as_bytes());
        }
        if !self.query.is_empty() {
            put_len_field(out, 5, self.query.as_bytes());
        }
        for item in &self.options {
            out.nested(6, |child| item.encode_to(child));
        }
        if self.selected_index != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, (self.selected_index as i64) as u64);
        }
        if !self.hint.is_empty() {
            put_len_field(out, 8, self.hint.as_bytes());
        }
        if self.searchable {
            encode_tag(out, 9, 0);
            encode_varint(out, u64::from(self.searchable));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.open = raw != 0,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.kind = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.title = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.subtitle = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.query = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => {
                        out.options.push(InteractiveDialogOption::decode(bytes)?)
                    }
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.selected_index = raw as i32,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.hint = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Varint(raw) => out.searchable = raw != 0,
                    _ => return Err(wrong_wire_type(9, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SessionEvent`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionEvent {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `event_seq`（2）。
    pub event_seq: u64,
    /// oneof `kind`。
    pub kind: Option<SessionEventKind>,
}

/// `SessionEvent` 的 oneof `kind`。
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEventKind {
    /// 字段 `message`（10）。
    Message(Message),
    /// 字段 `screen`（11）。
    Screen(Screen),
    /// 字段 `updated`（12）。
    Updated(Session),
    /// 字段 `closed`（13）。
    Closed(SessionClosed),
    /// 字段 `reset`（14）。
    Reset(bool),
    /// 字段 `draft`（15）。
    Draft(StreamingDraft),
    /// 字段 `dialog`（16）。
    Dialog(InteractiveDialog),
    /// 字段 `config_updated`（17）。
    ConfigUpdated(SessionConfig),
    /// 字段 `runtime_request`（18）。
    RuntimeRequest(RuntimeRequest),
    /// 字段 `pty_output`（19）。
    PtyOutput(PtyOutput),
}

impl SessionEvent {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if self.event_seq != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, self.event_seq);
        }
        if let Some(kind) = &self.kind {
            match kind {
                SessionEventKind::Message(value) => out.nested(10, |child| value.encode_to(child)),
                SessionEventKind::Screen(value) => out.nested(11, |child| value.encode_to(child)),
                SessionEventKind::Updated(value) => out.nested(12, |child| value.encode_to(child)),
                SessionEventKind::Closed(value) => out.nested(13, |child| value.encode_to(child)),
                SessionEventKind::Reset(value) => {
                    encode_tag(out, 14, 0);
                    encode_varint(out, u64::from(*value));
                }
                SessionEventKind::Draft(value) => out.nested(15, |child| value.encode_to(child)),
                SessionEventKind::Dialog(value) => out.nested(16, |child| value.encode_to(child)),
                SessionEventKind::ConfigUpdated(value) => {
                    out.nested(17, |child| value.encode_to(child))
                }
                SessionEventKind::RuntimeRequest(value) => {
                    out.nested(18, |child| value.encode_to(child))
                }
                SessionEventKind::PtyOutput(value) => {
                    out.nested(19, |child| value.encode_to(child))
                }
            }
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.event_seq = raw,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::Message(Message::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::Screen(Screen::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(11, 2, value)),
                },
                12 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::Updated(Session::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(12, 2, value)),
                },
                13 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::Closed(SessionClosed::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(13, 2, value)),
                },
                14 => match value {
                    FieldValue::Varint(raw) => out.kind = Some(SessionEventKind::Reset(raw != 0)),
                    _ => return Err(wrong_wire_type(14, 0, value)),
                },
                15 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::Draft(StreamingDraft::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(15, 2, value)),
                },
                16 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::Dialog(InteractiveDialog::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(16, 2, value)),
                },
                17 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::ConfigUpdated(SessionConfig::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(17, 2, value)),
                },
                18 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::RuntimeRequest(RuntimeRequest::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(18, 2, value)),
                },
                19 => match value {
                    FieldValue::Len(bytes) => {
                        out.kind = Some(SessionEventKind::PtyOutput(PtyOutput::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(19, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `InputRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `text`（2）。
    pub text: String,
    /// 字段 `submit`（3）。
    pub submit: bool,
    /// 字段 `delivery`（4）。
    pub delivery: String,
}

impl InputRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.text.is_empty() {
            put_len_field(out, 2, self.text.as_bytes());
        }
        if self.submit {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.submit));
        }
        if !self.delivery.is_empty() {
            put_len_field(out, 4, self.delivery.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.submit = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.delivery = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `KeysRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeysRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `keys`（2）。
    pub keys: Vec<Key>,
}

impl KeysRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.keys.is_empty() {
            out.nested(2, |payload| {
                for item in &self.keys {
                    encode_varint(payload, (item.value() as i64) as u64);
                }
            });
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => {
                        let mut pos = 0usize;
                        while pos < bytes.len() {
                            let (raw, next) = read_varint(bytes, pos)?;
                            out.keys.push(Key::from_value(raw as i32));
                            pos = next;
                        }
                    }
                    FieldValue::Varint(raw) => out.keys.push(Key::from_value(raw as i32)),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `StartSessionRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartSessionRequest {
    /// 字段 `tool`（1）。
    pub tool: String,
    /// 字段 `cwd`（2）。
    pub cwd: String,
    /// 字段 `resume_conversation_id`（3）。
    pub resume_conversation_id: String,
    /// oneof `target`。
    pub target: Option<StartSessionRequestTarget>,
}

/// `StartSessionRequest` 的 oneof `target`。
#[derive(Clone, Debug, PartialEq)]
pub enum StartSessionRequestTarget {
    /// 字段 `native`（8）。
    Native(NativeStart),
    /// 字段 `attach_existing`（9）。
    AttachExisting(AttachExisting),
    /// 字段 `pty`（10）。
    Pty(PtyStart),
    /// 字段 `fork`（11）。
    Fork(ForkStart),
}

impl StartSessionRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.tool.is_empty() {
            put_len_field(out, 1, self.tool.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 2, self.cwd.as_bytes());
        }
        if !self.resume_conversation_id.is_empty() {
            put_len_field(out, 3, self.resume_conversation_id.as_bytes());
        }
        if let Some(kind) = &self.target {
            match kind {
                StartSessionRequestTarget::Native(value) => {
                    out.nested(8, |child| value.encode_to(child))
                }
                StartSessionRequestTarget::AttachExisting(value) => {
                    out.nested(9, |child| value.encode_to(child))
                }
                StartSessionRequestTarget::Pty(value) => {
                    out.nested(10, |child| value.encode_to(child))
                }
                StartSessionRequestTarget::Fork(value) => {
                    out.nested(11, |child| value.encode_to(child))
                }
            }
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if out.target.is_some() && matches!(field_number, 8..=11) {
                return Err(CodecError::DuplicateChoice);
            }
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.resume_conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => {
                        out.target = Some(StartSessionRequestTarget::Native(NativeStart::decode(
                            bytes,
                        )?))
                    }
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => {
                        out.target = Some(StartSessionRequestTarget::AttachExisting(
                            AttachExisting::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => {
                        out.target = Some(StartSessionRequestTarget::Pty(PtyStart::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                11 => match value {
                    FieldValue::Len(bytes) => {
                        out.target =
                            Some(StartSessionRequestTarget::Fork(ForkStart::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(11, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ForkStart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForkStart {
    /// 字段 `conversation_id`（1）。
    pub conversation_id: String,
}

impl ForkStart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.conversation_id.is_empty() {
            put_len_field(out, 1, self.conversation_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `NativeStart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NativeStart {
    /// 字段 `source_terminal_id`（1）。
    pub source_terminal_id: String,
}

impl NativeStart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.source_terminal_id.is_empty() {
            put_len_field(out, 1, self.source_terminal_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.source_terminal_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `AttachExisting`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttachExisting {}

impl AttachExisting {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        let _ = out;
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        decode_fields(bytes, |_field_number, _value| Ok(()))?;
        Ok(Self::default())
    }
}

/// Proto 消息 `PtyStart`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PtyStart {
    /// 字段 `cols`（1）。
    pub cols: u32,
    /// 字段 `rows`（2）。
    pub rows: u32,
}

impl PtyStart {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.cols != 0 {
            encode_tag(out, 1, 0);
            encode_varint(out, u64::from(self.cols));
        }
        if self.rows != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.rows));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.cols = raw as u32,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.rows = raw as u32,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `StartSessionResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartSessionResponse {
    /// 字段 `session`（1）。
    pub session: Option<Box<Session>>,
}

impl StartSessionResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if let Some(item) = &self.session {
            out.nested(1, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.session = Some(Box::new(Session::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `StopSessionRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StopSessionRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
}

impl StopSessionRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `Presence`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Presence {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `source`（2）。
    pub source: PresenceSource,
    /// 字段 `typing`（3）。
    pub typing: bool,
}

impl Presence {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if self.source.value() != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, (self.source.value() as i64) as u64);
        }
        if self.typing {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.typing));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.source = PresenceSource::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.typing = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListFilesRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListFilesRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `cwd`（2）。
    pub cwd: String,
    /// 字段 `query`（3）。
    pub query: String,
    /// 字段 `limit`（4）。
    pub limit: u32,
}

impl ListFilesRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 2, self.cwd.as_bytes());
        }
        if !self.query.is_empty() {
            put_len_field(out, 3, self.query.as_bytes());
        }
        if self.limit != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.limit));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.query = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.limit = raw as u32,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `FileEntry`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileEntry {
    /// 字段 `rel_path`（1）。
    pub rel_path: String,
    /// 字段 `is_dir`（2）。
    pub is_dir: bool,
    /// 字段 `size_bytes`（3）。
    pub size_bytes: u64,
}

impl FileEntry {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.rel_path.is_empty() {
            put_len_field(out, 1, self.rel_path.as_bytes());
        }
        if self.is_dir {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.is_dir));
        }
        if self.size_bytes != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, self.size_bytes);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.rel_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.is_dir = raw != 0,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.size_bytes = raw,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListFilesResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListFilesResponse {
    /// 字段 `root_cwd`（1）。
    pub root_cwd: String,
    /// 字段 `files`（2）。
    pub files: Vec<FileEntry>,
    /// 字段 `truncated`（3）。
    pub truncated: bool,
}

impl ListFilesResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.root_cwd.is_empty() {
            put_len_field(out, 1, self.root_cwd.as_bytes());
        }
        for item in &self.files {
            out.nested(2, |child| item.encode_to(child));
        }
        if self.truncated {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.truncated));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.root_cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.files.push(FileEntry::decode(bytes)?),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.truncated = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SlashCommand`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SlashCommand {
    /// 字段 `name`（1）。
    pub name: String,
    /// 字段 `description`（2）。
    pub description: String,
    /// 字段 `args_hint`（3）。
    pub args_hint: String,
    /// 字段 `source`（4）。
    pub source: SlashCommandSource,
}

impl SlashCommand {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.name.is_empty() {
            put_len_field(out, 1, self.name.as_bytes());
        }
        if !self.description.is_empty() {
            put_len_field(out, 2, self.description.as_bytes());
        }
        if !self.args_hint.is_empty() {
            put_len_field(out, 3, self.args_hint.as_bytes());
        }
        if self.source.value() != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, (self.source.value() as i64) as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.description = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.args_hint = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => {
                        out.source = SlashCommandSource::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListCommandsRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListCommandsRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `tool`（2）。
    pub tool: String,
    /// 字段 `cwd`（3）。
    pub cwd: String,
}

impl ListCommandsRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.tool.is_empty() {
            put_len_field(out, 2, self.tool.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 3, self.cwd.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListCommandsResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListCommandsResponse {
    /// 字段 `commands`（1）。
    pub commands: Vec<SlashCommand>,
}

impl ListCommandsResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        for item in &self.commands {
            out.nested(1, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.commands.push(SlashCommand::decode(bytes)?),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ModelOption`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelOption {
    /// 字段 `id`（1）。
    pub id: String,
    /// 字段 `provider`（2）。
    pub provider: String,
    /// 字段 `name`（3）。
    pub name: String,
    /// 字段 `reasoning`（4）。
    pub reasoning: bool,
    /// 字段 `thinking_levels`（5）。
    pub thinking_levels: Vec<String>,
    /// 字段 `current`（6）。
    pub current: bool,
}

impl ModelOption {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.id.is_empty() {
            put_len_field(out, 1, self.id.as_bytes());
        }
        if !self.provider.is_empty() {
            put_len_field(out, 2, self.provider.as_bytes());
        }
        if !self.name.is_empty() {
            put_len_field(out, 3, self.name.as_bytes());
        }
        if self.reasoning {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.reasoning));
        }
        for item in &self.thinking_levels {
            put_len_field(out, 5, item.as_bytes());
        }
        if self.current {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.current));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.provider = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.reasoning = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.thinking_levels.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.current = raw != 0,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ContextUsage`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextUsage {
    /// 字段 `used_tokens`（1）。
    pub used_tokens: u64,
    /// 字段 `max_tokens`（2）。
    pub max_tokens: u64,
    /// 字段 `percent`（3）。
    pub percent: i32,
    /// 字段 `input_tokens`（4）。
    pub input_tokens: u64,
    /// 字段 `output_tokens`（5）。
    pub output_tokens: u64,
    /// 字段 `cache_read_tokens`（6）。
    pub cache_read_tokens: u64,
    /// 字段 `cache_write_tokens`（7）。
    pub cache_write_tokens: u64,
    /// 字段 `cost_usd`（8）。
    pub cost_usd: f64,
    /// 字段 `has_cost`（9）。
    pub has_cost: bool,
}

impl ContextUsage {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.used_tokens != 0 {
            encode_tag(out, 1, 0);
            encode_varint(out, self.used_tokens);
        }
        if self.max_tokens != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, self.max_tokens);
        }
        if self.percent != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, (self.percent as i64) as u64);
        }
        if self.input_tokens != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.input_tokens);
        }
        if self.output_tokens != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, self.output_tokens);
        }
        if self.cache_read_tokens != 0 {
            encode_tag(out, 6, 0);
            encode_varint(out, self.cache_read_tokens);
        }
        if self.cache_write_tokens != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, self.cache_write_tokens);
        }
        if self.cost_usd != 0.0 {
            encode_tag(out, 8, 1);
            out.extend_from_slice(&self.cost_usd.to_bits().to_le_bytes());
        }
        if self.has_cost {
            encode_tag(out, 9, 0);
            encode_varint(out, u64::from(self.has_cost));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.used_tokens = raw,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.max_tokens = raw,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.percent = raw as i32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.input_tokens = raw,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.output_tokens = raw,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.cache_read_tokens = raw,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.cache_write_tokens = raw,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Fixed64(raw) => out.cost_usd = f64::from_bits(raw),
                    _ => return Err(wrong_wire_type(8, 1, value)),
                },
                9 => match value {
                    FieldValue::Varint(raw) => out.has_cost = raw != 0,
                    _ => return Err(wrong_wire_type(9, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `QuotaWindow`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuotaWindow {
    /// 字段 `label`（1）。
    pub label: String,
    /// 字段 `used_percent`（2）。
    pub used_percent: i32,
    /// 字段 `window_minutes`（3）。
    pub window_minutes: u64,
    /// 字段 `resets_at_unix_sec`（4）。
    pub resets_at_unix_sec: i64,
}

impl QuotaWindow {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.label.is_empty() {
            put_len_field(out, 1, self.label.as_bytes());
        }
        if self.used_percent != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, (self.used_percent as i64) as u64);
        }
        if self.window_minutes != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, self.window_minutes);
        }
        if self.resets_at_unix_sec != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.resets_at_unix_sec as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.label = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.used_percent = raw as i32,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.window_minutes = raw,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.resets_at_unix_sec = raw as i64,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `QuotaInfo`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuotaInfo {
    /// 字段 `plan`（1）。
    pub plan: String,
    /// 字段 `windows`（2）。
    pub windows: Vec<QuotaWindow>,
    /// 字段 `summary`（3）。
    pub summary: String,
    /// 字段 `updated_unix_ms`（4）。
    pub updated_unix_ms: i64,
}

impl QuotaInfo {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.plan.is_empty() {
            put_len_field(out, 1, self.plan.as_bytes());
        }
        for item in &self.windows {
            out.nested(2, |child| item.encode_to(child));
        }
        if !self.summary.is_empty() {
            put_len_field(out, 3, self.summary.as_bytes());
        }
        if self.updated_unix_ms != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.updated_unix_ms as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.plan = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.windows.push(QuotaWindow::decode(bytes)?),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.summary = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.updated_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SessionConfig`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionConfig {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `model`（2）。
    pub model: String,
    /// 字段 `thinking_level`（3）。
    pub thinking_level: String,
    /// 字段 `runtime_mode`（4）。
    pub runtime_mode: RuntimeMode,
    /// 字段 `available_models`（5）。
    pub available_models: Vec<ModelOption>,
    /// 字段 `available_thinking_levels`（6）。
    pub available_thinking_levels: Vec<String>,
    /// 字段 `supported_runtime_modes`（7）。
    pub supported_runtime_modes: Vec<RuntimeMode>,
    /// 字段 `supports_mid_turn_config`（8）。
    pub supports_mid_turn_config: bool,
    /// 字段 `supports_steer`（9）。
    pub supports_steer: bool,
    /// 字段 `supports_interrupt`（10）。
    pub supports_interrupt: bool,
    /// 字段 `is_running`（11）。
    pub is_running: bool,
    /// 字段 `context_usage`（12）。
    pub context_usage: Option<Box<ContextUsage>>,
    /// 字段 `quota`（13）。
    pub quota: Option<Box<QuotaInfo>>,
    /// 字段 `turn_started_unix_ms`（14）。
    pub turn_started_unix_ms: i64,
}

impl SessionConfig {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.model.is_empty() {
            put_len_field(out, 2, self.model.as_bytes());
        }
        if !self.thinking_level.is_empty() {
            put_len_field(out, 3, self.thinking_level.as_bytes());
        }
        if self.runtime_mode.value() != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, (self.runtime_mode.value() as i64) as u64);
        }
        for item in &self.available_models {
            out.nested(5, |child| item.encode_to(child));
        }
        for item in &self.available_thinking_levels {
            put_len_field(out, 6, item.as_bytes());
        }
        if !self.supported_runtime_modes.is_empty() {
            out.nested(7, |payload| {
                for item in &self.supported_runtime_modes {
                    encode_varint(payload, (item.value() as i64) as u64);
                }
            });
        }
        if self.supports_mid_turn_config {
            encode_tag(out, 8, 0);
            encode_varint(out, u64::from(self.supports_mid_turn_config));
        }
        if self.supports_steer {
            encode_tag(out, 9, 0);
            encode_varint(out, u64::from(self.supports_steer));
        }
        if self.supports_interrupt {
            encode_tag(out, 10, 0);
            encode_varint(out, u64::from(self.supports_interrupt));
        }
        if self.is_running {
            encode_tag(out, 11, 0);
            encode_varint(out, u64::from(self.is_running));
        }
        if let Some(item) = &self.context_usage {
            out.nested(12, |child| item.encode_to(child));
        }
        if let Some(item) = &self.quota {
            out.nested(13, |child| item.encode_to(child));
        }
        if self.turn_started_unix_ms != 0 {
            encode_tag(out, 14, 0);
            encode_varint(out, self.turn_started_unix_ms as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.model = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.thinking_level = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => {
                        out.runtime_mode = RuntimeMode::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => {
                        out.available_models.push(ModelOption::decode(bytes)?)
                    }
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => {
                        out.available_thinking_levels.push(decode_string(bytes)?)
                    }
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => {
                        let mut pos = 0usize;
                        while pos < bytes.len() {
                            let (raw, next) = read_varint(bytes, pos)?;
                            out.supported_runtime_modes
                                .push(RuntimeMode::from_value(raw as i32));
                            pos = next;
                        }
                    }
                    FieldValue::Varint(raw) => out
                        .supported_runtime_modes
                        .push(RuntimeMode::from_value(raw as i32)),
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Varint(raw) => out.supports_mid_turn_config = raw != 0,
                    _ => return Err(wrong_wire_type(8, 0, value)),
                },
                9 => match value {
                    FieldValue::Varint(raw) => out.supports_steer = raw != 0,
                    _ => return Err(wrong_wire_type(9, 0, value)),
                },
                10 => match value {
                    FieldValue::Varint(raw) => out.supports_interrupt = raw != 0,
                    _ => return Err(wrong_wire_type(10, 0, value)),
                },
                11 => match value {
                    FieldValue::Varint(raw) => out.is_running = raw != 0,
                    _ => return Err(wrong_wire_type(11, 0, value)),
                },
                12 => match value {
                    FieldValue::Len(bytes) => {
                        out.context_usage = Some(Box::new(ContextUsage::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(12, 2, value)),
                },
                13 => match value {
                    FieldValue::Len(bytes) => out.quota = Some(Box::new(QuotaInfo::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(13, 2, value)),
                },
                14 => match value {
                    FieldValue::Varint(raw) => out.turn_started_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(14, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `GetSessionConfigRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetSessionConfigRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
}

impl GetSessionConfigRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SetSessionConfigRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SetSessionConfigRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `model`（2）。
    pub model: String,
    /// 字段 `thinking_level`（3）。
    pub thinking_level: String,
    /// 字段 `runtime_mode`（4）。
    pub runtime_mode: RuntimeMode,
}

impl SetSessionConfigRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.model.is_empty() {
            put_len_field(out, 2, self.model.as_bytes());
        }
        if !self.thinking_level.is_empty() {
            put_len_field(out, 3, self.thinking_level.as_bytes());
        }
        if self.runtime_mode.value() != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, (self.runtime_mode.value() as i64) as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.model = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.thinking_level = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => {
                        out.runtime_mode = RuntimeMode::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `AgentDefault`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentDefault {
    /// 字段 `tool`（1）。
    pub tool: String,
    /// 字段 `model`（2）。
    pub model: String,
    /// 字段 `thinking_level`（3）。
    pub thinking_level: String,
}

impl AgentDefault {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.tool.is_empty() {
            put_len_field(out, 1, self.tool.as_bytes());
        }
        if !self.model.is_empty() {
            put_len_field(out, 2, self.model.as_bytes());
        }
        if !self.thinking_level.is_empty() {
            put_len_field(out, 3, self.thinking_level.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.model = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.thinking_level = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `AgentDefaultResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentDefaultResponse {
    /// 字段 `default`（1）。
    pub default: Option<Box<AgentDefault>>,
}

impl AgentDefaultResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if let Some(item) = &self.default {
            out.nested(1, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => {
                        out.default = Some(Box::new(AgentDefault::decode(bytes)?))
                    }
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `GetAgentDefaultRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetAgentDefaultRequest {
    /// 字段 `tool`（1）。
    pub tool: String,
}

impl GetAgentDefaultRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.tool.is_empty() {
            put_len_field(out, 1, self.tool.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SetAgentDefaultRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SetAgentDefaultRequest {
    /// 字段 `tool`（1）。
    pub tool: String,
    /// 字段 `model`（2）。
    pub model: String,
    /// 字段 `thinking_level`（3）。
    pub thinking_level: String,
}

impl SetAgentDefaultRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.tool.is_empty() {
            put_len_field(out, 1, self.tool.as_bytes());
        }
        if !self.model.is_empty() {
            put_len_field(out, 2, self.model.as_bytes());
        }
        if !self.thinking_level.is_empty() {
            put_len_field(out, 3, self.thinking_level.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.model = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.thinking_level = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ClearAgentDefaultRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClearAgentDefaultRequest {
    /// 字段 `tool`（1）。
    pub tool: String,
}

impl ClearAgentDefaultRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.tool.is_empty() {
            put_len_field(out, 1, self.tool.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RuntimeRequestOption`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeRequestOption {
    /// 字段 `id`（1）。
    pub id: String,
    /// 字段 `label`（2）。
    pub label: String,
    /// 字段 `description`（3）。
    pub description: String,
    /// 字段 `preview`（4）。
    pub preview: String,
}

impl RuntimeRequestOption {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.id.is_empty() {
            put_len_field(out, 1, self.id.as_bytes());
        }
        if !self.label.is_empty() {
            put_len_field(out, 2, self.label.as_bytes());
        }
        if !self.description.is_empty() {
            put_len_field(out, 3, self.description.as_bytes());
        }
        if !self.preview.is_empty() {
            put_len_field(out, 4, self.preview.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.label = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.description = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.preview = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RuntimeQuestion`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeQuestion {
    /// 字段 `id`（1）。
    pub id: String,
    /// 字段 `header`（2）。
    pub header: String,
    /// 字段 `question`（3）。
    pub question: String,
    /// 字段 `options`（4）。
    pub options: Vec<RuntimeRequestOption>,
    /// 字段 `multi_select`（5）。
    pub multi_select: bool,
    /// 字段 `allow_custom_answer`（6）。
    pub allow_custom_answer: bool,
}

impl RuntimeQuestion {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.id.is_empty() {
            put_len_field(out, 1, self.id.as_bytes());
        }
        if !self.header.is_empty() {
            put_len_field(out, 2, self.header.as_bytes());
        }
        if !self.question.is_empty() {
            put_len_field(out, 3, self.question.as_bytes());
        }
        for item in &self.options {
            out.nested(4, |child| item.encode_to(child));
        }
        if self.multi_select {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.multi_select));
        }
        if self.allow_custom_answer {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.allow_custom_answer));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.header = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.question = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => {
                        out.options.push(RuntimeRequestOption::decode(bytes)?)
                    }
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.multi_select = raw != 0,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.allow_custom_answer = raw != 0,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RuntimeRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeRequest {
    /// 字段 `request_id`（1）。
    pub request_id: String,
    /// 字段 `kind`（2）。
    pub kind: RuntimeRequestKind,
    /// 字段 `resolved`（3）。
    pub resolved: bool,
    /// 字段 `title`（4）。
    pub title: String,
    /// 字段 `detail`（5）。
    pub detail: String,
    /// 字段 `tool_name`（6）。
    pub tool_name: String,
    /// 字段 `approval_options`（7）。
    pub approval_options: Vec<RuntimeRequestOption>,
    /// 字段 `questions`（8）。
    pub questions: Vec<RuntimeQuestion>,
    /// 字段 `dismissible`（9）。
    pub dismissible: bool,
}

impl RuntimeRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.request_id.is_empty() {
            put_len_field(out, 1, self.request_id.as_bytes());
        }
        if self.kind.value() != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, (self.kind.value() as i64) as u64);
        }
        if self.resolved {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.resolved));
        }
        if !self.title.is_empty() {
            put_len_field(out, 4, self.title.as_bytes());
        }
        if !self.detail.is_empty() {
            put_len_field(out, 5, self.detail.as_bytes());
        }
        if !self.tool_name.is_empty() {
            put_len_field(out, 6, self.tool_name.as_bytes());
        }
        for item in &self.approval_options {
            out.nested(7, |child| item.encode_to(child));
        }
        for item in &self.questions {
            out.nested(8, |child| item.encode_to(child));
        }
        if self.dismissible {
            encode_tag(out, 9, 0);
            encode_varint(out, u64::from(self.dismissible));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.request_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => {
                        out.kind = RuntimeRequestKind::from_value(raw as i32)
                    }
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.resolved = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.title = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.detail = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.tool_name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out
                        .approval_options
                        .push(RuntimeRequestOption::decode(bytes)?),
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.questions.push(RuntimeQuestion::decode(bytes)?),
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Varint(raw) => out.dismissible = raw != 0,
                    _ => return Err(wrong_wire_type(9, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RuntimeAnswer`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeAnswer {
    /// 字段 `question_id`（1）。
    pub question_id: String,
    /// 字段 `selected_values`（2）。
    pub selected_values: Vec<String>,
    /// 字段 `custom_text`（3）。
    pub custom_text: String,
}

impl RuntimeAnswer {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.question_id.is_empty() {
            put_len_field(out, 1, self.question_id.as_bytes());
        }
        for item in &self.selected_values {
            put_len_field(out, 2, item.as_bytes());
        }
        if !self.custom_text.is_empty() {
            put_len_field(out, 3, self.custom_text.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.question_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.selected_values.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.custom_text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RespondRuntimeRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RespondRuntimeRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `request_id`（2）。
    pub request_id: String,
    /// oneof `response`。
    pub response: Option<RespondRuntimeRequestResponse>,
}

/// `RespondRuntimeRequest` 的 oneof `response`。
#[derive(Clone, Debug, PartialEq)]
pub enum RespondRuntimeRequestResponse {
    /// 字段 `approval`（7）。
    Approval(RuntimeApproval),
    /// 字段 `answers`（8）。
    Answers(RuntimeAnswers),
    /// 字段 `cancel`（9）。
    Cancel(RuntimeCancel),
}

impl RespondRuntimeRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.request_id.is_empty() {
            put_len_field(out, 2, self.request_id.as_bytes());
        }
        if let Some(kind) = &self.response {
            match kind {
                RespondRuntimeRequestResponse::Approval(value) => {
                    out.nested(7, |child| value.encode_to(child))
                }
                RespondRuntimeRequestResponse::Answers(value) => {
                    out.nested(8, |child| value.encode_to(child))
                }
                RespondRuntimeRequestResponse::Cancel(value) => {
                    out.nested(9, |child| value.encode_to(child))
                }
            }
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if out.response.is_some() && matches!(field_number, 7..=9) {
                return Err(CodecError::DuplicateChoice);
            }
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.request_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => {
                        out.response = Some(RespondRuntimeRequestResponse::Approval(
                            RuntimeApproval::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => {
                        out.response = Some(RespondRuntimeRequestResponse::Answers(
                            RuntimeAnswers::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => {
                        out.response = Some(RespondRuntimeRequestResponse::Cancel(
                            RuntimeCancel::decode(bytes)?,
                        ))
                    }
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RuntimeApproval`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeApproval {
    /// 字段 `decision`（1）。
    pub decision: String,
    /// 字段 `feedback`（2）。
    pub feedback: String,
}

impl RuntimeApproval {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.decision.is_empty() {
            put_len_field(out, 1, self.decision.as_bytes());
        }
        if !self.feedback.is_empty() {
            put_len_field(out, 2, self.feedback.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.decision = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.feedback = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RuntimeAnswers`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeAnswers {
    /// 字段 `items`（1）。
    pub items: Vec<RuntimeAnswer>,
}

impl RuntimeAnswers {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        for item in &self.items {
            out.nested(1, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.items.push(RuntimeAnswer::decode(bytes)?),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `RuntimeCancel`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeCancel {}

impl RuntimeCancel {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        let _ = out;
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        decode_fields(bytes, |_field_number, _value| Ok(()))?;
        Ok(Self::default())
    }
}

/// Proto 消息 `InterruptTurnRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InterruptTurnRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
}

impl InterruptTurnRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ChangedFile`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChangedFile {
    /// 字段 `path`（1）。
    pub path: String,
    /// 字段 `status`（2）。
    pub status: String,
    /// 字段 `added`（3）。
    pub added: i32,
    /// 字段 `removed`（4）。
    pub removed: i32,
}

impl ChangedFile {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.path.is_empty() {
            put_len_field(out, 1, self.path.as_bytes());
        }
        if !self.status.is_empty() {
            put_len_field(out, 2, self.status.as_bytes());
        }
        if self.added != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, (self.added as i64) as u64);
        }
        if self.removed != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, (self.removed as i64) as u64);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.status = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.added = raw as i32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.removed = raw as i32,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `DiagnosticItem`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiagnosticItem {
    /// 字段 `file`（1）。
    pub file: String,
    /// 字段 `line`（2）。
    pub line: u32,
    /// 字段 `col`（3）。
    pub col: u32,
    /// 字段 `severity`（4）。
    pub severity: String,
    /// 字段 `message`（5）。
    pub message: String,
    /// 字段 `source`（6）。
    pub source: String,
}

impl DiagnosticItem {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.file.is_empty() {
            put_len_field(out, 1, self.file.as_bytes());
        }
        if self.line != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.line));
        }
        if self.col != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.col));
        }
        if !self.severity.is_empty() {
            put_len_field(out, 4, self.severity.as_bytes());
        }
        if !self.message.is_empty() {
            put_len_field(out, 5, self.message.as_bytes());
        }
        if !self.source.is_empty() {
            put_len_field(out, 6, self.source.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.file = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.line = raw as u32,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.col = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.severity = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.message = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.source = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `GetWorkspaceContextRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GetWorkspaceContextRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `cwd`（2）。
    pub cwd: String,
    /// 字段 `include_diff`（3）。
    pub include_diff: bool,
}

impl GetWorkspaceContextRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 2, self.cwd.as_bytes());
        }
        if self.include_diff {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.include_diff));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.include_diff = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `WorkspaceContext`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkspaceContext {
    /// 字段 `cwd`（1）。
    pub cwd: String,
    /// 字段 `git_branch`（2）。
    pub git_branch: String,
    /// 字段 `changed_files`（3）。
    pub changed_files: Vec<ChangedFile>,
    /// 字段 `git_diff`（4）。
    pub git_diff: String,
    /// 字段 `nvim_connected`（5）。
    pub nvim_connected: bool,
    /// 字段 `nvim_server`（6）。
    pub nvim_server: String,
    /// 字段 `nvim_file`（7）。
    pub nvim_file: String,
    /// 字段 `nvim_line`（8）。
    pub nvim_line: u32,
    /// 字段 `diagnostics`（9）。
    pub diagnostics: Vec<DiagnosticItem>,
    /// 字段 `open_buffers`（10）。
    pub open_buffers: Vec<String>,
}

impl WorkspaceContext {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.cwd.is_empty() {
            put_len_field(out, 1, self.cwd.as_bytes());
        }
        if !self.git_branch.is_empty() {
            put_len_field(out, 2, self.git_branch.as_bytes());
        }
        for item in &self.changed_files {
            out.nested(3, |child| item.encode_to(child));
        }
        if !self.git_diff.is_empty() {
            put_len_field(out, 4, self.git_diff.as_bytes());
        }
        if self.nvim_connected {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.nvim_connected));
        }
        if !self.nvim_server.is_empty() {
            put_len_field(out, 6, self.nvim_server.as_bytes());
        }
        if !self.nvim_file.is_empty() {
            put_len_field(out, 7, self.nvim_file.as_bytes());
        }
        if self.nvim_line != 0 {
            encode_tag(out, 8, 0);
            encode_varint(out, u64::from(self.nvim_line));
        }
        for item in &self.diagnostics {
            out.nested(9, |child| item.encode_to(child));
        }
        for item in &self.open_buffers {
            put_len_field(out, 10, item.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.git_branch = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.changed_files.push(ChangedFile::decode(bytes)?),
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.git_diff = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.nvim_connected = raw != 0,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.nvim_server = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.nvim_file = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Varint(raw) => out.nvim_line = raw as u32,
                    _ => return Err(wrong_wire_type(8, 0, value)),
                },
                9 => match value {
                    FieldValue::Len(bytes) => out.diagnostics.push(DiagnosticItem::decode(bytes)?),
                    _ => return Err(wrong_wire_type(9, 2, value)),
                },
                10 => match value {
                    FieldValue::Len(bytes) => out.open_buffers.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(10, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `OpenInNvimRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenInNvimRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `tool`（2）。
    pub tool: String,
    /// 字段 `cwd`（3）。
    pub cwd: String,
    /// 字段 `conversation_id`（4）。
    pub conversation_id: String,
    /// 字段 `stop_remote_rpc`（5）。
    pub stop_remote_rpc: bool,
}

impl OpenInNvimRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.tool.is_empty() {
            put_len_field(out, 2, self.tool.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 3, self.cwd.as_bytes());
        }
        if !self.conversation_id.is_empty() {
            put_len_field(out, 4, self.conversation_id.as_bytes());
        }
        if self.stop_remote_rpc {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.stop_remote_rpc));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.stop_remote_rpc = raw != 0,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `OpenInNvimResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenInNvimResponse {
    /// 字段 `opened`（1）。
    pub opened: bool,
    /// 字段 `nvim_server`（2）。
    pub nvim_server: String,
    /// 字段 `resume_command`（3）。
    pub resume_command: String,
    /// 字段 `message`（4）。
    pub message: String,
}

impl OpenInNvimResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.opened {
            encode_tag(out, 1, 0);
            encode_varint(out, u64::from(self.opened));
        }
        if !self.nvim_server.is_empty() {
            put_len_field(out, 2, self.nvim_server.as_bytes());
        }
        if !self.resume_command.is_empty() {
            put_len_field(out, 3, self.resume_command.as_bytes());
        }
        if !self.message.is_empty() {
            put_len_field(out, 4, self.message.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.opened = raw != 0,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.nvim_server = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.resume_command = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.message = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListDirRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListDirRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `cwd`（2）。
    pub cwd: String,
    /// 字段 `rel_path`（3）。
    pub rel_path: String,
}

impl ListDirRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 2, self.cwd.as_bytes());
        }
        if !self.rel_path.is_empty() {
            put_len_field(out, 3, self.rel_path.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.rel_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `DirEntry`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DirEntry {
    /// 字段 `name`（1）。
    pub name: String,
    /// 字段 `is_dir`（2）。
    pub is_dir: bool,
    /// 字段 `size_bytes`（3）。
    pub size_bytes: u64,
    /// 字段 `mod_unix_ms`（4）。
    pub mod_unix_ms: i64,
    /// 字段 `is_git_repo`（5）。
    pub is_git_repo: bool,
}

impl DirEntry {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.name.is_empty() {
            put_len_field(out, 1, self.name.as_bytes());
        }
        if self.is_dir {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.is_dir));
        }
        if self.size_bytes != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, self.size_bytes);
        }
        if self.mod_unix_ms != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.mod_unix_ms as u64);
        }
        if self.is_git_repo {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.is_git_repo));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.is_dir = raw != 0,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.size_bytes = raw,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.mod_unix_ms = raw as i64,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.is_git_repo = raw != 0,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ListDirResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListDirResponse {
    /// 字段 `root_cwd`（1）。
    pub root_cwd: String,
    /// 字段 `rel_path`（2）。
    pub rel_path: String,
    /// 字段 `entries`（3）。
    pub entries: Vec<DirEntry>,
    /// 字段 `truncated`（4）。
    pub truncated: bool,
}

impl ListDirResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.root_cwd.is_empty() {
            put_len_field(out, 1, self.root_cwd.as_bytes());
        }
        if !self.rel_path.is_empty() {
            put_len_field(out, 2, self.rel_path.as_bytes());
        }
        for item in &self.entries {
            out.nested(3, |child| item.encode_to(child));
        }
        if self.truncated {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.truncated));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.root_cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.rel_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.entries.push(DirEntry::decode(bytes)?),
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.truncated = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ReadFileRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReadFileRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `cwd`（2）。
    pub cwd: String,
    /// 字段 `rel_path`（3）。
    pub rel_path: String,
    /// 字段 `offset`（4）。
    pub offset: u64,
    /// 字段 `limit`（5）。
    pub limit: u32,
}

impl ReadFileRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 2, self.cwd.as_bytes());
        }
        if !self.rel_path.is_empty() {
            put_len_field(out, 3, self.rel_path.as_bytes());
        }
        if self.offset != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.offset);
        }
        if self.limit != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.limit));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.rel_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.offset = raw,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.limit = raw as u32,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `ReadFileResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReadFileResponse {
    /// 字段 `rel_path`（1）。
    pub rel_path: String,
    /// 字段 `total_size`（2）。
    pub total_size: u64,
    /// 字段 `data`（3）。
    pub data: Vec<u8>,
    /// 字段 `next_offset`（4）。
    pub next_offset: u64,
    /// 字段 `eof`（5）。
    pub eof: bool,
    /// 字段 `is_binary`（6）。
    pub is_binary: bool,
    /// 字段 `truncated`（7）。
    pub truncated: bool,
}

impl ReadFileResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.rel_path.is_empty() {
            put_len_field(out, 1, self.rel_path.as_bytes());
        }
        if self.total_size != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, self.total_size);
        }
        if !self.data.is_empty() {
            put_len_field(out, 3, &self.data);
        }
        if self.next_offset != 0 {
            encode_tag(out, 4, 0);
            encode_varint(out, self.next_offset);
        }
        if self.eof {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.eof));
        }
        if self.is_binary {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.is_binary));
        }
        if self.truncated {
            encode_tag(out, 7, 0);
            encode_varint(out, u64::from(self.truncated));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.rel_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.total_size = raw,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.data = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.next_offset = raw,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.eof = raw != 0,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.is_binary = raw != 0,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.truncated = raw != 0,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `BtwMessage`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BtwMessage {
    /// 字段 `role`（1）。
    pub role: String,
    /// 字段 `text`（2）。
    pub text: String,
}

impl BtwMessage {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.role.is_empty() {
            put_len_field(out, 1, self.role.as_bytes());
        }
        if !self.text.is_empty() {
            put_len_field(out, 2, self.text.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.role = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.text = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `BtwQueryRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BtwQueryRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `tool`（2）。
    pub tool: String,
    /// 字段 `cwd`（3）。
    pub cwd: String,
    /// 字段 `conversation_id`（4）。
    pub conversation_id: String,
    /// 字段 `question`（5）。
    pub question: String,
    /// 字段 `quote_author`（6）。
    pub quote_author: String,
    /// 字段 `quote_excerpt`（7）。
    pub quote_excerpt: String,
    /// 字段 `history`（8）。
    pub history: Vec<BtwMessage>,
}

impl BtwQueryRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.tool.is_empty() {
            put_len_field(out, 2, self.tool.as_bytes());
        }
        if !self.cwd.is_empty() {
            put_len_field(out, 3, self.cwd.as_bytes());
        }
        if !self.conversation_id.is_empty() {
            put_len_field(out, 4, self.conversation_id.as_bytes());
        }
        if !self.question.is_empty() {
            put_len_field(out, 5, self.question.as_bytes());
        }
        if !self.quote_author.is_empty() {
            put_len_field(out, 6, self.quote_author.as_bytes());
        }
        if !self.quote_excerpt.is_empty() {
            put_len_field(out, 7, self.quote_excerpt.as_bytes());
        }
        for item in &self.history {
            out.nested(8, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.cwd = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.question = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                6 => match value {
                    FieldValue::Len(bytes) => out.quote_author = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(6, 2, value)),
                },
                7 => match value {
                    FieldValue::Len(bytes) => out.quote_excerpt = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(7, 2, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.history.push(BtwMessage::decode(bytes)?),
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `BtwQueryResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BtwQueryResponse {
    /// 字段 `answer`（1）。
    pub answer: String,
    /// 字段 `model`（2）。
    pub model: String,
    /// 字段 `tool`（3）。
    pub tool: String,
}

impl BtwQueryResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.answer.is_empty() {
            put_len_field(out, 1, self.answer.as_bytes());
        }
        if !self.model.is_empty() {
            put_len_field(out, 2, self.model.as_bytes());
        }
        if !self.tool.is_empty() {
            put_len_field(out, 3, self.tool.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.answer = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.model = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.tool = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `CompactSessionRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompactSessionRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `instructions`（2）。
    pub instructions: String,
}

impl CompactSessionRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.instructions.is_empty() {
            put_len_field(out, 2, self.instructions.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.instructions = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `CompactSessionResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompactSessionResponse {
    /// 字段 `started`（1）。
    pub started: bool,
    /// 字段 `status`（2）。
    pub status: String,
}

impl CompactSessionResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if self.started {
            encode_tag(out, 1, 0);
            encode_varint(out, u64::from(self.started));
        }
        if !self.status.is_empty() {
            put_len_field(out, 2, self.status.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Varint(raw) => out.started = raw != 0,
                    _ => return Err(wrong_wire_type(1, 0, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.status = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `BrowseHostDirsRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BrowseHostDirsRequest {
    /// 字段 `path`（1）。
    pub path: String,
    /// 字段 `include_hidden`（2）。
    pub include_hidden: bool,
}

impl BrowseHostDirsRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.path.is_empty() {
            put_len_field(out, 1, self.path.as_bytes());
        }
        if self.include_hidden {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.include_hidden));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.include_hidden = raw != 0,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `HostDirEntry`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostDirEntry {
    /// 字段 `name`（1）。
    pub name: String,
    /// 字段 `path`（2）。
    pub path: String,
    /// 字段 `is_workspace`（3）。
    pub is_workspace: bool,
    /// 字段 `is_git_repo`（4）。
    pub is_git_repo: bool,
}

impl HostDirEntry {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.name.is_empty() {
            put_len_field(out, 1, self.name.as_bytes());
        }
        if !self.path.is_empty() {
            put_len_field(out, 2, self.path.as_bytes());
        }
        if self.is_workspace {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.is_workspace));
        }
        if self.is_git_repo {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.is_git_repo));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.is_workspace = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.is_git_repo = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `BrowseHostDirsResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BrowseHostDirsResponse {
    /// 字段 `current_path`（1）。
    pub current_path: String,
    /// 字段 `parent_path`（2）。
    pub parent_path: String,
    /// 字段 `home_path`（3）。
    pub home_path: String,
    /// 字段 `dirs`（4）。
    pub dirs: Vec<HostDirEntry>,
    /// 字段 `workspace_paths`（5）。
    pub workspace_paths: Vec<String>,
}

impl BrowseHostDirsResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.current_path.is_empty() {
            put_len_field(out, 1, self.current_path.as_bytes());
        }
        if !self.parent_path.is_empty() {
            put_len_field(out, 2, self.parent_path.as_bytes());
        }
        if !self.home_path.is_empty() {
            put_len_field(out, 3, self.home_path.as_bytes());
        }
        for item in &self.dirs {
            out.nested(4, |child| item.encode_to(child));
        }
        for item in &self.workspace_paths {
            put_len_field(out, 5, item.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.current_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.parent_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.home_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.dirs.push(HostDirEntry::decode(bytes)?),
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.workspace_paths.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `AddWorkspaceRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AddWorkspaceRequest {
    /// 字段 `parent_path`（1）。
    pub parent_path: String,
    /// 字段 `folder_name`（2）。
    pub folder_name: String,
    /// 字段 `path`（3）。
    pub path: String,
    /// 字段 `register_workspace`（4）。
    pub register_workspace: bool,
}

impl AddWorkspaceRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.parent_path.is_empty() {
            put_len_field(out, 1, self.parent_path.as_bytes());
        }
        if !self.folder_name.is_empty() {
            put_len_field(out, 2, self.folder_name.as_bytes());
        }
        if !self.path.is_empty() {
            put_len_field(out, 3, self.path.as_bytes());
        }
        if self.register_workspace {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.register_workspace));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.parent_path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.folder_name = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.register_workspace = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `AddWorkspaceResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AddWorkspaceResponse {
    /// 字段 `path`（1）。
    pub path: String,
    /// 字段 `workspaces`（2）。
    pub workspaces: Vec<Workspace>,
    /// 字段 `added`（3）。
    pub added: bool,
    /// 字段 `created_dir`（4）。
    pub created_dir: bool,
}

impl AddWorkspaceResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.path.is_empty() {
            put_len_field(out, 1, self.path.as_bytes());
        }
        for item in &self.workspaces {
            out.nested(2, |child| item.encode_to(child));
        }
        if self.added {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.added));
        }
        if self.created_dir {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.created_dir));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.path = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.workspaces.push(Workspace::decode(bytes)?),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.added = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.created_dir = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `PtyOutput`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PtyOutput {
    /// 字段 `data`（1）。
    pub data: Vec<u8>,
    /// 字段 `cols`（2）。
    pub cols: u32,
    /// 字段 `rows`（3）。
    pub rows: u32,
    /// 字段 `attached_locally`（4）。
    pub attached_locally: bool,
    /// 字段 `reset`（5）。
    pub reset: bool,
}

impl PtyOutput {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.data.is_empty() {
            put_len_field(out, 1, &self.data);
        }
        if self.cols != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.cols));
        }
        if self.rows != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.rows));
        }
        if self.attached_locally {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.attached_locally));
        }
        if self.reset {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.reset));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.data = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.cols = raw as u32,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.rows = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.attached_locally = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.reset = raw != 0,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `PtyWriteRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PtyWriteRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `data`（2）。
    pub data: Vec<u8>,
}

impl PtyWriteRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.data.is_empty() {
            put_len_field(out, 2, &self.data);
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.data = bytes.to_vec(),
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `PtyResizeRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PtyResizeRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `cols`（2）。
    pub cols: u32,
    /// 字段 `rows`（3）。
    pub rows: u32,
    /// 字段 `force`（4）。
    pub force: bool,
}

impl PtyResizeRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if self.cols != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.cols));
        }
        if self.rows != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.rows));
        }
        if self.force {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.force));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.cols = raw as u32,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.rows = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.force = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SwitchToTerminalRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SwitchToTerminalRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `cols`（2）。
    pub cols: u32,
    /// 字段 `rows`（3）。
    pub rows: u32,
}

impl SwitchToTerminalRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if self.cols != 0 {
            encode_tag(out, 2, 0);
            encode_varint(out, u64::from(self.cols));
        }
        if self.rows != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.rows));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Varint(raw) => out.cols = raw as u32,
                    _ => return Err(wrong_wire_type(2, 0, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.rows = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `SwitchToTerminalResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SwitchToTerminalResponse {
    /// 字段 `session`（1）。
    pub session: Option<Box<Session>>,
}

impl SwitchToTerminalResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if let Some(item) = &self.session {
            out.nested(1, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            if field_number == 1 {
                match value {
                    FieldValue::Len(bytes) => out.session = Some(Box::new(Session::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(1, 2, value)),
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `AgentMaintenanceRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentMaintenanceRequest {
    /// 字段 `session_id`（1）。
    pub session_id: String,
    /// 字段 `conversation_id`（2）。
    pub conversation_id: String,
    /// 字段 `action`（3）。
    pub action: AgentAction,
    /// 字段 `target_version`（4）。
    pub target_version: String,
}

impl AgentMaintenanceRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.session_id.is_empty() {
            put_len_field(out, 1, self.session_id.as_bytes());
        }
        if !self.conversation_id.is_empty() {
            put_len_field(out, 2, self.conversation_id.as_bytes());
        }
        if self.action.value() != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, (self.action.value() as i64) as u64);
        }
        if !self.target_version.is_empty() {
            put_len_field(out, 4, self.target_version.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.session_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.conversation_id = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.action = AgentAction::from_value(raw as i32),
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.target_version = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `AgentMaintenanceResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentMaintenanceResponse {
    /// 字段 `installed_version`（1）。
    pub installed_version: String,
    /// 字段 `latest_version`（2）。
    pub latest_version: String,
    /// 字段 `update_available`（3）。
    pub update_available: bool,
    /// 字段 `session`（4）。
    pub session: Option<Box<Session>>,
}

impl AgentMaintenanceResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.installed_version.is_empty() {
            put_len_field(out, 1, self.installed_version.as_bytes());
        }
        if !self.latest_version.is_empty() {
            put_len_field(out, 2, self.latest_version.as_bytes());
        }
        if self.update_available {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.update_available));
        }
        if let Some(item) = &self.session {
            out.nested(4, |child| item.encode_to(child));
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.installed_version = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.latest_version = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.update_available = raw != 0,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Len(bytes) => out.session = Some(Box::new(Session::decode(bytes)?)),
                    _ => return Err(wrong_wire_type(4, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `DesktopPreviewRequest`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopPreviewRequest {
    /// 字段 `token`（1）。
    pub token: String,
    /// 字段 `action`（2）。
    pub action: String,
    /// 字段 `answer`（3）。
    pub answer: String,
    /// 字段 `h264`（4）。
    pub h264: bool,
    /// 字段 `source_index`（5）。
    pub source_index: u32,
    /// 字段 `choose_again`（6）。
    pub choose_again: bool,
    /// 字段 `video_profile`（7）。
    pub video_profile: u32,
    /// 字段 `ice`（8）。
    pub ice: Vec<String>,
}

impl DesktopPreviewRequest {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.token.is_empty() {
            put_len_field(out, 1, self.token.as_bytes());
        }
        if !self.action.is_empty() {
            put_len_field(out, 2, self.action.as_bytes());
        }
        if !self.answer.is_empty() {
            put_len_field(out, 3, self.answer.as_bytes());
        }
        if self.h264 {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.h264));
        }
        if self.source_index != 0 {
            encode_tag(out, 5, 0);
            encode_varint(out, u64::from(self.source_index));
        }
        if self.choose_again {
            encode_tag(out, 6, 0);
            encode_varint(out, u64::from(self.choose_again));
        }
        if self.video_profile != 0 {
            encode_tag(out, 7, 0);
            encode_varint(out, u64::from(self.video_profile));
        }
        for item in &self.ice {
            put_len_field(out, 8, item.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.token = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.action = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Len(bytes) => out.answer = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(3, 2, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.h264 = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Varint(raw) => out.source_index = raw as u32,
                    _ => return Err(wrong_wire_type(5, 0, value)),
                },
                6 => match value {
                    FieldValue::Varint(raw) => out.choose_again = raw != 0,
                    _ => return Err(wrong_wire_type(6, 0, value)),
                },
                7 => match value {
                    FieldValue::Varint(raw) => out.video_profile = raw as u32,
                    _ => return Err(wrong_wire_type(7, 0, value)),
                },
                8 => match value {
                    FieldValue::Len(bytes) => out.ice.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(8, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Proto 消息 `DesktopPreviewResponse`（字段号与 remote.proto 一致）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopPreviewResponse {
    /// 字段 `state`（1）。
    pub state: String,
    /// 字段 `offer`（2）。
    pub offer: String,
    /// 字段 `source_count`（3）。
    pub source_count: u32,
    /// 字段 `remembered`（4）。
    pub remembered: bool,
    /// 字段 `ice`（5）。
    pub ice: Vec<String>,
}

impl DesktopPreviewResponse {
    /// 编码为 protobuf wire 字节（proto3 默认值省略）。
    pub fn encode(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.encode_to(&mut out);
        out
    }

    /// 返回 protobuf 字节数，不分配载荷缓冲区。
    pub fn encoded_len(&self) -> usize {
        let mut size = 0;
        self.encode_to(&mut size);
        size
    }
    fn encode_to(&self, out: &mut impl WireOutput) {
        if !self.state.is_empty() {
            put_len_field(out, 1, self.state.as_bytes());
        }
        if !self.offer.is_empty() {
            put_len_field(out, 2, self.offer.as_bytes());
        }
        if self.source_count != 0 {
            encode_tag(out, 3, 0);
            encode_varint(out, u64::from(self.source_count));
        }
        if self.remembered {
            encode_tag(out, 4, 0);
            encode_varint(out, u64::from(self.remembered));
        }
        for item in &self.ice {
            put_len_field(out, 5, item.as_bytes());
        }
    }

    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。
    ///
    /// # Errors
    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut out = Self::default();
        decode_fields(bytes, |field_number, value| {
            match field_number {
                1 => match value {
                    FieldValue::Len(bytes) => out.state = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(1, 2, value)),
                },
                2 => match value {
                    FieldValue::Len(bytes) => out.offer = decode_string(bytes)?,
                    _ => return Err(wrong_wire_type(2, 2, value)),
                },
                3 => match value {
                    FieldValue::Varint(raw) => out.source_count = raw as u32,
                    _ => return Err(wrong_wire_type(3, 0, value)),
                },
                4 => match value {
                    FieldValue::Varint(raw) => out.remembered = raw != 0,
                    _ => return Err(wrong_wire_type(4, 0, value)),
                },
                5 => match value {
                    FieldValue::Len(bytes) => out.ice.push(decode_string(bytes)?),
                    _ => return Err(wrong_wire_type(5, 2, value)),
                },
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

fn decode_map_entry_quotainfo(bytes: &[u8]) -> Result<(String, QuotaInfo), CodecError> {
    let mut entry_key = String::new();
    let mut entry_value = QuotaInfo::default();
    decode_fields(bytes, |field_number, value| {
        match field_number {
            1 => match value {
                FieldValue::Len(b) => entry_key = decode_string(b)?,
                _ => return Err(wrong_wire_type(1, 2, value)),
            },
            2 => match value {
                FieldValue::Len(b) => entry_value = QuotaInfo::decode(b)?,
                _ => return Err(wrong_wire_type(2, 2, value)),
            },
            _ => {}
        }
        Ok(())
    })?;
    Ok((entry_key, entry_value))
}

// ===================== 生成区结束 =====================
mod validation;

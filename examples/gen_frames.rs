//! 从 `proto/sidekick/v1/remote.proto` 生成 `src/frames.rs`（V2/V3 编解码）。
//!
//! 只使用标准库。生成结果提交进仓库，`make verify` 不重跑生成器；
//! 需要重新生成时运行受限的 `make gen-frames`（等价于
//! `cargo run --frozen --example gen_frames && cargo fmt --all`）。
//! 字段号、类型与枚举值全部来自 proto 源文件，禁止手工修改
//! `src/frames.rs` 的生成区。

#![forbid(unsafe_code)]
use std::fs;
use std::path::PathBuf;

const HEADER: &str = r##"//! V3 帧类型与 protobuf wire 编解码（生成文件，勿手工编辑生成区）。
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
    fn push(&mut self, byte:u8);
    fn extend_from_slice(&mut self, data:&[u8]);
    fn nested(&mut self, field:u32, emit:impl FnOnce(&mut Self));
}

impl WireOutput for usize {
    fn push(&mut self,_:u8){*self+=1;}
    fn extend_from_slice(&mut self,data:&[u8]){*self+=data.len();}
    fn nested(&mut self,field:u32,emit:impl FnOnce(&mut Self)){
        encode_tag(self,field,2);
        let mut size=0;
        emit(&mut size);
        encode_varint(self,size as u64);
        *self+=size;
    }
}

impl WireOutput for Vec<u8>{
    fn push(&mut self,byte:u8){Vec::push(self,byte);}
    fn extend_from_slice(&mut self,data:&[u8]){Vec::extend_from_slice(self,data);}
    fn nested(&mut self,field:u32,emit:impl FnOnce(&mut Self)){
        encode_tag(self,field,2);
        let prefix=self.len();
        self.push(0);
        emit(self);
        let end=self.len();
        let mut size=end-prefix-1;
        let extra=(usize::BITS-size.leading_zeros()).saturating_sub(1) as usize / 7;
        if extra>0{
            self.resize(end+extra,0);
            self.copy_within(prefix+1..end,prefix+1+extra);
        }
        for byte in &mut self[prefix..prefix+extra]{
            *byte=(size as u8 & 0x7f)|0x80;
            size>>=7;
        }
        self[prefix+extra]=size as u8;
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

"##;

type GResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Single,
    Repeated,
    Map,
}

#[derive(Clone)]
struct Field {
    kind: Kind,
    ty: String,
    name: String,
    num: u32,
}

struct EnumDef {
    name: String,
    values: Vec<(String, i32)>,
}

struct OneofDef {
    name: String,
    fields: Vec<Field>,
}

struct MsgDef {
    name: String,
    fields: Vec<Field>,
    oneofs: Vec<OneofDef>,
}

fn camel(snake: &str) -> String {
    let mut out = String::new();
    for part in snake.split('_').filter(|part| !part.is_empty()) {
        if part.chars().all(|ch| ch.is_ascii_digit()) {
            out.push('V');
            out.push_str(part);
        } else {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                out.push(first.to_ascii_uppercase());
                out.push_str(&chars.as_str().to_ascii_lowercase());
            }
        }
    }
    out
}

fn enum_variant(enum_name: &str, value_name: &str) -> String {
    let chars: Vec<char> = enum_name.chars().collect();
    let mut upper = String::new();
    for (index, ch) in chars.iter().enumerate() {
        if index > 0 {
            let prev = chars[index - 1];
            if (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && ch.is_ascii_uppercase() {
                upper.push('_');
            }
        }
        upper.push(ch.to_ascii_uppercase());
    }
    upper.push('_');
    let rest = value_name
        .strip_prefix(upper.as_str())
        .unwrap_or(value_name);
    camel(rest)
}

fn header_name(line: &str, prefix: &str) -> Option<String> {
    let rest = line.strip_prefix(prefix)?;
    let brace = rest.find('{')?;
    let name = rest[..brace].trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some(name.to_string())
}

fn enum_value(line: &str) -> Option<(String, i32)> {
    let s = line.trim_end().strip_suffix(';')?;
    let (name, num) = s.split_once('=')?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    let num: i32 = num.trim().parse().ok()?;
    Some((name.to_string(), num))
}

fn name_num(s: &str) -> Option<(String, u32)> {
    let s = s.trim_end().strip_suffix(';')?;
    let (name, num) = s.split_once('=')?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    let num: u32 = num.trim().parse().ok()?;
    Some((name.to_string(), num))
}

fn type_name_num(s: &str) -> Option<(String, String, u32)> {
    let s = s.trim_end().strip_suffix(';')?;
    let (lhs, num) = s.split_once('=')?;
    let num: u32 = num.trim().parse().ok()?;
    let mut parts = lhs.split_whitespace();
    let ty = parts.next()?;
    let name = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !ty.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        return None;
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some((ty.to_string(), name.to_string(), num))
}

fn parse_field(line: &str) -> Option<Field> {
    let normalized: String;
    let line = match line.find('[') {
        Some(bracket) if line.contains(']') => {
            normalized = format!("{};", line[..bracket].trim_end());
            normalized.as_str()
        }
        _ => line,
    };
    let trimmed = line.trim_end();
    if let Some(rest) = trimmed.strip_prefix("map")
        && let Some(rest) = rest.trim_start().strip_prefix('<')
        && let Some((key_part, after)) = rest.split_once('>')
        && let Some((key, val)) = key_part.split_once(',')
    {
        let key = key.trim();
        let val = val.trim();
        let key_ok = !key.is_empty()
            && key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        let val_ok = !val.is_empty()
            && val
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if key_ok
            && val_ok
            && let Some((name, num)) = name_num(after.trim_start())
        {
            return Some(Field {
                kind: Kind::Map,
                ty: val.to_string(),
                name,
                num,
            });
        }
    }
    if let Some(rest) = trimmed.strip_prefix("repeated")
        && let Some((ty, name, num)) = type_name_num(rest.trim_start())
    {
        return Some(Field {
            kind: Kind::Repeated,
            ty,
            name,
            num,
        });
    }
    if let Some((ty, name, num)) = type_name_num(trimmed) {
        return Some(Field {
            kind: Kind::Single,
            ty,
            name,
            num,
        });
    }
    None
}

#[derive(Clone, Copy)]
enum Frame {
    Enum(usize),
    Msg(usize),
    Oneof(usize, usize),
}

fn parse_proto(text: &str) -> (Vec<EnumDef>, Vec<MsgDef>) {
    let mut enums: Vec<EnumDef> = Vec::new();
    let mut messages: Vec<MsgDef> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(name) = header_name(line, "enum ") {
            enums.push(EnumDef {
                name,
                values: Vec::new(),
            });
            stack.push(Frame::Enum(enums.len() - 1));
            continue;
        }
        if let Some(name) = header_name(line, "message ") {
            messages.push(MsgDef {
                name,
                fields: Vec::new(),
                oneofs: Vec::new(),
            });
            stack.push(Frame::Msg(messages.len() - 1));
            continue;
        }
        if let Some(name) = header_name(line, "oneof ")
            && let Some(Frame::Msg(mi)) = stack.last().copied()
        {
            messages[mi].oneofs.push(OneofDef {
                name,
                fields: Vec::new(),
            });
            let oi = messages[mi].oneofs.len() - 1;
            stack.push(Frame::Oneof(mi, oi));
            continue;
        }
        if line == "}" {
            if !stack.is_empty() {
                stack.pop();
            }
            continue;
        }
        let Some(top) = stack.last().copied() else {
            continue;
        };
        match top {
            Frame::Enum(ei) => {
                if let Some((name, num)) = enum_value(line) {
                    enums[ei].values.push((name, num));
                }
            }
            Frame::Msg(mi) => {
                if line.starts_with("option ") || line.starts_with("reserved ") {
                    continue;
                }
                if let Some(field) = parse_field(line) {
                    messages[mi].fields.push(field);
                }
            }
            Frame::Oneof(mi, oi) => {
                if line.starts_with("option ") || line.starts_with("reserved ") {
                    continue;
                }
                if let Some(field) = parse_field(line) {
                    messages[mi].oneofs[oi].fields.push(field);
                }
            }
        }
    }
    (enums, messages)
}

struct Gen {
    enum_names: Vec<String>,
    msg_names: Vec<String>,
    out: Vec<String>,
}

impl Gen {
    fn new(enums: &[EnumDef], messages: &[MsgDef]) -> Self {
        Self {
            enum_names: enums.iter().map(|e| e.name.clone()).collect(),
            msg_names: messages.iter().map(|m| m.name.clone()).collect(),
            out: Vec::new(),
        }
    }

    fn w(&mut self, s: impl Into<String>) {
        self.out.push(s.into());
    }

    fn is_enum(&self, t: &str) -> bool {
        self.enum_names.iter().any(|name| name == t)
    }

    fn is_msg(&self, t: &str) -> bool {
        self.msg_names.iter().any(|name| name == t)
    }

    fn rust_type(&self, f: &Field) -> String {
        let t = f.ty.as_str();
        let base = match t {
            "string" => "String".to_string(),
            "bool" => "bool".to_string(),
            "int32" => "i32".to_string(),
            "int64" => "i64".to_string(),
            "uint32" => "u32".to_string(),
            "uint64" => "u64".to_string(),
            "double" => "f64".to_string(),
            "bytes" => "Vec<u8>".to_string(),
            other => other.to_string(),
        };
        match f.kind {
            Kind::Repeated => format!("Vec<{base}>"),
            Kind::Map => {
                let val = if t == "string" { "String" } else { t };
                format!("Vec<(String, {val})>")
            }
            Kind::Single if self.is_msg(t) => format!("Option<Box<{t}>>"),
            Kind::Single => base,
        }
    }

    fn enc_scalar_varint(&mut self, expr: &str, f: &Field, indent: &str) {
        let t = f.ty.as_str();
        let val = if t == "int32" {
            format!("({expr} as i64) as u64")
        } else if t == "int64" {
            format!("{expr} as u64")
        } else if t == "bool" || t == "uint32" {
            format!("u64::from({expr})")
        } else if self.is_enum(t) {
            format!("({expr}.value() as i64) as u64")
        } else {
            expr.to_string()
        };
        self.w(format!("{indent}encode_tag(out, {}, 0);", f.num));
        self.w(format!("{indent}encode_varint(out, {val});"));
    }

    fn enc_field(&mut self, f: &Field) {
        let indent = "        ";
        let t = f.ty.as_str();
        let name = f.name.as_str();
        let n = f.num;
        if f.kind == Kind::Map {
            self.w(format!("{indent}for (key, value) in &self.{name} {{"));
            self.w(format!("{indent}    out.nested({n},|entry| {{"));
            self.w(format!(
                "{indent}    if !key.is_empty() {{ put_len_field(entry, 1, key.as_bytes()); }}"
            ));
            self.w(format!(
                "{indent}    entry.nested(2, |child|value.encode_to(child));"
            ));
            self.w(format!("{indent}    }});"));
            self.w(format!("{indent}}}"));
            return;
        }
        if f.kind == Kind::Repeated {
            if t == "string" {
                self.w(format!(
                    "{indent}for item in &self.{name} {{ put_len_field(out, {n}, item.as_bytes()); }}"
                ));
            } else if t == "bytes" {
                self.w(format!(
                    "{indent}for item in &self.{name} {{ put_len_field(out, {n}, item); }}"
                ));
            } else if self.is_msg(t) {
                self.w(format!(
                    "{indent}for item in &self.{name} {{ out.nested({n},|child|item.encode_to(child)); }}"
                ));
            } else if t == "double" {
                self.w(format!(
                    "{indent}if !self.{name}.is_empty() {{ out.nested({n}, |payload| {{ for item in &self.{name} {{ payload.extend_from_slice(&item.to_bits().to_le_bytes()); }} }}); }}"
                ));
            } else {
                self.w(format!(
                    "{indent}if !self.{name}.is_empty() {{ out.nested({n}, |payload| {{"
                ));
                self.w(format!("{indent}    for item in &self.{name} {{"));
                let expr = if t == "int32" {
                    "(*item as i64) as u64".to_string()
                } else if t == "int64" {
                    "*item as u64".to_string()
                } else if t == "bool" || t == "uint32" {
                    "u64::from(*item)".to_string()
                } else if self.is_enum(t) {
                    "(item.value() as i64) as u64".to_string()
                } else {
                    "*item".to_string()
                };
                self.w(format!("{indent}        encode_varint(payload, {expr});"));
                self.w(format!("{indent}    }}"));
                self.w(format!("{indent}    }});"));
                self.w(format!("{indent}}}"));
            }
            return;
        }
        if t == "string" {
            self.w(format!(
                "{indent}if !self.{name}.is_empty() {{ put_len_field(out, {n}, self.{name}.as_bytes()); }}"
            ));
        } else if t == "bytes" {
            self.w(format!(
                "{indent}if !self.{name}.is_empty() {{ put_len_field(out, {n}, &self.{name}); }}"
            ));
        } else if t == "double" {
            self.w(format!(
                "{indent}if self.{name} != 0.0 {{ encode_tag(out, {n}, 1); out.extend_from_slice(&self.{name}.to_bits().to_le_bytes()); }}"
            ));
        } else if self.is_msg(t) {
            self.w(format!(
                "{indent}if let Some(item) = &self.{name} {{ out.nested({n},|child|item.encode_to(child)); }}"
            ));
        } else {
            let cond = if t == "bool" {
                format!("self.{name}")
            } else if self.is_enum(t) {
                format!("self.{name}.value() != 0")
            } else {
                format!("self.{name} != 0")
            };
            self.w(format!("{indent}if {cond} {{"));
            let expr = format!("self.{name}");
            let deeper = format!("{indent}    ");
            self.enc_scalar_varint(&expr, f, &deeper);
            self.w(format!("{indent}}}"));
        }
    }

    fn enc_oneof_field(&mut self, f: &Field, enum_name: &str) {
        let indent = "            ";
        let t = f.ty.as_str();
        let n = f.num;
        let variant = camel(&f.name);
        if t == "string" {
            self.w(format!(
                "{indent}{enum_name}::{variant}(value) => put_len_field(out, {n}, value.as_bytes()),"
            ));
        } else if t == "bytes" {
            self.w(format!(
                "{indent}{enum_name}::{variant}(value) => put_len_field(out, {n}, value),"
            ));
        } else if t == "bool" {
            self.w(format!(
                "{indent}{enum_name}::{variant}(value) => {{ encode_tag(out, {n}, 0); encode_varint(out, u64::from(*value)); }},"
            ));
        } else if t == "double" {
            self.w(format!(
                "{indent}{enum_name}::{variant}(value) => {{ encode_tag(out, {n}, 1); out.extend_from_slice(&value.to_bits().to_le_bytes()); }},"
            ));
        } else if self.is_msg(t) {
            self.w(format!(
                "{indent}{enum_name}::{variant}(value) => out.nested({n},|child|value.encode_to(child)),"
            ));
        } else {
            self.w(format!(
                "{indent}{enum_name}::{variant}(value) => {{ encode_tag(out, {n}, 0); encode_varint(out, (*value as i64) as u64); }},"
            ));
        }
    }

    fn varint_expr(&self, t: &str) -> String {
        if self.is_enum(t) {
            format!("{t}::from_value(raw as i32)")
        } else if t == "int32" {
            "raw as i32".to_string()
        } else if t == "int64" {
            "raw as i64".to_string()
        } else if t == "uint32" {
            "raw as u32".to_string()
        } else if t == "bool" {
            "raw != 0".to_string()
        } else {
            "raw".to_string()
        }
    }

    fn expected_wire(&self, f: &Field) -> u32 {
        let t = f.ty.as_str();
        if f.kind == Kind::Map || t == "string" || t == "bytes" || self.is_msg(t) {
            return 2;
        }
        if t == "double" {
            return if f.kind == Kind::Repeated { 2 } else { 1 };
        }
        if f.kind == Kind::Repeated {
            return 2;
        }
        0
    }

    fn dec_assign(&mut self, target: &str, f: &Field, indent: &str) {
        let t = f.ty.as_str();
        if f.kind == Kind::Map {
            self.w(format!("{indent}FieldValue::Len(bytes) => {{"));
            self.w(format!(
                "{indent}    let (key, value) = decode_map_entry(bytes)?;"
            ));
            self.w(format!("{indent}    {target}.push((key, value));"));
            self.w(format!("{indent}}}"));
            return;
        }
        if f.kind == Kind::Repeated {
            if t == "string" {
                self.w(format!(
                    "{indent}FieldValue::Len(bytes) => {target}.push(decode_string(bytes)?),"
                ));
            } else if t == "bytes" {
                self.w(format!(
                    "{indent}FieldValue::Len(bytes) => {target}.push(bytes.to_vec()),"
                ));
            } else if self.is_msg(t) {
                self.w(format!(
                    "{indent}FieldValue::Len(bytes) => {target}.push({t}::decode(bytes)?),"
                ));
            } else if t == "double" {
                self.w(format!(
                    "{indent}FieldValue::Len(bytes) => {{ let mut pos = 0usize; while pos + 8 <= bytes.len() {{ let mut raw = [0u8; 8]; raw.copy_from_slice(&bytes[pos..pos + 8]); {target}.push(f64::from_bits(u64::from_le_bytes(raw))); pos += 8; }} if pos != bytes.len() {{ return Err(CodecError::Truncated); }} }},"
                ));
                self.w(format!(
                    "{indent}FieldValue::Fixed64(raw) => {target}.push(f64::from_bits(raw)),"
                ));
            } else {
                let conv = self.varint_expr(t);
                self.w(format!(
                    "{indent}FieldValue::Len(bytes) => {{ let mut pos = 0usize; while pos < bytes.len() {{ let (raw, next) = read_varint(bytes, pos)?; {target}.push({conv}); pos = next; }} }},"
                ));
                self.w(format!(
                    "{indent}FieldValue::Varint(raw) => {target}.push({conv}),"
                ));
            }
            return;
        }
        if t == "string" {
            self.w(format!(
                "{indent}FieldValue::Len(bytes) => {target} = decode_string(bytes)?,"
            ));
        } else if t == "bytes" {
            self.w(format!(
                "{indent}FieldValue::Len(bytes) => {target} = bytes.to_vec(),"
            ));
        } else if t == "double" {
            self.w(format!(
                "{indent}FieldValue::Fixed64(raw) => {target} = f64::from_bits(raw),"
            ));
        } else if self.is_msg(t) {
            self.w(format!(
                "{indent}FieldValue::Len(bytes) => {target} = Some(Box::new({t}::decode(bytes)?)),"
            ));
        } else {
            let conv = self.varint_expr(t);
            self.w(format!(
                "{indent}FieldValue::Varint(raw) => {target} = {conv},"
            ));
        }
    }

    fn dec_field(&mut self, f: &Field, target: &str, single: bool) {
        let indent = "                ";
        let n = f.num;
        let expected = self.expected_wire(f);
        if single {
            self.w(format!("{indent}if field_number == {n} {{ match value {{"));
        } else {
            self.w(format!("{indent}{n} => match value {{"));
        }
        let inner = format!("{indent}    ");
        self.dec_assign(target, f, &inner);
        self.w(format!(
            "{indent}    _ => return Err(wrong_wire_type({n}, {expected}, value)),"
        ));
        if single {
            self.w(format!("{indent}}} }}"));
        } else {
            self.w(format!("{indent}}},"));
        }
    }

    fn dec_oneof_field(&mut self, f: &Field, enum_name: &str, target: &str, single: bool) {
        let indent = "                ";
        let t = f.ty.as_str();
        let n = f.num;
        let variant = camel(&f.name);
        if single {
            self.w(format!("{indent}if field_number == {n} {{ match value {{"));
        } else {
            self.w(format!("{indent}{n} => match value {{"));
        }
        if t == "bool" {
            self.w(format!(
                "{indent}    FieldValue::Varint(raw) => {target} = Some({enum_name}::{variant}(raw != 0)),"
            ));
        } else if self.is_enum(t) {
            self.w(format!(
                "{indent}    FieldValue::Varint(raw) => {target} = Some({enum_name}::{variant}({t}::from_value(raw as i32))),"
            ));
        } else if t == "int32" || t == "uint32" || t == "int64" || t == "uint64" {
            let cast = if t == "int32" {
                "raw as i32"
            } else if t == "uint32" {
                "raw as u32"
            } else if t == "int64" {
                "raw as i64"
            } else {
                "raw"
            };
            self.w(format!(
                "{indent}    FieldValue::Varint(raw) => {target} = Some({enum_name}::{variant}({cast})),"
            ));
        } else if t == "double" {
            self.w(format!(
                "{indent}    FieldValue::Fixed64(raw) => {target} = Some({enum_name}::{variant}(f64::from_bits(raw))),"
            ));
        } else if t == "string" {
            self.w(format!(
                "{indent}    FieldValue::Len(bytes) => {target} = Some({enum_name}::{variant}(decode_string(bytes)?)),"
            ));
        } else if t == "bytes" {
            self.w(format!(
                "{indent}    FieldValue::Len(bytes) => {target} = Some({enum_name}::{variant}(bytes.to_vec())),"
            ));
        } else if self.is_msg(t) {
            self.w(format!(
                "{indent}    FieldValue::Len(bytes) => {target} = Some({enum_name}::{variant}({t}::decode(bytes)?)),"
            ));
        }
        let expected = self.expected_wire(f);
        self.w(format!(
            "{indent}    _ => return Err(wrong_wire_type({n}, {expected}, value)),"
        ));
        if single {
            self.w(format!("{indent}}} }}"));
        } else {
            self.w(format!("{indent}}},"));
        }
    }

    fn emit_enum(&mut self, e: &EnumDef) {
        let name = e.name.as_str();
        self.w(format!(
            "/// Proto 枚举 `{name}`。未知数值保留为 `Unknown`。"
        ));
        self.w("#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]");
        self.w(format!("pub enum {name} {{"));
        let mut zero_done = false;
        for (value_name, num) in &e.values {
            let variant = enum_variant(name, value_name);
            if *num == 0 && !zero_done {
                self.w(format!("    /// {value_name} = {num}。"));
                self.w("    #[default]");
                zero_done = true;
            } else {
                self.w(format!("    /// {value_name} = {num}。"));
            }
            self.w(format!("    {variant},"));
        }
        self.w("    /// proto 中未定义的枚举数值。");
        self.w("    Unknown(i32),");
        self.w("}");
        self.w("");
        self.w(format!("impl {name} {{"));
        self.w("    /// 返回 proto 数值。");
        self.w("    pub fn value(self) -> i32 {");
        self.w("        match self {");
        for (value_name, num) in &e.values {
            let variant = enum_variant(name, value_name);
            self.w(format!("            Self::{variant} => {num},"));
        }
        self.w("            Self::Unknown(value) => value,");
        self.w("        }");
        self.w("    }");
        self.w("");
        self.w("    /// 从 proto 数值构造；未定义值保留为 `Unknown`。");
        self.w("    pub fn from_value(value: i32) -> Self {");
        self.w("        match value {");
        for (value_name, num) in &e.values {
            let variant = enum_variant(name, value_name);
            self.w(format!("            {num} => Self::{variant},"));
        }
        self.w("            _ => Self::Unknown(value),");
        self.w("        }");
        self.w("    }");
        self.w("}");
        self.w("");
    }

    fn oneof_payload(&self, t: &str) -> String {
        if self.is_msg(t) {
            t.to_string()
        } else {
            match t {
                "string" => "String".to_string(),
                "bytes" => "Vec<u8>".to_string(),
                "bool" => "bool".to_string(),
                "double" => "f64".to_string(),
                "int32" => "i32".to_string(),
                "int64" => "i64".to_string(),
                "uint32" => "u32".to_string(),
                "uint64" => "u64".to_string(),
                other => other.to_string(),
            }
        }
    }

    fn emit_message(&mut self, m: &MsgDef) {
        let name = m.name.as_str();
        if m.fields.is_empty() && m.oneofs.len() == 1 {
            let oo = &m.oneofs[0];
            self.w(format!(
                "/// Proto 消息 `{name}`（仅 oneof `{}`，直接以枚举表示）。",
                oo.name
            ));
            self.w("#[derive(Clone, Debug, Default, PartialEq)]");
            self.w(format!("pub enum {name} {{"));
            self.w("    /// 空消息（无 oneof 分支）。");
            self.w("    #[default]");
            self.w("    Empty,");
            for f in &oo.fields {
                let variant = camel(&f.name);
                let payload = match f.ty.as_str() {
                    "string" => "String".to_string(),
                    "bytes" => "Vec<u8>".to_string(),
                    "bool" => "bool".to_string(),
                    "double" => "f64".to_string(),
                    "int32" => "i32".to_string(),
                    "int64" => "i64".to_string(),
                    "uint32" => "u32".to_string(),
                    "uint64" => "u64".to_string(),
                    other => other.to_string(),
                };
                self.w(format!("    /// 字段 `{}`（{}）。", f.name, f.num));
                self.w(format!("    {variant}({payload}),"));
            }
            self.w("}");
            self.w("");
            self.w(format!("impl {name} {{"));
            self.w("    /// 编码为 protobuf wire 字节（proto3 默认值省略）。");
            self.w("    pub fn encode(&self) -> Vec<u8> {");
            self.w("        let mut out: Vec<u8> = Vec::new();");
            self.w("        self.encode_to(&mut out);");
            self.w("        out");
            self.w("    }");
            self.w("");
            self.w("    /// 返回 protobuf 字节数，不分配载荷缓冲区。");
            self.w("    pub fn encoded_len(&self) -> usize { let mut size=0; self.encode_to(&mut size); size }");
            self.w("    fn encode_to(&self, out: &mut impl WireOutput) {");
            self.w("        match self {");
            self.w("            Self::Empty => {}");
            for f in &oo.fields {
                self.enc_oneof_field(f, name);
            }
            self.w("        }");
            self.w("    }");
            self.w("");
            self.w("    /// 从 protobuf wire 字节解码；空输入对应 Empty。");
            self.w("    ///");
            self.w("    /// # Errors");
            self.w("    /// 输入截断或 wire type 错误时返回错误。");
            self.w("    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {");
            self.w("        let mut out: Option<Self> = None;");
            self.w("        decode_fields(bytes, |field_number, value| {");
            self.w("            match field_number {");
            for f in &oo.fields {
                self.dec_oneof_field(f, name, "out", false);
            }
            self.w("                _ => {}");
            self.w("            }");
            self.w("            Ok(())");
            self.w("        })?;");
            self.w("        Ok(out.unwrap_or_default())");
            self.w("    }");
            self.w("}");
            self.w("");
            return;
        }
        let mut oneof_enums: Vec<(String, String, &OneofDef)> = Vec::new();
        for oo in &m.oneofs {
            let enum_name = if name == "Frame" && oo.name == "body" {
                "FrameBody".to_string()
            } else if oo.name == "kind" {
                format!("{name}Kind")
            } else {
                format!("{name}{}", camel(&oo.name))
            };
            oneof_enums.push((oo.name.clone(), enum_name, oo));
        }
        self.w(format!(
            "/// Proto 消息 `{name}`（字段号与 remote.proto 一致）。"
        ));
        self.w("#[derive(Clone, Debug, Default, PartialEq)]");
        self.w(format!("pub struct {name} {{"));
        for f in &m.fields {
            self.w(format!("    /// 字段 `{}`（{}）。", f.name, f.num));
            self.w(format!("    pub {}: {},", f.name, self.rust_type(f)));
        }
        for (oo_name, enum_name, _) in &oneof_enums {
            self.w(format!("    /// oneof `{oo_name}`。"));
            self.w(format!("    pub {oo_name}: Option<{enum_name}>,"));
        }
        self.w("}");
        self.w("");
        for (oo_name, enum_name, oo) in &oneof_enums {
            self.w(format!("/// `{name}` 的 oneof `{oo_name}`。"));
            self.w("#[derive(Clone, Debug, PartialEq)]");
            self.w(format!("pub enum {enum_name} {{"));
            for f in &oo.fields {
                let variant = camel(&f.name);
                let payload = self.oneof_payload(&f.ty);
                self.w(format!("    /// 字段 `{}`（{}）。", f.name, f.num));
                self.w(format!("    {variant}({payload}),"));
            }
            self.w("}");
            self.w("");
            if enum_name == "FrameBody" {
                self.w("impl FrameBody {");
                self.w("    /// 返回该 body 变体在 Frame 中的 proto 字段号。");
                self.w("    pub fn field_number(&self) -> u32 {");
                self.w("        match self {");
                for f in &oo.fields {
                    let variant = camel(&f.name);
                    self.w(format!("            Self::{variant}(_) => {},", f.num));
                }
                self.w("        }");
                self.w("    }");
                self.w("}");
                self.w("");
            }
        }
        self.w(format!("impl {name} {{"));
        self.w("    /// 编码为 protobuf wire 字节（proto3 默认值省略）。");
        self.w("    pub fn encode(&self) -> Vec<u8> {");
        self.w("        let mut out: Vec<u8> = Vec::new();");
        self.w("        self.encode_to(&mut out);");
        self.w("        out");
        self.w("    }");
        self.w("");
        self.w("    /// 返回 protobuf 字节数，不分配载荷缓冲区。");
        self.w("    pub fn encoded_len(&self) -> usize { let mut size=0; self.encode_to(&mut size); size }");
        self.w("    fn encode_to(&self, out: &mut impl WireOutput) {");
        if m.fields.is_empty() && m.oneofs.is_empty() {
            self.w("        let _ = out;");
        }
        for f in &m.fields {
            self.enc_field(f);
        }
        for (oo_name, enum_name, oo) in &oneof_enums {
            self.w(format!("        if let Some(kind) = &self.{oo_name} {{"));
            self.w("            match kind {");
            for f in &oo.fields {
                self.enc_oneof_field(f, enum_name);
            }
            self.w("            }");
            self.w("        }");
        }
        self.w("    }");
        self.w("");
        self.w("    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。");
        self.w("    ///");
        self.w("    /// # Errors");
        self.w("    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。");
        self.w("    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {");
        if m.fields.is_empty() && m.oneofs.is_empty() {
            self.w("        decode_fields(bytes, |_field_number, _value| Ok(()))?;");
            self.w("        Ok(Self::default())");
            self.w("    }");
            self.w("}");
            self.w("");
            return;
        }
        self.w("        let mut out = Self::default();");
        self.w("        decode_fields(bytes, |field_number, value| {");
        if matches!(
            name,
            "Frame" | "StartSessionRequest" | "GetMessagesRequest" | "RespondRuntimeRequest"
        ) {
            for (oo_name, _, oo) in &oneof_enums {
                let mut nums: Vec<u32> = oo.fields.iter().map(|f| f.num).collect();
                nums.sort_unstable();
                let mut groups: Vec<Vec<u32>> = Vec::new();
                for num in nums {
                    if let Some(last) = groups.last_mut()
                        && last.last().copied().unwrap_or_default() + 1 == num
                    {
                        last.push(num);
                        continue;
                    }
                    groups.push(vec![num]);
                }
                let tags = groups
                    .iter()
                    .map(|group| {
                        if group.len() == 1 {
                            format!("{}", group[0])
                        } else {
                            format!("{}..={}", group[0], group[group.len() - 1])
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                self.w(format!(
                    "            if out.{oo_name}.is_some() && matches!(field_number, {tags}) {{ return Err(CodecError::DuplicateChoice); }}"
                ));
            }
        }
        let total_fields = m.fields.len()
            + oneof_enums
                .iter()
                .map(|(_, _, oo)| oo.fields.len())
                .sum::<usize>();
        if total_fields == 1 {
            if let Some(f) = m.fields.first() {
                let target = format!("out.{}", f.name);
                self.dec_field(f, &target, true);
            } else if let Some((oo_name, enum_name, oo)) = oneof_enums.first()
                && let Some(f) = oo.fields.first()
            {
                let target = format!("out.{oo_name}");
                self.dec_oneof_field(f, enum_name, &target, true);
            }
        } else {
            self.w("            match field_number {");
            for f in &m.fields {
                let target = format!("out.{}", f.name);
                self.dec_field(f, &target, false);
            }
            for (oo_name, enum_name, oo) in &oneof_enums {
                for f in &oo.fields {
                    let target = format!("out.{oo_name}");
                    self.dec_oneof_field(f, enum_name, &target, false);
                }
            }
            self.w("                _ => {}");
            self.w("            }");
        }
        self.w("            Ok(())");
        self.w("        })?;");
        self.w("        Ok(out)");
        self.w("    }");
        self.w("}");
        self.w("");
    }

    fn emit_map_helper(&mut self, messages: &[MsgDef]) {
        let mut value_types: Vec<String> = Vec::new();
        for m in messages {
            for f in &m.fields {
                if f.kind == Kind::Map && !value_types.iter().any(|ty| ty == &f.ty) {
                    value_types.push(f.ty.clone());
                }
            }
        }
        for vt in &value_types {
            let lower = vt.to_ascii_lowercase();
            self.w(format!(
                "fn decode_map_entry_{lower}(bytes: &[u8]) -> Result<(String, {vt}), CodecError> {{"
            ));
            self.w("    let mut entry_key = String::new();");
            self.w(format!("    let mut entry_value = {vt}::default();"));
            self.w("    decode_fields(bytes, |field_number, value| {");
            self.w("        match field_number {");
            self.w("            1 => match value { FieldValue::Len(b) => entry_key = decode_string(b)?, _ => return Err(wrong_wire_type(1, 2, value)), },");
            self.w(format!(
                "            2 => match value {{ FieldValue::Len(b) => entry_value = {vt}::decode(b)?, _ => return Err(wrong_wire_type(2, 2, value)), }},"
            ));
            self.w("            _ => {}");
            self.w("        }");
            self.w("        Ok(())");
            self.w("    })?;");
            self.w("    Ok((entry_key, entry_value))");
            self.w("}");
            self.w("");
        }
    }
}

fn main() -> GResult<()> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let text = fs::read_to_string(root.join("proto/sidekick/v1/remote.proto"))?;
    let (enums, messages) = parse_proto(&text);
    if enums.is_empty() || messages.is_empty() {
        return Err("proto 解析为空".into());
    }
    let mut generator = Gen::new(&enums, &messages);
    generator.w(HEADER);
    generator.w("// ===================== 生成区开始（勿手工编辑） =====================");
    generator.w("");
    for e in &enums {
        generator.emit_enum(e);
    }
    for m in &messages {
        generator.emit_message(m);
    }
    generator.emit_map_helper(&messages);
    generator.w("// ===================== 生成区结束 =====================");
    generator.w("mod validation;");
    let mut content = format!("{}\n", generator.out.join("\n"));
    for m in &messages {
        for f in &m.fields {
            if f.kind == Kind::Map {
                content = content.replace(
                    "decode_map_entry(bytes)?",
                    &format!("decode_map_entry_{}(bytes)?", f.ty.to_ascii_lowercase()),
                );
            }
        }
    }
    fs::write(root.join("src/frames.rs"), content)?;
    println!(
        "generated src/frames.rs enums={} messages={}",
        enums.len(),
        messages.len()
    );
    Ok(())
}

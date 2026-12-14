#!/usr/bin/env python3
"""从 proto/sidekick/v1/remote.proto 生成 src/frames.rs（V2 编解码）。

只使用 Python 标准库。生成结果提交进仓库，`make verify` 不重跑本脚本；
需要重新生成时用受限的 `make gen-frames`。字段号、类型与枚举值全部来自
proto 源文件，禁止手工修改 src/frames.rs 的生成区。
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PROTO = ROOT / "proto" / "sidekick" / "v1" / "remote.proto"
OUT = ROOT / "src" / "frames.rs"

SCALARS = {"string", "bool", "int32", "int64", "uint32", "uint64", "double", "bytes"}


def camel(snake: str) -> str:
    parts = [p for p in snake.split("_") if p != ""]
    out = []
    for part in parts:
        if part.isdigit():
            out.append("V" + part)
        else:
            out.append(part[:1].upper() + part[1:].lower())
    return "".join(out)


def enum_variant(enum_name: str, value_name: str) -> str:
    prefix = re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "_", enum_name).upper() + "_"
    rest = value_name
    if rest.startswith(prefix):
        rest = rest[len(prefix) :]
    return camel(rest)


def parse_proto(text: str):
    enums = []  # (name, [(value_name, number)])
    messages = []  # dict name, fields: list of dicts
    stack = []  # ("enum"|"message"|"oneof", obj)
    for raw in text.splitlines():
        line = raw.split("//", 1)[0].strip()
        if not line:
            continue
        m = re.match(r"enum\s+(\w+)\s*\{", line)
        if m:
            obj = {"name": m.group(1), "values": []}
            enums.append(obj)
            stack.append(("enum", obj))
            continue
        m = re.match(r"message\s+(\w+)\s*\{", line)
        if m:
            obj = {"name": m.group(1), "fields": [], "oneofs": []}
            messages.append(obj)
            stack.append(("message", obj))
            continue
        m = re.match(r"oneof\s+(\w+)\s*\{", line)
        if m and stack and stack[-1][0] == "message":
            obj = {"name": m.group(1), "fields": []}
            stack[-1][1]["oneofs"].append(obj)
            stack.append(("oneof", obj))
            continue
        if line == "}":
            if stack:
                stack.pop()
            continue
        if not stack:
            continue
        kind, obj = stack[-1]
        if kind == "enum":
            m = re.match(r"(\w+)\s*=\s*(-?\d+)\s*;", line)
            if m:
                obj["values"].append((m.group(1), int(m.group(2))))
            continue
        # message / oneof fields
        if line.startswith(("option ", "reserved ")):
            continue
        field = parse_field(line)
        if field:
            obj["fields"].append(field)
    return enums, messages


def parse_field(line: str):
    line = re.sub(r"\s*\[.*\]\s*;", ";", line)
    m = re.match(r"map\s*<\s*(\w+)\s*,\s*(\w+)\s*>\s+(\w+)\s*=\s*(\d+)\s*;", line)
    if m:
        return {"kind": "map", "key": m.group(1), "type": m.group(2), "name": m.group(3), "num": int(m.group(4))}
    m = re.match(r"repeated\s+(\w+)\s+(\w+)\s*=\s*(\d+)\s*;", line)
    if m:
        return {"kind": "repeated", "type": m.group(1), "name": m.group(2), "num": int(m.group(3))}
    m = re.match(r"(\w+)\s+(\w+)\s*=\s*(\d+)\s*;", line)
    if m:
        return {"kind": "single", "type": m.group(1), "name": m.group(2), "num": int(m.group(3))}
    return None


class Gen:
    def __init__(self, enums, messages):
        self.enum_names = {e["name"] for e in enums}
        self.msg_names = {m["name"] for m in messages}
        self.out = []

    def w(self, s=""):
        self.out.append(s)

    def is_enum(self, t):
        return t in self.enum_names

    def is_msg(self, t):
        return t in self.msg_names

    def rust_type(self, f):
        t = f["type"]
        base = {
            "string": "String",
            "bool": "bool",
            "int32": "i32",
            "int64": "i64",
            "uint32": "u32",
            "uint64": "u64",
            "double": "f64",
            "bytes": "Vec<u8>",
        }.get(t)
        if base is None:
            base = t
        if f["kind"] == "repeated":
            return f"Vec<{base}>"
        if f["kind"] == "map":
            val = {"string": "String"}.get(f["type"], f["type"])
            return f"Vec<(String, {val})>"
        if f["kind"] == "single" and self.is_msg(t):
            return f"Option<Box<{t}>>"
        return base

    # ---------- encode helpers ----------
    def enc_scalar_varint(self, expr, f, indent):
        t = f["type"]
        if t == "int32":
            val = f"({expr} as i64) as u64"
        elif t == "int64":
            val = f"{expr} as u64"
        elif t == "bool":
            val = f"u64::from({expr})"
        elif t == "uint32":
            val = f"u64::from({expr})"
        elif self.is_enum(t):
            val = f"({expr}.value() as i64) as u64"
        else:
            val = f"{expr}"
        self.w(f"{indent}encode_tag(out, {f['num']}, 0);")
        self.w(f"{indent}encode_varint(out, {val});")

    def enc_field(self, f, indent="        "):
        t = f["type"]
        name = f["name"]
        n = f["num"]
        if f["kind"] == "map":
            self.w(f"{indent}for (key, value) in &self.{name} {{")
            self.w(f"{indent}    let mut entry: Vec<u8> = Vec::new();")
            self.w(f"{indent}    if !key.is_empty() {{ put_len_field(&mut entry, 1, key.as_bytes()); }}")
            self.w(f"{indent}    put_len_field(&mut entry, 2, &value.encode());")
            self.w(f"{indent}    put_len_field(out, {n}, &entry);")
            self.w(f"{indent}}}")
            return
        if f["kind"] == "repeated":
            if t == "string":
                self.w(f"{indent}for item in &self.{name} {{ put_len_field(out, {n}, item.as_bytes()); }}")
            elif t == "bytes":
                self.w(f"{indent}for item in &self.{name} {{ put_len_field(out, {n}, item); }}")
            elif self.is_msg(t):
                self.w(f"{indent}for item in &self.{name} {{ put_len_field(out, {n}, &item.encode()); }}")
            elif t == "double":
                self.w(f"{indent}if !self.{name}.is_empty() {{ let mut payload: Vec<u8> = Vec::new(); for item in &self.{name} {{ payload.extend_from_slice(&item.to_bits().to_le_bytes()); }} put_len_field(out, {n}, &payload); }}")
            else:
                self.w(f"{indent}if !self.{name}.is_empty() {{ let mut payload: Vec<u8> = Vec::new();")
                self.w(f"{indent}    for item in &self.{name} {{")
                if t == "int32":
                    expr = "(*item as i64) as u64"
                elif t == "int64":
                    expr = "*item as u64"
                elif t == "bool":
                    expr = "u64::from(*item)"
                elif t == "uint32":
                    expr = "u64::from(*item)"
                elif self.is_enum(t):
                    expr = "(item.value() as i64) as u64"
                else:
                    expr = "*item"
                self.w(f"{indent}        encode_varint(&mut payload, {expr});")
                self.w(f"{indent}    }}")
                self.w(f"{indent}    put_len_field(out, {n}, &payload);")
                self.w(f"{indent}}}")
            return
        # single
        if t == "string":
            self.w(f"{indent}if !self.{name}.is_empty() {{ put_len_field(out, {n}, self.{name}.as_bytes()); }}")
        elif t == "bytes":
            self.w(f"{indent}if !self.{name}.is_empty() {{ put_len_field(out, {n}, &self.{name}); }}")
        elif t == "double":
            self.w(f"{indent}if self.{name} != 0.0 {{ encode_tag(out, {n}, 1); out.extend_from_slice(&self.{name}.to_bits().to_le_bytes()); }}")
        elif self.is_msg(t):
            self.w(f"{indent}if let Some(item) = &self.{name} {{ put_len_field(out, {n}, &item.encode()); }}")
        else:
            if t == "bool":
                cond = f"self.{name}"
            elif self.is_enum(t):
                cond = f"self.{name}.value() != 0"
            else:
                cond = f"self.{name} != 0"
            self.w(f"{indent}if {cond} {{")
            self.enc_scalar_varint(f"self.{name}", f, indent + "    ")
            self.w(f"{indent}}}")

    def enc_oneof_field(self, f, enum_name, indent="            "):
        t = f["type"]
        n = f["num"]
        variant = camel(f["name"])
        if t == "string":
            self.w(f"{indent}{enum_name}::{variant}(value) => put_len_field(out, {n}, value.as_bytes()),")
        elif t == "bytes":
            self.w(f"{indent}{enum_name}::{variant}(value) => put_len_field(out, {n}, value),")
        elif t == "bool":
            self.w(f"{indent}{enum_name}::{variant}(value) => {{ encode_tag(out, {n}, 0); encode_varint(out, u64::from(*value)); }},")
        elif t == "double":
            self.w(f"{indent}{enum_name}::{variant}(value) => {{ encode_tag(out, {n}, 1); out.extend_from_slice(&value.to_bits().to_le_bytes()); }},")
        elif self.is_msg(t):
            self.w(f"{indent}{enum_name}::{variant}(value) => put_len_field(out, {n}, &value.encode()),")
        else:
            self.w(f"{indent}{enum_name}::{variant}(value) => {{ encode_tag(out, {n}, 0); encode_varint(out, (*value as i64) as u64); }},")

    # ---------- decode helpers ----------
    def dec_assign(self, target, f, indent):
        t = f["type"]
        if f["kind"] == "map":
            self.w(f"{indent}FieldValue::Len(bytes) => {{")
            self.w(f"{indent}    let (key, value) = decode_map_entry(bytes)?;")
            self.w(f"{indent}    {target}.push((key, value));")
            self.w(f"{indent}}}")
            return
        if f["kind"] == "repeated":
            if t == "string":
                self.w(f"{indent}FieldValue::Len(bytes) => {target}.push(decode_string(bytes)?),")
            elif t == "bytes":
                self.w(f"{indent}FieldValue::Len(bytes) => {target}.push(bytes.to_vec()),")
            elif self.is_msg(t):
                self.w(f"{indent}FieldValue::Len(bytes) => {target}.push({t}::decode(bytes)?),")
            elif t == "double":
                self.w(f"{indent}FieldValue::Len(bytes) => {{ let mut pos = 0usize; while pos + 8 <= bytes.len() {{ let mut raw = [0u8; 8]; raw.copy_from_slice(&bytes[pos..pos + 8]); {target}.push(f64::from_bits(u64::from_le_bytes(raw))); pos += 8; }} if pos != bytes.len() {{ return Err(CodecError::Truncated); }} }},")
                self.w(f"{indent}FieldValue::Fixed64(raw) => {target}.push(f64::from_bits(raw)),")
            else:
                conv = self.from_varint_expr(t)
                self.w(f"{indent}FieldValue::Len(bytes) => {{ let mut pos = 0usize; while pos < bytes.len() {{ let (raw, next) = read_varint(bytes, pos)?; {target}.push({conv}); pos = next; }} }},")
                self.w(f"{indent}FieldValue::Varint(raw) => {target}.push({conv}),")
            return
        # single
        if t == "string":
            self.w(f"{indent}FieldValue::Len(bytes) => {target} = decode_string(bytes)?,")
        elif t == "bytes":
            self.w(f"{indent}FieldValue::Len(bytes) => {target} = bytes.to_vec(),")
        elif t == "double":
            self.w(f"{indent}FieldValue::Fixed64(raw) => {target} = f64::from_bits(raw),")
        elif self.is_msg(t):
            self.w(f"{indent}FieldValue::Len(bytes) => {target} = Some(Box::new({t}::decode(bytes)?)),")
        else:
            conv = self.from_varint_expr(t, target)
            self.w(f"{indent}FieldValue::Varint(raw) => {target} = {conv},")

    def from_varint_expr(self, t, target=None):
        if self.is_enum(t):
            return f"{t}::from_value(raw as i32)"
        if t == "int32":
            return "raw as i32"
        if t == "int64":
            return "raw as i64"
        if t == "uint32":
            return "raw as u32"
        if t == "bool":
            return "raw != 0"
        return "raw"

    def expected_wire(self, f):
        t = f["type"]
        if f["kind"] == "map" or t in ("string", "bytes") or self.is_msg(t):
            return 2
        if t == "double":
            return 2 if f["kind"] == "repeated" else 1
        if f["kind"] == "repeated":
            return 2
        return 0

    def dec_field(self, f, target, indent="                ", single=False):
        # 根据期望 wire 生成 match 分支 + 错误分支
        n = f["num"]
        expected = self.expected_wire(f)
        if single:
            self.w(f"{indent}if field_number == {n} {{ match value {{")
        else:
            self.w(f"{indent}{n} => match value {{")
        self.dec_assign(target, f, indent + "    ")
        self.w(f"{indent}    _ => return Err(wrong_wire_type({n}, {expected}, value)),")
        self.w(f"{indent}}} }}") if single else self.w(f"{indent}}},")

    def dec_oneof_field(self, f, enum_name, target, indent="                ", single=False):
        t = f["type"]
        n = f["num"]
        variant = camel(f["name"])
        if single:
            self.w(f"{indent}if field_number == {n} {{ match value {{")
        else:
            self.w(f"{indent}{n} => match value {{")
        if t == "bool":
            conv = "raw != 0"
            self.w(f"{indent}    FieldValue::Varint(raw) => {target} = Some({enum_name}::{variant}({conv})),")
        elif self.is_enum(t):
            self.w(f"{indent}    FieldValue::Varint(raw) => {target} = Some({enum_name}::{variant}({t}::from_value(raw as i32))),")
        elif t in ("int32", "uint32", "int64", "uint64"):
            cast = {"int32": "raw as i32", "uint32": "raw as u32", "int64": "raw as i64", "uint64": "raw"}[t]
            self.w(f"{indent}    FieldValue::Varint(raw) => {target} = Some({enum_name}::{variant}({cast})),")
        elif t == "double":
            self.w(f"{indent}    FieldValue::Fixed64(raw) => {target} = Some({enum_name}::{variant}(f64::from_bits(raw))),")
        elif t == "string":
            self.w(f"{indent}    FieldValue::Len(bytes) => {target} = Some({enum_name}::{variant}(decode_string(bytes)?)),")
        elif t == "bytes":
            self.w(f"{indent}    FieldValue::Len(bytes) => {target} = Some({enum_name}::{variant}(bytes.to_vec())),")
        elif self.is_msg(t):
            self.w(f"{indent}    FieldValue::Len(bytes) => {target} = Some({enum_name}::{variant}({t}::decode(bytes)?)),")
        self.w(f"{indent}    _ => return Err(wrong_wire_type({n}, {self.expected_wire(f)}, value)),")
        self.w(f"{indent}}} }}") if single else self.w(f"{indent}}},")

    def emit_enum(self, e):
        name = e["name"]
        self.w(f"/// Proto 枚举 `{name}`。未知数值保留为 `Unknown`。")
        self.w("#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]")
        self.w(f"pub enum {name} {{")
        zero_done = False
        for value_name, num in e["values"]:
            variant = enum_variant(name, value_name)
            if num == 0 and not zero_done:
                self.w(f"    /// {value_name} = {num}。")
                self.w(f"    #[default]")
                zero_done = True
            else:
                self.w(f"    /// {value_name} = {num}。")
            self.w(f"    {variant},")
        self.w("    /// proto 中未定义的枚举数值。")
        self.w("    Unknown(i32),")
        self.w("}")
        self.w("")
        self.w(f"impl {name} {{")
        self.w("    /// 返回 proto 数值。")
        self.w("    pub fn value(self) -> i32 {")
        self.w("        match self {")
        for value_name, num in e["values"]:
            variant = enum_variant(name, value_name)
            self.w(f"            Self::{variant} => {num},")
        self.w("            Self::Unknown(value) => value,")
        self.w("        }")
        self.w("    }")
        self.w("")
        self.w("    /// 从 proto 数值构造；未定义值保留为 `Unknown`。")
        self.w("    pub fn from_value(value: i32) -> Self {")
        self.w("        match value {")
        for value_name, num in e["values"]:
            variant = enum_variant(name, value_name)
            self.w(f"            {num} => Self::{variant},")
        self.w("            _ => Self::Unknown(value),")
        self.w("        }")
        self.w("    }")
        self.w("}")
        self.w("")

    def emit_message(self, m, enums_by_name):
        name = m["name"]
        # 仅含一个 oneof、无普通字段的消息（如 Part）：直接生成同名枚举，
        # 空消息对应 Empty 变体，编码为零字节。
        if not m["fields"] and len(m["oneofs"]) == 1:
            oo = m["oneofs"][0]
            self.w(f"/// Proto 消息 `{name}`（仅 oneof `{oo['name']}`，直接以枚举表示）。")
            self.w("#[derive(Clone, Debug, Default, PartialEq)]")
            self.w(f"pub enum {name} {{")
            self.w("    /// 空消息（无 oneof 分支）。")
            self.w("    #[default]")
            self.w("    Empty,")
            for f in oo["fields"]:
                variant = camel(f["name"])
                t = f["type"]
                payload = {"string": "String", "bytes": "Vec<u8>", "bool": "bool", "double": "f64", "int32": "i32", "int64": "i64", "uint32": "u32", "uint64": "u64"}.get(t, t)
                self.w(f"    /// 字段 `{f['name']}`（{f['num']}）。")
                self.w(f"    {variant}({payload}),")
            self.w("}")
            self.w("")
            self.w(f"impl {name} {{")
            self.w("    /// 编码为 protobuf wire 字节（proto3 默认值省略）。")
            self.w("    pub fn encode(&self) -> Vec<u8> {")
            self.w("        let mut out: Vec<u8> = Vec::new();")
            self.w("        self.encode_to(&mut out);")
            self.w("        out")
            self.w("    }")
            self.w("")
            self.w("    /// 把编码追加到 `out`。")
            self.w("    pub(crate) fn encode_to(&self, out: &mut Vec<u8>) {")
            self.w("        match self {")
            self.w("            Self::Empty => {}")
            for f in oo["fields"]:
                self.enc_oneof_field(f, name, indent="            ")
            self.w("        }")
            self.w("    }")
            self.w("")
            self.w("    /// 从 protobuf wire 字节解码；空输入对应 Empty。")
            self.w("    ///")
            self.w("    /// # Errors")
            self.w("    /// 输入截断或 wire type 错误时返回错误。")
            self.w("    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {")
            self.w("        let mut out: Option<Self> = None;")
            self.w("        decode_fields(bytes, |field_number, value| {")
            self.w("            match field_number {")
            for f in oo["fields"]:
                self.dec_oneof_field(f, name, "out")
            self.w("                _ => {}")
            self.w("            }")
            self.w("            Ok(())")
            self.w("        })?;")
            self.w("        Ok(out.unwrap_or_default())")
            self.w("    }")
            self.w("}")
            self.w("")
            return
        # oneof kind enum name: Frame->FrameBody specially; others MessageKind? Go names PartKind/SessionEventKind
        oneof_enums = {}
        for oo in m["oneofs"]:
            if name == "Frame" and oo["name"] == "body":
                enum_name = "FrameBody"
            elif oo["name"] == "kind":
                enum_name = f"{name}Kind"
            else:
                enum_name = camel(oo["name"])
            oneof_enums[oo["name"]] = (enum_name, oo)
        self.w(f"/// Proto 消息 `{name}`（字段号与 remote.proto 一致）。")
        self.w("#[derive(Clone, Debug, Default, PartialEq)]")
        self.w(f"pub struct {name} {{")
        for f in m["fields"]:
            self.w(f"    /// 字段 `{f['name']}`（{f['num']}）。")
            self.w(f"    pub {f['name']}: {self.rust_type(f)},")
        for oo_name, (enum_name, oo) in oneof_enums.items():
            self.w(f"    /// oneof `{oo_name}`。")
            self.w(f"    pub {oo_name}: Option<{enum_name}>,")
        self.w("}")
        self.w("")
        # oneof enums first
        for oo_name, (enum_name, oo) in oneof_enums.items():
            self.w(f"/// `{name}` 的 oneof `{oo_name}`。")
            self.w("#[derive(Clone, Debug, PartialEq)]")
            self.w(f"pub enum {enum_name} {{")
            for f in oo["fields"]:
                variant = camel(f["name"])
                t = f["type"]
                if self.is_msg(t):
                    payload = t
                elif t == "string":
                    payload = "String"
                elif t == "bytes":
                    payload = "Vec<u8>"
                elif t == "bool":
                    payload = "bool"
                elif t == "double":
                    payload = "f64"
                elif self.is_enum(t):
                    payload = t
                else:
                    payload = {"int32": "i32", "int64": "i64", "uint32": "u32", "uint64": "u64"}.get(t, t)
                self.w(f"    /// 字段 `{f['name']}`（{f['num']}）。")
                self.w(f"    {variant}({payload}),")
            self.w("}")
            self.w("")
            if enum_name == "FrameBody":
                self.w("impl FrameBody {")
                self.w("    /// 返回该 body 变体在 Frame 中的 proto 字段号。")
                self.w("    pub fn field_number(&self) -> u32 {")
                self.w("        match self {")
                for f in oo["fields"]:
                    variant = camel(f["name"])
                    self.w(f"            Self::{variant}(_) => {f['num']},")
                self.w("        }")
                self.w("    }")
                self.w("}")
                self.w("")
        # impl encode/decode
        self.w(f"impl {name} {{")
        self.w("    /// 编码为 protobuf wire 字节（proto3 默认值省略）。")
        self.w("    pub fn encode(&self) -> Vec<u8> {")
        self.w("        let mut out: Vec<u8> = Vec::new();")
        self.w("        self.encode_to(&mut out);")
        self.w("        out")
        self.w("    }")
        self.w("")
        self.w("    /// 把编码追加到 `out`。")
        self.w("    pub(crate) fn encode_to(&self, out: &mut Vec<u8>) {")
        if not m["fields"] and not m["oneofs"]:
            self.w("        let _ = out;")
        for f in m["fields"]:
            self.enc_field(f)
        for oo_name, (enum_name, oo) in oneof_enums.items():
            self.w(f"        if let Some(kind) = &self.{oo_name} {{")
            self.w("            match kind {")
            for f in oo["fields"]:
                self.enc_oneof_field(f, enum_name)
            self.w("            }")
            self.w("        }")
        self.w("    }")
        self.w("")
        self.w("    /// 从 protobuf wire 字节解码；未知字段跳过，未知枚举保留数值。")
        self.w("    ///")
        self.w("    /// # Errors")
        self.w("    /// 输入截断、varint 溢出、wire type 错误或字符串非 UTF-8 时返回错误。")
        self.w("    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {")
        if not m["fields"] and not m["oneofs"]:
            self.w("        decode_fields(bytes, |_field_number, _value| Ok(()))?;")
            self.w("        Ok(Self::default())")
            self.w("    }")
            self.w("}")
            self.w("")
            return
        self.w("        let mut out = Self::default();")
        self.w("        decode_fields(bytes, |field_number, value| {")
        total_fields = len(m["fields"]) + sum(len(oo["fields"]) for _, oo in oneof_enums.values())
        if total_fields == 1:
            if m["fields"]:
                f = m["fields"][0]
                self.dec_field(f, f"out.{f['name']}", single=True)
            else:
                oo_name, (enum_name, oo) = next(iter(oneof_enums.items()))
                f = oo["fields"][0]
                self.dec_oneof_field(f, enum_name, f"out.{oo_name}", single=True)
        else:
            self.w("            match field_number {")
            for f in m["fields"]:
                self.dec_field(f, f"out.{f['name']}")
            for oo_name, (enum_name, oo) in oneof_enums.items():
                for f in oo["fields"]:
                    self.dec_oneof_field(f, enum_name, f"out.{oo_name}")
            self.w("                _ => {}")
            self.w("            }")
        self.w("            Ok(())")
        self.w("        })?;")
        self.w("        Ok(out)")
        self.w("    }")
        self.w("}")
        self.w("")

    def emit_map_helper(self, messages):
        # decode_map_entry typed per map value type: generate generic-ish helpers per value type used
        value_types = []
        for m in messages:
            for f in m["fields"]:
                if f["kind"] == "map" and f["type"] not in value_types:
                    value_types.append(f["type"])
        for vt in value_types:
            self.w(f"fn decode_map_entry_{vt.lower()}(bytes: &[u8]) -> Result<(String, {vt}), CodecError> {{")
            self.w("    let mut entry_key = String::new();")
            self.w(f"    let mut entry_value = {vt}::default();")
            self.w("    decode_fields(bytes, |field_number, value| {")
            self.w("        match field_number {")
            self.w("            1 => match value { FieldValue::Len(b) => entry_key = decode_string(b)?, _ => return Err(wrong_wire_type(1, 2, value)), },")
            self.w(f"            2 => match value {{ FieldValue::Len(b) => entry_value = {vt}::decode(b)?, _ => return Err(wrong_wire_type(2, 2, value)), }},")
            self.w("            _ => {}")
            self.w("        }")
            self.w("        Ok(())")
            self.w("    })?;")
            self.w("    Ok((entry_key, entry_value))")
            self.w("}")
            self.w("")


HEADER = r'''//! V2 帧类型与 protobuf wire 编解码（生成文件，勿手工编辑生成区）。
//!
//! 由 `tools/generate_frames.py` 从 `proto/sidekick/v1/remote.proto` 生成：
//! 运行受限的 `make gen-frames` 重新生成。标准库实现 proto3 线格式，
//! 与 Go 基线 `proto.Marshal` 的字段号、packed 重复、oneof 存在性一致；
//! 未知字段跳过、未知枚举保留数值。生成区代码不使用任何 lint 豁免。
//!
//! 校验入口见 [`Frame::validate_v2`](crate::frames::Frame::validate_v2)：V2 身份字段缺失时显式拒绝。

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
    /// Frame.version 不是 PROTOCOL_VERSION_2（携带实际数值）。
    VersionNotV2(i32),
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
            Self::VersionNotV2(value) => write!(f, "protocol version {value} is not V2"),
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

fn encode_varint(out: &mut Vec<u8>, mut value: u64) {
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

fn encode_tag(out: &mut Vec<u8>, field_number: u32, wire_type: u32) {
    encode_varint(out, (u64::from(field_number) << 3) | u64::from(wire_type));
}

fn put_len_field(out: &mut Vec<u8>, field_number: u32, bytes: &[u8]) {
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

'''

VALIDATE = r'''
impl Frame {
    /// 校验 V2 必填身份：版本为 2；事件带 session_id/event_seq；
    /// Message 带 conversation_id 与 seq；StreamingDraft 带 turn_id 与 revision；
    /// Subscribe 带 session_id。缺失时显式拒绝，不做无序号回退。
    ///
    /// # Errors
    /// 任一必填字段缺失或版本不是 V2 时返回对应 [`CodecError`]。
    pub fn validate_v2(&self) -> Result<(), CodecError> {
        if self.version.value() != 2 {
            return Err(CodecError::VersionNotV2(self.version.value()));
        }
        if let Some(body) = &self.body {
            match body {
                FrameBody::Subscribe(request) => {
                    if request.session_id.is_empty() {
                        return Err(CodecError::SessionIdMissing);
                    }
                }
                FrameBody::Event(event) => {
                    if event.session_id.is_empty() {
                        return Err(CodecError::SessionIdMissing);
                    }
                    if event.event_seq == 0 {
                        return Err(CodecError::EventSeqMissing);
                    }
                    if let Some(kind) = &event.kind {
                        match kind {
                            SessionEventKind::Message(message) => {
                                if message.conversation_id.is_empty() {
                                    return Err(CodecError::ConversationIdMissing);
                                }
                                if message.seq == 0 {
                                    return Err(CodecError::MessageSeqMissing);
                                }
                            }
                            SessionEventKind::Draft(draft) => {
                                if draft.turn_id.is_empty() {
                                    return Err(CodecError::DraftTurnMissing);
                                }
                                if draft.revision == 0 {
                                    return Err(CodecError::DraftRevisionMissing);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
'''


def main() -> int:
    text = PROTO.read_text(encoding="utf-8")
    enums, messages = parse_proto(text)
    if len(enums) == 0 or len(messages) == 0:
        print("proto 解析为空", file=sys.stderr)
        return 1
    gen = Gen(enums, messages)
    # map entry helper 命名修正: dec_assign 使用 decode_map_entry; 先生成类型专用再赋统一别名
    # 简化: 在 emit 前把 dec_assign 中的调用按值类型替换处理已在 Gen 内写为 decode_map_entry(bytes)
    # 这里递归改写: 生成 per-type 后 patch
    gen.w(HEADER)
    gen.w("// ===================== 生成区开始（勿手工编辑） =====================")
    gen.w("")
    for e in enums:
        gen.emit_enum(e)
    for m in messages:
        gen.emit_message(m, {e["name"]: e for e in enums})
    gen.emit_map_helper(messages)
    gen.w("// ===================== 生成区结束 =====================")
    gen.w(VALIDATE)
    content = "\n".join(gen.out) + "\n"
    # map 解码调用统一为按类型 helper
    for m in messages:
        for f in m["fields"]:
            if f["kind"] == "map":
                content = content.replace(
                    "decode_map_entry(bytes)?",
                    f"decode_map_entry_{f['type'].lower()}(bytes)?",
                )
    OUT.write_text(content, encoding="utf-8")
    print(f"generated {OUT.relative_to(ROOT)} enums={len(enums)} messages={len(messages)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

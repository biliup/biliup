//! Minimal Protobuf decoder for Douyin danmaku.
//!
//! This implements just enough protobuf parsing to decode Douyin's
//! PushFrame, Response, and ChatMessage structures.

use std::borrow::Cow;
use std::collections::HashMap;

/// Maximum nesting depth when skipping deprecated Protobuf group fields (`wire_type` 3/4).
pub const MAX_GROUP_DEPTH: usize = 32;

/// Protobuf wire types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireType {
    Varint = 0,
    Fixed64 = 1,
    LengthDelimited = 2,
    StartGroup = 3,
    EndGroup = 4,
    Fixed32 = 5,
}

impl WireType {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(WireType::Varint),
            1 => Some(WireType::Fixed64),
            2 => Some(WireType::LengthDelimited),
            3 => Some(WireType::StartGroup),
            4 => Some(WireType::EndGroup),
            5 => Some(WireType::Fixed32),
            _ => None,
        }
    }
}

/// A simple protobuf value.
#[derive(Debug, Clone)]
pub enum ProtoValue {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    Bytes(Vec<u8>),
    String(String),
}

impl ProtoValue {
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            ProtoValue::Varint(v) => Some(*v),
            ProtoValue::Fixed64(v) => Some(*v),
            ProtoValue::Fixed32(v) => Some(*v as u64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            ProtoValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            ProtoValue::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// View any length-delimited field (`String` or `Bytes`) as raw bytes without cloning.
    pub fn as_raw_bytes(&self) -> Option<&[u8]> {
        match self {
            ProtoValue::Bytes(b) => Some(b.as_slice()),
            ProtoValue::String(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// View any length-delimited field as `&str` if it is valid UTF-8, even when it
    /// contains control characters such as `U+007F` that caused classification as `Bytes`.
    pub fn as_utf8_str(&self) -> Option<&str> {
        match self {
            ProtoValue::String(s) => Some(s.as_str()),
            ProtoValue::Bytes(b) => std::str::from_utf8(b).ok(),
            _ => None,
        }
    }

    /// Decode any length-delimited field as UTF-8 lossily (`U+FFFD` replacement on invalid bytes).
    pub fn to_string_lossy(&self) -> Option<Cow<'_, str>> {
        match self {
            ProtoValue::String(s) => Some(Cow::Borrowed(s.as_str())),
            ProtoValue::Bytes(b) => Some(String::from_utf8_lossy(b)),
            _ => None,
        }
    }
}

/// A simple protobuf message reader.
pub struct ProtoReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    /// Read a varint.
    pub fn read_varint(&mut self) -> Option<u64> {
        let mut result: u64 = 0;
        let mut shift = 0;

        loop {
            if self.pos >= self.data.len() {
                return None;
            }

            let byte = self.data[self.pos];
            self.pos += 1;

            if shift == 63 && byte > 1 {
                return None;
            }
            result |= ((byte & 0x7F) as u64) << shift;

            if byte & 0x80 == 0 {
                break;
            }

            shift += 7;
            if shift >= 64 {
                return None;
            }
        }

        Some(result)
    }

    /// Read a field tag (field number + wire type).
    pub fn read_tag(&mut self) -> Option<(u32, WireType)> {
        let v = self.read_varint()?;
        let field_num = u32::try_from(v >> 3).ok()?;
        if field_num == 0 || field_num > 0x1fff_ffff {
            return None;
        }
        let wire_type = WireType::from_u8((v & 0x07) as u8)?;
        Some((field_num, wire_type))
    }

    /// Read bytes (length-delimited).
    pub fn read_bytes(&mut self) -> Option<Vec<u8>> {
        // 长度来自对端，可达 u64::MAX：`pos + len` 必须做溢出检查
        let len = usize::try_from(self.read_varint()?).ok()?;
        let end = self.pos.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        let bytes = self.data[self.pos..end].to_vec();
        self.pos = end;
        Some(bytes)
    }

    /// Read a string.
    pub fn read_string(&mut self) -> Option<String> {
        let bytes = self.read_bytes()?;
        String::from_utf8(bytes).ok()
    }

    /// Read fixed32.
    pub fn read_fixed32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.data.len() {
            return None;
        }
        let v = u32::from_le_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]);
        self.pos += 4;
        Some(v)
    }

    /// Read fixed64.
    pub fn read_fixed64(&mut self) -> Option<u64> {
        if self.pos + 8 > self.data.len() {
            return None;
        }
        let v = u64::from_le_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
            self.data[self.pos + 4],
            self.data[self.pos + 5],
            self.data[self.pos + 6],
            self.data[self.pos + 7],
        ]);
        self.pos += 8;
        Some(v)
    }

    /// Skip a deprecated Protobuf group (`StartGroup` .. `EndGroup`) with bounded nesting depth.
    /// When `expected_field_num` is `Some(group_num)`, the closing `EndGroup` tag must match `group_num`.
    fn skip_group(&mut self, expected_field_num: Option<u32>, depth: usize) -> bool {
        if depth >= MAX_GROUP_DEPTH {
            return false;
        }
        while !self.is_empty() {
            let Some((field_num, wire_type)) = self.read_tag() else {
                return false;
            };
            match wire_type {
                WireType::EndGroup => {
                    return expected_field_num.is_none_or(|expected| field_num == expected);
                }
                WireType::StartGroup => {
                    if !self.skip_group(Some(field_num), depth + 1) {
                        return false;
                    }
                }
                other => {
                    if !self.skip_field(other) {
                        return false;
                    }
                }
            }
        }
        false
    }

    /// Classify owned length-delimited bytes without redundant allocations or retaining slab capacity.
    fn classify_length_delimited(mut bytes: Vec<u8>) -> ProtoValue {
        bytes.shrink_to_fit();
        match String::from_utf8(bytes) {
            Ok(s)
                if s.chars()
                    .all(|c| !c.is_control() || c == '\n' || c == '\r' || c == '\t') =>
            {
                ProtoValue::String(s)
            }
            Ok(s) => ProtoValue::Bytes(s.into_bytes()),
            Err(err) => ProtoValue::Bytes(err.into_bytes()),
        }
    }

    /// Skip a field value based on wire type.
    pub fn skip_field(&mut self, wire_type: WireType) -> bool {
        match wire_type {
            WireType::Varint => self.read_varint().is_some(),
            WireType::Fixed64 => {
                if self.pos + 8 <= self.data.len() {
                    self.pos += 8;
                    true
                } else {
                    false
                }
            }
            WireType::Fixed32 => {
                if self.pos + 4 <= self.data.len() {
                    self.pos += 4;
                    true
                } else {
                    false
                }
            }
            WireType::LengthDelimited => {
                if let Some(end) = self
                    .read_varint()
                    .and_then(|len| usize::try_from(len).ok())
                    .and_then(|len| self.pos.checked_add(len))
                    && end <= self.data.len()
                {
                    self.pos = end;
                    return true;
                }
                false
            }
            WireType::StartGroup => self.skip_group(None, 0),
            WireType::EndGroup => false,
        }
    }

    /// Parse all fields into a map.
    pub fn parse_all(&mut self) -> HashMap<u32, Vec<ProtoValue>> {
        let mut fields: HashMap<u32, Vec<ProtoValue>> = HashMap::new();

        while !self.is_empty() {
            if let Some((field_num, wire_type)) = self.read_tag() {
                let value = match wire_type {
                    WireType::Varint => self.read_varint().map(ProtoValue::Varint),
                    WireType::Fixed64 => self.read_fixed64().map(ProtoValue::Fixed64),
                    WireType::Fixed32 => self.read_fixed32().map(ProtoValue::Fixed32),
                    WireType::LengthDelimited => {
                        self.read_bytes().map(Self::classify_length_delimited)
                    }
                    WireType::StartGroup => {
                        if !self.skip_group(Some(field_num), 0) {
                            break;
                        }
                        continue;
                    }
                    WireType::EndGroup => break,
                };

                if let Some(v) = value {
                    fields.entry(field_num).or_default().push(v);
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        fields
    }

    /// Parse all fields and fail if the message contains a truncated or
    /// otherwise invalid field.  `parse_all` is intentionally lenient for a
    /// few legacy callers, but protocol decoders should use this variant so a
    /// damaged frame is not mistaken for an empty/partial message.
    pub fn parse_all_strict(&mut self) -> Option<HashMap<u32, Vec<ProtoValue>>> {
        let mut fields: HashMap<u32, Vec<ProtoValue>> = HashMap::new();

        while !self.is_empty() {
            let (field_num, wire_type) = self.read_tag()?;
            if field_num == 0 {
                return None;
            }

            let value = match wire_type {
                WireType::Varint => ProtoValue::Varint(self.read_varint()?),
                WireType::Fixed64 => ProtoValue::Fixed64(self.read_fixed64()?),
                WireType::Fixed32 => ProtoValue::Fixed32(self.read_fixed32()?),
                WireType::LengthDelimited => Self::classify_length_delimited(self.read_bytes()?),
                WireType::StartGroup => {
                    if !self.skip_group(Some(field_num), 0) {
                        return None;
                    }
                    continue;
                }
                WireType::EndGroup => return None,
            };

            fields.entry(field_num).or_default().push(value);
        }

        Some(fields)
    }
}

/// Protobuf writer for building messages.
pub struct ProtoWriter {
    buffer: Vec<u8>,
}

impl ProtoWriter {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    pub fn get_buffer(&self) -> &[u8] {
        &self.buffer
    }

    pub fn into_buffer(self) -> Vec<u8> {
        self.buffer
    }

    /// Write a varint.
    pub fn write_varint(&mut self, mut value: u64) {
        loop {
            let mut byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            self.buffer.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    /// Write a field tag.
    pub fn write_tag(&mut self, field_num: u32, wire_type: WireType) {
        let tag = ((field_num as u64) << 3) | (wire_type as u64);
        self.write_varint(tag);
    }

    /// Write a string field.
    pub fn write_string(&mut self, field_num: u32, value: &str) {
        self.write_tag(field_num, WireType::LengthDelimited);
        self.write_varint(value.len() as u64);
        self.buffer.extend_from_slice(value.as_bytes());
    }

    /// Write a bytes field.
    pub fn write_bytes(&mut self, field_num: u32, value: &[u8]) {
        self.write_tag(field_num, WireType::LengthDelimited);
        self.write_varint(value.len() as u64);
        self.buffer.extend_from_slice(value);
    }

    /// Write a varint field.
    pub fn write_varint_field(&mut self, field_num: u32, value: u64) {
        self.write_tag(field_num, WireType::Varint);
        self.write_varint(value);
    }
}

impl Default for ProtoWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_varint() {
        let mut writer = ProtoWriter::new();
        writer.write_varint(300);

        let mut reader = ProtoReader::new(writer.get_buffer());
        assert_eq!(reader.read_varint(), Some(300));
    }

    #[test]
    fn test_string_field() {
        let mut writer = ProtoWriter::new();
        writer.write_string(1, "hello");

        let mut reader = ProtoReader::new(writer.get_buffer());
        let fields = reader.parse_all();

        assert!(fields.contains_key(&1));
        assert_eq!(fields[&1][0].as_str(), Some("hello"));
    }

    #[test]
    fn strict_parser_rejects_truncated_length_delimited_field() {
        let mut reader = ProtoReader::new(&[0x0a, 0x02, b'x']);
        assert!(reader.parse_all_strict().is_none());
    }

    #[test]
    fn overflowing_varints_and_field_tags_are_rejected() {
        let mut data = vec![0xff; 9];
        data.push(2);
        assert!(ProtoReader::new(&data).read_varint().is_none());
        data[9] = 1;
        assert_eq!(ProtoReader::new(&data).read_varint(), Some(u64::MAX));

        let mut writer = ProtoWriter::new();
        writer.write_varint((u32::MAX as u64 + 2) << 3);
        writer.write_varint(1);
        assert!(
            ProtoReader::new(writer.get_buffer())
                .parse_all_strict()
                .is_none()
        );
    }

    /// 长度前缀为 u64::MAX（10 字节 varint）：修复前 `pos + len` 溢出（debug）
    /// 或回绕后以 end < start 切片（release），两种构建都会 panic。
    #[test]
    fn huge_length_prefix_is_rejected_without_panicking() {
        let data = [
            0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
        ];
        assert!(ProtoReader::new(&data).parse_all_strict().is_none());
        assert!(ProtoReader::new(&data[1..]).read_bytes().is_none());
        assert!(!ProtoReader::new(&data[1..]).skip_field(WireType::LengthDelimited));
    }

    #[test]
    fn deprecated_group_wire_types_are_skipped_with_bounded_depth() {
        // Field 1 = "before", Field 4 = StartGroup { Field 2 = 99, Nested Field 5 = StartGroup { Field 1 = "inner" } EndGroup(5) } EndGroup(4), Field 3 = "after"
        let mut writer = ProtoWriter::new();
        writer.write_string(1, "before");
        writer.write_tag(4, WireType::StartGroup);
        writer.write_varint_field(2, 99);
        writer.write_tag(5, WireType::StartGroup);
        writer.write_string(1, "inner");
        writer.write_tag(5, WireType::EndGroup);
        writer.write_tag(4, WireType::EndGroup);
        writer.write_string(3, "after");

        let fields = ProtoReader::new(writer.get_buffer())
            .parse_all_strict()
            .expect("valid group should be skipped without failing strict parse");
        assert_eq!(fields[&1][0].as_str(), Some("before"));
        assert_eq!(fields[&3][0].as_str(), Some("after"));
        assert!(!fields.contains_key(&4));

        // Mismatched EndGroup field number must fail strict parsing.
        let mut mismatched = ProtoWriter::new();
        mismatched.write_tag(4, WireType::StartGroup);
        mismatched.write_varint_field(1, 1);
        mismatched.write_tag(5, WireType::EndGroup);
        assert!(
            ProtoReader::new(mismatched.get_buffer())
                .parse_all_strict()
                .is_none()
        );

        // Unmatched top-level EndGroup must fail strict parsing.
        let mut lone_end = ProtoWriter::new();
        lone_end.write_tag(4, WireType::EndGroup);
        assert!(
            ProtoReader::new(lone_end.get_buffer())
                .parse_all_strict()
                .is_none()
        );

        // Excessive nesting (> MAX_GROUP_DEPTH) must be rejected without stack overflow.
        let mut deep = ProtoWriter::new();
        for _ in 0..=MAX_GROUP_DEPTH {
            deep.write_tag(1, WireType::StartGroup);
        }
        for _ in 0..=MAX_GROUP_DEPTH {
            deep.write_tag(1, WireType::EndGroup);
        }
        assert!(
            ProtoReader::new(deep.get_buffer())
                .parse_all_strict()
                .is_none()
        );
    }

    #[test]
    fn control_character_strings_remain_accessible_via_utf8_and_lossy_helpers() {
        let mut writer = ProtoWriter::new();
        writer.write_string(1, "cursor\x7fext");
        let fields = ProtoReader::new(writer.get_buffer())
            .parse_all_strict()
            .unwrap();
        let val = &fields[&1][0];
        assert!(val.as_str().is_none());
        assert_eq!(val.as_utf8_str(), Some("cursor\x7fext"));
        assert_eq!(val.to_string_lossy().as_deref(), Some("cursor\x7fext"));
        assert_eq!(val.as_raw_bytes(), Some(&b"cursor\x7fext"[..]));
    }
}

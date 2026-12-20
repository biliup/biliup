//! 虎牙 WUP(getCdnTokenInfoEx) 请求所需的最小 tars 编解码。
//!
//! 只实现该接口用到的子集：TarsV3 uni-packet（`map<string, bytes>` 载荷）、
//! `HUYA.GetCdnTokenExReq`/`HUYA.UserId` 结构编码与 `HUYA.GetCdnTokenExRsp` 解码。

use rand::Rng;

pub(crate) const WUP_MAIN_URL: &str = "https://wup.huya.com";
pub(crate) const WUP_YST_URL: &str = "https://snmhuya.yst.aisee.tv/liveui/getCdnTokenInfoEx";

const TYPE_INT8: u8 = 0;
const TYPE_INT16: u8 = 1;
const TYPE_INT32: u8 = 2;
const TYPE_INT64: u8 = 3;
const TYPE_FLOAT: u8 = 4;
const TYPE_DOUBLE: u8 = 5;
const TYPE_STRING1: u8 = 6;
const TYPE_STRING4: u8 = 7;
const TYPE_MAP: u8 = 8;
const TYPE_LIST: u8 = 9;
const TYPE_STRUCT_BEGIN: u8 = 10;
const TYPE_STRUCT_END: u8 = 11;
const TYPE_ZERO: u8 = 12;
const TYPE_SIMPLE_LIST: u8 = 13;
const TYPE_BYTES: u8 = TYPE_SIMPLE_LIST;

/// Tars 容器（Struct / Map / List）最大嵌套深度，防止畸形报文触发递归栈溢出。
const MAX_TARS_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TarsError {
    UnexpectedEof,
    InvalidWireType(u8),
    UnexpectedStructEnd,
    UnexpectedTag { expected: u8, actual: u8 },
    TypeMismatch { expected: &'static str, actual: u8 },
    NegativeLength(i64),
    LengthOverflow,
    IntegerOverflow(i64),
    MaxDepthExceeded,
    InvalidSimpleListElemType(u8),
    MissingTag(u8),
}

impl std::fmt::Display for TarsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnexpectedEof => write!(f, "unexpected EOF while decoding Tars stream"),
            Self::InvalidWireType(ty) => write!(f, "invalid Tars wire type: {ty}"),
            Self::UnexpectedStructEnd => write!(f, "unexpected Tars struct end marker"),
            Self::UnexpectedTag { expected, actual } => {
                write!(f, "unexpected Tars tag: expected {expected}, got {actual}")
            }
            Self::TypeMismatch { expected, actual } => {
                write!(
                    f,
                    "Tars wire type mismatch: expected {expected}, got {actual}"
                )
            }
            Self::NegativeLength(len) => write!(f, "negative Tars length/count: {len}"),
            Self::LengthOverflow => write!(f, "Tars length/offset overflow"),
            Self::IntegerOverflow(val) => write!(f, "Tars integer overflow: {val}"),
            Self::MaxDepthExceeded => {
                write!(f, "Tars nesting depth exceeded limit ({MAX_TARS_DEPTH})")
            }
            Self::InvalidSimpleListElemType(ty) => {
                write!(f, "invalid Tars SimpleList element wire type: {ty}")
            }
            Self::MissingTag(tag) => write!(f, "missing required Tars tag: {tag}"),
        }
    }
}

impl std::error::Error for TarsError {}

struct TarsOutputStream {
    buffer: Vec<u8>,
}

impl TarsOutputStream {
    fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    fn write_head(&mut self, tag: u8, ty: u8) {
        if tag < 15 {
            self.buffer.push((tag << 4) | ty);
        } else {
            self.buffer.push(0xF0 | ty);
            self.buffer.push(tag);
        }
    }

    fn write_int8(&mut self, tag: u8, value: i8) {
        if value == 0 {
            self.write_head(tag, TYPE_ZERO);
        } else {
            self.write_head(tag, TYPE_INT8);
            self.buffer.push(value as u8);
        }
    }

    fn write_int16(&mut self, tag: u8, value: i16) {
        if (-128..=127).contains(&value) {
            self.write_int8(tag, value as i8);
        } else {
            self.write_head(tag, TYPE_INT16);
            self.buffer.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn write_int32(&mut self, tag: u8, value: i32) {
        if (-32768..=32767).contains(&value) {
            self.write_int16(tag, value as i16);
        } else {
            self.write_head(tag, TYPE_INT32);
            self.buffer.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn write_int64(&mut self, tag: u8, value: i64) {
        if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&value) {
            self.write_int32(tag, value as i32);
        } else {
            self.write_head(tag, TYPE_INT64);
            self.buffer.extend_from_slice(&value.to_be_bytes());
        }
    }

    #[cfg(test)]
    fn write_float(&mut self, tag: u8, value: f32) {
        if value == 0.0 && value.is_sign_positive() {
            self.write_head(tag, TYPE_ZERO);
        } else {
            self.write_head(tag, TYPE_FLOAT);
            self.buffer.extend_from_slice(&value.to_be_bytes());
        }
    }

    #[cfg(test)]
    fn write_double(&mut self, tag: u8, value: f64) {
        if value == 0.0 && value.is_sign_positive() {
            self.write_head(tag, TYPE_ZERO);
        } else {
            self.write_head(tag, TYPE_DOUBLE);
            self.buffer.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn write_string(&mut self, tag: u8, value: &str) {
        let bytes = value.as_bytes();
        if let Ok(len) = u8::try_from(bytes.len()) {
            self.write_head(tag, TYPE_STRING1);
            self.buffer.push(len);
        } else {
            let len = u32::try_from(bytes.len()).expect("Tars string length exceeds u32::MAX");
            self.write_head(tag, TYPE_STRING4);
            self.buffer.extend_from_slice(&len.to_be_bytes());
        }
        self.buffer.extend_from_slice(bytes);
    }

    fn write_bytes(&mut self, tag: u8, value: &[u8]) {
        let len = i32::try_from(value.len()).expect("Tars SimpleList length exceeds i32::MAX");
        self.write_head(tag, TYPE_BYTES);
        self.write_head(0, TYPE_INT8);
        self.write_int32(0, len);
        self.buffer.extend_from_slice(value);
    }

    fn write_map_str_bytes(&mut self, tag: u8, entries: &[(&str, &[u8])]) {
        let len = i32::try_from(entries.len()).expect("Tars map length exceeds i32::MAX");
        self.write_head(tag, TYPE_MAP);
        self.write_int32(0, len);
        for (key, value) in entries {
            self.write_string(0, key);
            self.write_bytes(1, value);
        }
    }

    fn write_empty_str_map(&mut self, tag: u8) {
        self.write_head(tag, TYPE_MAP);
        self.write_int32(0, 0);
    }

    #[cfg(test)]
    fn write_list<T>(&mut self, tag: u8, items: &[T], mut write_item: impl FnMut(&mut Self, &T)) {
        let len = i32::try_from(items.len()).expect("Tars list length exceeds i32::MAX");
        self.write_head(tag, TYPE_LIST);
        self.write_int32(0, len);
        for item in items {
            write_item(self, item);
        }
    }

    #[cfg(test)]
    fn write_map<K, V>(
        &mut self,
        tag: u8,
        entries: &[(K, V)],
        mut write_entry: impl FnMut(&mut Self, &K, &V),
    ) {
        let len = i32::try_from(entries.len()).expect("Tars map length exceeds i32::MAX");
        self.write_head(tag, TYPE_MAP);
        self.write_int32(0, len);
        for (key, value) in entries {
            write_entry(self, key, value);
        }
    }

    fn write_struct_begin(&mut self, tag: u8) {
        self.write_head(tag, TYPE_STRUCT_BEGIN);
    }

    fn write_struct_end(&mut self) {
        self.write_head(0, TYPE_STRUCT_END);
    }
}

struct TarsInputStream<'a> {
    data: &'a [u8],
    pos: usize,
    depth: usize,
    in_struct: bool,
}

impl<'a> TarsInputStream<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            depth: 0,
            in_struct: false,
        }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take_bytes(&mut self, len: usize) -> Result<&'a [u8], TarsError> {
        if len > self.remaining() {
            return Err(TarsError::UnexpectedEof);
        }
        let end = self.pos.checked_add(len).ok_or(TarsError::LengthOverflow)?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or(TarsError::UnexpectedEof)?;
        self.pos = end;
        Ok(slice)
    }

    fn advance(&mut self, len: usize) -> Result<(), TarsError> {
        let _ = self.take_bytes(len)?;
        Ok(())
    }

    fn with_nested<T>(
        &mut self,
        enter_struct: bool,
        f: impl FnOnce(&mut Self) -> Result<T, TarsError>,
    ) -> Result<T, TarsError> {
        let next_depth = self
            .depth
            .checked_add(1)
            .ok_or(TarsError::MaxDepthExceeded)?;
        if next_depth > MAX_TARS_DEPTH {
            return Err(TarsError::MaxDepthExceeded);
        }
        let prev_in_struct = self.in_struct;
        self.depth = next_depth;
        self.in_struct = enter_struct;
        let result = f(self);
        self.in_struct = prev_in_struct;
        self.depth -= 1;
        result
    }

    fn validate_wire_type(ty: u8) -> Result<u8, TarsError> {
        if ty <= TYPE_SIMPLE_LIST {
            Ok(ty)
        } else {
            Err(TarsError::InvalidWireType(ty))
        }
    }

    fn peek_head(&self) -> Result<Option<(u8, u8)>, TarsError> {
        if self.remaining() == 0 {
            return Ok(None);
        }
        let byte = *self.data.get(self.pos).ok_or(TarsError::UnexpectedEof)?;
        let raw_tag = (byte >> 4) & 0x0F;
        let ty = Self::validate_wire_type(byte & 0x0F)?;
        if raw_tag >= 15 {
            let next_pos = self.pos.checked_add(1).ok_or(TarsError::LengthOverflow)?;
            let tag = *self.data.get(next_pos).ok_or(TarsError::UnexpectedEof)?;
            Ok(Some((tag, ty)))
        } else {
            Ok(Some((raw_tag, ty)))
        }
    }

    fn read_head(&mut self) -> Result<(u8, u8), TarsError> {
        let &[byte] = self.take_bytes(1)? else {
            return Err(TarsError::UnexpectedEof);
        };
        let raw_tag = (byte >> 4) & 0x0F;
        let ty = Self::validate_wire_type(byte & 0x0F)?;
        if raw_tag >= 15 {
            let &[tag] = self.take_bytes(1)? else {
                return Err(TarsError::UnexpectedEof);
            };
            Ok((tag, ty))
        } else {
            Ok((raw_tag, ty))
        }
    }

    fn expect_next_tag(&self, expected_tag: u8) -> Result<(), TarsError> {
        let Some((tag, ty)) = self.peek_head()? else {
            return Err(TarsError::UnexpectedEof);
        };
        if ty == TYPE_STRUCT_END {
            return Err(TarsError::UnexpectedStructEnd);
        }
        if tag != expected_tag {
            return Err(TarsError::UnexpectedTag {
                expected: expected_tag,
                actual: tag,
            });
        }
        Ok(())
    }

    fn skip_to_tag(&mut self, target: u8) -> Result<bool, TarsError> {
        while let Some((tag, ty)) = self.peek_head()? {
            if ty == TYPE_STRUCT_END {
                return if self.in_struct {
                    Ok(false)
                } else {
                    Err(TarsError::UnexpectedStructEnd)
                };
            }
            if tag > target {
                return Ok(false);
            }
            if tag == target {
                return Ok(true);
            }
            let (_, ty) = self.read_head()?;
            self.skip_field(ty)?;
        }
        if self.in_struct {
            Err(TarsError::UnexpectedEof)
        } else {
            Ok(false)
        }
    }

    fn skip_struct_end(&mut self) -> Result<(), TarsError> {
        loop {
            let (_, ty) = self.read_head()?;
            if ty == TYPE_STRUCT_END {
                return Ok(());
            }
            self.skip_field(ty)?;
        }
    }

    fn skip_field(&mut self, ty: u8) -> Result<(), TarsError> {
        match ty {
            TYPE_INT8 => self.advance(1),
            TYPE_INT16 => self.advance(2),
            TYPE_INT32 | TYPE_FLOAT => self.advance(4),
            TYPE_INT64 | TYPE_DOUBLE => self.advance(8),
            TYPE_STRING1 => {
                let &[len_byte] = self.take_bytes(1)? else {
                    return Err(TarsError::UnexpectedEof);
                };
                self.advance(usize::from(len_byte))
            }
            TYPE_STRING4 => {
                let len = self.read_string4_len()?;
                self.advance(len)
            }
            TYPE_MAP => {
                let count = self.read_map_count()?;
                self.with_nested(false, |s| {
                    for idx in 0..count {
                        if (count - idx).saturating_mul(2) > s.remaining() {
                            return Err(TarsError::UnexpectedEof);
                        }
                        let (_, key_ty) = s.read_head()?;
                        s.skip_field(key_ty)?;
                        let (_, val_ty) = s.read_head()?;
                        s.skip_field(val_ty)?;
                    }
                    Ok(())
                })
            }
            TYPE_LIST => {
                let count = self.read_list_count()?;
                self.with_nested(false, |s| {
                    for idx in 0..count {
                        if count - idx > s.remaining() {
                            return Err(TarsError::UnexpectedEof);
                        }
                        let (_, elem_ty) = s.read_head()?;
                        s.skip_field(elem_ty)?;
                    }
                    Ok(())
                })
            }
            TYPE_STRUCT_BEGIN => self.with_nested(true, |s| s.skip_struct_end()),
            TYPE_STRUCT_END => Err(TarsError::UnexpectedStructEnd),
            TYPE_ZERO => Ok(()),
            TYPE_SIMPLE_LIST => {
                let (_, elem_ty) = self.read_head()?;
                if elem_ty != TYPE_INT8 {
                    return Err(TarsError::InvalidSimpleListElemType(elem_ty));
                }
                let len = self.read_non_negative_len()?;
                self.advance(len)
            }
            other => Err(TarsError::InvalidWireType(other)),
        }
    }

    fn read_i32_be(&mut self) -> Result<i32, TarsError> {
        let b = self.take_bytes(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_string4_len(&mut self) -> Result<usize, TarsError> {
        let raw_len = self.read_i32_be()?;
        let len =
            usize::try_from(raw_len).map_err(|_| TarsError::NegativeLength(i64::from(raw_len)))?;
        if len > self.remaining() {
            return Err(TarsError::UnexpectedEof);
        }
        Ok(len)
    }

    fn read_non_negative_len(&mut self) -> Result<usize, TarsError> {
        let size = self.read_int_value()?;
        let size_u64 = u64::try_from(size).map_err(|_| TarsError::NegativeLength(size))?;
        let remaining = u64::try_from(self.remaining()).unwrap_or(u64::MAX);
        if size_u64 > remaining {
            return Err(TarsError::UnexpectedEof);
        }
        usize::try_from(size_u64).map_err(|_| TarsError::LengthOverflow)
    }

    fn read_list_count(&mut self) -> Result<usize, TarsError> {
        self.read_non_negative_len()
    }

    fn read_map_count(&mut self) -> Result<usize, TarsError> {
        let raw_count = self.read_int_value()?;
        let count_u64 =
            u64::try_from(raw_count).map_err(|_| TarsError::NegativeLength(raw_count))?;
        let remaining = u64::try_from(self.remaining()).unwrap_or(u64::MAX);
        if count_u64.saturating_mul(2) > remaining {
            return Err(TarsError::UnexpectedEof);
        }
        usize::try_from(count_u64).map_err(|_| TarsError::LengthOverflow)
    }

    /// 读取一个 tag 0 整数值（用于 Map/List 元素计数与 SimpleList 字节长度）。
    fn read_int_value(&mut self) -> Result<i64, TarsError> {
        let (tag, ty) = self.read_head()?;
        if tag != 0 {
            return Err(TarsError::UnexpectedTag {
                expected: 0,
                actual: tag,
            });
        }
        self.read_int_body(ty)
    }

    fn read_int_body(&mut self, ty: u8) -> Result<i64, TarsError> {
        match ty {
            TYPE_ZERO => Ok(0),
            TYPE_INT8 => {
                let &[b] = self.take_bytes(1)? else {
                    return Err(TarsError::UnexpectedEof);
                };
                Ok(i64::from(b as i8))
            }
            TYPE_INT16 => {
                let b = self.take_bytes(2)?;
                Ok(i64::from(i16::from_be_bytes([b[0], b[1]])))
            }
            TYPE_INT32 => Ok(i64::from(self.read_i32_be()?)),
            TYPE_INT64 => {
                let b = self.take_bytes(8)?;
                Ok(i64::from_be_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ]))
            }
            other => Err(TarsError::TypeMismatch {
                expected: "integer",
                actual: other,
            }),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn read_float_body(&mut self, ty: u8) -> Result<f32, TarsError> {
        match ty {
            TYPE_ZERO => Ok(0.0),
            TYPE_FLOAT => {
                let b = self.take_bytes(4)?;
                Ok(f32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            }
            other => Err(TarsError::TypeMismatch {
                expected: "float",
                actual: other,
            }),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn read_double_body(&mut self, ty: u8) -> Result<f64, TarsError> {
        match ty {
            TYPE_ZERO => Ok(0.0),
            TYPE_FLOAT => Ok(f64::from(self.read_float_body(TYPE_FLOAT)?)),
            TYPE_DOUBLE => {
                let b = self.take_bytes(8)?;
                Ok(f64::from_be_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ]))
            }
            other => Err(TarsError::TypeMismatch {
                expected: "double",
                actual: other,
            }),
        }
    }

    fn read_string_body(&mut self, ty: u8) -> Result<String, TarsError> {
        let len = match ty {
            TYPE_STRING1 => {
                let &[len_byte] = self.take_bytes(1)? else {
                    return Err(TarsError::UnexpectedEof);
                };
                usize::from(len_byte)
            }
            TYPE_STRING4 => self.read_string4_len()?,
            other => {
                return Err(TarsError::TypeMismatch {
                    expected: "string",
                    actual: other,
                });
            }
        };
        let bytes = self.take_bytes(len)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn read_bytes_body(&mut self) -> Result<Vec<u8>, TarsError> {
        let (_, elem_ty) = self.read_head()?;
        if elem_ty != TYPE_INT8 {
            return Err(TarsError::InvalidSimpleListElemType(elem_ty));
        }
        let len = self.read_non_negative_len()?;
        let bytes = self.take_bytes(len)?;
        Ok(bytes.to_vec())
    }

    fn seek_required_tag(&mut self, tag: u8) -> Result<u8, TarsError> {
        if !self.skip_to_tag(tag)? {
            return Err(TarsError::MissingTag(tag));
        }
        let (_, ty) = self.read_head()?;
        Ok(ty)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn read_int64(&mut self, tag: u8) -> Result<i64, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        self.read_int_body(ty)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn read_int32(&mut self, tag: u8) -> Result<i32, TarsError> {
        let val = self.read_int64(tag)?;
        i32::try_from(val).map_err(|_| TarsError::IntegerOverflow(val))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn read_float(&mut self, tag: u8) -> Result<f32, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        self.read_float_body(ty)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn read_double(&mut self, tag: u8) -> Result<f64, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        self.read_double_body(ty)
    }

    fn read_string(&mut self, tag: u8) -> Result<String, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        self.read_string_body(ty)
    }

    fn read_bytes(&mut self, tag: u8) -> Result<Vec<u8>, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        if ty != TYPE_SIMPLE_LIST {
            return Err(TarsError::TypeMismatch {
                expected: "simple_list",
                actual: ty,
            });
        }
        self.read_bytes_body()
    }

    fn read_struct<T>(
        &mut self,
        tag: u8,
        f: impl FnOnce(&mut Self) -> Result<T, TarsError>,
    ) -> Result<T, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        if ty != TYPE_STRUCT_BEGIN {
            return Err(TarsError::TypeMismatch {
                expected: "struct",
                actual: ty,
            });
        }
        self.with_nested(true, |s| {
            let value = f(s)?;
            s.skip_struct_end()?;
            Ok(value)
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn read_list<T>(
        &mut self,
        tag: u8,
        mut read_elem: impl FnMut(&mut Self) -> Result<T, TarsError>,
    ) -> Result<Vec<T>, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        if ty != TYPE_LIST {
            return Err(TarsError::TypeMismatch {
                expected: "list",
                actual: ty,
            });
        }
        let count = self.read_list_count()?;
        self.with_nested(false, |s| {
            let mut items = Vec::with_capacity(count.min(64));
            for idx in 0..count {
                if count - idx > s.remaining() {
                    return Err(TarsError::UnexpectedEof);
                }
                s.expect_next_tag(0)?;
                items.push(read_elem(s)?);
            }
            Ok(items)
        })
    }

    fn read_map<K, V>(
        &mut self,
        tag: u8,
        mut read_key: impl FnMut(&mut Self) -> Result<K, TarsError>,
        mut read_val: impl FnMut(&mut Self) -> Result<V, TarsError>,
    ) -> Result<Vec<(K, V)>, TarsError> {
        let ty = self.seek_required_tag(tag)?;
        if ty != TYPE_MAP {
            return Err(TarsError::TypeMismatch {
                expected: "map",
                actual: ty,
            });
        }
        let count = self.read_map_count()?;
        self.with_nested(false, |s| {
            let mut entries = Vec::with_capacity(count.min(64));
            for idx in 0..count {
                if (count - idx).saturating_mul(2) > s.remaining() {
                    return Err(TarsError::UnexpectedEof);
                }
                s.expect_next_tag(0)?;
                let key = read_key(s)?;
                s.expect_next_tag(1)?;
                let val = read_val(s)?;
                entries.push((key, val));
            }
            Ok(entries)
        })
    }
}

/// 生成随机的虎牙客户端 sHuYaUA（对应 Python UAGenerator.get_random_hyapp_ua）。
pub(crate) fn random_hyapp_ua() -> String {
    let mut rng = rand::thread_rng();
    // (平台短名, 版本, 是否安卓系——安卓系追加随机 build 号与 api level)
    let configs = [
        ("adr", "13.1.0", true),
        ("ios", "13.1.0", false),
        ("huya_nftv", "2.6.10", true),
        ("pc_exe", "7000000", false),
    ];
    let (platform, version, android) = configs[rng.gen_range(0..configs.len())];
    if android {
        format!(
            "{platform}&{version}.{}&official&{}",
            rng.gen_range(3000..=5000),
            rng.gen_range(28..=36)
        )
    } else {
        format!("{platform}&{version}&official")
    }
}

/// 编码 getCdnTokenInfoEx 的 TarsV3 uni-packet 请求体。
pub(crate) fn encode_get_cdn_token_ex(stream_name: &str, huya_ua: &str) -> Vec<u8> {
    // HUYA.GetCdnTokenExReq，写在 tag 0
    let mut req = TarsOutputStream::new();
    req.write_struct_begin(0);
    req.write_string(0, ""); // sFlvUrl
    req.write_string(1, stream_name); // sStreamName
    req.write_int32(2, 0); // iLoopTime
    req.write_struct_begin(3); // tId: HUYA.UserId
    req.write_int64(0, 0); // lUid
    req.write_string(1, ""); // sGuid
    req.write_string(2, ""); // sToken
    req.write_string(3, huya_ua); // sHuYaUA
    req.write_string(4, ""); // sCookie
    req.write_int32(5, 0); // iTokenType
    req.write_string(6, ""); // sDeviceId
    req.write_string(7, ""); // sQIMEI
    req.write_struct_end();
    req.write_int32(4, 66); // iAppId
    req.write_struct_end();

    // TarsV3 载荷：map<string, bytes> { "tReq": <encoded req> }
    let mut payload = TarsOutputStream::new();
    payload.write_map_str_bytes(0, &[("tReq", &req.buffer)]);

    // RequestPacket
    let mut packet = TarsOutputStream::new();
    packet.write_int16(1, 3); // iVersion = 3
    packet.write_int8(2, 0); // cPacketType
    packet.write_int32(3, 0); // iMessageType
    packet.write_int32(4, 1); // iRequestId
    packet.write_string(5, "liveui"); // sServantName
    packet.write_string(6, "getCdnTokenInfoEx"); // sFuncName
    packet.write_bytes(7, &payload.buffer); // sBuffer
    packet.write_int32(8, 0); // iTimeout
    packet.write_empty_str_map(9); // context
    packet.write_empty_str_map(10); // status

    let mut out = Vec::with_capacity(4 + packet.buffer.len());
    out.extend_from_slice(&((4 + packet.buffer.len()) as u32).to_be_bytes());
    out.extend_from_slice(&packet.buffer);
    out
}

fn decode_get_cdn_token_ex_inner(body: &[u8]) -> Result<String, TarsError> {
    let data = body.get(4..).ok_or(TarsError::UnexpectedEof)?;
    let mut packet = TarsInputStream::new(data);
    let payload = packet.read_bytes(7)?;

    // map<string, bytes>，找 "tRsp"
    let mut map = TarsInputStream::new(&payload);
    let entries = map.read_map(0, |s| s.read_string(0), |s| s.read_bytes(1))?;
    for (key, value) in entries {
        if key == "tRsp" {
            // HUYA.GetCdnTokenExRsp 结构体在 tag 0，sFlvToken 在结构体内 tag 0
            let mut rsp = TarsInputStream::new(&value);
            return rsp.read_struct(0, |s| s.read_string(0));
        }
    }
    Err(TarsError::MissingTag(0))
}

/// 从 getCdnTokenInfoEx 响应中解出 sFlvToken。
pub(crate) fn decode_get_cdn_token_ex(body: &[u8]) -> Option<String> {
    decode_get_cdn_token_ex_inner(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    // 黄金数据由移植前的 Python tars 实现生成：
    // stream_name = "1234567-1234567-5299160-2469038-10057-A-0-1-imgplus"
    // sHuYaUA = "adr&13.1.0.4321&official&30"
    const GOLDEN_REQ: &str = "000000a210032c3c400156066c6976657569661167657443646e546f6b656e496e666f45787d0000740800010604745265711d0000670a06001633313233343536372d313233343536372d353239393136302d323436393033382d31303035372d412d302d312d696d67706c75732c3a0c16002600361b6164722631332e312e302e34333231266f6666696369616c26333046005c660076000b40420b8c980ca80c";
    // 同一实现编码的响应包，sFlvToken 见下方断言，iExpireTime = 1699999999
    const GOLDEN_RSP: &str = "0000009210032c3c400156066c6976657569661167657443646e546f6b656e496e666f45787d0000640800010604745273701d0000570a064e77735365637265743d61626331323326777354696d653d36366626666d3d6447567a6446397a64484a6c5957302533442663747970653d687579615f6c69766526743d3130302666733d62676374126553f0ff0b8c980ca80c";

    fn hex_decode(input: &str) -> Vec<u8> {
        (0..input.len())
            .step_by(2)
            .map(|idx| u8::from_str_radix(&input[idx..idx + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn encode_matches_python_reference_bytes() {
        let encoded = encode_get_cdn_token_ex(
            "1234567-1234567-5299160-2469038-10057-A-0-1-imgplus",
            "adr&13.1.0.4321&official&30",
        );
        assert_eq!(encoded, hex_decode(GOLDEN_REQ));
    }

    #[test]
    fn decode_extracts_flv_token_from_python_reference_bytes() {
        let token = decode_get_cdn_token_ex(&hex_decode(GOLDEN_RSP)).unwrap();
        assert_eq!(
            token,
            "wsSecret=abc123&wsTime=66f&fm=dGVzdF9zdHJlYW0%3D&ctype=huya_live&t=100&fs=bgct"
        );
    }

    #[test]
    fn decode_rejects_truncated_body() {
        let mut body = hex_decode(GOLDEN_RSP);
        body.truncate(20);
        assert!(decode_get_cdn_token_ex(&body).is_none());
    }

    #[test]
    fn random_hyapp_ua_has_expected_shape() {
        for _ in 0..50 {
            let ua = random_hyapp_ua();
            let parts: Vec<&str> = ua.split('&').collect();
            assert!(parts.len() == 3 || parts.len() == 4, "unexpected ua: {ua}");
            assert_eq!(parts[2], "official");
        }
    }

    #[test]
    fn truncated_list_and_map_claiming_huge_counts_fail_immediately() {
        // 12 字节截断包：tag 0 的 TYPE_LIST 声明 i32::MAX 个元素
        let list_i32_max: [u8; 12] = [
            0x09, 0x02, 0x7F, 0xFF, 0xFF, 0xFF, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C,
        ];
        let start = Instant::now();
        let mut s = TarsInputStream::new(&list_i32_max);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedEof));
        let mut s = TarsInputStream::new(&list_i32_max);
        assert_eq!(
            s.read_list(0, |inner| inner.read_int32(0)),
            Err(TarsError::UnexpectedEof)
        );
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "truncated TYPE_LIST took too long: {:?}",
            start.elapsed()
        );

        // 12 字节截断包：tag 0 的 TYPE_MAP 声明 i32::MAX 对键值
        let map_i32_max: [u8; 12] = [
            0x08, 0x02, 0x7F, 0xFF, 0xFF, 0xFF, 0x0C, 0x1C, 0x0C, 0x1C, 0x0C, 0x1C,
        ];
        let start = Instant::now();
        let mut s = TarsInputStream::new(&map_i32_max);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedEof));
        let mut s = TarsInputStream::new(&map_i32_max);
        assert_eq!(
            s.read_map(0, |inner| inner.read_int32(0), |inner| inner.read_int32(1)),
            Err(TarsError::UnexpectedEof)
        );
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "truncated TYPE_MAP took too long: {:?}",
            start.elapsed()
        );

        // 12 字节截断包：tag 0 的 TYPE_MAP 声明 i64::MAX 对键值（在 32 位与 64 位平台上都应返回 UnexpectedEof）
        let map_i64_max: [u8; 12] = [
            0x08, 0x03, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x0C, 0x1C,
        ];
        let mut s = TarsInputStream::new(&map_i64_max);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedEof));
        let mut s = TarsInputStream::new(&map_i64_max);
        assert_eq!(
            s.read_map(0, |inner| inner.read_int32(0), |inner| inner.read_int32(1)),
            Err(TarsError::UnexpectedEof)
        );

        // 12 字节截断包：tag 0 的 TYPE_LIST 声明 i64::MAX 个元素（覆盖 32 位平台 read_non_negative_len）
        let list_i64_max: [u8; 12] = [
            0x09, 0x03, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x0C, 0x0C,
        ];
        let mut s = TarsInputStream::new(&list_i64_max);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedEof));
        let mut s = TarsInputStream::new(&list_i64_max);
        assert_eq!(
            s.read_list(0, |inner| inner.read_int32(0)),
            Err(TarsError::UnexpectedEof)
        );

        // 12 字节截断包：tag 0 的 TYPE_SIMPLE_LIST 声明 i64::MAX 字节长度
        let simple_list_i64_max: [u8; 12] = [
            0x0D, 0x00, 0x03, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
        ];
        let mut s = TarsInputStream::new(&simple_list_i64_max);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedEof));
        let mut s = TarsInputStream::new(&simple_list_i64_max);
        assert_eq!(s.read_bytes(0), Err(TarsError::UnexpectedEof));

        // 计数通过首字节预检但中途遭遇 EOF（声明 3 个元素，第 1 个元素占满剩余缓冲）
        let mid_eof_list: [u8; 12] = [
            0x09, 0x00, 0x03, // TYPE_LIST, count = 3 (remaining = 9 >= 3)
            0x06, 0x07, b'a', b'b', b'c', b'd', b'e', b'f', b'g', // elem 0 占满 9 字节
        ];
        let mut s = TarsInputStream::new(&mid_eof_list);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedEof));
        let mut s = TarsInputStream::new(&mid_eof_list);
        assert_eq!(
            s.read_list(0, |inner| inner.read_string(0)),
            Err(TarsError::UnexpectedEof)
        );

        // 构造 sBuffer 内层 map 声明 i32::MAX 的畸形 WUP 响应包
        let mut bad_pkt = TarsOutputStream::new();
        bad_pkt.write_bytes(7, &map_i32_max);
        let mut body = vec![0, 0, 0, 0];
        body.extend_from_slice(&bad_pkt.buffer);
        assert_eq!(
            decode_get_cdn_token_ex_inner(&body),
            Err(TarsError::UnexpectedEof)
        );
        assert!(decode_get_cdn_token_ex(&body).is_none());
    }

    #[test]
    fn negative_lengths_in_simple_list_string4_and_containers_return_err() {
        // 负数 TYPE_SIMPLE_LIST（size = -7，修复前 pos += size as usize 回绕死循环或 debug panic）
        let neg_simple_list_i8 = [0x0D, 0x00, 0x00, 0xF9, 0x10, 0x01];
        let mut s = TarsInputStream::new(&neg_simple_list_i8);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::NegativeLength(-7)));
        let mut s = TarsInputStream::new(&neg_simple_list_i8);
        assert_eq!(s.read_bytes(0), Err(TarsError::NegativeLength(-7)));

        // 负数 TYPE_SIMPLE_LIST（size = -1, TYPE_INT32）
        let neg_simple_list_i32 = [0x0D, 0x00, 0x02, 0xFF, 0xFF, 0xFF, 0xFF];
        let mut s = TarsInputStream::new(&neg_simple_list_i32);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::NegativeLength(-1)));
        let mut s = TarsInputStream::new(&neg_simple_list_i32);
        assert_eq!(s.read_bytes(0), Err(TarsError::NegativeLength(-1)));

        // 负数 TYPE_STRING4（len = -1 与 i32::MIN）
        let neg_string4_minus1 = [0x07, 0xFF, 0xFF, 0xFF, 0xFF, b'a', b'b'];
        let mut s = TarsInputStream::new(&neg_string4_minus1);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::NegativeLength(-1)));
        let mut s = TarsInputStream::new(&neg_string4_minus1);
        assert_eq!(s.read_string(0), Err(TarsError::NegativeLength(-1)));

        let neg_string4_min = [0x07, 0x80, 0x00, 0x00, 0x00];
        let mut s = TarsInputStream::new(&neg_string4_min);
        assert_eq!(
            s.skip_to_tag(1),
            Err(TarsError::NegativeLength(i64::from(i32::MIN)))
        );
        let mut s = TarsInputStream::new(&neg_string4_min);
        assert_eq!(
            s.read_string(0),
            Err(TarsError::NegativeLength(i64::from(i32::MIN)))
        );

        // 负数计数的 TYPE_LIST 与 TYPE_MAP
        let neg_list = [0x09, 0x00, 0xFF, 0x10, 0x01];
        let mut s = TarsInputStream::new(&neg_list);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::NegativeLength(-1)));
        let mut s = TarsInputStream::new(&neg_list);
        assert_eq!(
            s.read_list(0, |inner| inner.read_int32(0)),
            Err(TarsError::NegativeLength(-1))
        );

        let neg_map = [0x08, 0x00, 0xFF, 0x10, 0x01];
        let mut s = TarsInputStream::new(&neg_map);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::NegativeLength(-1)));
        let mut s = TarsInputStream::new(&neg_map);
        assert_eq!(
            s.read_map(0, |inner| inner.read_int32(0), |inner| inner.read_int32(1)),
            Err(TarsError::NegativeLength(-1))
        );
    }

    #[test]
    fn deeply_nested_structs_and_mutual_container_recursion_bounded() {
        // 512 层连续 TYPE_STRUCT_BEGIN (0x0A)
        let nested_structs = vec![0x0A; 512];
        let mut s = TarsInputStream::new(&nested_structs);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::MaxDepthExceeded));
        let mut s = TarsInputStream::new(&nested_structs);
        assert_eq!(
            s.read_struct(0, |_| Ok(())),
            Err(TarsError::MaxDepthExceeded)
        );
        let mut s = TarsInputStream::new(&nested_structs);
        assert_eq!(
            s.read_struct(0, |inner| inner.read_int32(1)),
            Err(TarsError::MaxDepthExceeded)
        );

        // 放入 WUP 包中也应安全拒绝
        let mut pkt = TarsOutputStream::new();
        pkt.write_head(1, TYPE_STRUCT_BEGIN);
        pkt.buffer.extend_from_slice(&nested_structs);
        let mut body = vec![0, 0, 0, 0];
        body.extend_from_slice(&pkt.buffer);
        assert_eq!(
            decode_get_cdn_token_ex_inner(&body),
            Err(TarsError::MaxDepthExceeded)
        );

        // Struct -> List(1) -> Map(1) 相互递归 16 轮（共 48 层 > MAX_TARS_DEPTH = 32）
        let mut mutual = Vec::new();
        for _ in 0..16 {
            mutual.push(0x0A); // tag 0, TYPE_STRUCT_BEGIN
            mutual.extend_from_slice(&[0x09, 0x00, 0x01]); // tag 0, TYPE_LIST, count = 1
            mutual.extend_from_slice(&[0x08, 0x00, 0x01, 0x0C]); // tag 0, TYPE_MAP, count = 1, key = ZERO
            // map value 为下一轮的 tag 1 TYPE_STRUCT_BEGIN:
            mutual.push(0x1A);
        }
        mutual.resize(mutual.len() + 64, 0x0C);
        let mut s = TarsInputStream::new(&mutual);
        assert_eq!(s.skip_to_tag(2), Err(TarsError::MaxDepthExceeded));

        // 恰好 MAX_TARS_DEPTH (32) 层合法闭合结构仍能正常跳过
        let mut valid_border = Vec::new();
        valid_border.resize(MAX_TARS_DEPTH, 0x0A);
        valid_border.push(0x0C); // 最内层 tag 0 TYPE_ZERO
        valid_border.resize(valid_border.len() + MAX_TARS_DEPTH, 0x0B);
        valid_border.extend_from_slice(&[0x10, 0x2A]); // tag 1, INT8 = 42
        let mut s = TarsInputStream::new(&valid_border);
        assert_eq!(s.read_int32(1), Ok(42));
    }

    #[test]
    fn all_wire_types_enforce_bounds_and_reject_invalid_markers() {
        // 截断的定长数值与字符串类型
        let truncated_cases: &[&[u8]] = &[
            &[0x00],                         // TYPE_INT8 缺 1 字节
            &[0x01, 0x12],                   // TYPE_INT16 缺 1 字节
            &[0x02, 0x12, 0x34],             // TYPE_INT32 缺 2 字节
            &[0x03, 0x01, 0x02, 0x03, 0x04], // TYPE_INT64 缺 4 字节
            &[0x04, 0x3F, 0x80],             // TYPE_FLOAT 缺 2 字节
            &[0x05, 0x3F, 0xF0, 0x00],       // TYPE_DOUBLE 缺 5 字节
            &[0x06],                         // TYPE_STRING1 缺长度字节
            &[0x06, 0x05, b'a', b'b'],       // TYPE_STRING1 内容截断
            &[0x07, 0x00, 0x00],             // TYPE_STRING4 缺长度字节
            &[0x07, 0x7F, 0xFF, 0xFF, 0xFF], // TYPE_STRING4 声明 i32::MAX 正长度越界
            &[0x0A, 0x0C],                   // TYPE_STRUCT_BEGIN 缺失 TYPE_STRUCT_END
            &[0xF0],                         // 扩展 tag (>=15) 缺第 2 字节
        ];
        for case in truncated_cases {
            let mut s = TarsInputStream::new(case);
            assert_eq!(
                s.skip_to_tag(14),
                Err(TarsError::UnexpectedEof),
                "case {case:02x?} should fail with UnexpectedEof"
            );
        }

        // 顶层与容器内出现孤立 TYPE_STRUCT_END (0x0B)
        let mut s = TarsInputStream::new(&[0x0B]);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedStructEnd));
        let mut s = TarsInputStream::new(&[0x09, 0x00, 0x01, 0x0B]);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::UnexpectedStructEnd));

        // TYPE_SIMPLE_LIST 内层元素类型非 TYPE_INT8
        let mut s = TarsInputStream::new(&[0x0D, 0x02, 0x0C]);
        assert_eq!(
            s.skip_to_tag(1),
            Err(TarsError::InvalidSimpleListElemType(TYPE_INT32))
        );

        // 非法 wire type 14 与 15
        let mut s = TarsInputStream::new(&[0x0E]);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::InvalidWireType(14)));
        let mut s = TarsInputStream::new(&[0x0F]);
        assert_eq!(s.skip_to_tag(1), Err(TarsError::InvalidWireType(15)));
    }

    #[test]
    fn valid_wup_struct_map_list_and_all_wire_types_round_trip() {
        // 1. 完整解码 encode_get_cdn_token_ex 生成的 WUP 请求包
        let stream_name = "999999-888888-12345-10057-A-0-1";
        let ua = "pc_exe&7000000&official";
        let encoded_req = encode_get_cdn_token_ex(stream_name, ua);

        let mut req_pkt = TarsInputStream::new(&encoded_req[4..]);
        assert_eq!(req_pkt.read_int32(1), Ok(3));
        assert_eq!(req_pkt.read_int32(2), Ok(0));
        assert_eq!(req_pkt.read_int32(3), Ok(0));
        assert_eq!(req_pkt.read_int32(4), Ok(1));
        assert_eq!(req_pkt.read_string(5), Ok("liveui".to_string()));
        assert_eq!(req_pkt.read_string(6), Ok("getCdnTokenInfoEx".to_string()));
        let req_payload = req_pkt.read_bytes(7).unwrap();
        assert_eq!(req_pkt.read_int32(8), Ok(0));
        let ctx = req_pkt
            .read_map(9, |s| s.read_string(0), |s| s.read_string(1))
            .unwrap();
        assert!(ctx.is_empty());

        let mut payload_map = TarsInputStream::new(&req_payload);
        let entries = payload_map
            .read_map(0, |s| s.read_string(0), |s| s.read_bytes(1))
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "tReq");

        let mut inner_req = TarsInputStream::new(&entries[0].1);
        let (decoded_stream, decoded_ua, app_id) = inner_req
            .read_struct(0, |s| {
                assert_eq!(s.read_string(0)?, "");
                let sn = s.read_string(1)?;
                assert_eq!(s.read_int32(2)?, 0);
                let inner_ua = s.read_struct(3, |uid| {
                    assert_eq!(uid.read_int64(0)?, 0);
                    uid.read_string(3)
                })?;
                let app_id = s.read_int32(4)?;
                Ok((sn, inner_ua, app_id))
            })
            .unwrap();
        assert_eq!(decoded_stream, stream_name);
        assert_eq!(decoded_ua, ua);
        assert_eq!(app_id, 66);

        // 2. 覆盖全部 14 种 wire type (0..=13) + 扩展 tag (>=15) 的复合 Struct/Map/List 编解码与跳过往返
        let long_str = "虎牙Tars长字符串_".repeat(30); // > 255 字节，走 TYPE_STRING4
        assert!(long_str.len() > 255);

        let mut composite = TarsOutputStream::new();
        composite.write_struct_begin(0);
        composite.write_int8(0, 0); // TYPE_ZERO (12)
        composite.write_int8(1, -42); // TYPE_INT8 (0)
        composite.write_int16(2, -30_000); // TYPE_INT16 (1)
        composite.write_int32(3, 1_500_000_000); // TYPE_INT32 (2)
        composite.write_int64(4, 5_000_000_000_000); // TYPE_INT64 (3)
        composite.write_float(5, 3.25_f32); // TYPE_FLOAT (4)
        composite.write_double(6, -98765.4321_f64); // TYPE_DOUBLE (5)
        composite.write_string(7, "短字符串_ok"); // TYPE_STRING1 (6)
        composite.write_string(8, &long_str); // TYPE_STRING4 (7)
        composite.write_bytes(9, b"\x00\x01\x02\xFE\xFF"); // TYPE_SIMPLE_LIST (13)
        composite.write_list(10, &["cdn_tx", "cdn_ali", "cdn_hw"], |s, item| {
            s.write_string(0, item);
        }); // TYPE_LIST (9)
        composite.write_map(
            11,
            &[
                ("flv", vec![1000_i64, 2000_i64]),
                ("hls", vec![4000_i64, 8_000_000_000_i64]),
            ],
            |s, k, v| {
                s.write_string(0, k);
                s.write_list(1, v, |ls, n| ls.write_int64(0, *n));
            },
        ); // TYPE_MAP (8) 嵌套 TYPE_LIST
        composite.write_struct_begin(15); // 扩展 tag = 15, TYPE_STRUCT_BEGIN (10)
        composite.write_string(0, "nested_struct");
        composite.write_float(1, 0.0_f32);
        composite.write_struct_end(); // TYPE_STRUCT_END (11)
        composite.write_string(200, "tail_marker"); // 扩展 tag = 200
        composite.write_struct_end();

        // 2a. 逐字段类型化读取验证
        let mut reader = TarsInputStream::new(&composite.buffer);
        reader
            .read_struct(0, |s| {
                assert_eq!(s.read_int32(0)?, 0);
                assert_eq!(s.read_int32(1)?, -42);
                assert_eq!(s.read_int32(2)?, -30_000);
                assert_eq!(s.read_int32(3)?, 1_500_000_000);
                assert_eq!(s.read_int64(4)?, 5_000_000_000_000);
                assert_eq!(s.read_float(5)?, 3.25_f32);
                assert_eq!(s.read_double(6)?, -98765.4321_f64);
                assert_eq!(s.read_string(7)?, "短字符串_ok");
                assert_eq!(s.read_string(8)?, long_str);
                assert_eq!(s.read_bytes(9)?, b"\x00\x01\x02\xFE\xFF");
                assert_eq!(
                    s.read_list(10, |ls| ls.read_string(0))?,
                    vec!["cdn_tx", "cdn_ali", "cdn_hw"]
                );
                let map = s.read_map(
                    11,
                    |ms| ms.read_string(0),
                    |ms| ms.read_list(1, |ls| ls.read_int64(0)),
                )?;
                assert_eq!(
                    map,
                    vec![
                        ("flv".to_string(), vec![1000, 2000]),
                        ("hls".to_string(), vec![4000, 8_000_000_000]),
                    ]
                );
                let nested = s.read_struct(15, |ns| Ok((ns.read_string(0)?, ns.read_float(1)?)))?;
                assert_eq!(nested, ("nested_struct".to_string(), 0.0_f32));
                assert_eq!(s.read_string(200)?, "tail_marker");
                Ok(())
            })
            .unwrap();
        assert_eq!(reader.remaining(), 0);

        // 2b. 直接 skip_to_tag(200) 跳过前方全部 14 种 wire type 字段
        let mut skipper = TarsInputStream::new(&composite.buffer);
        let tail = skipper
            .read_struct(0, |s| s.read_string(200))
            .expect("skipping all 14 Tars wire types should succeed");
        assert_eq!(tail, "tail_marker");
        assert_eq!(skipper.remaining(), 0);

        // 3. 含额外未知字段（Float/Double/List/Map）的 WUP 响应包往返解码验证
        let expected_token = "wsSecret=deadbeef&wsTime=6789abcd&fm=dGVzdA%3D%3D&ctype=huya_live";
        let mut rsp_struct = TarsOutputStream::new();
        rsp_struct.write_struct_begin(0);
        rsp_struct.write_string(0, expected_token);
        rsp_struct.write_int32(1, 1_800_000_000);
        rsp_struct.write_list(2, &[1_i32, 2, 3], |s, v| s.write_int32(0, *v));
        rsp_struct.write_struct_end();

        let mut rsp_payload = TarsOutputStream::new();
        rsp_payload.write_map_str_bytes(0, &[("extra", b"\x0c"), ("tRsp", &rsp_struct.buffer)]);

        let mut rsp_pkt = TarsOutputStream::new();
        rsp_pkt.write_int16(1, 3);
        rsp_pkt.write_float(2, 1.5_f32);
        rsp_pkt.write_double(3, 2.5_f64);
        rsp_pkt.write_list(4, &["meta"], |s, v| s.write_string(0, v));
        rsp_pkt.write_bytes(7, &rsp_payload.buffer);
        let mut rsp_body = Vec::with_capacity(4 + rsp_pkt.buffer.len());
        rsp_body.extend_from_slice(&((4 + rsp_pkt.buffer.len()) as u32).to_be_bytes());
        rsp_body.extend_from_slice(&rsp_pkt.buffer);

        assert_eq!(
            decode_get_cdn_token_ex(&rsp_body).as_deref(),
            Some(expected_token)
        );
    }
}

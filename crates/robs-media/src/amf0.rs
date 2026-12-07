//! Adobe Action Message Format 0 (AMF0) binary encoder and decoder.
//!
//! Implements the core AMF0 data types required by RTMP 1.0 command messages
//! (`connect`, `releaseStream`, `FCPublish`, `createStream`, `publish`,
//! `_result`, `_error`, `onStatus`) and script/metadata messages
//! (`@setDataFrame`, `onMetaData`).

use crate::error::{MediaError, MediaResult};

/// AMF0 type marker for IEEE-754 64-bit big-endian floating-point number.
pub const MARKER_NUMBER: u8 = 0x00;
/// AMF0 type marker for 1-byte boolean (`0x00` = false, non-zero = true).
pub const MARKER_BOOLEAN: u8 = 0x01;
/// AMF0 type marker for UTF-8 string with 16-bit big-endian byte length.
pub const MARKER_STRING: u8 = 0x02;
/// AMF0 type marker for anonymous key-value object terminated by `0x00 0x00 0x09`.
pub const MARKER_OBJECT: u8 = 0x03;
/// AMF0 type marker for null.
pub const MARKER_NULL: u8 = 0x05;
/// AMF0 type marker for undefined (decoded as [`Amf0Value::Null`]).
pub const MARKER_UNDEFINED: u8 = 0x06;
/// AMF0 type marker for ECMA (associative) array with 32-bit count hint.
pub const MARKER_ECMA_ARRAY: u8 = 0x08;
/// AMF0 object-end marker following an empty (`0x00 0x00`) property name.
pub const MARKER_OBJECT_END: u8 = 0x09;
/// AMF0 type marker for UTF-8 long string with 32-bit big-endian byte length.
pub const MARKER_LONG_STRING: u8 = 0x0C;

/// Maximum permitted nesting depth when decoding AMF0 containers to prevent
/// stack exhaustion on malformed or hostile wire input.
const MAX_DECODE_DEPTH: usize = 64;

/// A dynamically typed AMF0 value used in RTMP commands and FLV metadata.
#[derive(Clone, Debug, PartialEq)]
pub enum Amf0Value {
    /// IEEE-754 double-precision floating-point number (`0x00`).
    Number(f64),
    /// Boolean flag (`0x01`).
    Boolean(bool),
    /// UTF-8 string (`0x02`, or `0x0C` for strings longer than 65,535 bytes).
    String(String),
    /// Ordered list of key-value properties (`0x03`).
    Object(Vec<(String, Amf0Value)>),
    /// Null (or decoded Undefined) marker (`0x05` / `0x06`).
    Null,
    /// Associative ECMA array with ordered key-value properties (`0x08`).
    EcmaArray(Vec<(String, Amf0Value)>),
}

impl Amf0Value {
    /// Returns the inner `f64` if this value is [`Amf0Value::Number`].
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Returns the inner `bool` if this value is [`Amf0Value::Boolean`].
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Boolean(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns the inner string slice if this value is [`Amf0Value::String`].
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Returns the key-value entries if this value is an [`Amf0Value::Object`]
    /// or [`Amf0Value::EcmaArray`].
    pub fn as_entries(&self) -> Option<&[(String, Amf0Value)]> {
        match self {
            Self::Object(entries) | Self::EcmaArray(entries) => Some(entries.as_slice()),
            _ => None,
        }
    }

    /// Looks up a named property inside an [`Amf0Value::Object`] or
    /// [`Amf0Value::EcmaArray`].
    pub fn get(&self, key: &str) -> Option<&Amf0Value> {
        self.as_entries()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

/// Encodes a single [`Amf0Value`] and appends the resulting bytes to `out`.
pub fn encode_value(val: &Amf0Value, out: &mut Vec<u8>) {
    match val {
        Amf0Value::Number(n) => {
            out.push(MARKER_NUMBER);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Amf0Value::Boolean(b) => {
            out.push(MARKER_BOOLEAN);
            out.push(u8::from(*b));
        }
        Amf0Value::String(s) => {
            let bytes = s.as_bytes();
            if let Ok(len16) = u16::try_from(bytes.len()) {
                out.push(MARKER_STRING);
                out.extend_from_slice(&len16.to_be_bytes());
                out.extend_from_slice(bytes);
            } else {
                let len32 = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                out.push(MARKER_LONG_STRING);
                out.extend_from_slice(&len32.to_be_bytes());
                out.extend_from_slice(&bytes[..len32 as usize]);
            }
        }
        Amf0Value::Object(entries) => {
            out.push(MARKER_OBJECT);
            encode_property_list(entries, out);
        }
        Amf0Value::Null => {
            out.push(MARKER_NULL);
        }
        Amf0Value::EcmaArray(entries) => {
            out.push(MARKER_ECMA_ARRAY);
            let count = u32::try_from(entries.len()).unwrap_or(u32::MAX);
            out.extend_from_slice(&count.to_be_bytes());
            encode_property_list(entries, out);
        }
    }
}

/// Encodes a slice of [`Amf0Value`]s sequentially into a freshly allocated buffer.
pub fn encode_values(vals: &[Amf0Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 16);
    for val in vals {
        encode_value(val, &mut out);
    }
    out
}

/// Decodes a single [`Amf0Value`] from `buf` starting at `*cursor`, advancing
/// `*cursor` past the consumed bytes on success.
pub fn decode_value(buf: &[u8], cursor: &mut usize) -> MediaResult<Amf0Value> {
    decode_value_depth(buf, cursor, 0)
}

/// Decodes all consecutive [`Amf0Value`]s contained in `buf` until the buffer
/// is exhausted.
pub fn decode_all(buf: &[u8]) -> MediaResult<Vec<Amf0Value>> {
    let mut cursor = 0;
    let mut values = Vec::new();
    while cursor < buf.len() {
        values.push(decode_value(buf, &mut cursor)?);
    }
    Ok(values)
}

fn encode_property_list(entries: &[(String, Amf0Value)], out: &mut Vec<u8>) {
    for (key, value) in entries {
        let key_bytes = key.as_bytes();
        let len = u16::try_from(key_bytes.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&key_bytes[..len as usize]);
        encode_value(value, out);
    }
    // Empty key length (0x0000) followed by Object-End marker (0x09).
    out.extend_from_slice(&[0x00, 0x00, MARKER_OBJECT_END]);
}

fn decode_value_depth(buf: &[u8], cursor: &mut usize, depth: usize) -> MediaResult<Amf0Value> {
    if depth > MAX_DECODE_DEPTH {
        return Err(amf0_invalid_data("AMF0 nesting depth exceeded maximum limit"));
    }

    let marker = read_u8(buf, cursor)?;
    match marker {
        MARKER_NUMBER => {
            let bytes = read_exact::<8>(buf, cursor)?;
            Ok(Amf0Value::Number(f64::from_be_bytes(bytes)))
        }
        MARKER_BOOLEAN => {
            let b = read_u8(buf, cursor)?;
            Ok(Amf0Value::Boolean(b != 0))
        }
        MARKER_STRING => {
            let len = read_u16(buf, cursor)? as usize;
            let s = read_utf8(buf, cursor, len)?;
            Ok(Amf0Value::String(s))
        }
        MARKER_LONG_STRING => {
            let len = read_u32(buf, cursor)? as usize;
            let s = read_utf8(buf, cursor, len)?;
            Ok(Amf0Value::String(s))
        }
        MARKER_OBJECT => {
            let entries = decode_property_list(buf, cursor, depth + 1)?;
            Ok(Amf0Value::Object(entries))
        }
        MARKER_NULL | MARKER_UNDEFINED => Ok(Amf0Value::Null),
        MARKER_ECMA_ARRAY => {
            // 4-byte associative count hint (ignored in favor of end marker per spec).
            let _count_hint = read_u32(buf, cursor)?;
            let entries = decode_property_list(buf, cursor, depth + 1)?;
            Ok(Amf0Value::EcmaArray(entries))
        }
        other => Err(amf0_invalid_data(format!(
            "unsupported AMF0 type marker 0x{other:02X}"
        ))),
    }
}

fn decode_property_list(
    buf: &[u8],
    cursor: &mut usize,
    depth: usize,
) -> MediaResult<Vec<(String, Amf0Value)>> {
    let mut entries = Vec::new();
    loop {
        let key_len = read_u16(buf, cursor)? as usize;
        if key_len == 0 {
            let end_marker = read_u8(buf, cursor)?;
            if end_marker == MARKER_OBJECT_END {
                break;
            }
            return Err(amf0_invalid_data(format!(
                "expected AMF0 object-end marker 0x09 after empty key, found 0x{end_marker:02X}"
            )));
        }
        let key = read_utf8(buf, cursor, key_len)?;
        let value = decode_value_depth(buf, cursor, depth)?;
        entries.push((key, value));
    }
    Ok(entries)
}

fn read_u8(buf: &[u8], cursor: &mut usize) -> MediaResult<u8> {
    if *cursor >= buf.len() {
        return Err(amf0_eof("unexpected EOF reading AMF0 byte"));
    }
    let val = buf[*cursor];
    *cursor += 1;
    Ok(val)
}

fn read_exact<const N: usize>(buf: &[u8], cursor: &mut usize) -> MediaResult<[u8; N]> {
    let end = cursor
        .checked_add(N)
        .ok_or_else(|| amf0_eof("AMF0 cursor overflow"))?;
    if end > buf.len() {
        return Err(amf0_eof(format!(
            "unexpected EOF reading {N} AMF0 bytes (available: {})",
            buf.len().saturating_sub(*cursor)
        )));
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&buf[*cursor..end]);
    *cursor = end;
    Ok(out)
}

fn read_u16(buf: &[u8], cursor: &mut usize) -> MediaResult<u16> {
    Ok(u16::from_be_bytes(read_exact::<2>(buf, cursor)?))
}

fn read_u32(buf: &[u8], cursor: &mut usize) -> MediaResult<u32> {
    Ok(u32::from_be_bytes(read_exact::<4>(buf, cursor)?))
}

fn read_utf8(buf: &[u8], cursor: &mut usize, len: usize) -> MediaResult<String> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| amf0_eof("AMF0 string length overflow"))?;
    if end > buf.len() {
        return Err(amf0_eof(format!(
            "unexpected EOF reading AMF0 string of {len} bytes"
        )));
    }
    let slice = &buf[*cursor..end];
    let s = std::str::from_utf8(slice)
        .map_err(|e| amf0_invalid_data(format!("invalid UTF-8 in AMF0 string: {e}")))?;
    *cursor = end;
    Ok(s.to_owned())
}

fn amf0_eof(msg: impl Into<String>) -> MediaError {
    MediaError::Protocol(msg.into())
}

fn amf0_invalid_data(msg: impl Into<String>) -> MediaError {
    MediaError::Protocol(msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_primitives() {
        let samples = vec![
            Amf0Value::Number(0.0),
            Amf0Value::Number(-42.5),
            Amf0Value::Number(1_920_000.125),
            Amf0Value::Boolean(true),
            Amf0Value::Boolean(false),
            Amf0Value::String(String::new()),
            Amf0Value::String("connect".to_owned()),
            Amf0Value::String("héllo 世界 🎬".to_owned()),
            Amf0Value::Null,
        ];

        for sample in &samples {
            let mut buf = Vec::new();
            encode_value(sample, &mut buf);
            let mut cursor = 0;
            let decoded = decode_value(&buf, &mut cursor).expect("decode must succeed");
            assert_eq!(cursor, buf.len());
            assert_eq!(&decoded, sample);
        }
    }

    #[test]
    fn roundtrip_long_string() {
        let long = "a".repeat(70_000);
        let val = Amf0Value::String(long);
        let mut buf = Vec::new();
        encode_value(&val, &mut buf);
        assert_eq!(buf[0], MARKER_LONG_STRING);
        let mut cursor = 0;
        let decoded = decode_value(&buf, &mut cursor).expect("decode long string");
        assert_eq!(cursor, buf.len());
        assert_eq!(decoded, val);
    }

    #[test]
    fn roundtrip_nested_object_and_ecma_array() {
        let cmd = vec![
            Amf0Value::String("@setDataFrame".to_owned()),
            Amf0Value::String("onMetaData".to_owned()),
            Amf0Value::EcmaArray(vec![
                ("width".to_owned(), Amf0Value::Number(1920.0)),
                ("height".to_owned(), Amf0Value::Number(1080.0)),
                ("stereo".to_owned(), Amf0Value::Boolean(true)),
                (
                    "nested".to_owned(),
                    Amf0Value::Object(vec![
                        ("encoder".to_owned(), Amf0Value::String("ROBS".to_owned())),
                        ("extra".to_owned(), Amf0Value::Null),
                    ]),
                ),
            ]),
        ];

        let wire = encode_values(&cmd);
        let decoded = decode_all(&wire).expect("decode_all must succeed");
        assert_eq!(decoded, cmd);

        let meta = &decoded[2];
        assert_eq!(meta.get("width").and_then(Amf0Value::as_number), Some(1920.0));
        assert_eq!(meta.get("stereo").and_then(Amf0Value::as_bool), Some(true));
        assert_eq!(
            meta.get("nested")
                .and_then(|v| v.get("encoder"))
                .and_then(Amf0Value::as_str),
            Some("ROBS")
        );
    }

    #[test]
    fn decode_undefined_maps_to_null() {
        let buf = [MARKER_UNDEFINED];
        let mut cursor = 0;
        let val = decode_value(&buf, &mut cursor).expect("undefined decodes as null");
        assert_eq!(val, Amf0Value::Null);
        assert_eq!(cursor, 1);
    }

    #[test]
    fn rejects_truncated_and_malformed_inputs() {
        // Empty input
        assert!(decode_value(&[], &mut 0).is_err());
        // Truncated number
        assert!(decode_value(&[MARKER_NUMBER, 0, 1, 2], &mut 0).is_err());
        // Truncated string
        assert!(decode_value(&[MARKER_STRING, 0, 5, b'a', b'b'], &mut 0).is_err());
        // Unterminated object
        assert!(decode_value(&[MARKER_OBJECT, 0, 1, b'k', MARKER_NULL], &mut 0).is_err());
        // Unknown type marker
        assert!(decode_value(&[0x7F], &mut 0).is_err());
        // Invalid UTF-8
        assert!(decode_value(&[MARKER_STRING, 0, 2, 0xFF, 0xFE], &mut 0).is_err());
    }

    #[test]
    fn rejects_excessive_nesting_depth() {
        let mut buf = Vec::new();
        for _ in 0..70 {
            buf.push(MARKER_OBJECT);
            buf.extend_from_slice(&1u16.to_be_bytes());
            buf.push(b'x');
        }
        buf.push(MARKER_NULL);
        for _ in 0..70 {
            buf.extend_from_slice(&[0x00, 0x00, MARKER_OBJECT_END]);
        }
        assert!(decode_value(&buf, &mut 0).is_err());
    }
}

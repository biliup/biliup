//! STT (Serialized Text Transfer) codec for Douyu.
//!
//! STT is a simple text-based serialization format used by Douyu:
//! - Key-value pairs: `key@=value/`
//! - Nested structures use recursive parsing
//! - Special characters: `@A` -> `@`, `@S` -> `/`

use std::collections::HashMap;

const MAX_DECODE_DEPTH: usize = 64;

/// Decode STT format to a nested structure.
pub fn decode(input: &str) -> SttValue {
    decode_at_depth(input, 0)
}

fn decode_at_depth(input: &str, depth: usize) -> SttValue {
    // Repeated `@=` separators can otherwise exhaust the thread stack.
    if depth >= MAX_DECODE_DEPTH {
        return SttValue::String(decode_string(input));
    }

    if input.contains('/') {
        let items: Vec<&str> = input.split('/').filter(|s| !s.is_empty()).collect();
        let mut dict = HashMap::new();
        let mut list = Vec::new();

        for item in items {
            let decoded = decode_at_depth(item, depth + 1);
            if let SttValue::Map(map) = decoded {
                dict.extend(map);
            } else {
                list.push(decoded);
            }
        }

        if !dict.is_empty() {
            SttValue::Map(dict)
        } else if !list.is_empty() {
            SttValue::List(list)
        } else {
            SttValue::Map(dict)
        }
    } else if input.contains("@=") {
        if let Some((key, value)) = input.split_once("@=") {
            let mut map = HashMap::new();
            let key_decoded = decode_string(key);
            let value_decoded = decode_at_depth(value, depth + 1);
            map.insert(key_decoded, value_decoded);
            SttValue::Map(map)
        } else {
            SttValue::String(decode_string(input))
        }
    } else {
        SttValue::String(decode_string(input))
    }
}

/// Decode special characters in STT string (`@S` -> `/`, `@A` -> `@`) in a single pass.
fn decode_string(s: &str) -> String {
    if !s.contains('@') {
        return s.to_string();
    }

    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '@' {
            match chars.next() {
                Some('A') => out.push('@'),
                Some('S') => out.push('/'),
                Some(other) => {
                    out.push('@');
                    out.push(other);
                }
                None => out.push('@'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Encode a string for STT format.
#[allow(dead_code)]
fn encode_string(s: &str) -> String {
    s.replace('@', "@A").replace('/', "@S")
}

/// STT value types.
#[derive(Debug, Clone)]
pub enum SttValue {
    String(String),
    Map(HashMap<String, SttValue>),
    List(Vec<SttValue>),
}

impl SttValue {
    /// Get as string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            SttValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// Get value from map by key.
    pub fn get(&self, key: &str) -> Option<&SttValue> {
        match self {
            SttValue::Map(map) => map.get(key),
            _ => None,
        }
    }

    /// Get string value from map by key.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_simple() {
        let input = "type@=chatmsg/txt@=hello/";
        let result = decode(input);

        assert_eq!(result.get_str("type"), Some("chatmsg"));
        assert_eq!(result.get_str("txt"), Some("hello"));
    }

    #[test]
    fn test_decode_special_chars() {
        let input = "txt@=hello@Aworld@Stest/";
        let result = decode(input);

        assert_eq!(result.get_str("txt"), Some("hello@world/test"));
    }

    #[test]
    fn test_decode_nested() {
        let input = "type@=chatmsg/nn@=user1/txt@=test message/col@=1/";
        let result = decode(input);

        assert_eq!(result.get_str("type"), Some("chatmsg"));
        assert_eq!(result.get_str("nn"), Some("user1"));
        assert_eq!(result.get_str("txt"), Some("test message"));
        assert_eq!(result.get_str("col"), Some("1"));
    }

    #[test]
    fn escaped_literal_escape_sequences_round_trip() {
        for text in ["literal @S and @A / @", "@S", "@A", "/@", "@/", "@@S"] {
            let input = format!("txt@={}/", encode_string(text));
            assert_eq!(decode(&input).get_str("txt"), Some(text));
        }
    }

    #[test]
    fn mixed_bare_segment_does_not_discard_parsed_map_entries() {
        let input = "type@=chatmsg/nn@=Alice/txt@=hello/col@=2/trailing_flag/";
        let result = decode(input);
        assert_eq!(result.get_str("type"), Some("chatmsg"));
        assert_eq!(result.get_str("nn"), Some("Alice"));
        assert_eq!(result.get_str("txt"), Some("hello"));
        assert_eq!(result.get_str("col"), Some("2"));

        let list_only = decode("alpha/beta/gamma/");
        match list_only {
            SttValue::List(items) => assert_eq!(items.len(), 3),
            other => panic!("expected SttValue::List, got {other:?}"),
        }
    }

    #[test]
    fn deeply_nested_values_do_not_overflow_the_stack() {
        let input = "key@=".repeat(100_000);
        let _ = decode(&input);
    }
}

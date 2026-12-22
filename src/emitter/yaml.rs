//! YAML emitter for Hone values

use super::Emitter;
use crate::errors::HoneResult;
use crate::evaluator::Value;

/// YAML output emitter
pub struct YamlEmitter {
    /// Indentation string
    indent: String,
}

impl Default for YamlEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl YamlEmitter {
    /// Create a new YAML emitter
    pub fn new() -> Self {
        Self {
            indent: "  ".to_string(),
        }
    }

    /// Create a YAML emitter with custom indentation
    pub fn with_indent(indent: impl Into<String>) -> Self {
        Self {
            indent: indent.into(),
        }
    }

    /// Emit a value at the given depth
    fn emit_value(&self, value: &Value, depth: usize, inline: bool) -> String {
        match value {
            Value::Null => "null".to_string(),
            Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(n) => {
                if n.is_infinite() {
                    if n.is_sign_positive() {
                        ".inf"
                    } else {
                        "-.inf"
                    }
                    .to_string()
                } else if n.is_nan() {
                    ".nan".to_string()
                } else if n.fract() == 0.0 {
                    format!("{:.1}", n)
                } else {
                    n.to_string()
                }
            }
            Value::String(s) if s.contains('\n') && !inline && self.can_emit_block_string(s) => {
                self.emit_block_string(s, depth)
            }
            Value::String(s) => self.escape_string(s, inline),
            Value::Array(arr) => self.emit_array(arr, depth, inline),
            Value::Object(obj) => self.emit_object(obj, depth, inline),
        }
    }

    /// Whether a multiline string can be losslessly represented as a YAML literal block scalar.
    /// Strings containing disallowed control characters (\r, \0, etc.), only whitespace, or
    /// multiple trailing newlines fall back to double-quoted escaping for exact round-tripping.
    fn can_emit_block_string(&self, s: &str) -> bool {
        if s.ends_with("\n\n") || s == "\n" {
            return false;
        }
        // Control characters other than '\n' and '\t' cannot appear raw in YAML block scalars
        if s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
            return false;
        }
        true
    }

    /// Emit a multiline string using YAML literal block style (|)
    fn emit_block_string(&self, s: &str, depth: usize) -> String {
        let indent = self.indent.repeat(depth + 1);
        let has_trailing_nl = s.ends_with('\n');
        let chomp = if has_trailing_nl { "" } else { "-" };
        let body = if has_trailing_nl {
            s.strip_suffix('\n').unwrap_or(s)
        } else {
            s
        };

        // If the first non-empty line starts with spaces, YAML requires an explicit
        // indentation indicator (e.g. `|2-`) so leading spaces are preserved.
        let needs_indent_indicator = body
            .split('\n')
            .find(|line| !line.is_empty())
            .is_some_and(|first| first.starts_with(' '));
        let indent_indicator = if needs_indent_indicator {
            self.indent.len().to_string()
        } else {
            String::new()
        };

        let mut result = format!("|{}{}\n", indent_indicator, chomp);
        for (i, line) in body.split('\n').enumerate() {
            if i > 0 {
                result.push('\n');
            }
            if !line.is_empty() {
                result.push_str(&indent);
                result.push_str(line);
            }
        }
        result
    }

    /// Escape a string for YAML (safe for both YAML 1.1 and YAML 1.2 parsers)
    fn escape_string(&self, s: &str, inline: bool) -> String {
        let starts_or_ends_ws = s.chars().next().is_some_and(|c| c.is_whitespace())
            || s.chars().last().is_some_and(|c| c.is_whitespace());
        let has_control = s.chars().any(|c| c.is_control());
        let has_flow_indicator = s.contains(',')
            || s.contains('[')
            || s.contains(']')
            || s.contains('{')
            || s.contains('}');
        let starts_indicator = matches!(
            s.chars().next(),
            Some('@' | '`' | '|' | '>' | '!' | '*' | '&' | '{' | '}' | '[' | ']' | '%' | ',')
        ) || s == "-"
            || s.starts_with("- ")
            || s == "?"
            || s.starts_with("? ")
            || s == "---"
            || s == "...";

        // Check if we need quoting
        let needs_quotes = s.is_empty()
            || starts_or_ends_ws
            || has_control
            || s.contains(':')
            || s.contains('#')
            || s.contains('"')
            || s.contains('\'')
            || starts_indicator
            || (inline && has_flow_indicator)
            || self.looks_like_number(s)
            || self.looks_like_bool(s)
            || self.looks_like_null(s)
            || self.looks_like_timestamp(s);

        if !needs_quotes {
            return s.to_string();
        }

        self.double_quote_string(s)
    }

    /// Double-quote and escape a string for YAML
    fn double_quote_string(&self, s: &str) -> String {
        let mut result = String::with_capacity(s.len() + 2);
        result.push('"');

        for ch in s.chars() {
            match ch {
                '"' => result.push_str("\\\""),
                '\\' => result.push_str("\\\\"),
                '\n' => result.push_str("\\n"),
                '\r' => result.push_str("\\r"),
                '\t' => result.push_str("\\t"),
                '\0' => result.push_str("\\0"),
                c if c.is_control() => {
                    result.push_str(&format!("\\u{:04x}", c as u32));
                }
                c => result.push(c),
            }
        }

        result.push('"');
        result
    }

    /// Check if a string looks like a YAML 1.1/1.2 number or special float
    fn looks_like_number(&self, s: &str) -> bool {
        if s.parse::<f64>().is_ok() || s.parse::<i64>().is_ok() {
            return true;
        }
        let lower = s.to_lowercase();
        // YAML special float literals
        if matches!(
            lower.as_str(),
            ".inf" | "+.inf" | "-.inf" | ".nan" | "inf" | "+inf" | "-inf" | "nan"
        ) {
            return true;
        }
        // Hex / octal / binary integer literals (YAML 1.1 & 1.2)
        let unsigned = lower.strip_prefix(['+', '-']).unwrap_or(&lower);
        if let Some(hex) = unsigned.strip_prefix("0x") {
            return !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit() || c == '_');
        }
        if let Some(oct) = unsigned.strip_prefix("0o") {
            return !oct.is_empty() && oct.chars().all(|c| matches!(c, '0'..='7' | '_'));
        }
        if let Some(bin) = unsigned.strip_prefix("0b") {
            return !bin.is_empty() && bin.chars().all(|c| matches!(c, '0' | '1' | '_'));
        }
        false
    }

    /// Check if a string looks like a YAML 1.1/1.2 boolean
    fn looks_like_bool(&self, s: &str) -> bool {
        matches!(
            s.to_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off" | "y" | "n"
        )
    }

    /// Check if a string looks like YAML null
    fn looks_like_null(&self, s: &str) -> bool {
        matches!(s.to_lowercase().as_str(), "null" | "~")
    }

    /// Check if a string looks like a YAML 1.1 ISO-8601 date/timestamp (`YYYY-MM-DD[...]`).
    /// YAML 1.1 parsers (PyYAML, Ruby Psych, Go yaml.v2 / Helm) parse unquoted dates as
    /// timestamp objects rather than strings (e.g. Loki `schemaConfig.configs[].from: "2024-01-01"`).
    fn looks_like_timestamp(&self, s: &str) -> bool {
        let bytes = s.as_bytes();
        // Minimum `YYYY-M-D` is 8 bytes
        if bytes.len() < 8 {
            return false;
        }
        if !bytes[0..4].iter().all(|b| b.is_ascii_digit()) || bytes[4] != b'-' {
            return false;
        }
        // Month: 1 or 2 digits
        let mut i = 5;
        let m_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() && i - m_start < 2 {
            i += 1;
        }
        if i == m_start || i >= bytes.len() || bytes[i] != b'-' {
            return false;
        }
        i += 1; // skip '-'
                // Day: 1 or 2 digits
        let d_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() && i - d_start < 2 {
            i += 1;
        }
        if i == d_start {
            return false;
        }
        i == bytes.len() || matches!(bytes[i], b'T' | b't' | b' ')
    }

    /// Emit an array
    fn emit_array(&self, arr: &[Value], depth: usize, inline: bool) -> String {
        if arr.is_empty() {
            return "[]".to_string();
        }

        // Use inline format for simple arrays
        if inline || self.is_simple_array(arr) {
            let items: Vec<_> = arr
                .iter()
                .map(|v| self.emit_value(v, depth, true))
                .collect();
            return format!("[{}]", items.join(", "));
        }

        // Block format
        let indent = self.indent.repeat(depth);
        let mut result = String::new();

        for item in arr {
            if !result.is_empty() {
                result.push('\n');
            }
            result.push_str(&indent);
            result.push_str("- ");

            // Handle nested structures
            match item {
                Value::Object(obj) if !obj.is_empty() => {
                    // For objects in arrays, emit inline-style on first line
                    // then continue with proper indentation
                    result.push_str(&self.emit_object_as_array_item(obj, depth + 1));
                }
                Value::Array(inner) if !inner.is_empty() && !self.is_simple_array(inner) => {
                    result.push('\n');
                    result.push_str(&self.emit_array(inner, depth + 1, false));
                }
                _ => {
                    result.push_str(&self.emit_value(item, depth + 1, true));
                }
            }
        }

        result
    }

    /// Emit an object as an array item (special formatting for YAML)
    fn emit_object_as_array_item(
        &self,
        obj: &indexmap::IndexMap<String, Value>,
        depth: usize,
    ) -> String {
        if obj.is_empty() {
            return "{}".to_string();
        }

        let indent = self.indent.repeat(depth);
        let mut result = String::new();
        let mut first = true;

        for (key, value) in obj {
            if !first {
                result.push('\n');
                result.push_str(&indent);
            }
            first = false;

            result.push_str(&self.escape_key(key));
            result.push(':');

            match value {
                Value::Object(inner) if !inner.is_empty() => {
                    result.push('\n');
                    result.push_str(&self.emit_object(inner, depth + 1, false));
                }
                Value::Array(inner) if !inner.is_empty() && !self.is_simple_array(inner) => {
                    result.push('\n');
                    result.push_str(&self.emit_array(inner, depth + 1, false));
                }
                Value::String(s) if s.contains('\n') && self.can_emit_block_string(s) => {
                    result.push(' ');
                    result.push_str(&self.emit_block_string(s, depth));
                }
                _ => {
                    result.push(' ');
                    result.push_str(&self.emit_value(value, depth + 1, true));
                }
            }
        }

        result
    }

    /// Emit an object
    fn emit_object(
        &self,
        obj: &indexmap::IndexMap<String, Value>,
        depth: usize,
        inline: bool,
    ) -> String {
        if obj.is_empty() {
            return "{}".to_string();
        }

        // Use inline format for simple objects
        if inline && self.is_simple_object(obj) {
            let items: Vec<_> = obj
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        self.escape_key(k),
                        self.emit_value(v, depth, true)
                    )
                })
                .collect();
            return format!("{{{}}}", items.join(", "));
        }

        // Block format
        let indent = self.indent.repeat(depth);
        let mut result = String::new();

        for (key, value) in obj {
            if !result.is_empty() {
                result.push('\n');
            }
            result.push_str(&indent);
            result.push_str(&self.escape_key(key));
            result.push(':');

            match value {
                Value::Object(inner) if !inner.is_empty() => {
                    result.push('\n');
                    result.push_str(&self.emit_object(inner, depth + 1, false));
                }
                Value::Array(inner) if !inner.is_empty() && !self.is_simple_array(inner) => {
                    result.push('\n');
                    result.push_str(&self.emit_array(inner, depth + 1, false));
                }
                Value::String(s) if s.contains('\n') && self.can_emit_block_string(s) => {
                    result.push(' ');
                    result.push_str(&self.emit_block_string(s, depth));
                }
                _ => {
                    result.push(' ');
                    result.push_str(&self.emit_value(value, depth + 1, true));
                }
            }
        }

        result
    }

    /// Escape a key for YAML
    fn escape_key(&self, key: &str) -> String {
        // Keys need quoting for special chars, flow indicators, bool-like, number-like, or null-like values
        let needs_quotes = key.is_empty()
            || key.chars().any(|c| c.is_control() || c.is_whitespace())
            || key.contains(':')
            || key.contains('#')
            || key.contains(',')
            || key.contains('[')
            || key.contains(']')
            || key.contains('{')
            || key.contains('}')
            || key.contains('"')
            || key.contains('\'')
            || key.contains('\\')
            || matches!(
                key.chars().next(),
                Some('!' | '&' | '*' | '@' | '`' | '|' | '>' | '%' | '?')
            )
            || key == "-"
            || key.starts_with("- ")
            || key == "---"
            || key == "..."
            || self.looks_like_number(key)
            || self.looks_like_bool(key)
            || self.looks_like_null(key)
            || self.looks_like_timestamp(key);

        if needs_quotes {
            self.double_quote_string(key)
        } else {
            key.to_string()
        }
    }

    /// Check if an array contains only simple values
    fn is_simple_array(&self, arr: &[Value]) -> bool {
        arr.len() <= 5 && arr.iter().all(|v| self.is_simple_value(v))
    }

    /// Check if an object is simple enough for inline format
    fn is_simple_object(&self, obj: &indexmap::IndexMap<String, Value>) -> bool {
        obj.len() <= 2 && obj.values().all(|v| self.is_simple_value(v))
    }

    /// Check if a value is simple (scalar or small)
    fn is_simple_value(&self, value: &Value) -> bool {
        match value {
            Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) => true,
            Value::String(s) => s.len() <= 50,
            Value::Array(arr) => arr.is_empty(),
            Value::Object(obj) => obj.is_empty(),
        }
    }
}

impl Emitter for YamlEmitter {
    fn emit(&self, value: &Value) -> HoneResult<String> {
        let result = match value {
            Value::Object(obj) if !obj.is_empty() => self.emit_object(obj, 0, false),
            Value::Array(arr) if !arr.is_empty() => self.emit_array(arr, 0, false),
            _ => self.emit_value(value, 0, false),
        };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn obj(pairs: &[(&str, Value)]) -> Value {
        let mut map = IndexMap::new();
        for (k, v) in pairs {
            map.insert(k.to_string(), v.clone());
        }
        Value::Object(map)
    }

    #[test]
    fn test_emit_null() {
        let emitter = YamlEmitter::new();
        assert_eq!(emitter.emit(&Value::Null).unwrap(), "null");
    }

    #[test]
    fn test_emit_bool() {
        let emitter = YamlEmitter::new();
        assert_eq!(emitter.emit(&Value::Bool(true)).unwrap(), "true");
        assert_eq!(emitter.emit(&Value::Bool(false)).unwrap(), "false");
    }

    #[test]
    fn test_emit_int() {
        let emitter = YamlEmitter::new();
        assert_eq!(emitter.emit(&Value::Int(42)).unwrap(), "42");
    }

    #[test]
    fn test_emit_float() {
        let emitter = YamlEmitter::new();
        assert_eq!(emitter.emit(&Value::Float(3.14)).unwrap(), "3.14");
    }

    #[test]
    fn test_emit_string() {
        let emitter = YamlEmitter::new();
        assert_eq!(
            emitter.emit(&Value::String("hello".into())).unwrap(),
            "hello"
        );
        assert_eq!(
            emitter.emit(&Value::String("hello world".into())).unwrap(),
            "hello world"
        );
    }

    #[test]
    fn test_emit_string_needs_quotes() {
        let emitter = YamlEmitter::new();
        // Colon needs quotes
        assert!(emitter
            .emit(&Value::String("key: value".into()))
            .unwrap()
            .starts_with('"'));
        // Number-like strings need quotes
        assert!(emitter
            .emit(&Value::String("123".into()))
            .unwrap()
            .starts_with('"'));
        // Boolean-like strings need quotes
        assert!(emitter
            .emit(&Value::String("true".into()))
            .unwrap()
            .starts_with('"'));
    }

    #[test]
    fn test_emit_simple_array() {
        let emitter = YamlEmitter::new();
        let arr = Value::Array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]);
        assert_eq!(emitter.emit(&arr).unwrap(), "[1, 2, 3]");
    }

    #[test]
    fn test_emit_complex_array() {
        let emitter = YamlEmitter::new();
        let arr = Value::Array(vec![
            obj(&[("name", Value::String("a".into()))]),
            obj(&[("name", Value::String("b".into()))]),
        ]);
        let result = emitter.emit(&arr).unwrap();
        // Arrays of small objects use inline format for the nested object
        assert!(result.contains("- ") || result.contains("["));
    }

    #[test]
    fn test_emit_object() {
        let emitter = YamlEmitter::new();
        let obj = obj(&[
            ("host", Value::String("localhost".into())),
            ("port", Value::Int(8080)),
        ]);
        let result = emitter.emit(&obj).unwrap();
        assert!(result.contains("host: localhost"));
        assert!(result.contains("port: 8080"));
    }

    #[test]
    fn test_emit_nested_object() {
        let emitter = YamlEmitter::new();
        let obj = obj(&[(
            "server",
            obj(&[
                ("host", Value::String("localhost".into())),
                ("port", Value::Int(8080)),
            ]),
        )]);
        let result = emitter.emit(&obj).unwrap();
        assert!(result.contains("server:"));
        assert!(result.contains("  host: localhost"));
        assert!(result.contains("  port: 8080"));
    }

    #[test]
    fn test_emit_empty() {
        let emitter = YamlEmitter::new();
        assert_eq!(emitter.emit(&Value::Array(vec![])).unwrap(), "[]");
        assert_eq!(emitter.emit(&Value::Object(IndexMap::new())).unwrap(), "{}");
    }

    #[test]
    fn test_emit_special_floats() {
        let emitter = YamlEmitter::new();
        assert_eq!(emitter.emit(&Value::Float(f64::INFINITY)).unwrap(), ".inf");
        assert_eq!(
            emitter.emit(&Value::Float(f64::NEG_INFINITY)).unwrap(),
            "-.inf"
        );
        assert_eq!(emitter.emit(&Value::Float(f64::NAN)).unwrap(), ".nan");
    }

    #[test]
    fn test_emit_block_string() {
        let emitter = YamlEmitter::new();
        // Multiline string in an object should use block style
        let obj = obj(&[(
            "script",
            Value::String("#!/bin/bash\necho hello\nexit 0".into()),
        )]);
        let result = emitter.emit(&obj).unwrap();
        assert!(
            result.contains("script: |-"),
            "Expected block style, got: {}",
            result
        );
        assert!(result.contains("  #!/bin/bash"));
        assert!(result.contains("  echo hello"));
        assert!(result.contains("  exit 0"));
    }

    #[test]
    fn test_emit_block_string_trailing_newline() {
        let emitter = YamlEmitter::new();
        // String ending with newline uses | (not |-)
        let obj = obj(&[("content", Value::String("line1\nline2\n".into()))]);
        let result = emitter.emit(&obj).unwrap();
        assert!(
            result.contains("content: |\n"),
            "Expected | chomp, got: {}",
            result
        );
    }

    #[test]
    fn test_emit_block_string_nested() {
        let emitter = YamlEmitter::new();
        // Block string inside nested object gets proper indentation
        let obj = obj(&[(
            "config",
            obj(&[("script", Value::String("line1\nline2".into()))]),
        )]);
        let result = emitter.emit(&obj).unwrap();
        assert!(
            result.contains("script: |-"),
            "Expected block style, got: {}",
            result
        );
        assert!(result.contains("    line1"));
        assert!(result.contains("    line2"));
    }

    #[test]
    fn test_emit_multiline_string_inline_stays_escaped() {
        let emitter = YamlEmitter::new();
        // In inline context (arrays), multiline strings should stay escaped
        let arr = Value::Array(vec![Value::String("a\nb".into())]);
        let result = emitter.emit(&arr).unwrap();
        // Simple array uses inline format, so newline should be escaped
        assert!(
            result.contains("\\n"),
            "Expected escaped newline in inline context, got: {}",
            result
        );
    }

    #[test]
    fn test_emit_key_quoting() {
        let emitter = YamlEmitter::new();
        // Keys that look like booleans need quoting
        let obj_bool = obj(&[("yes", Value::String("value".into()))]);
        assert!(emitter.emit(&obj_bool).unwrap().contains("\"yes\":"));

        // Keys that look like numbers need quoting
        let obj_num = obj(&[("123", Value::String("value".into()))]);
        assert!(emitter.emit(&obj_num).unwrap().contains("\"123\":"));

        // Keys that look like null need quoting
        let obj_null = obj(&[("null", Value::String("value".into()))]);
        assert!(emitter.emit(&obj_null).unwrap().contains("\"null\":"));

        // Normal keys don't need quoting
        let obj_normal = obj(&[("name", Value::String("value".into()))]);
        let result = emitter.emit(&obj_normal).unwrap();
        assert!(result.contains("name:"));
        assert!(!result.contains("\"name\""));
    }
}

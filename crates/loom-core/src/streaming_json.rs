//! Incremental JSON parsing for streaming tool-call arguments.
//!
//! Providers stream tool arguments as string fragments. Callers that want to
//! render or inspect arguments while the model is still producing them need a
//! best-effort value for an incomplete prefix. Strict parsing still owns the
//! final result; the partial path only repairs truncation at the end of the
//! buffer so malformed JSON never masquerades as a complete value.

use serde_json::{Map, Value};

use crate::error::{ErrorKind, LoomError};

#[derive(Debug, Clone, Default)]
pub struct StreamingJsonParser {
    buffer: String,
}

impl StreamingJsonParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_str(&mut self, delta: &str) {
        self.buffer.push_str(delta);
    }

    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    pub fn partial_value(&self) -> Option<Value> {
        partial_json(&self.buffer)
    }

    pub fn finish(self) -> Result<Value, LoomError> {
        serde_json::from_str(&self.buffer).map_err(|error| {
            LoomError::new(ErrorKind::InvalidRequest, format!("invalid JSON: {error}"))
        })
    }
}

/// Parse the longest complete or prefix-repaired value in `raw`.
pub fn parse_partial_json(raw: &str) -> Option<Value> {
    partial_json(raw)
}

fn partial_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        return Some(value);
    }
    let mut parser = PartialParser {
        input: raw,
        pos: 0,
        depth: 0,
    };
    parser.skip_ws();
    if parser.at_end() {
        return None;
    }
    let value = match parser.parse_value()? {
        ParsedValue::Value(value) => value,
        ParsedValue::Incomplete => return None,
    };
    parser.skip_ws();
    if parser.at_end() { Some(value) } else { None }
}

enum ParsedValue {
    Value(Value),
    /// The value started but has no usable content yet (e.g. a lone `-`).
    Incomplete,
}

/// Matches serde_json's default recursion limit so the repair fallback never
/// recurses deeper than the strict parser allows.
const MAX_DEPTH: usize = 128;

struct PartialParser<'a> {
    input: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> PartialParser<'a> {
    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn at_end(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if matches!(ch, ' ' | '\t' | '\n' | '\r') {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self) -> Option<ParsedValue> {
        self.skip_ws();
        let ch = self.peek()?;
        match ch {
            '{' | '[' => {
                if self.depth >= MAX_DEPTH {
                    return None;
                }
                self.depth += 1;
                let parsed = if ch == '{' {
                    self.parse_object()
                } else {
                    self.parse_array()
                };
                self.depth -= 1;
                parsed
            }
            '"' => {
                let (string, _) = self.parse_string()?;
                Some(ParsedValue::Value(Value::String(string)))
            }
            '-' | '0'..='9' => self.parse_number(),
            't' => self.parse_literal("true"),
            'f' => self.parse_literal("false"),
            'n' => self.parse_literal("null"),
            _ => None,
        }
    }

    fn parse_literal(&mut self, literal: &'static str) -> Option<ParsedValue> {
        let rest = self.rest();
        let common = rest
            .chars()
            .zip(literal.chars())
            .take_while(|(a, b)| a == b)
            .count();
        if common == literal.chars().count() {
            self.pos += literal.len();
            let value = match literal {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => Value::Null,
            };
            return Some(ParsedValue::Value(value));
        }
        if common == rest.chars().count() && common > 0 {
            // The buffer ended in the middle of a keyword; the keyword is the
            // only value that prefix can become, so expose it partially.
            self.pos = self.input.len();
            let value = match literal {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => Value::Null,
            };
            return Some(ParsedValue::Value(value));
        }
        None
    }

    fn parse_number(&mut self) -> Option<ParsedValue> {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.bump();
            if self.at_end() {
                return Some(ParsedValue::Incomplete);
            }
        }
        let digits_start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_digit() {
                self.bump();
            } else {
                break;
            }
        }
        if self.pos == digits_start {
            return None;
        }
        let mut valid_end = self.pos;
        if self.peek() == Some('.') {
            self.bump();
            let frac_start = self.pos;
            while let Some(ch) = self.peek() {
                if ch.is_ascii_digit() {
                    self.bump();
                } else {
                    break;
                }
            }
            if self.pos == frac_start {
                if self.at_end() {
                    // Trailing decimal point: the prefix before it is the
                    // best complete approximation.
                    return self.finish_number(&self.input[start..valid_end]);
                }
                return None;
            }
            valid_end = self.pos;
        }
        if matches!(self.peek(), Some('e') | Some('E')) {
            self.bump();
            if matches!(self.peek(), Some('+') | Some('-')) {
                self.bump();
            }
            let exp_start = self.pos;
            while let Some(ch) = self.peek() {
                if ch.is_ascii_digit() {
                    self.bump();
                } else {
                    break;
                }
            }
            if self.pos == exp_start {
                if self.at_end() {
                    return self.finish_number(&self.input[start..valid_end]);
                }
                return None;
            }
            valid_end = self.pos;
        }
        self.finish_number(&self.input[start..valid_end])
    }

    fn finish_number(&self, token: &str) -> Option<ParsedValue> {
        serde_json::from_str::<Value>(token)
            .ok()
            .map(ParsedValue::Value)
    }

    /// Returns the repaired string plus whether the closing quote was seen.
    fn parse_string(&mut self) -> Option<(String, bool)> {
        if self.bump() != Some('"') {
            return None;
        }
        let mut out = String::new();
        loop {
            let Some(ch) = self.peek() else {
                return Some((out, false));
            };
            if ch == '"' {
                self.bump();
                return Some((out, true));
            }
            if ch != '\\' {
                // JSON strings cannot contain raw control characters; reject
                // them instead of completing malformed input.
                if (ch as u32) < 0x20 {
                    return None;
                }
                self.bump();
                out.push(ch);
                continue;
            }
            self.bump();
            let Some(escape) = self.peek() else {
                // Dangling escape at the end of the stream: truncate it.
                return Some((out, false));
            };
            match escape {
                '"' => {
                    self.bump();
                    out.push('"');
                }
                '\\' => {
                    self.bump();
                    out.push('\\');
                }
                '/' => {
                    self.bump();
                    out.push('/');
                }
                'b' => {
                    self.bump();
                    out.push('\u{0008}');
                }
                'f' => {
                    self.bump();
                    out.push('\u{000C}');
                }
                'n' => {
                    self.bump();
                    out.push('\n');
                }
                'r' => {
                    self.bump();
                    out.push('\r');
                }
                't' => {
                    self.bump();
                    out.push('\t');
                }
                'u' => {
                    self.bump();
                    match self.parse_unicode_escape(&mut out) {
                        UnicodeEscape::Complete => {}
                        UnicodeEscape::Incomplete => return Some((out, false)),
                        UnicodeEscape::Invalid => return None,
                    }
                }
                _ => return None,
            }
        }
    }

    fn read_hex4(&mut self) -> Option<Result<u16, ()>> {
        // None means incomplete at EOF; Some(Err(())) is malformed.
        let mut digits = String::with_capacity(4);
        for _ in 0..4 {
            let ch = self.peek()?;
            if !ch.is_ascii_hexdigit() {
                return Some(Err(()));
            }
            digits.push(ch);
            self.bump();
        }
        Some(u16::from_str_radix(&digits, 16).map_err(|_| ()))
    }

    fn parse_unicode_escape(&mut self, out: &mut String) -> UnicodeEscape {
        let high = match self.read_hex4() {
            None => return UnicodeEscape::Incomplete,
            Some(unit) => match unit {
                Ok(unit) => unit,
                Err(()) => return UnicodeEscape::Invalid,
            },
        };
        if !(0xD800..=0xDBFF).contains(&high) {
            match char::from_u32(u32::from(high)) {
                Some(ch) => out.push(ch),
                None => return UnicodeEscape::Invalid,
            }
            return UnicodeEscape::Complete;
        }
        // A high surrogate only becomes a scalar after a following low
        // surrogate escape; if that escape is truncated, drop the pending
        // pair rather than inventing a replacement character mid-stream.
        if self.peek().is_none() {
            return UnicodeEscape::Incomplete;
        }
        if self.peek() != Some('\\') {
            return UnicodeEscape::Invalid;
        }
        if self.rest().len() == 1 || self.rest() == "\\u" {
            self.pos = self.input.len();
            return UnicodeEscape::Incomplete;
        }
        if !self.rest().starts_with("\\u") {
            return UnicodeEscape::Invalid;
        }
        self.bump();
        self.bump();
        let low = match self.read_hex4() {
            None => return UnicodeEscape::Incomplete,
            Some(unit) => match unit {
                Ok(unit) => unit,
                Err(()) => return UnicodeEscape::Invalid,
            },
        };
        if !(0xDC00..=0xDFFF).contains(&low) {
            return UnicodeEscape::Invalid;
        }
        let scalar = 0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
        match char::from_u32(scalar) {
            Some(ch) => out.push(ch),
            None => return UnicodeEscape::Invalid,
        }
        UnicodeEscape::Complete
    }

    fn parse_object(&mut self) -> Option<ParsedValue> {
        self.bump(); // '{'
        let mut map = Map::new();
        self.skip_ws();
        if self.at_end() {
            return Some(ParsedValue::Value(Value::Object(map)));
        }
        if self.peek() == Some('}') {
            self.bump();
            return Some(ParsedValue::Value(Value::Object(map)));
        }
        loop {
            self.skip_ws();
            if self.at_end() {
                return Some(ParsedValue::Value(Value::Object(map)));
            }
            if self.peek() != Some('"') {
                return None;
            }
            let (key, key_complete) = self.parse_string()?;
            if !key_complete {
                return Some(ParsedValue::Value(Value::Object(map)));
            }
            self.skip_ws();
            if self.at_end() {
                return Some(ParsedValue::Value(Value::Object(map)));
            }
            if self.bump() != Some(':') {
                return None;
            }
            self.skip_ws();
            if self.at_end() {
                return Some(ParsedValue::Value(Value::Object(map)));
            }
            let value = match self.parse_value()? {
                ParsedValue::Value(value) => value,
                ParsedValue::Incomplete => {
                    return Some(ParsedValue::Value(Value::Object(map)));
                }
            };
            map.insert(key, value);
            self.skip_ws();
            if self.at_end() {
                return Some(ParsedValue::Value(Value::Object(map)));
            }
            match self.peek() {
                Some(',') => {
                    self.bump();
                    self.skip_ws();
                    if self.at_end() {
                        return Some(ParsedValue::Value(Value::Object(map)));
                    }
                }
                Some('}') => {
                    self.bump();
                    return Some(ParsedValue::Value(Value::Object(map)));
                }
                _ => return None,
            }
        }
    }

    fn parse_array(&mut self) -> Option<ParsedValue> {
        self.bump(); // '['
        let mut values = Vec::new();
        self.skip_ws();
        if self.at_end() {
            return Some(ParsedValue::Value(Value::Array(values)));
        }
        if self.peek() == Some(']') {
            self.bump();
            return Some(ParsedValue::Value(Value::Array(values)));
        }
        loop {
            self.skip_ws();
            if self.at_end() {
                return Some(ParsedValue::Value(Value::Array(values)));
            }
            match self.parse_value()? {
                ParsedValue::Value(value) => values.push(value),
                ParsedValue::Incomplete => {
                    return Some(ParsedValue::Value(Value::Array(values)));
                }
            }
            self.skip_ws();
            if self.at_end() {
                return Some(ParsedValue::Value(Value::Array(values)));
            }
            match self.peek() {
                Some(',') => {
                    self.bump();
                    self.skip_ws();
                    if self.at_end() {
                        return Some(ParsedValue::Value(Value::Array(values)));
                    }
                }
                Some(']') => {
                    self.bump();
                    return Some(ParsedValue::Value(Value::Array(values)));
                }
                _ => return None,
            }
        }
    }
}

enum UnicodeEscape {
    Complete,
    Incomplete,
    Invalid,
}

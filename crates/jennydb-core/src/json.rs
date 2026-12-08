//! Strict JSON parsing and RFC 8785 (JCS) serialization (SPEC 4.4, 4.5 attrs).
//!
//! The parser is written here, rather than taken from a general-purpose library,
//! because the format depends on details a general parser hides:
//!
//! - it must see every number literal, to tell whether JCS would lose precision;
//! - duplicate object keys, lone surrogates and over-deep nesting must be errors,
//!   so that "does this JSON get canonicalized" has exactly one answer.
//!
//! Number rule. SPEC 4.4 says a document is not canonicalized when a number "cannot be
//! represented exactly by an IEEE 754 double (JCS would lose precision)".
//! SPEC-GAP: read literally that would exclude `0.7`. This implementation uses the
//! reading that matches the stated reason: a literal is accepted when converting it to
//! a double and printing that double the JCS way gives back the same decimal value.
//! So `0.7`, `1.50` and `1e2` are fine; `12345678901234567890`,
//! `0.1000000000000000055` and `1e400` are not.

use std::cmp::Ordering;
use std::fmt;

use crate::text::nfc;

/// Maximum nesting of arrays and objects.
///
/// SPEC-GAP: the spec sets no limit. A limit is needed to bound recursion, and because
/// it decides whether a document counts as parseable it is part of the format.
pub const MAX_DEPTH: usize = 128;

/// A JSON value. Object entries are sorted by key in UTF-16 code unit order (the JCS
/// order) and keys are unique; numbers are finite. Build objects with [`Json::object`].
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonError {
    InvalidUtf8,
    Syntax {
        offset: usize,
        reason: &'static str,
    },
    TooDeep,
    DuplicateKey,
    /// A number that JCS cannot serialize without changing its value.
    InexactNumber,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsonError::InvalidUtf8 => f.write_str("not valid UTF-8"),
            JsonError::Syntax { offset, reason } => write!(f, "{reason} at byte {offset}"),
            JsonError::TooDeep => write!(f, "nested deeper than {MAX_DEPTH} levels"),
            JsonError::DuplicateKey => f.write_str("duplicate object key"),
            JsonError::InexactNumber => {
                f.write_str("a number cannot be represented exactly as a double")
            }
        }
    }
}

/// Compares two strings by UTF-16 code units, the key order required by RFC 8785.
pub fn cmp_utf16(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

impl Json {
    /// Builds an object: sorts the entries into JCS order and rejects duplicate keys.
    pub fn object(mut entries: Vec<(String, Json)>) -> Result<Json, JsonError> {
        entries.sort_by(|a, b| cmp_utf16(&a.0, &b.0));
        if entries.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(JsonError::DuplicateKey);
        }
        Ok(Json::Object(entries))
    }

    /// Normalizes every string, keys included, to Unicode NFC. Keys that become equal
    /// after normalization are a [`JsonError::DuplicateKey`].
    pub fn into_nfc(self) -> Result<Json, JsonError> {
        Ok(match self {
            Json::String(s) => Json::String(nfc(&s).into_owned()),
            Json::Array(items) => Json::Array(
                items
                    .into_iter()
                    .map(Json::into_nfc)
                    .collect::<Result<_, _>>()?,
            ),
            Json::Object(entries) => Json::object(
                entries
                    .into_iter()
                    .map(|(k, v)| Ok((nfc(&k).into_owned(), v.into_nfc()?)))
                    .collect::<Result<_, JsonError>>()?,
            )?,
            other => other,
        })
    }

    /// Whether any string or key contains U+0000.
    pub fn contains_nul(&self) -> bool {
        match self {
            Json::String(s) => s.contains('\0'),
            Json::Array(items) => items.iter().any(Json::contains_nul),
            Json::Object(entries) => entries
                .iter()
                .any(|(k, v)| k.contains('\0') || v.contains_nul()),
            _ => false,
        }
    }

    /// Serializes with RFC 8785 (JCS).
    ///
    /// # Panics
    /// Panics on a non-finite number. The parser never produces one.
    pub fn to_jcs(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_jcs(&mut out);
        out
    }

    fn write_jcs(&self, out: &mut Vec<u8>) {
        match self {
            Json::Null => out.extend_from_slice(b"null"),
            Json::Bool(true) => out.extend_from_slice(b"true"),
            Json::Bool(false) => out.extend_from_slice(b"false"),
            Json::Number(n) => out.extend_from_slice(number_to_string(*n).as_bytes()),
            Json::String(s) => write_string(s, out),
            Json::Array(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    item.write_jcs(out);
                }
                out.push(b']');
            }
            Json::Object(entries) => {
                debug_assert!(
                    entries
                        .windows(2)
                        .all(|w| cmp_utf16(&w[0].0, &w[1].0) == Ordering::Less),
                    "object entries must be sorted and unique"
                );
                out.push(b'{');
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    write_string(key, out);
                    out.push(b':');
                    value.write_jcs(out);
                }
                out.push(b'}');
            }
        }
    }
}

/// ECMAScript `Number.prototype.toString`, as RFC 8785 requires.
fn number_to_string(n: f64) -> String {
    assert!(n.is_finite(), "JSON numbers must be finite");
    if n == 0.0 {
        // Covers negative zero, which serializes as "0" (RFC 8785, ECMAScript).
        // SPEC-GAP: so -0 and -0.0 are accepted and read back as 0: the sign of zero is
        // the one thing about a number that canonicalization drops.
        return "0".to_owned();
    }
    ryu_js::Buffer::new().format_finite(n).to_owned()
}

fn write_string(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\u{08}' => out.extend_from_slice(b"\\b"),
            '\u{09}' => out.extend_from_slice(b"\\t"),
            '\u{0a}' => out.extend_from_slice(b"\\n"),
            '\u{0c}' => out.extend_from_slice(b"\\f"),
            '\u{0d}' => out.extend_from_slice(b"\\r"),
            c if c < '\u{20}' => out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes()),
            c => out.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes()),
        }
    }
    out.push(b'"');
}

/// Parses one JSON document (RFC 8259), strictly.
pub fn parse(input: &[u8]) -> Result<Json, JsonError> {
    let text = std::str::from_utf8(input).map_err(|_| JsonError::InvalidUtf8)?;
    let mut p = Parser {
        text,
        bytes: input,
        pos: 0,
    };
    p.skip_ws();
    let value = p.value(0)?;
    p.skip_ws();
    if p.pos != input.len() {
        return Err(p.syntax("trailing characters"));
    }
    Ok(value)
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn syntax(&self, reason: &'static str) -> JsonError {
        JsonError::Syntax {
            offset: self.pos,
            reason,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, JsonError> {
        match self.peek() {
            None => Err(self.syntax("unexpected end of input")),
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.syntax("unexpected character")),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, JsonError> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(self.syntax("unexpected character"))
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, JsonError> {
        if depth >= MAX_DEPTH {
            return Err(JsonError::TooDeep);
        }
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(self.syntax("expected ',' or ']'")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, JsonError> {
        if depth >= MAX_DEPTH {
            return Err(JsonError::TooDeep);
        }
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.syntax("expected a string key"));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.syntax("expected ':'"));
            }
            self.pos += 1;
            self.skip_ws();
            entries.push((key, self.value(depth + 1)?));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Json::object(entries);
                }
                _ => return Err(self.syntax("expected ',' or '}'")),
            }
        }
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.pos += 1; // opening quote
        let mut out = String::new();
        let mut start = self.pos;
        loop {
            match self.peek() {
                None => return Err(self.syntax("unterminated string")),
                Some(b'"') => {
                    out.push_str(&self.text[start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    out.push_str(&self.text[start..self.pos]);
                    self.pos += 1;
                    out.push(self.escape()?);
                    start = self.pos;
                }
                Some(0x00..=0x1f) => return Err(self.syntax("control character in string")),
                Some(_) => self.pos += 1,
            }
        }
    }

    fn escape(&mut self) -> Result<char, JsonError> {
        let Some(c) = self.peek() else {
            return Err(self.syntax("unterminated string"));
        };
        self.pos += 1;
        Ok(match c {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{08}',
            b'f' => '\u{0c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let hi = self.hex4()?;
                let code = match hi {
                    0xd800..=0xdbff => {
                        if !self.bytes[self.pos..].starts_with(b"\\u") {
                            return Err(self.syntax("unpaired surrogate"));
                        }
                        self.pos += 2;
                        let lo = self.hex4()?;
                        if !(0xdc00..=0xdfff).contains(&lo) {
                            return Err(self.syntax("unpaired surrogate"));
                        }
                        0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                    }
                    0xdc00..=0xdfff => return Err(self.syntax("unpaired surrogate")),
                    _ => hi,
                };
                char::from_u32(code).ok_or_else(|| self.syntax("invalid escape"))?
            }
            _ => {
                self.pos -= 1;
                return Err(self.syntax("invalid escape"));
            }
        })
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let digit = match self.peek() {
                Some(c @ b'0'..=b'9') => c - b'0',
                Some(c @ b'a'..=b'f') => c - b'a' + 10,
                Some(c @ b'A'..=b'F') => c - b'A' + 10,
                _ => return Err(self.syntax("invalid \\u escape")),
            };
            value = (value << 4) | digit as u32;
            self.pos += 1;
        }
        Ok(value)
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn number(&mut self) -> Result<Json, JsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let int_digits = match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                1
            }
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(self.syntax("invalid number")),
        };
        let mut plain_integer = true;
        if self.peek() == Some(b'.') {
            plain_integer = false;
            self.pos += 1;
            if self.digits() == 0 {
                return Err(self.syntax("invalid number"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            plain_integer = false;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.digits() == 0 {
                return Err(self.syntax("invalid number"));
            }
        }
        let literal = &self.text[start..self.pos];
        let value: f64 = literal.parse().map_err(|_| self.syntax("invalid number"))?;
        if !value.is_finite() {
            return Err(JsonError::InexactNumber);
        }
        // Integers below 10^15 are always exact; everything else is checked.
        let certainly_exact = plain_integer && int_digits <= 15;
        if !certainly_exact && !same_decimal(literal, &number_to_string(value)) {
            return Err(JsonError::InexactNumber);
        }
        Ok(Json::Number(value))
    }
}

/// A decimal literal reduced to `0.DIGITS × 10^exponent`, with no leading or trailing
/// zero digits. Zero is `(false, "", 0)`.
type Decimal = (bool, Vec<u8>, i64);

/// Reduces a JSON number literal (or ECMAScript number string) to a [`Decimal`].
/// `None` when the exponent does not fit; such a value is never a finite double.
fn decimal(literal: &str) -> Option<Decimal> {
    let (negative, rest) = match literal.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, literal),
    };
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let (int_part, frac_part) = match mantissa.find('.') {
        Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
        None => (mantissa, ""),
    };
    let mut digits: Vec<u8> = int_part.bytes().chain(frac_part.bytes()).collect();
    let leading_zeros = digits.iter().take_while(|d| **d == b'0').count();
    digits.drain(..leading_zeros);
    while digits.last() == Some(&b'0') {
        digits.pop();
    }
    if digits.is_empty() {
        return Some((false, digits, 0));
    }
    let mut exp: i64 = 0;
    if let Some(e) = exponent {
        let (exp_negative, exp_digits) = match e.as_bytes().first() {
            Some(b'-') => (true, &e[1..]),
            Some(b'+') => (false, &e[1..]),
            _ => (false, e),
        };
        for d in exp_digits.bytes() {
            exp = exp.checked_mul(10)?.checked_add((d - b'0') as i64)?;
        }
        if exp_negative {
            exp = -exp;
        }
    }
    let exp = exp
        .checked_add(int_part.len() as i64)?
        .checked_sub(leading_zeros as i64)?;
    Some((negative, digits, exp))
}

/// Whether two decimal strings denote the same number.
fn same_decimal(a: &str, b: &str) -> bool {
    match (decimal(a), decimal(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jcs(input: &str) -> String {
        String::from_utf8(parse(input.as_bytes()).unwrap().to_jcs()).unwrap()
    }

    fn obj(entries: Vec<(&str, Json)>) -> Json {
        Json::object(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
        .unwrap()
    }

    // ---- RFC 8785 conformance -------------------------------------------------------

    /// RFC 8785 Appendix B: IEEE 754 bit patterns and their required serialization.
    #[test]
    fn rfc8785_appendix_b_numbers() {
        let cases: [(u64, &str); 24] = [
            (0x0000000000000000, "0"),
            (0x8000000000000000, "0"),
            (0x0000000000000001, "5e-324"),
            (0x8000000000000001, "-5e-324"),
            (0x7fefffffffffffff, "1.7976931348623157e+308"),
            (0xffefffffffffffff, "-1.7976931348623157e+308"),
            (0x4340000000000000, "9007199254740992"),
            (0xc340000000000000, "-9007199254740992"),
            (0x4430000000000000, "295147905179352830000"),
            (0x44b52d02c7e14af5, "9.999999999999997e+22"),
            (0x44b52d02c7e14af6, "1e+23"),
            (0x44b52d02c7e14af7, "1.0000000000000001e+23"),
            (0x444b1ae4d6e2ef4e, "999999999999999700000"),
            (0x444b1ae4d6e2ef4f, "999999999999999900000"),
            (0x444b1ae4d6e2ef50, "1e+21"),
            (0x3eb0c6f7a0b5ed8c, "9.999999999999997e-7"),
            (0x3eb0c6f7a0b5ed8d, "0.000001"),
            (0x41b3de4355555553, "333333333.3333332"),
            (0x41b3de4355555554, "333333333.33333325"),
            (0x41b3de4355555555, "333333333.3333333"),
            (0x41b3de4355555556, "333333333.3333334"),
            (0x41b3de4355555557, "333333333.33333343"),
            (0xbecbf647612f3696, "-0.0000033333333333333333"),
            (0x43143ff3c1cb0959, "1424953923781206.2"),
        ];
        for (bits, expected) in cases {
            assert_eq!(
                number_to_string(f64::from_bits(bits)),
                expected,
                "bits {bits:016x}"
            );
        }
    }

    /// RFC 8785 section 3.2.2: the worked serialization example. Built by hand because
    /// its input contains numbers this parser deliberately refuses.
    #[test]
    #[allow(clippy::excessive_precision)] // the literals are the RFC's own input
    fn rfc8785_serialization_example() {
        let value = obj(vec![
            (
                "numbers",
                Json::Array(vec![
                    Json::Number(333333333.33333329),
                    Json::Number(1E30),
                    Json::Number(4.50),
                    Json::Number(2e-3),
                    Json::Number(0.000000000000000000000000001),
                ]),
            ),
            (
                "string",
                Json::String("\u{20ac}$\u{0f}\u{0a}A'\u{42}\u{22}\u{5c}\\\"/".into()),
            ),
            (
                "literals",
                Json::Array(vec![Json::Null, Json::Bool(true), Json::Bool(false)]),
            ),
        ]);
        let expected = "{\"literals\":[null,true,false],\"numbers\":[333333333.3333333,1e+30,4.5,0.002,1e-27],\"string\":\"\u{20ac}$\\u000f\\nA'B\\\"\\\\\\\\\\\"/\"}";
        assert_eq!(String::from_utf8(value.to_jcs()).unwrap(), expected);
    }

    /// RFC 8785 section 3.2.3: keys sort by UTF-16 code units, not by code point.
    #[test]
    fn rfc8785_key_sorting_example() {
        let input = r#"{
            "\u20ac": "Euro Sign",
            "\r": "Carriage Return",
            "\ufb33": "Hebrew Letter Dalet With Dagesh",
            "1": "One",
            "\ud83d\ude00": "Emoji: Grinning Face",
            "\u0080": "Control",
            "\u00f6": "Latin Small Letter O With Diaeresis"
        }"#;
        let Json::Object(entries) = parse(input.as_bytes()).unwrap() else {
            panic!()
        };
        let values: Vec<&str> = entries
            .iter()
            .map(|(_, v)| match v {
                Json::String(s) => s.as_str(),
                _ => panic!(),
            })
            .collect();
        assert_eq!(
            values,
            [
                "Carriage Return",
                "One",
                "Control",
                "Latin Small Letter O With Diaeresis",
                "Euro Sign",
                "Emoji: Grinning Face",
                "Hebrew Letter Dalet With Dagesh",
            ]
        );
    }

    #[test]
    fn string_escaping() {
        assert_eq!(
            jcs(r#""\u0000\u001f\b\t\n\f\r\"\\\/\u007f""#),
            "\"\\u0000\\u001f\\b\\t\\n\\f\\r\\\"\\\\/\u{7f}\""
        );
        assert_eq!(jcs(r#""\ud83d\ude00 \u00e9""#), "\"\u{1f600} \u{e9}\"");
    }

    #[test]
    fn whitespace_and_key_order_are_normalized() {
        assert_eq!(
            jcs(" { \"b\" : [ 1 , 2.0 , 1e2 ] ,\n\t\"a\" : { } , \"c\":[] } "),
            r#"{"a":{},"b":[1,2,100],"c":[]}"#
        );
        assert_eq!(jcs("-0"), "0");
        assert_eq!(jcs("-0.0e5"), "0");
        assert_eq!(jcs("1.50"), "1.5");
        assert_eq!(jcs("0.7"), "0.7");
        assert_eq!(jcs("1E21"), "1e+21");
        assert_eq!(jcs("123456789012345680000"), "123456789012345680000");
    }

    // ---- strictness -----------------------------------------------------------------

    #[test]
    fn rejects_invalid_json() {
        let bad: &[&[u8]] = &[
            b"",
            b" ",
            b"{",
            b"[1,]",
            b"[1 2]",
            b"{\"a\":1,}",
            b"{a:1}",
            b"{\"a\" 1}",
            b"'a'",
            b"01",
            b"1.",
            b".5",
            b"1e",
            b"+1",
            b"-",
            b"0x10",
            b"NaN",
            b"Infinity",
            b"tru",
            b"nul",
            b"\"abc",
            b"\"a\nb\"",
            b"\"\\x\"",
            b"\"\\u12\"",
            b"\"\\ud800\"",
            b"\"\\ud800\\u0041\"",
            b"\"\\udc00\"",
            b"1 2",
            b"\xef\xbb\xbf1",
            b"\"\xff\"",
            b"[1] x",
        ];
        for input in bad {
            let r = parse(input);
            assert!(
                matches!(r, Err(JsonError::Syntax { .. } | JsonError::InvalidUtf8)),
                "{:?} gave {r:?}",
                String::from_utf8_lossy(input)
            );
        }
    }

    #[test]
    fn rejects_duplicate_keys() {
        assert_eq!(parse(br#"{"a":1,"a":2}"#), Err(JsonError::DuplicateKey));
        assert_eq!(
            parse(br#"{"a":1,"\u0061":1}"#),
            Err(JsonError::DuplicateKey)
        );
        assert_eq!(
            parse(br#"[{"x":{"k":1,"b":2,"k":3}}]"#),
            Err(JsonError::DuplicateKey)
        );
    }

    #[test]
    fn depth_limit() {
        let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse(ok.as_bytes()).is_ok());
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert_eq!(parse(deep.as_bytes()), Err(JsonError::TooDeep));
        let very_deep = "[".repeat(1_000_000);
        assert_eq!(parse(very_deep.as_bytes()), Err(JsonError::TooDeep));
    }

    #[test]
    fn number_precision_rule() {
        let exact = [
            "0",
            "-0",
            "1",
            "-1",
            "0.7",
            "0.1",
            "1.50",
            "1e2",
            "1E+2",
            "100e-2",
            "999999999999999",
            "9007199254740992",
            "9007199254740993e0",
            "-9007199254740992",
            "123456789012345680000",
            "1e21",
            "1.7976931348623157e308",
            "5e-324",
            "0.000001",
            "0e999999999999999999999999",
            "0.0000000000000000000000000000000000000000000",
            "10000000000000000000000000000000000000000",
        ];
        for lit in exact {
            let r = parse(lit.as_bytes());
            if lit == "9007199254740993e0" {
                assert_eq!(r, Err(JsonError::InexactNumber), "{lit}");
            } else {
                assert!(matches!(r, Ok(Json::Number(_))), "{lit} gave {r:?}");
            }
        }
        let inexact = [
            "9007199254740993",
            "12345678901234567890",
            "0.1000000000000000055",
            "333333333.33333329",
            "1e400",
            "-1e400",
            "1e-400",
            "2e-324",
            "1e99999999999999999999",
            "1e-99999999999999999999",
            "0.30000000000000004441",
            "1.00000000000000000001",
        ];
        for lit in inexact {
            assert_eq!(
                parse(lit.as_bytes()),
                Err(JsonError::InexactNumber),
                "{lit}"
            );
        }
    }

    #[test]
    fn decimal_reduction() {
        assert_eq!(decimal("100"), Some((false, b"1".to_vec(), 3)));
        assert_eq!(decimal("1e2"), Some((false, b"1".to_vec(), 3)));
        assert_eq!(decimal("0.001"), Some((false, b"1".to_vec(), -2)));
        assert_eq!(decimal("-12.340e-1"), Some((true, b"1234".to_vec(), 1)));
        assert_eq!(decimal("0.000"), Some((false, vec![], 0)));
        assert_eq!(decimal("-0e-7"), Some((false, vec![], 0)));
        assert_eq!(decimal("1e99999999999999999999"), None);
        assert!(same_decimal("1.5e+3", "1500"));
        assert!(!same_decimal("1.5e+3", "-1500"));
    }

    #[test]
    fn nfc_normalization_of_strings_and_keys() {
        let v = parse("{\"cafe\u{301}\":\"e\u{301}\"}".as_bytes())
            .unwrap()
            .into_nfc()
            .unwrap();
        assert_eq!(
            String::from_utf8(v.to_jcs()).unwrap(),
            "{\"caf\u{e9}\":\"\u{e9}\"}"
        );
        let clash = parse("{\"e\u{301}\":1,\"\u{e9}\":2}".as_bytes()).unwrap();
        assert_eq!(clash.into_nfc(), Err(JsonError::DuplicateKey));
    }

    #[test]
    fn jcs_output_reparses_to_the_same_value() {
        let input = r#"{"z":[1,2.5,-3e-7,"x\ny",null,true],"a":{"k":"v"},"\u20ac":1e30}"#;
        let v = parse(input.as_bytes()).unwrap();
        let again = parse(&v.to_jcs()).unwrap();
        assert_eq!(v, again);
        assert_eq!(v.to_jcs(), again.to_jcs());
    }
}

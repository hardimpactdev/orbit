//! The PHP side of Laravel's payload: `serialize()` for `data.command`, and `json_encode()` with default flags for
//! the Activity `properties` column, so both runtimes write the same bytes.

use anyhow::{anyhow, bail, Result};
use serde_json::{Map, Number, Value};

/// A PHP value from `unserialize()`, limited to what queued job properties hold.
#[derive(Debug, Clone, PartialEq)]
pub enum Php {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Vec<u8>),
    Array(Vec<(Php, Php)>),
    Object { class: String, props: Vec<(String, Php)> },
    Enum(String),
}

impl Php {
    /// A public property of an object (Laravel's queued job properties are public).
    pub fn prop(&self, name: &str) -> Option<&Php> {
        match self {
            Php::Object { props, .. } => props.iter().find(|(k, _)| k == name).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The JSON form of a scalar or array; objects and enums are refused, as the job's payload holds neither.
    pub fn to_json(&self) -> Result<Value> {
        Ok(match self {
            Php::Null => Value::Null,
            Php::Bool(b) => Value::Bool(*b),
            Php::Int(i) => Value::from(*i),
            Php::Float(f) => Number::from_f64(*f).map_or(Value::Null, Value::Number),
            Php::Str(s) => Value::String(String::from_utf8(s.clone())?),
            Php::Array(items) => {
                let list = items.iter().enumerate().all(|(i, (k, _))| *k == Php::Int(i64::try_from(i).unwrap_or(-1)));
                if list && !items.is_empty() {
                    Value::Array(items.iter().map(|(_, v)| v.to_json()).collect::<Result<_>>()?)
                } else {
                    let mut map = Map::new();
                    for (k, v) in items {
                        let key = match k {
                            Php::Int(i) => i.to_string(),
                            Php::Str(s) => String::from_utf8(s.clone())?,
                            other => bail!("array key {other:?}"),
                        };
                        map.insert(key, v.to_json()?);
                    }
                    Value::Object(map)
                }
            }
            Php::Object { class, .. } => bail!("object {class} in a JSON payload"),
            Php::Enum(e) => bail!("enum {e} in a JSON payload"),
        })
    }
}

/// `unserialize()` for the subset above. Refuses references and custom serializers (`C:`), which plain jobs never use.
pub fn unserialize(input: &[u8]) -> Result<Php> {
    let mut p = Parser { s: input, i: 0 };
    let v = p.value()?;
    if p.i != input.len() {
        bail!("trailing bytes at {}", p.i);
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn byte(&mut self) -> Result<u8> {
        let b = *self.s.get(self.i).ok_or_else(|| anyhow!("unexpected end"))?;
        self.i += 1;
        Ok(b)
    }

    fn expect(&mut self, b: u8) -> Result<()> {
        let got = self.byte()?;
        if got != b {
            bail!("expected {:?} at {}, got {:?}", char::from(b), self.i - 1, char::from(got));
        }
        Ok(())
    }

    fn until(&mut self, end: u8) -> Result<&[u8]> {
        let start = self.i;
        while self.byte()? != end {}
        Ok(&self.s[start..self.i - 1])
    }

    fn int_until(&mut self, end: u8) -> Result<i64> {
        Ok(std::str::from_utf8(self.until(end)?)?.parse()?)
    }

    fn len_until(&mut self, end: u8) -> Result<usize> {
        Ok(usize::try_from(self.int_until(end)?)?)
    }

    fn quoted(&mut self, len: usize) -> Result<Vec<u8>> {
        self.expect(b'"')?;
        let end = self.i.checked_add(len).filter(|e| *e <= self.s.len()).ok_or_else(|| anyhow!("string past end"))?;
        let bytes = self.s[self.i..end].to_vec();
        self.i = end;
        self.expect(b'"')?;
        Ok(bytes)
    }

    fn value(&mut self) -> Result<Php> {
        let tag = self.byte()?;
        if tag == b'N' {
            self.expect(b';')?;
            return Ok(Php::Null);
        }
        self.expect(b':')?;
        Ok(match tag {
            b'b' => Php::Bool(self.int_until(b';')? != 0),
            b'i' => Php::Int(self.int_until(b';')?),
            b'd' => Php::Float(std::str::from_utf8(self.until(b';')?)?.parse()?),
            b's' => {
                let len = self.len_until(b':')?;
                let s = self.quoted(len)?;
                self.expect(b';')?;
                Php::Str(s)
            }
            b'E' => {
                let len = self.len_until(b':')?;
                let s = self.quoted(len)?;
                self.expect(b';')?;
                Php::Enum(String::from_utf8(s)?)
            }
            b'a' => {
                let n = self.len_until(b':')?;
                self.expect(b'{')?;
                let mut items = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let k = self.value()?;
                    items.push((k, self.value()?));
                }
                self.expect(b'}')?;
                Php::Array(items)
            }
            b'O' => {
                let len = self.len_until(b':')?;
                let class = String::from_utf8(self.quoted(len)?)?;
                self.expect(b':')?;
                let n = self.len_until(b':')?;
                self.expect(b'{')?;
                let mut props = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let Php::Str(raw) = self.value()? else { bail!("non-string property name") };
                    // Protected ("\0*\0name") and private ("\0Class\0name") names keep only the name.
                    let name = raw.rsplit(|b| *b == 0).next().unwrap_or_default();
                    props.push((String::from_utf8(name.to_vec())?, self.value()?));
                }
                self.expect(b'}')?;
                Php::Object { class, props }
            }
            other => bail!("unsupported serialize tag {:?}", char::from(other)),
        })
    }
}

/// `json_encode($value)` with PHP's default flags: `/` escaped as `\/`, non-ASCII as `\uXXXX` (UTF-16 pairs).
pub fn json_encode(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(v, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_str(k, out);
                out.push(':');
                write_json(v, out);
            }
            out.push('}');
        }
    }
}

fn write_str(s: &str, out: &mut String) {
    use std::fmt::Write;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' => out.push_str("\\/"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 || u32::from(c) > 0x7f => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::{json_encode, unserialize, Php};

    #[test]
    fn reads_a_laravel_job_command() {
        let raw = br#"O:45:"App\Jobs\Operations\SendOperationOverdueAlert":4:{s:7:"payload";a:2:{s:5:"event";s:17:"operation.overdue";s:12:"operation_id";i:7;}s:10:"connection";s:7:"gateway";s:5:"queue";s:5:"tasks";s:11:"afterCommit";b:1;}"#;
        let job = unserialize(raw).expect("parses");
        assert_eq!(job.prop("queue"), Some(&Php::Str(b"tasks".to_vec())));
        let payload = job.prop("payload").expect("payload").to_json().expect("json");
        assert_eq!(payload["operation_id"], 7);
        assert_eq!(json_encode(&payload), r#"{"event":"operation.overdue","operation_id":7}"#);
    }

    #[test]
    fn strips_protected_and_private_names() {
        let job = unserialize(b"O:1:\"A\":2:{s:4:\"\0*\0p\";i:1;s:5:\"\0A\0qq\";N;}").expect("parses");
        assert_eq!(job.prop("p"), Some(&Php::Int(1)));
        assert_eq!(job.prop("qq"), Some(&Php::Null));
    }

    #[test]
    fn encodes_like_php_defaults() {
        // Expected bytes from PHP 8.5: php -r 'echo json_encode(["u"=>"a/b é 😀\x7f"]);'
        let v = serde_json::json!({"u": "a/b é 😀\u{7f}"});
        assert_eq!(json_encode(&v), "{\"u\":\"a\\/b \\u00e9 \\ud83d\\ude00\u{7f}\"}");
    }
}

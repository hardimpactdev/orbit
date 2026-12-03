//! `json_encode()` with PHP's default flags, copied from the plain-Rust spike, so Activity `properties` bytes match Eloquent.

use serde_json::Value;

/// `json_encode($value)` with PHP's default flags: `/` escaped as `\/`, non-ASCII as `\uXXXX` (UTF-16 pairs).
pub fn encode(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out, false);
    out
}

/// Preserve struct field order while matching PHP's default wire escapes.
pub fn encode_ordered(value: &impl serde::Serialize) -> Result<String, serde_json::Error> {
    use std::fmt::Write as _;
    let json = serde_json::to_string(value)?;
    let mut result = String::new();
    for character in json.chars() {
        match character {
            '/' => result.push_str("\\/"),
            c if u32::from(c) > 0x7f => {
                for unit in c.encode_utf16(&mut [0u16; 2]) {
                    let _ = write!(result, "\\u{unit:04x}");
                }
            }
            c => result.push(c),
        }
    }
    Ok(result)
}

pub fn encode_preserving_fractions(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out, true);
    out
}

// Compare decimal values, so equivalent exponent and fraction spellings replay together.
pub(crate) fn decimal_value(token: &str) -> Option<(String, i64)> {
    let (mantissa, exponent) = token.split_once(['e', 'E']).unwrap_or((token, "0"));
    let magnitude = mantissa.trim_start_matches('-');
    let (integer, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
    let digits = format!("{integer}{fraction}");
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some((String::from("0"), 0));
    }
    let significant = digits.trim_end_matches('0');
    let exponent = exponent
        .parse::<i64>()
        .ok()?
        .checked_sub(fraction.len() as i64)?
        .checked_add((digits.len() - significant.len()) as i64)?;
    let sign = if mantissa.starts_with('-') { "-" } else { "" };
    Some((format!("{sign}{significant}"), exponent))
}

fn write_fraction(value: f64, out: &mut String) {
    use std::fmt::Write as _;
    if value.is_sign_negative() {
        out.push('-');
    }
    if value == 0.0 {
        out.push_str("0.0");
        return;
    }
    // serde_json and PHP choose the nearest even digit when two shortest decimals tie.
    // Rust's Display can choose the other digit. Keep PHP's decimal/exponent layout.
    let number = serde_json::Number::from_f64(value.abs()).expect("finite JSON number");
    let (digits, exponent) = decimal_value(&number.to_string()).expect("finite decimal");
    let point = digits.len() as i64 + exponent;
    if !(0.0001..1e17).contains(&value.abs()) {
        let (first, rest) = digits.split_at(1);
        let fraction = if rest.is_empty() { "0" } else { rest };
        let _ = write!(out, "{first}.{fraction}e{:+}", point - 1);
    } else if point <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-point) as usize));
        out.push_str(&digits);
    } else if exponent >= 0 {
        out.push_str(&digits);
        out.extend(std::iter::repeat_n('0', exponent as usize));
        out.push_str(".0");
    } else {
        let (whole, fraction) = digits.split_at(point as usize);
        let _ = write!(out, "{whole}.{fraction}");
    }
}

fn write_json(value: &Value, out: &mut String, preserve_fractions: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if preserve_fractions && (n.is_f64() || n.as_i64().is_none()) {
                write_fraction(n.as_f64().expect("JSON number"), out);
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(v, out, preserve_fractions);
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
                write_json(v, out, preserve_fractions);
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
    #[test]
    fn preserves_php_float_digits_and_exponent_layout() {
        let halfway = 1_000_000_000_000_000.0 + 0.25;
        let values = serde_json::json!([1e-4, 1e-5, 1.25e17, 1e16, -0.0, halfway, 5e-324]);
        assert_eq!(
            super::encode_preserving_fractions(&values),
            "[0.0001,1.0e-5,1.25e+17,10000000000000000.0,-0.0,1000000000000000.2,5.0e-324]"
        );
    }

    #[test]
    fn encodes_like_php_defaults() {
        // Expected bytes from PHP 8.5: php -r 'echo json_encode(["u"=>"a/b é 😀\x7f"]);'
        let v = serde_json::json!({"u": "a/b é 😀\u{7f}"});
        assert_eq!(
            super::encode(&v),
            "{\"u\":\"a\\/b \\u00e9 \\ud83d\\ude00\u{7f}\"}"
        );
    }
}

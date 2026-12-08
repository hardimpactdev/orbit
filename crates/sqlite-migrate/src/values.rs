use std::fmt::Write as _;
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Timelike as _, Utc};
use regex::Regex;
use serde_json::value::RawValue;
use sqlx::{Row as _, sqlite::SqliteRow};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Integer,
    Real,
    Text,
    Blob,
    Numeric,
    Boolean,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Json,
}

impl Kind {
    pub(crate) fn declared(declared: &str) -> Option<Self> {
        let name = declared.to_ascii_uppercase();
        if name.split_ascii_whitespace().collect::<String>() == "TINYINT(1)" {
            return Some(Self::Boolean);
        }
        let base = if let Some((before, after)) = name.split_once('(')
            && let Some((_, rest)) = after.split_once(')')
        {
            format!("{} {}", before.trim(), rest.trim())
        } else {
            name.clone()
        };
        let base = base.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
        Some(match base.as_str() {
            "" => return None,
            "BOOL" | "BOOLEAN" => Self::Boolean,
            "DATE" => Self::Date,
            "TIME" | "TIME WITHOUT TIME ZONE" => Self::Time,
            "DATETIME" | "TIMESTAMP" | "TIMESTAMP WITHOUT TIME ZONE" => Self::Timestamp,
            "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => Self::TimestampTz,
            "JSON" | "JSONB" => Self::Json,
            _ if name.contains("INT") => Self::Integer,
            _ if ["CHAR", "CLOB", "TEXT"]
                .iter()
                .any(|part| name.contains(part)) =>
            {
                Self::Text
            }
            _ if name.contains("BLOB") => Self::Blob,
            _ if ["REAL", "FLOA", "DOUB"]
                .iter()
                .any(|part| name.contains(part)) =>
            {
                Self::Real
            }
            _ => Self::Numeric,
        })
    }

    pub(crate) fn sql(self) -> &'static str {
        match self {
            Self::Integer => "bigint",
            Self::Real => "double precision",
            Self::Text => "text COLLATE \"C\"",
            Self::Blob => "bytea",
            Self::Numeric => "numeric",
            Self::Boolean => "boolean",
            Self::Date => "date",
            Self::Time => "time",
            Self::Timestamp => "timestamp",
            Self::TimestampTz => "timestamptz",
            Self::Json => "json",
        }
    }

    fn utc_default(self, token: &str) -> Option<&'static str> {
        match (self, token) {
            (Self::Timestamp, "CURRENT_TIMESTAMP") => {
                Some("date_trunc('second', statement_timestamp() AT TIME ZONE 'UTC')")
            }
            (Self::TimestampTz, "CURRENT_TIMESTAMP") => {
                Some("date_trunc('second', statement_timestamp(), 'UTC')")
            }
            (Self::Date, "CURRENT_DATE") => {
                Some("(statement_timestamp() AT TIME ZONE 'UTC')::date")
            }
            (Self::Time, "CURRENT_TIME") => {
                Some("date_trunc('second', statement_timestamp() AT TIME ZONE 'UTC')::time")
            }
            (Self::Text, "CURRENT_TIMESTAMP") => {
                Some("to_char(statement_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')")
            }
            (Self::Text, "CURRENT_DATE") => {
                Some("to_char(statement_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD')")
            }
            (Self::Text, "CURRENT_TIME") => {
                Some("to_char(statement_timestamp() AT TIME ZONE 'UTC', 'HH24:MI:SS')")
            }
            _ => None,
        }
    }

    pub(crate) fn default_sql(self, tokens: &[&str]) -> Result<String, &'static str> {
        let mut tokens = tokens;
        while let ["(", inner @ .., ")"] = tokens {
            tokens = inner;
        }
        if let [token] = tokens
            && let Some(sql) = self.utc_default(&token.to_ascii_uppercase())
        {
            return Ok(sql.to_owned());
        }
        let value = self.literal(tokens).map_err(
            |_| "default must be a compatible literal or a supported CURRENT date or time",
        )?;
        let mut sql = String::new();
        self.write(&mut sql, value)?;
        Ok(sql)
    }

    pub(crate) fn literal(self, tokens: &[&str]) -> Result<Value, &'static str> {
        let value = match tokens {
            [token] => Value::literal(token),
            [sign @ ("+" | "-"), number] => Value::number(&format!("{sign}{number}")),
            _ => None,
        }
        .ok_or("expected a supported SQLite literal")?;
        Ok(match (self, value) {
            (Self::Text, Value::Integer(n)) => Value::Text(n.to_string()),
            (Self::Text | Self::Blob | Self::Json | Self::Date | Self::Time, value) => value,
            (_, Value::Text(s)) => Value::number(s.trim_ascii()).unwrap_or(Value::Text(s)),
            (_, value) => value,
        })
    }

    pub(crate) fn write(self, sql: &mut String, value: Value) -> Result<(), &'static str> {
        match (self, value) {
            (_, Value::Null) => sql.push_str("NULL"),
            (Self::Integer | Self::Numeric, Value::Integer(n)) => append(sql, n),
            (Self::Real, Value::Integer(n)) => {
                // In a REAL-affinity SQLite column, integer inputs are already stored as doubles.
                append(sql, n);
                sql.push_str("::double precision");
            }
            (Self::Integer | Self::Boolean, Value::Real(n)) => {
                let integer = sqlite_integer(n).ok_or("expected a signed 64-bit integer")?;
                self.write(sql, Value::Integer(integer))?;
            }
            (Self::Real, Value::Real(n)) if n.is_infinite() => {
                quote_text(
                    sql,
                    if n.is_sign_negative() {
                        "-Infinity"
                    } else {
                        "Infinity"
                    },
                )?;
                sql.push_str("::double precision");
            }
            (Self::Real, Value::Real(n)) => {
                // Quote a round-trippable float so PostgreSQL parses it directly as float8.
                quote_text(sql, &format!("{n:e}"))?;
                sql.push_str("::double precision");
            }
            (Self::Numeric, Value::Real(n)) if n.is_finite() => append(sql, format_args!("{n:e}")),
            (Self::Boolean, Value::Integer(0)) => sql.push_str("FALSE"),
            (Self::Boolean, Value::Integer(1)) => sql.push_str("TRUE"),
            (Self::Boolean, _) => return Err("boolean values must be integers 0 or 1"),
            (Self::Text, Value::Text(s)) => quote_text(sql, &s)?,
            (Self::Blob, Value::Blob(bytes)) => {
                sql.push_str("decode('");
                sql.push_str(&hex::encode(bytes));
                sql.push_str("', 'hex')");
            }
            (Self::Json, Value::Text(s)) => {
                serde_json::from_str::<&RawValue>(&s).map_err(|_| "invalid JSON text")?;
                quote_text(sql, &s)?;
                sql.push_str("::json");
            }
            (Self::Date, Value::Text(s)) => {
                let date = NaiveDate::parse_from_str(&s, "%Y-%m-%d")
                    .map_err(|_| "expected an ISO date (YYYY-MM-DD)")?;
                let normalized = date.format("%Y-%m-%d").to_string();
                if s != normalized || !valid_year(&normalized) {
                    return Err("expected an ISO date (YYYY-MM-DD)");
                }
                quote_text(sql, &normalized)?;
                sql.push_str("::date");
            }
            (Self::Time, Value::Text(s)) => {
                let time = naive_time(&s)?;
                quote_text(sql, &time.format("%H:%M:%S%.f").to_string())?;
                sql.push_str("::time");
            }
            (Self::Timestamp | Self::TimestampTz, value) => {
                let timestamp = timestamp(value)?;
                let normalized = timestamp.format("%Y-%m-%d %H:%M:%S%.f").to_string();
                if !valid_year(&normalized) {
                    return Err("timestamp year must be between 0001 and 9999");
                }
                if self == Self::TimestampTz {
                    quote_text(sql, &format!("{normalized}+00"))?;
                    sql.push_str("::timestamptz");
                } else {
                    quote_text(sql, &normalized)?;
                    sql.push_str("::timestamp");
                }
            }
            (Self::Integer, _) => return Err("expected integer storage"),
            (Self::Real, _) => return Err("expected real or integer storage"),
            (Self::Text, _) => return Err("expected text storage"),
            (Self::Blob, _) => return Err("expected blob storage"),
            (Self::Numeric, _) => return Err("expected finite real or integer storage"),
            (Self::Json, _) => return Err("expected JSON text"),
            (Self::Date, _) => return Err("expected an ISO date (YYYY-MM-DD)"),
            (Self::Time, _) => return Err("expected ISO time (HH:MM:SS)"),
        }
        Ok(())
    }
}

pub(crate) enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    pub(crate) fn read(row: &SqliteRow, offset: usize) -> Result<Self, sqlx::Error> {
        let class: &str = row.try_get(offset + 1)?;
        match class {
            "null" => Ok(Self::Null),
            "integer" => row.try_get_unchecked(offset).map(Self::Integer),
            "real" => row.try_get_unchecked(offset).map(Self::Real),
            "text" => row.try_get_unchecked(offset).map(Self::Text),
            "blob" => row.try_get_unchecked(offset).map(Self::Blob),
            _ => Err(sqlx::Error::Protocol("unknown SQLite storage class".into())),
        }
    }

    fn literal(token: &str) -> Option<Self> {
        match token.to_ascii_uppercase().as_str() {
            "NULL" => Some(Self::Null),
            "TRUE" => Some(Self::Integer(1)),
            "FALSE" => Some(Self::Integer(0)),
            _ if token.starts_with('\'') => Some(Self::Text(unquote(token, '\'')?)),
            _ if token.starts_with("x'") || token.starts_with("X'") => Some(Self::Blob(
                hex::decode(token.get(2..)?.strip_suffix('\'')?).ok()?,
            )),
            _ if token.starts_with("0x") || token.starts_with("0X") => {
                u64::from_str_radix(token.get(2..)?, 16)
                    .ok()
                    .map(|n| Self::Integer(i64::from_ne_bytes(n.to_ne_bytes())))
            }
            _ => Self::number(token),
        }
    }

    fn number(token: &str) -> Option<Self> {
        if let Ok(n) = token.parse::<i64>() {
            return Some(Self::Integer(n));
        }
        if !token
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'))
        {
            return None;
        }
        let n: f64 = token.parse().ok()?;
        Some(Self::Real(n))
    }
}

fn sqlite_integer(value: f64) -> Option<i64> {
    // Decimal formatting avoids saturating a float just outside the i64 range.
    (value.is_finite() && value.fract() == 0.0)
        .then(|| format!("{value:.0}").parse().ok())
        .flatten()
}

fn valid_year(normalized: &str) -> bool {
    normalized.as_bytes().get(4) == Some(&b'-') && !normalized.starts_with("0000")
}

fn naive_time(s: &str) -> Result<NaiveTime, &'static str> {
    static ISO_TIME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,6}0*)?$")
            .expect("static ISO time pattern")
    });
    if !ISO_TIME.is_match(s) {
        return Err("expected ISO time (HH:MM:SS) with at most microsecond precision");
    }
    let time =
        NaiveTime::parse_from_str(s, "%H:%M:%S%.f").map_err(|_| "expected ISO time (HH:MM:SS)")?;
    if time.nanosecond() >= 1_000_000_000 || time.nanosecond() % 1_000 != 0 {
        return Err("time must have no leap second and at most microsecond precision");
    }
    Ok(time)
}

fn timestamp(value: Value) -> Result<NaiveDateTime, &'static str> {
    match value {
        Value::Integer(epoch) => DateTime::from_timestamp(epoch, 0)
            .map(|dt| dt.naive_utc())
            .ok_or("Unix timestamp is outside the supported range"),
        Value::Text(s) => {
            if let Some((date, time)) = s.split_once([' ', 'T']) {
                // Check precision before normalization can discard the source's leap second.
                let end = time.find(['Z', '+', '-']).unwrap_or(time.len());
                let clock = naive_time(&time[..end])?;
                if end == time.len() {
                    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d")
                        .map_err(|_| "expected an ISO timestamp")?;
                    return Ok(date.and_time(clock));
                }
                let normalized = s.replace(' ', "T");
                return DateTime::parse_from_rfc3339(&normalized)
                    .map(|dt| dt.with_timezone(&Utc).naive_utc())
                    .map_err(|_| "expected an ISO timestamp with an RFC 3339 offset");
            }
            Err("expected an ISO timestamp or Unix epoch seconds")
        }
        _ => Err("expected ISO timestamp text or integer Unix epoch seconds"),
    }
}

pub(crate) fn unquote(token: &str, quote: char) -> Option<String> {
    let body = token.strip_prefix(quote)?.strip_suffix(quote)?;
    Some(body.replace(&format!("{quote}{quote}"), &quote.to_string()))
}

pub(crate) fn quote_text(sql: &mut String, text: &str) -> Result<(), &'static str> {
    if text.contains('\0') {
        return Err("PostgreSQL text cannot contain a NUL byte");
    }
    sql.push_str("E'");
    for ch in text.chars() {
        match ch {
            '\'' => sql.push_str("''"),
            '\\' => sql.push_str("\\\\"),
            '\n' => sql.push_str("\\n"),
            '\r' => sql.push_str("\\r"),
            _ => sql.push(ch),
        }
    }
    sql.push('\'');
    Ok(())
}

pub(crate) fn append(sql: &mut String, value: impl std::fmt::Display) {
    write!(sql, "{value}").expect("writing to a String is infallible");
}

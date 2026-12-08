use std::sync::LazyLock;

use regex::Regex;

use crate::{convert::ConversionError, schema::Column, values::unquote};

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?sx)
        \s+ | --[^\n]* | /\*.*?\*/
        | [xX]?'(?:[^']|'')*' | "(?:[^"]|"")*" | `(?:[^`]|``)*` | \[[^\]]*\]
        | 0[xX][0-9a-fA-F]+ | (?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?
        | [\p{L}\p{N}_$]+ | (?:<>|!=|<=|>=|==) | .
        "#,
    )
    .expect("static SQLite token pattern")
});

pub(crate) fn tokens(sql: &str) -> Vec<&str> {
    TOKENS
        .find_iter(sql)
        .map(|m| m.as_str())
        .filter(|s| !s.trim().is_empty() && !s.starts_with("--") && !s.starts_with("/*"))
        .collect()
}

pub(crate) fn keyword(token: &str, expected: &str) -> bool {
    token.eq_ignore_ascii_case(expected)
}

pub(crate) fn name(token: &str) -> Option<String> {
    match token.chars().next()? {
        quote @ ('"' | '`') => unquote(token, quote),
        '[' => Some(token.strip_prefix('[')?.strip_suffix(']')?.to_owned()),
        ch if ch.is_alphabetic() || ch == '_' => Some(token.to_owned()),
        _ => None,
    }
}

pub(crate) fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn qualified(name: &str) -> String {
    format!("public.{}", ident(name))
}

pub(crate) fn validate_identifier(object: &str, identifier: &str) -> Result<(), ConversionError> {
    // PostgreSQL would truncate a longer identifier and could bind it to a different object.
    if identifier.is_empty() || identifier.len() > 63 || identifier.contains(['\n', '\r', '\0']) {
        return Err(ConversionError::unsupported(
            object,
            "identifier must be 1 to 63 UTF-8 bytes with no NUL or line break",
        ));
    }
    Ok(())
}

pub(crate) fn grouped<'a, 'b>(tokens: &mut &'a [&'b str]) -> Option<&'a [&'b str]> {
    let ["(", rest @ ..] = *tokens else {
        return None;
    };
    let mut depth = 1;
    for (i, &token) in rest.iter().enumerate() {
        match token {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            *tokens = &rest[i + 1..];
            return Some(&rest[..i]);
        }
    }
    None
}

pub(crate) fn predicate(
    table: &str,
    columns: &[Column],
    input: &[&str],
) -> Result<String, ConversionError> {
    let mut rest = input;
    let mut sql = String::new();
    let mut depth = 0usize;
    loop {
        while let ["(", tail @ ..] = rest {
            sql.push('(');
            rest = tail;
            depth += 1;
        }
        let [column_name, tail @ ..] = rest else {
            return Err(ConversionError::unsupported(
                table,
                "expected a column in predicate",
            ));
        };
        let column = name(column_name)
            .and_then(|name| columns.iter().find(|c| c.name.eq_ignore_ascii_case(&name)))
            .ok_or_else(|| {
                ConversionError::unsupported(table, "predicate must refer to a declared column")
            })?;
        rest = tail;
        sql.push_str(&condition(table, column, &mut rest)?);
        while let [")", tail @ ..] = rest {
            depth = depth
                .checked_sub(1)
                .ok_or_else(|| column.error(table, "unbalanced parentheses in predicate"))?;
            sql.push(')');
            rest = tail;
        }
        match rest {
            [] if depth == 0 => return Ok(sql),
            [op, tail @ ..] if keyword(op, "AND") || keyword(op, "OR") => {
                sql.push_str(if keyword(op, "AND") { " AND " } else { " OR " });
                rest = tail;
            }
            _ => return Err(column.error(table, "unsupported expression in predicate")),
        }
    }
}

fn condition(
    table: &str,
    column: &Column,
    tokens: &mut &[&str],
) -> Result<String, ConversionError> {
    use crate::values::Kind::{Date, Json, Time, Timestamp, TimestampTz};
    let mut sql = ident(&column.name);
    match *tokens {
        [is, not, null, rest @ ..]
            if keyword(is, "IS") && keyword(not, "NOT") && keyword(null, "NULL") =>
        {
            *tokens = rest;
            sql.push_str(" IS NOT NULL");
        }
        [is, null, rest @ ..] if keyword(is, "IS") && keyword(null, "NULL") => {
            *tokens = rest;
            sql.push_str(" IS NULL");
        }
        _ if matches!(column.kind, Date | Json | Time | Timestamp | TimestampTz) => {
            return Err(column.error(
                table,
                "predicate on this type only supports IS NULL or IS NOT NULL",
            ));
        }
        [
            op @ ("=" | "==" | "!=" | "<>" | "<" | ">" | "<=" | ">="),
            rest @ ..,
        ] => {
            *tokens = rest;
            sql.push(' ');
            sql.push_str(if *op == "==" { "=" } else { op });
            sql.push(' ');
            literal(table, column, tokens, &mut sql)?;
        }
        [op, rest @ ..] if keyword(op, "IN") => {
            *tokens = rest;
            let mut list = grouped(tokens)
                .ok_or_else(|| column.error(table, "IN requires a list of literals"))?;
            sql.push_str(" IN (");
            loop {
                literal(table, column, &mut list, &mut sql)?;
                match list {
                    [] => break,
                    [",", rest @ ..] => {
                        list = rest;
                        sql.push_str(", ");
                    }
                    _ => return Err(column.error(table, "IN requires a list of literals")),
                }
            }
            sql.push(')');
        }
        _ => return Err(column.error(table, "unsupported predicate operator")),
    }
    Ok(sql)
}

fn literal(
    table: &str,
    column: &Column,
    tokens: &mut &[&str],
    sql: &mut String,
) -> Result<(), ConversionError> {
    let count = if matches!(tokens.first(), Some(&("+" | "-"))) {
        2
    } else {
        1
    };
    let (value, rest) = tokens
        .split_at_checked(count)
        .ok_or_else(|| column.error(table, "missing predicate literal"))?;
    let value = column
        .kind
        .literal(value)
        .map_err(|why| column.error(table, why))?;
    column
        .kind
        .write(sql, value)
        .map_err(|why| column.error(table, why))?;
    *tokens = rest;
    Ok(())
}

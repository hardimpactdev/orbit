//! Reconstructs a restricted plain `pg_dump` as typed table definitions and rows.
//! Dump text is never submitted as SQL or run through a PostgreSQL shell.

use std::{collections::BTreeMap, iter::Peekable, str::Lines};

use crate::Failure;

const SETTINGS: &[&str] = &[
    "SET statement_timeout = 0;",
    "SET lock_timeout = 0;",
    "SET idle_in_transaction_session_timeout = 0;",
    "SET transaction_timeout = 0;",
    "SET client_encoding = 'UTF8';",
    "SET standard_conforming_strings = on;",
    "SELECT pg_catalog.set_config('search_path', '', false);",
    "SET check_function_bodies = false;",
    "SET xmloption = content;",
    "SET client_min_messages = warning;",
    "SET row_security = off;",
    "SET default_tablespace = '';",
    "SET default_table_access_method = heap;",
];

pub(crate) struct Table<'a> {
    pub(crate) columns: Vec<(&'a str, &'static str)>,
    pub(crate) values: Vec<Vec<Option<String>>>,
}

pub(crate) fn refused() -> Failure {
    Failure::new(
        "postgres.dump_unsupported",
        "the plain dump is outside the supported PostgreSQL shape",
    )
}

fn identifier(value: &str) -> bool {
    value.len() <= 63
        && value
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || *b == b'_')
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn columns<'a>(lines: &mut Peekable<Lines<'a>>) -> Option<Vec<(&'a str, &'static str)>> {
    let mut columns = Vec::new();
    loop {
        let line = lines.next()?.trim();
        let (column, data_type) = line.trim_end_matches(',').split_once(' ')?;
        let data_type = match data_type {
            "smallint" => "int2",
            "integer" => "int4",
            "bigint" => "int8",
            "boolean" => "bool",
            "text" => "text",
            "date" => "date",
            "timestamp without time zone" => "timestamp",
            _ => return None,
        };
        if !identifier(column)
            || columns.len() == 32
            || columns.iter().any(|(name, _)| *name == column)
        {
            return None;
        }
        columns.push((column, data_type));
        if !line.ends_with(',') {
            return (lines.next()? == ");").then_some(columns);
        }
    }
}

#[expect(clippy::option_option, reason = "Distinguish a malformed field from the explicit SQL NULL marker")]
fn copy_value(field: &str) -> Option<Option<String>> {
    if field == r"\N" {
        return Some(None);
    }
    let mut value = String::new();
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        value.push(match c {
            '\\' => match chars.next()? {
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                '\\' => '\\',
                _ => return None,
            },
            c => c,
        });
    }
    Some(Some(value))
}

fn read_copy(
    table: &mut Table<'_>,
    names: &str,
    lines: &mut Peekable<Lines<'_>>,
    rows: &mut usize,
) -> Option<()> {
    if !table.values.is_empty()
        || !names
            .split(", ")
            .eq(table.columns.iter().map(|(name, _)| *name))
    {
        return None;
    }
    table.values.resize_with(table.columns.len(), Vec::new);
    loop {
        let line = lines.next()?;
        if line == r"\." {
            return Some(());
        }
        *rows += 1;
        if *rows > 10_000 || line.split('\t').count() != table.columns.len() {
            return None;
        }
        for (field, values) in line.split('\t').zip(&mut table.values) {
            values.push(copy_value(field)?);
        }
    }
}

pub(crate) fn parse(text: &str) -> Result<BTreeMap<&str, Table<'_>>, Failure> {
    parse_dump(text).ok_or_else(refused)
}

fn parse_dump(text: &str) -> Option<BTreeMap<&str, Table<'_>>> {
    if text.contains('\0') || !text.starts_with("--\n-- PostgreSQL database dump\n--\n") {
        return None;
    }
    let mut tables = BTreeMap::new();
    let mut lines = text.lines().peekable();
    let mut wrapper = None;
    let mut closed = false;
    let mut body = false;
    let mut rows = 0;
    while let Some(line) = lines.next() {
        if line.is_empty() || line.starts_with("--") {
            continue;
        }
        if closed {
            return None;
        }
        if let Some(key) = line.strip_prefix(r"\restrict ") {
            if body
                || wrapper.is_some()
                || key.is_empty()
                || key.len() > 128
                || !key.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return None;
            }
            wrapper = Some(key);
            continue;
        }
        if let Some(key) = line.strip_prefix(r"\unrestrict ") {
            if wrapper != Some(key) {
                return None;
            }
            closed = true;
            continue;
        }
        body = true;
        if SETTINGS.contains(&line) {
            continue;
        }
        if let Some(name) = line
            .strip_prefix("CREATE TABLE public.")
            .and_then(|line| line.strip_suffix(" ("))
        {
            if !identifier(name) || tables.len() == 128 || tables.contains_key(name) {
                return None;
            }
            tables.insert(
                name,
                Table {
                    columns: columns(&mut lines)?,
                    values: Vec::new(),
                },
            );
        } else if let Some((name, names)) = line
            .strip_prefix("COPY public.")
            .and_then(|line| line.strip_suffix(") FROM stdin;"))
            .and_then(|line| line.split_once(" ("))
        {
            read_copy(tables.get_mut(name)?, names, &mut lines, &mut rows)?;
        } else {
            return None;
        }
    }
    (!tables.is_empty()
        && (wrapper.is_none() || closed)
        && tables.values().all(|t| !t.values.is_empty()))
    .then_some(tables)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = "--\n-- PostgreSQL database dump\n--\n\n\\restrict key\n\
         CREATE TABLE public.sample (\n    id integer,\n    label text\n);\n\
         COPY public.sample (id, label) FROM stdin;\n7\tfirst\\nline\n11\t\\N\n\\.\n\
         \\unrestrict key\n";

    #[test]
    fn typed_rows_preserve_copy_nulls_and_escaped_text() {
        let dump = parse(DUMP).unwrap();
        assert_eq!(dump["sample"].columns, [("id", "int4"), ("label", "text")]);
        assert_eq!(dump["sample"].values[1], [Some("first\nline".into()), None]);
    }

    #[test]
    fn refuses_commands_and_unsupported_schema_before_loading() {
        for dump in [
            DUMP.replace("id integer", "id integer DEFAULT pg_sleep(20)"),
            DUMP.replace("CREATE TABLE", "CREATE UNLOGGED TABLE"),
            DUMP.replace("FROM stdin", "FROM PROGRAM 'id'"),
            DUMP.replace("\\unrestrict key", "\\unrestrict other"),
            DUMP.replace("\\unrestrict key", "\\! id\n\\unrestrict key"),
            DUMP.replace("label text", "label attacker.text"),
            DUMP.replace("id, label", "label, id"),
            DUMP.replace("\\unrestrict key", "\\unrestrict key\nCREATE ROLE other;"),
            DUMP.replace("\\.\n", ""),
        ] {
            assert!(parse(&dump).is_err());
        }
    }
}

use std::io::{Cursor, Write as _};

use super::*;

/// Real output of `pg_dump --no-owner --no-acl` (postgres:18) and `mysqldump --routines --triggers` (mysql:8.4), the
/// fixture servers' images: COPY data, `$$` bodies, the restrict pair, triggers and a procedure under `DELIMITER ;;`,
/// `_binary` literals with bytes that are not UTF-8, and `sql_mode` changes mid-dump (one to `NO_BACKSLASH_ESCAPES`).
const PG18: &[u8] = include_bytes!("tests/dumps/pg18.sql");
const MY84: &[u8] = include_bytes!("tests/dumps/my84.sql");

fn splitter(dump: &[u8], dialect: Dialect) -> Splitter<Cursor<Vec<u8>>> {
    Splitter::new(
        Cursor::new(dump.to_vec()),
        dialect,
        1 << 20,
        "shop",
        Source::Plain,
    )
}

/// Every item with its copy data, as a loader sees it; MySQL's `sql_mode` follows each literal `SET sql_mode = '…'`.
fn split(dump: &[u8], dialect: Dialect) -> Result<Vec<(Item, Vec<u8>)>, Refusal> {
    let mut splitter = splitter(dump, dialect);
    let mut items = Vec::new();
    while let Some(item) = splitter.next_item()? {
        let mut data = Vec::new();
        if let Item::Copy { .. } = item {
            while let Some(chunk) = splitter.copy_data()? {
                data.extend_from_slice(&chunk);
            }
        }
        if let Item::Statement { sql, .. } = &item {
            if let Some((_, mode)) = sql.split_once("sql_mode              = '") {
                let mode = mode.split('\'').next().unwrap_or_default();
                splitter.set_mysql_escapes(if mode.contains("NO_BACKSLASH_ESCAPES") {
                    Escapes::Plain
                } else {
                    Escapes::Backslash
                });
            }
        }
        items.push((item, data));
    }
    Ok(items)
}

fn sql(item: &Item) -> &str {
    match item {
        Item::Statement { sql, .. } | Item::Copy { sql, .. } => sql,
    }
}

fn refusal(dump: &str, dialect: Dialect) -> Refusal {
    split(dump.as_bytes(), dialect).expect_err("the dump is refused")
}

#[test]
fn a_real_pg_dump_splits_into_its_statements_and_copy_data() {
    let items = split(PG18, Dialect::Pg).expect("pg_dump 18 output splits");
    let texts: Vec<&str> = items.iter().map(|(item, _)| sql(item)).collect();
    assert!(
        texts
            .iter()
            .all(|text| !text.starts_with('\\') && !text.contains("restrict")),
        "the restrict pair is dropped"
    );
    assert_eq!(texts[0], "SET statement_timeout = 0");
    assert!(texts.contains(&"SELECT pg_catalog.set_config('search_path', '', false)"));
    let tagged = texts
        .iter()
        .find(|text| text.starts_with("CREATE FUNCTION public.tagged"))
        .expect("tagged");
    assert!(
        tagged.ends_with("$_$ SELECT 'tag:' || x || $q$;$q$ $_$"),
        "{tagged}"
    );
    let touch = texts
        .iter()
        .find(|text| text.starts_with("CREATE FUNCTION public.touch"))
        .expect("touch");
    assert!(
        touch.contains("'none; really');") && touch.ends_with("$$"),
        "{touch}"
    );
    assert!(texts.contains(&"COMMENT ON TABLE public.items IS 'Items; with a semicolon'"));
    let copies: Vec<_> = items
        .iter()
        .filter(|(item, _)| matches!(item, Item::Copy { .. }))
        .collect();
    assert_eq!(copies.len(), 2);
    assert_eq!(
        sql(&copies[0].0),
        "COPY public.items (id, name, note, price, data, made, tags) FROM stdin"
    );
    let data = String::from_utf8(copies[0].1.clone()).expect("copy text");
    assert_eq!(data.lines().count(), 4);
    assert!(
        data.contains("\ttab\\there\\nnewline and \\\\ backslash\t")
            && data.contains("a;b; -- not a comment")
    );
    assert_eq!(copies[1].1, b"1\t1\t2\n2\t2\t5\n");
    assert_eq!(copies[0].0.line(), 139);
    assert!(texts
        .last()
        .expect("last")
        .starts_with("ALTER TABLE ONLY public.orders"));
    assert!(texts
        .iter()
        .all(|text| !text.trim().is_empty() && !text.starts_with("--")));
}

#[test]
fn a_real_mysqldump_splits_with_its_delimiters_binary_literals_and_sql_modes() {
    let items = split(MY84, Dialect::My).expect("mysqldump 8.4 output splits");
    let texts: Vec<&str> = items.iter().map(|(item, _)| sql(item)).collect();
    assert!(texts
        .iter()
        .all(|text| !text.to_ascii_uppercase().starts_with("DELIMITER")));
    let insert = texts
        .iter()
        .find(|text| text.starts_with("INSERT INTO `items`"))
        .expect("items insert");
    assert!(insert.contains("_binary X'00FF10'"), "{insert}");
    assert!(insert.contains("_binary X'DEADBEEF27225C00'"), "{insert}");
    assert!(
        insert.contains("'it\\'s \\\"quoted\\\"'"),
        "text literals stay as written: {insert}"
    );
    assert!(
        insert.contains("_binary ';;'"),
        "a UTF-8 binary literal stays as written: {insert}"
    );
    let trigger = texts
        .iter()
        .find(|text| text.contains("TRIGGER `items_touch`"))
        .expect("trigger");
    assert!(
        trigger.contains("SET NEW.note = 'none; really'; END IF;")
            && trigger.trim_end().ends_with("END */"),
        "{trigger}"
    );
    let escaped = texts
        .iter()
        .find(|text| text.contains("TRIGGER `orders_touch`"))
        .expect("orders trigger");
    assert!(escaped.contains("LENGTH('a\\b')"), "{escaped}");
    let procedure = texts
        .iter()
        .find(|text| text.contains("PROCEDURE `total`(OUT n int)"))
        .expect("procedure");
    assert!(
        procedure.contains("-- ; inside") && procedure.trim_end().ends_with("END"),
        "{procedure}"
    );
    assert!(texts
        .iter()
        .any(|text| text.starts_with("/*!50003 SET sql_mode              = @saved_sql_mode */")));
    assert!(items
        .iter()
        .all(|(item, _)| matches!(item, Item::Statement { .. })));
}

#[test]
fn a_gzipped_dump_reads_the_same_and_a_corrupt_one_refuses() {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(PG18).expect("gzip");
    let gzipped = encoder.finish().expect("gzip");
    let read = |bytes: Vec<u8>| {
        let decoder =
            std::io::BufReader::new(flate2::read::MultiGzDecoder::new(Cursor::new(bytes)));
        let mut splitter = Splitter::new(decoder, Dialect::Pg, 1 << 20, "shop", Source::Gzip);
        let mut count = 0;
        while let Some(item) = splitter.next_item()? {
            if let Item::Copy { .. } = item {
                while splitter.copy_data()?.is_some() {}
            }
            count += 1;
        }
        Ok::<_, Refusal>(count)
    };
    assert_eq!(
        read(gzipped.clone()),
        Ok(split(PG18, Dialect::Pg).expect("plain").len())
    );
    let mut corrupt = gzipped;
    let middle = corrupt.len() / 2;
    corrupt[middle] ^= 0xff;
    corrupt.truncate(corrupt.len() - 4);
    assert_eq!(
        read(corrupt).map_err(|refusal| refusal.message()),
        Err("gzip failed".to_owned())
    );
}

#[test]
fn postgres_literals_follow_the_client_rules() {
    let items = split(
        b"SELECT E'it\\'s; here', 'plain\\';\nSET standard_conforming_strings = off;\nSELECT 'a\\'b;c';\n\
          SET standard_conforming_strings = on;\nSELECT $1, \"semi;colon\" /* a /* nested; */ comment */ FROM x;\n\
          -- only a comment;\n;\nSELECT 1",
        Dialect::Pg,
    )
    .expect("splits");
    let texts: Vec<&str> = items.iter().map(|(item, _)| sql(item)).collect();
    assert_eq!(
        texts,
        [
            "SELECT E'it\\'s; here', 'plain\\'",
            "SET standard_conforming_strings = off",
            "SELECT 'a\\'b;c'",
            "SET standard_conforming_strings = on",
            "SELECT $1, \"semi;colon\" /* a /* nested; */ comment */ FROM x",
            "SELECT 1",
        ]
    );
    assert_eq!(items[4].0.line(), 5);
}

#[test]
fn mysql_follows_its_sql_mode_and_delimiter() {
    let mut splitter = splitter(b"SELECT 'a\\';b';\nSELECT 'c\\';\nSELECT `x``;y`; # c;\nDELIMITER $$\nSELECT 1; SELECT 2$$\n", Dialect::My);
    let first = splitter.next_item().expect("first").expect("item");
    assert_eq!(sql(&first), "SELECT 'a\\';b'");
    splitter.set_mysql_escapes(Escapes::Plain);
    assert_eq!(
        sql(&splitter.next_item().expect("second").expect("item")),
        "SELECT 'c\\'"
    );
    assert_eq!(
        sql(&splitter.next_item().expect("third").expect("item")),
        "SELECT `x``;y`"
    );
    assert_eq!(
        sql(&splitter.next_item().expect("fourth").expect("item")),
        "SELECT 1; SELECT 2"
    );
    assert_eq!(splitter.next_item(), Ok(None));
}

#[test]
fn client_commands_and_unsafe_shapes_are_refused_with_their_line() {
    let cases: &[(&str, Dialect, &str, u64)] = &[
        ("SELECT 1;\n\\! id\n", Dialect::Pg, "meta command", 2),
        ("SELECT 1 \\g\n", Dialect::Pg, "meta command", 1),
        (
            "\\copy t from '/etc/passwd'\n",
            Dialect::Pg,
            "meta command",
            1,
        ),
        (
            "\\restrict abc\n\\restrict def\n",
            Dialect::Pg,
            "meta command",
            2,
        ),
        (
            "\\restrict abc\nSELECT 1;\n\\unrestrict xyz\n",
            Dialect::Pg,
            "meta command",
            3,
        ),
        (
            "SELECT 1;\n\\restrict late\n",
            Dialect::Pg,
            "meta command",
            2,
        ),
        ("BEGIN;\n", Dialect::Pg, "transaction control", 1),
        (
            "SELECT 1;\n  commit;\n",
            Dialect::Pg,
            "transaction control",
            2,
        ),
        (
            "PREPARE TRANSACTION 'x';\n",
            Dialect::Pg,
            "transaction control",
            1,
        ),
        ("COPY t TO STDOUT;\n", Dialect::Pg, "copy not from stdin", 1),
        (
            "COPY t FROM PROGRAM 'id';\n",
            Dialect::Pg,
            "copy not from stdin",
            1,
        ),
        (
            "COPY t FROM '/etc/passwd';\n",
            Dialect::Pg,
            "copy not from stdin",
            1,
        ),
        (
            "SET client_encoding = 'LATIN1';\n",
            Dialect::Pg,
            "client encoding",
            1,
        ),
        (
            "COPY t FROM stdin;\n1\n",
            Dialect::Pg,
            "unterminated copy",
            2,
        ),
        ("SELECT 'open\n", Dialect::Pg, "unterminated text", 1),
        ("\\! id\n", Dialect::My, "client command", 1),
        ("SELECT 1;\nsystem id;\n", Dialect::My, "client command", 2),
        ("source /etc/passwd;\n", Dialect::My, "client command", 1),
        ("SELECT 1\\G\n", Dialect::My, "client command", 1),
        ("USE other;\n", Dialect::My, "other database", 1),
        ("USE `sho``p`;\n", Dialect::My, "other database", 1),
        ("SELECT `open;\n", Dialect::My, "unterminated text", 1),
    ];
    for (dump, dialect, kind, line) in cases {
        let found = refusal(dump, *dialect);
        assert_eq!((found.kind, found.line), (*kind, *line), "{dump:?}");
        let message = found.message();
        assert!(
            message.len() <= 64
                && message
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" ()".contains(&b)),
            "{message}"
        );
    }
    let used = split(b"USE `shop`;\nUSE shop;\n", Dialect::My).expect("the recorded database");
    assert_eq!(used.len(), 2);
}

#[test]
fn binary_literals_become_hex_and_other_bytes_refuse() {
    let mut dump = b"INSERT INTO t VALUES (_binary '\xff\\'\\\\\\0x', 'ok');".to_vec();
    let items = split(&dump, Dialect::My).expect("binary literal");
    assert_eq!(
        sql(&items[0].0),
        "INSERT INTO t VALUES (_binary X'FF275C0078', 'ok')"
    );
    dump = b"INSERT INTO t VALUES ('\xff');".to_vec();
    assert_eq!(
        split(&dump, Dialect::My).expect_err("text").kind,
        "text not UTF8"
    );
    dump = b"SELECT '\xff';".to_vec();
    assert_eq!(
        split(&dump, Dialect::Pg).expect_err("text").kind,
        "text not UTF8"
    );
    let mut plain = Splitter::new(
        Cursor::new(b"SELECT _binary '\xff\\';".to_vec()),
        Dialect::My,
        1 << 20,
        "shop",
        Source::Plain,
    );
    plain.set_mysql_escapes(Escapes::Plain);
    assert_eq!(
        sql(&plain.next_item().expect("item").expect("item")),
        "SELECT _binary X'FF5C'"
    );
}

#[test]
fn a_statement_over_the_cap_refuses() {
    let mut splitter = Splitter::new(
        Cursor::new(b"SELECT 'xxxxxxxxxxxxxxxxxxxxxxxx';".to_vec()),
        Dialect::My,
        16,
        "shop",
        Source::Plain,
    );
    assert_eq!(
        splitter.next_item().expect_err("too long").kind,
        "statement too long"
    );
}

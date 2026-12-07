use std::io::{BufRead, Cursor, Read, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// Real output of `pg_dump --no-owner --no-acl` (postgres:18): COPY data, `$$` bodies and the restrict pair.
const PG18: &[u8] = include_bytes!("testdata/pg18.sql");

/// Every item with its copy data, as a loader sees it.
fn split(dump: &[u8]) -> Result<Vec<(Item, Vec<u8>)>, Refusal> {
    let mut splitter = Splitter::new(Cursor::new(dump.to_vec()), 1 << 20, Source::Plain);
    let mut items = Vec::new();
    while let Some(item) = splitter.next_item()? {
        let mut data = Vec::new();
        if let Item::Copy { .. } = item {
            while let Some(chunk) = splitter.copy_data()? {
                data.extend_from_slice(&chunk);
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

fn refusal(dump: &str) -> Refusal {
    split(dump.as_bytes()).expect_err("the dump is refused")
}

#[test]
fn a_real_pg_dump_splits_into_its_statements_and_copy_data() {
    let items = split(PG18).expect("pg_dump 18 output splits");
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
    assert!(
        texts
            .last()
            .expect("last")
            .starts_with("ALTER TABLE ONLY public.orders")
    );
    assert!(
        texts
            .iter()
            .all(|text| !text.trim().is_empty() && !text.starts_with("--"))
    );
}

#[test]
fn a_gzipped_dump_reads_the_same_and_a_corrupt_one_refuses() {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(PG18).expect("gzip");
    let gzipped = encoder.finish().expect("gzip");
    let read = |bytes: Vec<u8>| {
        let decoder =
            std::io::BufReader::new(flate2::read::MultiGzDecoder::new(Cursor::new(bytes)));
        let mut splitter = Splitter::new(decoder, 1 << 20, Source::Gzip);
        let mut count = 0;
        while let Some(item) = splitter.next_item()? {
            if let Item::Copy { .. } = item {
                while splitter.copy_data()?.is_some() {}
            }
            count += 1;
        }
        Ok::<_, Refusal>(count)
    };
    assert_eq!(read(gzipped.clone()), Ok(split(PG18).expect("plain").len()));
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
fn client_commands_and_unsafe_shapes_are_refused_with_their_line() {
    let cases: &[(&str, &str, u64)] = &[
        ("SELECT 1;\n\\! id\n", "meta command", 2),
        ("SELECT 1 \\g\n", "meta command", 1),
        ("\\copy t from '/etc/passwd'\n", "meta command", 1),
        ("\\restrict abc\n\\restrict def\n", "meta command", 2),
        (
            "\\restrict abc\nSELECT 1;\n\\unrestrict xyz\n",
            "meta command",
            3,
        ),
        ("SELECT 1;\n\\restrict late\n", "meta command", 2),
        ("BEGIN;\n", "transaction control", 1),
        ("SELECT 1;\n  commit;\n", "transaction control", 2),
        ("PREPARE TRANSACTION 'x';\n", "transaction control", 1),
        ("COPY t TO STDOUT;\n", "copy not from stdin", 1),
        ("COPY t FROM PROGRAM 'id';\n", "copy not from stdin", 1),
        ("COPY t FROM '/etc/passwd';\n", "copy not from stdin", 1),
        ("SET client_encoding = 'LATIN1';\n", "client encoding", 1),
        ("COPY t FROM stdin;\n1\n", "unterminated copy", 2),
        ("SELECT 'open\n", "unterminated text", 1),
    ];
    for (dump, kind, line) in cases {
        let found = refusal(dump);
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
}

#[test]
fn text_that_is_not_utf8_refuses() {
    assert_eq!(
        split(b"SELECT '\xff';").expect_err("text").kind,
        "text not UTF8"
    );
}

#[test]
fn a_statement_over_the_cap_refuses() {
    let mut splitter = Splitter::new(
        Cursor::new(b"SELECT 'xxxxxxxxxxxxxxxxxxxxxxxx';".to_vec()),
        16,
        Source::Plain,
    );
    assert_eq!(
        splitter.next_item().expect_err("too long").kind,
        "statement too long"
    );
}

/// Counts bytes the splitter consumes. `fill_buf` exposes the unread tail, and only `consume` advances the count, so a
/// bounded `read_until` cannot hide a full-line read.
struct Budget {
    data: Vec<u8>,
    pos: Arc<AtomicUsize>,
}

impl Read for Budget {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let pos = self.pos.load(Ordering::Relaxed);
        let n = (self.data.len() - pos).min(buf.len());
        buf[..n].copy_from_slice(&self.data[pos..pos + n]);
        self.pos.store(pos + n, Ordering::Relaxed);
        Ok(n)
    }
}

impl BufRead for Budget {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        let pos = self.pos.load(Ordering::Relaxed);
        Ok(&self.data[pos..])
    }

    fn consume(&mut self, amt: usize) {
        self.pos.fetch_add(amt, Ordering::Relaxed);
    }
}

#[test]
fn a_line_exactly_at_the_cap_passes() {
    let cap = 64;
    let mut splitter = Splitter::new(Cursor::new(vec![b'a'; cap]), cap, Source::Plain);
    assert_eq!(
        sql(&splitter.next_item().expect("eof").expect("statement")),
        "a".repeat(cap)
    );
    assert_eq!(splitter.next_item(), Ok(None));

    let mut line = vec![b'b'; cap];
    line.extend_from_slice(b";\n");
    let mut splitter = Splitter::new(Cursor::new(line), cap, Source::Plain);
    assert_eq!(
        sql(&splitter.next_item().expect("semicolon").expect("statement")),
        "b".repeat(cap)
    );
    assert_eq!(splitter.next_item(), Ok(None));
}

#[test]
fn a_line_one_byte_over_the_cap_refuses_without_buffering_the_rest() {
    let cap = 32;
    let mut data = vec![b'a'; cap + 1];
    let tail = 64 * 1024;
    data.extend(vec![b'b'; tail]);
    let total = data.len();
    let pos = Arc::new(AtomicUsize::new(0));
    let mut splitter = Splitter::new(
        Budget {
            data,
            pos: Arc::clone(&pos),
        },
        cap,
        Source::Plain,
    );
    let refusal = splitter.next_item().expect_err("too long");
    assert_eq!((refusal.kind, refusal.line), ("statement too long", 1));
    let read = pos.load(Ordering::Relaxed);
    assert_eq!(read, super::line_limit(cap));
    assert!(read < total, "read {read} of {total}");
}

#[test]
fn a_statement_split_across_lines_assembles() {
    let cap = 64;
    let mut splitter = Splitter::new(
        Cursor::new(b"SELECT 'hel\nlo',\n  1;\n".to_vec()),
        cap,
        Source::Plain,
    );
    assert_eq!(
        sql(&splitter.next_item().expect("split").expect("statement")),
        "SELECT 'hel\nlo',\n  1"
    );
    assert_eq!(splitter.next_item(), Ok(None));

    // Each line is under the line bound. The assembled statement still hits the cap.
    let mut over = b"SELECT ".to_vec();
    over.extend(std::iter::repeat_n(b'z', 40));
    over.push(b'\n');
    over.extend(std::iter::repeat_n(b'y', 40));
    over.extend_from_slice(b";\n");
    let mut splitter = Splitter::new(Cursor::new(over), 50, Source::Plain);
    assert_eq!(
        splitter.next_item().expect_err("assembled").kind,
        "statement too long"
    );
}

#[test]
fn a_copy_row_longer_than_the_statement_cap_is_kept() {
    let cap = 64;
    let mut dump = b"COPY t FROM stdin;\n".to_vec();
    let row = vec![b'x'; super::line_limit(cap) + 40];
    dump.extend_from_slice(&row);
    dump.extend_from_slice(b"\n\\.\n");
    let mut splitter = Splitter::new(Cursor::new(dump), cap, Source::Plain);
    assert_eq!(
        sql(&splitter.next_item().expect("copy").expect("item")),
        "COPY t FROM stdin"
    );
    let mut data = Vec::new();
    while let Some(chunk) = splitter.copy_data().expect("row") {
        data.extend_from_slice(&chunk);
    }
    assert!(data.windows(row.len()).any(|window| window == row));
}

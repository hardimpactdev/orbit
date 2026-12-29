//! The dotenv editor: applies key changes to the bytes of one dotenv file the caller read, as phpdotenv reads it.

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

static KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,254}$").expect("a valid pattern"));

/// The UTF-8 BOM phpdotenv strips from the first line before it reads a name.
const BOM: &[u8] = &[0xef, 0xbb, 0xbf];

/// One key and its line text after `=`, as written (quoted where phpdotenv needs quotes). The value may be a secret.
#[derive(Debug, Clone, Deserialize)]
pub struct Pair {
    /// The key name.
    pub key: String,
    /// The text after `=`.
    pub value: String,
}

/// The lines to remove by key, in the order of their first one, and whether the key is set as well.
struct Former<'a>(Vec<(&'a str, Vec<&'a str>, bool)>);

impl<'a> Former<'a> {
    fn of(set: &[Pair], remove: &'a [Written]) -> Self {
        let mut keys: Vec<(&str, Vec<&str>, bool)> = Vec::new();
        for w in remove {
            if let Some((_, fingerprints, _)) = keys.iter_mut().find(|(key, ..)| *key == w.key) {
                fingerprints.push(&w.fingerprint);
            } else {
                let set = set.iter().any(|pair| pair.key == w.key);
                keys.push((&w.key, vec![&w.fingerprint], set));
            }
        }
        Self(keys)
    }

    /// The keys whose lines go without another one in their place.
    fn gone(&self) -> impl Iterator<Item = (&'a str, &[&'a str])> {
        let gone = self.0.iter().filter(|(.., set)| !set);
        gone.map(|(key, fingerprints, _)| (*key, fingerprints.as_slice()))
    }

    fn lines(&self, pair: &Pair) -> Option<&[&'a str]> {
        let mut keys = self.0.iter();
        let found = keys.find(|(key, ..)| *key == pair.key);
        found.map(|(_, fingerprints, _)| fingerprints.as_slice())
    }

    /// Whether `pair` may replace only the lines named for its key.
    fn limits(&self, pair: &Pair) -> bool {
        self.lines(pair).is_some()
    }

    /// Whether the assignment on `lines` at `span` may get the value of `pair`.
    fn replaces(&self, pair: &Pair, lines: &[Vec<u8>], span: &Span) -> bool {
        self.lines(pair)
            .is_none_or(|former| is_any(lines, span, former))
    }
}

/// Whether the assignment on `lines` at `span` is one line with one of the `fingerprints`.
fn is_any(lines: &[Vec<u8>], span: &Span, fingerprints: &[&str]) -> bool {
    let digest = crate::sha256(line_text(&lines[span.start], span.start));
    let mut fingerprints = fingerprints.iter();
    span.start == span.end && fingerprints.any(|own| digest.eq_ignore_ascii_case(own))
}

/// A line Orbit wrote that must go: its key and the SHA-256 hex of `KEY=value` as written, so no value travels for it.
#[derive(Debug, Clone, Deserialize)]
pub struct Written {
    /// The key name.
    pub key: String,
    /// SHA-256 hex of the line `KEY=value`.
    pub fingerprint: String,
}

/// What [`dotenv_edit`] did, by key name; never a value.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Report {
    /// Keys whose existing line got the new value.
    pub written: Vec<String>,
    /// Keys added at the end.
    pub added: Vec<String>,
    /// Keys left as they were: a `${...}` reference, or a line Orbit did not write.
    pub kept: Vec<String>,
    /// Keys whose line already held the value.
    pub unchanged: Vec<String>,
    /// Keys whose line Orbit wrote went.
    pub removed: Vec<String>,
}

/// One assignment's first and last line, as phpdotenv groups a multiline value into one entry.
struct Span {
    start: usize,
    end: usize,
}

/// A multiline value that has opened and not yet closed.
struct Opened {
    index: usize,
    line: Vec<u8>,
}

/// How many unescaped quotes close a value: the opening line needs a second quote, a later line needs one.
#[derive(Clone, Copy)]
enum QuoteScan {
    Opening,
    Later,
}

/// Checks the shape of a [`dotenv_edit`]: valid key names, no key set twice, no line to remove named twice, no line break in a
/// value, and SHA-256 hex fingerprints. One key can come with several fingerprints: a change that failed on its way leaves more
/// than one value that Orbit may have written. The error names keys, never a value.
///
/// # Errors
///
/// The first shape the edit breaks.
pub fn dotenv_check(set: &[Pair], remove: &[Written]) -> Result<(), String> {
    let twice = |key: &str| Err(format!("key {key} is named twice"));
    let mut keys = std::collections::BTreeSet::new();
    let mut lines = std::collections::BTreeSet::new();
    for key in set
        .iter()
        .map(|p| &p.key)
        .chain(remove.iter().map(|w| &w.key))
    {
        if !KEY.is_match(key) {
            return Err(format!("{key:?} is not a key name"));
        }
    }
    for pair in set {
        if !keys.insert(&pair.key) {
            return twice(&pair.key);
        }
    }
    for written in remove {
        let line = (&written.key, written.fingerprint.to_ascii_lowercase());
        if !lines.insert(line) {
            return twice(&written.key);
        }
    }
    if set.iter().any(|p| p.value.contains(['\n', '\r', '\0'])) {
        return Err("a value holds a line break".into());
    }
    if remove
        .iter()
        .any(|w| w.fingerprint.len() != 64 || !w.fingerprint.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("a fingerprint is not SHA-256 hex".into());
    }
    Ok(())
}

/// Applies `set` with the guest editor, then removes each line `remove` names, to a dotenv file's bytes. Only a single-line
/// assignment whose text (without its CR and the BOM) has the named fingerprint goes; a changed line stays as `kept`. A key in
/// both takes its value only in place of a line that `remove` names: any other line stays, and a missing one is not added. An
/// agent from before that refuses such an edit, so it never writes the value over somebody's own.
/// Answers the new bytes, or `None` when every byte already matches, and what happened to each key. The caller reads and
/// writes the file; call [`dotenv_check`] first.
///
/// # Errors
///
/// A bare carriage return, an unclosed multiline value, or a multiline value of a key to set.
pub fn dotenv_edit(
    data: &[u8],
    set: &[Pair],
    remove: &[Written],
) -> Result<(Option<Vec<u8>>, Report), String> {
    let mut report = Report::default();
    let lines = split(data);
    let found = assignments(&lines)?;
    let former = Former::of(set, remove);
    for pair in set {
        match found.get(pair.key.as_bytes()) {
            None if former.limits(pair) => report.kept.push(pair.key.clone()),
            None => report.added.push(pair.key.clone()),
            Some(spans) if spans.iter().any(|span| referenced(&lines, span)) => {
                report.kept.push(pair.key.clone());
            }
            Some(spans) => {
                let wanted = format!("{}={}", pair.key, pair.value);
                let has =
                    |span: &Span| line_text(&lines[span.start], span.start) == wanted.as_bytes();
                let mut others = spans.iter().filter(|span| !has(span)).peekable();
                if others.peek().is_none() {
                    report.unchanged.push(pair.key.clone());
                } else if !others.any(|span| former.replaces(pair, &lines, span)) {
                    report.kept.push(pair.key.clone());
                } else {
                    report.written.push(pair.key.clone());
                }
            }
        }
    }
    let after_set = edited(data, set, &former)?;
    let base = after_set.as_deref().unwrap_or(data);
    let after_remove = without(base, &former, &mut report)?;
    let out = after_remove.or(after_set);
    Ok((out.filter(|bytes| bytes != data), report))
}

/// Lists old assignment names for a replacement report without treating value lines as names.
/// An unparseable file has no reportable names.
pub fn dotenv_keys(data: &[u8]) -> Vec<String> {
    if bare_cr(data) {
        return Vec::new();
    }
    assignments(&split(data))
        .unwrap_or_default()
        .into_keys()
        .filter(|key| {
            !key.is_empty()
                && key
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
        })
        .filter_map(|key| String::from_utf8(key).ok())
        .collect()
}

/// The line's text without its CR and, on the first line, without the BOM.
fn line_text(line: &[u8], index: usize) -> &[u8] {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if index == 0 {
        line.strip_prefix(BOM).unwrap_or(line)
    } else {
        line
    }
}

fn split(data: &[u8]) -> Vec<Vec<u8>> {
    data.split(|byte| *byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect()
}

fn join(lines: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
    }
    out
}

/// The file without each assignment line that has one of the fingerprints `former` names for its key, unless the key is set. A line someone changed,
/// a multiline value and a `${...}` reference stay (`kept`). `None` when no line went.
fn without(
    data: &[u8],
    former: &Former<'_>,
    report: &mut Report,
) -> Result<Option<Vec<u8>>, String> {
    if former.gone().next().is_none() {
        return Ok(None);
    }
    if bare_cr(data) {
        return Err("line endings".to_owned());
    }
    let lines = split(data);
    let found = assignments(&lines)?;
    let mut drop = std::collections::BTreeSet::new();
    for (key, fingerprints) in former.gone() {
        let Some(spans) = found.get(key.as_bytes()) else {
            continue;
        };
        let mut went = false;
        let mut stayed = false;
        for span in spans {
            if is_any(&lines, span, fingerprints) {
                drop.insert(span.start);
                went = true;
            } else {
                stayed = true;
            }
        }
        if went {
            report.removed.push(key.to_owned());
        }
        if stayed {
            report.kept.push(key.to_owned());
        }
    }
    if drop.is_empty() {
        return Ok(None);
    }
    let mut kept: Vec<Vec<u8>> = lines
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !drop.contains(index))
        .map(|(_, line)| line)
        .collect();
    // A dropped first line takes the BOM along; the new first line gets it back.
    if drop.contains(&0) && data.starts_with(BOM) {
        if let Some(first) = kept.first_mut() {
            first.splice(0..0, BOM.iter().copied());
        }
    }
    Ok(Some(join(&kept)))
}

/// The guest file with the order's keys applied, or `None` when every byte already matches. An existing assignment whose
/// text holds an unescaped `${` stays, and so does one that `former` does not name for a key it limits. Every ordinary duplicate is
/// replaced. Every byte that is not one of those lines stays,
/// including its line ending. A bare carriage return, an unclosed multiline value, or a multiline value of a named key fails.
fn edited(data: &[u8], values: &[Pair], former: &Former<'_>) -> Result<Option<Vec<u8>>, String> {
    if bare_cr(data) {
        return Err("line endings".to_owned());
    }
    let mut lines = split(data);
    let found = assignments(&lines)?;
    let mut order: Vec<&Pair> = values.iter().collect();
    order.sort_by(|one, other| one.key.cmp(&other.key));
    let mut appended = Vec::new();
    for pair in order {
        let rendered = format!("{}={}", pair.key, pair.value).into_bytes();
        let Some(spans) = found.get(pair.key.as_bytes()) else {
            if !former.limits(pair) {
                appended.push(rendered);
            }
            continue;
        };
        if spans.iter().any(|span| referenced(&lines, span)) {
            continue;
        }
        let spans: Vec<&Span> = spans
            .iter()
            .filter(|span| former.replaces(pair, &lines, span))
            .collect();
        if let Some(span) = spans.iter().find(|span| span.start != span.end) {
            return Err(format!("line {}", span.start + 1));
        }
        for span in spans {
            let mut next = Vec::new();
            if span.start == 0 && lines[0].starts_with(BOM) {
                next.extend_from_slice(BOM);
            }
            next.extend_from_slice(&rendered);
            if lines[span.start].ends_with(b"\r") {
                next.push(b'\r');
            }
            if lines[span.start] != next {
                lines[span.start] = next;
            }
        }
    }
    if !appended.is_empty() {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(Vec::new());
        }
        lines.pop();
        lines.append(&mut appended);
        lines.push(Vec::new());
    }
    let out = join(&lines);
    Ok((out != data).then_some(out))
}

/// A carriage return that is not the start of a CRLF pair: this editor accepts LF and CRLF files only.
fn bare_cr(data: &[u8]) -> bool {
    data.iter()
        .enumerate()
        .any(|(index, byte)| *byte == b'\r' && data.get(index + 1) != Some(&b'\n'))
}

/// Whether the assignment's own bytes hold an unescaped `${`.
fn referenced(lines: &[Vec<u8>], span: &Span) -> bool {
    let mut joined = Vec::new();
    for (offset, index) in (span.start..=span.end).enumerate() {
        if offset > 0 {
            joined.push(b'\n');
        }
        joined.extend_from_slice(&lines[index]);
    }
    joined.windows(2).enumerate().any(|(index, pair)| {
        pair == b"${"
            && joined[..index]
                .iter()
                .rev()
                .take_while(|&&byte| byte == b'\\')
                .count()
                .is_multiple_of(2)
    })
}

/// Each key's assignment spans. An unclosed multiline value fails with its opening line.
fn assignments(
    lines: &[Vec<u8>],
) -> Result<std::collections::BTreeMap<Vec<u8>, Vec<Span>>, String> {
    let mut found: std::collections::BTreeMap<Vec<u8>, Vec<Span>> =
        std::collections::BTreeMap::new();
    let mut opened: Option<Opened> = None;
    for (index, raw) in lines.iter().enumerate() {
        let mut line = raw.strip_suffix(b"\r").unwrap_or(raw).to_vec();
        if index == 0 && line.starts_with(BOM) {
            line.drain(..BOM.len());
        }
        if opened.is_none() && opens_multiline(&line) {
            opened = Some(Opened { index, line });
            continue;
        }
        let start = if let Some(open) = &opened {
            if !closes_quotes(&line, QuoteScan::Later) {
                continue;
            }
            let start = open.index;
            line.clone_from(&open.line);
            opened = None;
            start
        } else {
            index
        };
        if blank_or_comment(&line) {
            continue;
        }
        if let Some(name) = entry_name(&line) {
            found
                .entry(name)
                .or_default()
                .push(Span { start, end: index });
        }
    }
    if let Some(open) = opened {
        return Err(format!("line {}", open.index + 1));
    }
    Ok(found)
}

/// phpdotenv's multiline start: a `="` before any `#`, not closed on this line.
fn opens_multiline(line: &[u8]) -> bool {
    let Some(pos) = line.windows(2).position(|pair| pair == b"=\"") else {
        return false;
    };
    if line
        .iter()
        .position(|byte| *byte == b'#')
        .is_some_and(|hash| hash < pos)
    {
        return false;
    }
    !closes_quotes(line, QuoteScan::Opening)
}

/// phpdotenv's quote count, after backslash pairs are removed: an opening line closes only with a second quote.
fn closes_quotes(line: &[u8], scan: QuoteScan) -> bool {
    let mut stripped = Vec::with_capacity(line.len());
    let mut index = 0;
    while index < line.len() {
        if index + 1 < line.len() && line[index] == b'\\' && line[index + 1] == b'\\' {
            index += 2;
            continue;
        }
        stripped.push(line[index]);
        index += 1;
    }
    let quotes = stripped
        .iter()
        .enumerate()
        .filter(|(at, byte)| **byte == b'"' && (*at == 0 || stripped[*at - 1] != b'\\'))
        .count();
    match scan {
        QuoteScan::Opening => quotes > 1,
        QuoteScan::Later => quotes >= 1,
    }
}

fn blank_or_comment(line: &[u8]) -> bool {
    matches!(trim(line).first(), None | Some(b'#'))
}

/// The assignment's name: text before the first `=`, trimmed, without a leading `export` and one layer of quotes.
fn entry_name(entry: &[u8]) -> Option<Vec<u8>> {
    let eq = entry.iter().position(|byte| *byte == b'=')?;
    let mut name = trim(&entry[..eq]).to_vec();
    if name.len() > 6
        && name.starts_with(b"export")
        && matches!(name[6], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
    {
        let rest = name[6..]
            .iter()
            .position(|byte| !matches!(*byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
            .unwrap_or(name.len() - 6);
        name = name[6 + rest..].to_vec();
    }
    if name.len() >= 3 && (name[0] == b'"' || name[0] == b'\'') && name[0] == name[name.len() - 1] {
        name = name[1..name.len() - 1].to_vec();
    }
    Some(name)
}

/// phpdotenv's trim set for names and comment lines.
fn trim(bytes: &[u8]) -> &[u8] {
    let is_trim = |byte: u8| matches!(byte, b' ' | b'\n' | b'\r' | b'\t' | 0 | 0x0b);
    let start = bytes
        .iter()
        .position(|byte| !is_trim(*byte))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !is_trim(*byte))
        .map_or(start, |index| index + 1);
    &bytes[start..end]
}

#[cfg(test)]
mod edit_tests {
    use super::Pair;

    fn edited(data: &[u8], values: &[Pair]) -> Result<Option<Vec<u8>>, String> {
        super::edited(data, values, &super::Former::of(values, &[]))
    }

    fn pairs(values: &[(&str, &str)]) -> Vec<Pair> {
        values
            .iter()
            .map(|(key, value)| Pair {
                key: (*key).to_owned(),
                value: (*value).to_owned(),
            })
            .collect()
    }

    #[test]
    fn a_reference_stays_duplicates_are_updated_and_other_bytes_stay() {
        let before = b"DB_HOST=old\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nexport DB_PORT=3308\nDB_DATABASE=a\nDB_DATABASE=b\n";
        let values = pairs(&[
            ("DB_HOST", "\"10.44.0.7\""),
            ("DB_PASSWORD", "\"pw-Secret\\$1\\\"x\""),
            ("DB_PORT", "\"3306\""),
            ("DB_DATABASE", "\"servauto\""),
        ]);
        let edited = edited(before, &values).expect("edit");
        assert_eq!(
            edited.as_deref(),
            Some(&b"DB_HOST=\"10.44.0.7\"\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nDB_PORT=\"3306\"\nDB_DATABASE=\"servauto\"\nDB_DATABASE=\"servauto\"\n"[..])
        );
    }

    #[test]
    fn line_endings_a_multiline_value_and_an_escaped_reference_follow_the_editor() {
        let crlf = b"OTHER=stay\r\nDB_HOST=old\r\n";
        assert_eq!(
            edited(crlf, &pairs(&[("DB_HOST", "\"x\"")]))
                .expect("crlf")
                .as_deref(),
            Some(&b"OTHER=stay\r\nDB_HOST=\"x\"\r\n"[..])
        );
        let bare = b"A=1\rDB_HOST=old\r";
        assert_eq!(
            edited(bare, &pairs(&[("DB_HOST", "x")])).expect_err("bare cr"),
            "line endings"
        );
        let open = b"DB_HOST=\"open\nnever closes\n";
        assert_eq!(
            edited(open, &pairs(&[("DB_HOST", "x")])).expect_err("unclosed"),
            "line 1"
        );
        let multi = b"DB_HOST=\"a\nb\"\n";
        assert_eq!(
            edited(multi, &pairs(&[("DB_HOST", "x")])).expect_err("multiline"),
            "line 1"
        );
        let escaped = b"DB_PASSWORD=\"a\\${b\"\n";
        assert_eq!(
            edited(escaped, &pairs(&[("DB_PASSWORD", "new")]))
                .expect("escaped")
                .as_deref(),
            Some(&b"DB_PASSWORD=new\n"[..])
        );
        let odd = b"# \xff\nDB_HOST=old\n";
        assert_eq!(
            edited(odd, &pairs(&[("DB_HOST", "new")]))
                .expect("bytes")
                .as_deref(),
            Some(&b"# \xff\nDB_HOST=new\n"[..])
        );
        let order = pairs(&[("NEW", "n"), ("APP", "a")]);
        assert_eq!(
            edited(b"Z=1", &order).expect("append").as_deref(),
            Some(&b"Z=1\nAPP=a\nNEW=n\n"[..])
        );
    }
}

#[cfg(test)]
mod report_tests {
    use super::{dotenv_check, dotenv_edit, Pair, Written};
    use crate::sha256 as sha256_hex;

    #[test]
    fn a_rendered_literal_round_trips_and_can_be_updated_again() {
        let file = b"APP_KEY=actual-key\nAPI_SECRET=old\n";
        let rendered = "\"pw\\${APP_KEY}x \\$1\t# \\\"' \\\\\\${APP_KEY}\\\\\"";
        let literal = pairs(&[("API_SECRET", rendered)]);
        let (out, report) = dotenv_edit(file, &literal, &[]).unwrap();
        let out = out.unwrap();
        assert_eq!(
            out,
            format!("APP_KEY=actual-key\nAPI_SECRET={rendered}\n").into_bytes()
        );
        assert_eq!(report.written, ["API_SECRET"]);

        let (again, report) = dotenv_edit(&out, &literal, &[]).unwrap();
        assert!(again.is_none());
        assert_eq!(report.unchanged, ["API_SECRET"]);

        let (next, report) = dotenv_edit(&out, &pairs(&[("API_SECRET", "new")]), &[]).unwrap();
        assert_eq!(
            next.as_deref(),
            Some(&b"APP_KEY=actual-key\nAPI_SECRET=new\n"[..])
        );
        assert_eq!(report.written, ["API_SECRET"]);
    }

    #[test]
    fn a_reference_after_an_escaped_backslash_is_kept() {
        let file = b"APP_KEY=actual-key\nAPI_SECRET=\"\\\\${APP_KEY}\"\n";
        let (out, report) = dotenv_edit(file, &pairs(&[("API_SECRET", "new")]), &[]).unwrap();
        assert!(out.is_none());
        assert_eq!(report.kept, ["API_SECRET"]);
    }

    fn pairs(values: &[(&str, &str)]) -> Vec<Pair> {
        values
            .iter()
            .map(|(key, value)| Pair {
                key: (*key).to_owned(),
                value: (*value).to_owned(),
            })
            .collect()
    }

    fn written(key: &str, value: &str) -> Written {
        Written {
            key: key.into(),
            fingerprint: sha256_hex(format!("{key}={value}").as_bytes()),
        }
    }

    #[test]
    fn edit_reports_key_names_and_a_repeat_changes_nothing() {
        let laravel = b"APP_NAME=Laravel\nDB_CONNECTION=sqlite\n# DB_HOST=127.0.0.1\nCACHE=${DB_CONNECTION}\n";
        let set = pairs(&[
            ("DB_CONNECTION", "pgsql"),
            ("DB_HOST", "127.0.0.1"),
            ("CACHE", "file"),
        ]);
        let (out, report) = dotenv_edit(laravel, &set, &[]).unwrap();
        let out = out.unwrap();
        assert_eq!(
            String::from_utf8(out.clone()).unwrap(),
            "APP_NAME=Laravel\nDB_CONNECTION=pgsql\n# DB_HOST=127.0.0.1\nCACHE=${DB_CONNECTION}\nDB_HOST=127.0.0.1\n"
        );
        assert_eq!(report.written, ["DB_CONNECTION"]);
        assert_eq!(report.added, ["DB_HOST"]);
        assert_eq!(report.kept, ["CACHE"]);
        let (again, report) = dotenv_edit(&out, &set, &[]).unwrap();
        assert!(again.is_none());
        assert_eq!(report.unchanged, ["DB_CONNECTION", "DB_HOST"]);
    }

    #[test]
    fn removal_takes_only_the_line_orbit_wrote() {
        let file = b"A=1\nDB_HOST=127.0.0.1\nDB_PASSWORD=changed-by-hand\nDB_PORT=5432\nDB_PORT=5432\nB=2\n";
        let remove = [
            written("DB_HOST", "127.0.0.1"),
            written("DB_PASSWORD", "secret"),
            written("DB_PORT", "5432"),
            written("REVERB_APP_ID", "x"),
        ];
        let (out, report) = dotenv_edit(file, &[], &remove).unwrap();
        assert_eq!(
            String::from_utf8(out.unwrap()).unwrap(),
            "A=1\nDB_PASSWORD=changed-by-hand\nB=2\n"
        );
        assert_eq!(report.removed, ["DB_HOST", "DB_PORT"]);
        assert_eq!(report.kept, ["DB_PASSWORD"]);
        let (out, _) = dotenv_edit(b"A=1\n", &[], &remove).unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn removal_keeps_crlf_and_the_bom() {
        let file = b"\xef\xbb\xbfDB_HOST=h\r\nA=1\r\n";
        let (out, report) = dotenv_edit(file, &[], &[written("DB_HOST", "h")]).unwrap();
        assert_eq!(out.as_deref(), Some(&b"\xef\xbb\xbfA=1\r\n"[..]));
        assert_eq!(report.removed, ["DB_HOST"]);
    }

    /// A change that failed on its way leaves two values Orbit may have written. Whichever is in the file goes, and an edit
    /// of somebody else stays.
    #[test]
    fn a_line_goes_by_any_fingerprint_of_its_key() {
        let remove = [
            written("DB_HOST", "10.44.0.10"),
            written("DB_HOST", "10.44.0.11"),
        ];
        dotenv_check(&[], &remove).unwrap();
        for ours in ["10.44.0.10", "10.44.0.11"] {
            let file = format!("APP=1\nDB_HOST={ours}\nOTHER=2\n");
            let (left, report) = dotenv_edit(file.as_bytes(), &[], &remove).unwrap();
            assert_eq!(left.unwrap(), b"APP=1\nOTHER=2\n");
            assert_eq!(
                (report.removed, report.kept),
                (vec!["DB_HOST".to_owned()], vec![])
            );
        }
        let (left, report) = dotenv_edit(b"DB_HOST=mine\n", &[], &remove).unwrap();
        assert_eq!((left, report.kept), (None, vec!["DB_HOST".to_owned()]));
        // The same line twice is no edit.
        let twice = [written("A", "1"), written("A", "1")];
        assert!(dotenv_check(&[], &twice).is_err());
    }

    /// A value comes back in place of a line that Orbit wrote over it. What somebody else wrote or took out since stays so.
    #[test]
    fn a_former_value_comes_back_only_over_a_line_of_ours() {
        let back = pairs(&[("DB_HOST", "10.44.0.10")]);
        let over = [
            written("DB_HOST", "10.44.0.11"),
            written("DB_HOST", "10.44.0.12"),
        ];
        dotenv_check(&back, &over).unwrap();
        for ours in ["10.44.0.11", "10.44.0.12"] {
            let file = format!("APP=1\r\nDB_HOST={ours}\r\n");
            let (restored, report) = dotenv_edit(file.as_bytes(), &back, &over).unwrap();
            assert_eq!(restored.unwrap(), b"APP=1\r\nDB_HOST=10.44.0.10\r\n");
            assert_eq!(report.written, ["DB_HOST"]);
        }
        let (same, report) = dotenv_edit(b"DB_HOST=10.44.0.10\n", &back, &over).unwrap();
        assert_eq!((same, report.unchanged.len()), (None, 1));
        for theirs in ["DB_HOST=mine\n", "DB_HOST=\"a\nb\"\n", "APP=1\n"] {
            let (left, report) = dotenv_edit(theirs.as_bytes(), &back, &over).unwrap();
            assert_eq!((left, report.kept), (None, vec!["DB_HOST".to_owned()]));
        }
    }

    #[test]
    fn check_refuses_bad_names_twice_named_keys_line_breaks_and_short_fingerprints() {
        assert!(dotenv_check(&pairs(&[("A", "1")]), &[written("B", "2")]).is_ok());
        assert!(dotenv_check(&pairs(&[("1A", "1")]), &[]).is_err());
        assert!(dotenv_check(&pairs(&[("A", "1"), ("A", "2")]), &[]).is_err());
        assert!(dotenv_check(&pairs(&[("A", "1\n")]), &[]).is_err());
        let short = Written {
            key: "A".into(),
            fingerprint: "ab".into(),
        };
        assert!(dotenv_check(&[], &[short]).is_err());
        assert_eq!(
            sha256_hex(b"A=1"),
            "f1d316d330440dea46d96ad43f6562ff9411c1b84700794dcd584f18146a18f6"
        );
    }
}

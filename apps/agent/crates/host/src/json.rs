//! `json.ensure`: keys of one JSON file, each present with a value or absent. Lifted from the JSON merges of
//! `instance.prepare`, for any file and key. It writes through the same guards as `file.ensure`.
//!
//! The file is read into a tree of its own that keeps every scalar's text, so a number is never rounded and a key never
//! moves: a rewrite changes only the keys the order names and the layout.
//!
//! With `at`, the file is inside one verified local container, edited through its init's root ([`crate::guest`]), with a
//! numeric owner `{uid, gid, mode}` inside the instance as `file.ensure` takes. Those are namespace ids: the instance id
//! map turns them into the host ids `fchown` sets. The same keys, counts and validation apply, and the Node path is not written.

use serde::Deserialize;
use serde_json::Value;

use crate::at;
use crate::fs;
use crate::guest;
use crate::{absolute, invalid, parse, sha256, Failure, Ids, Owner, System, DIGEST};

/// The deepest nesting of objects and arrays the reader takes, the top object included. A write that would pass it
/// refuses, so a file this primitive wrote always reads again.
const DEPTH: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input<O = Owner> {
    path: String,
    /// The owner and mode the file must have, also when this order makes it.
    owner: O,
    /// Each key's desired state, in order.
    keys: Vec<Key>,
    /// When set, a live file must still hold this digest, or already the result, else nothing changes.
    from_sha256: Option<String>,
}

/// One key, named by a JSON Pointer (RFC 6901) through objects only, such as `/editor/fontSize`.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Key {
    Present { pointer: String, value: Value },
    Absent { pointer: String },
}

impl Key {
    fn pointer(&self) -> &str {
        match self {
            Self::Present { pointer, .. } | Self::Absent { pointer } => pointer,
        }
    }
}

/// A JSON value as the file spells it: a scalar keeps its exact text, an object its members in order.
#[derive(Debug, Clone)]
enum Node {
    /// `null`, `true`, `false`, a number or a string, as written.
    Scalar(String),
    Array(Vec<Node>),
    Object(Vec<Member>),
}

#[derive(Debug, Clone)]
struct Member {
    name: String,
    /// The name as written, quotes and escapes included.
    spelled: String,
    value: Node,
}

/// Converges each key of the file and answers how many changes it made: one per key set or removed, and one for an owner
/// or mode repaired on a file whose keys already hold. A repeat answers `0`. A missing file is made as an object when a
/// key must be present; a missing object on a key's path is made. Keys the order does not name keep their text and order.
/// When anything changes, the file is written again, two-space indented with a final line break; otherwise its bytes stay.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, `json.file_invalid` for a file that is not one JSON
/// object without a repeated key, `json.path_conflict` for a key whose path passes a value that is not an object,
/// `json.too_deep` for a result nested deeper than the reader takes, `json.hard_linked` for a file with more than one
/// name, `json.number_inexact` for a managed number the order decoder may have rounded, `owned_revision_conflict` for a
/// guarded file that changed or is missing, and `json.ensure_failed` for a link or other
/// non-file at the path and any failed read, write or read-back. Every refusal comes before the first write.
pub fn json_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let (mut body, at) = at::take(input)?;
    if body.get("stopped").is_some() {
        let fields = body.as_object_mut().ok_or_else(|| invalid("stopped JSON fields"))?;
        if fields.remove("stopped") != Some(Value::Bool(true)) {
            return Err(invalid("stopped"));
        }
        let at = at.ok_or_else(|| invalid("stopped JSON requires a guest"))?;
        if let Some(content) = fields.remove("private_keys") {
            if fields.contains_key("keys") {
                return Err(invalid("one source of JSON keys is allowed"));
            }
            let content: crate::BlobRef = parse(&content)?;
            let bytes = zeroize::Zeroizing::new(content.private_bytes(system)?);
            let keys: Value = serde_json::from_slice(&bytes).map_err(|_| invalid("private keys"))?;
            fields.insert("keys".into(), keys);
        }
        let input: Input<at::Ids> = parse(&body)?;
        let Some(mode) = input.owner.bits() else {
            return Err(invalid("JSON guest owner"));
        };
        let pointers = validate(&input.path, &input.keys, input.from_sha256.as_deref())?;
        let ids = Ids { uid: input.owner.uid, gid: input.owner.gid, mode };
        return json_stopped(system, &input, ids, &pointers, &at);
    }
    if let Some(at) = at {
        if !at::objects(input, &[&["owner"]]) {
            return Err(invalid("owner is an object"));
        }
        let input: Input<at::Ids> = parse(&body)?;
        let Some(mode) = input.owner.bits() else {
            return Err(invalid("json"));
        };
        let pointers = validate(&input.path, &input.keys, input.from_sha256.as_deref())?;
        let ids = Ids { uid: input.owner.uid, gid: input.owner.gid, mode };
        return json_at(system, &input, ids, &pointers, &at);
    }
    let input: Input = parse(&body)?;
    if !input.owner.valid() {
        return Err(invalid("json"));
    }
    let pointers = validate(&input.path, &input.keys, input.from_sha256.as_deref())?;
    let failed = |detail: String| Failure::new("json.ensure_failed", detail);
    let ids = input.owner.ids(system, "json.ensure_failed")?;
    let dest = system.path(&input.path);
    let held = fs::read_counted(&dest).map_err(|error| failed(format!("{}: {error}", input.path)))?;
    // A second name shares the inode: neither its content, its owner nor its mode changes through this one.
    if held.as_ref().is_some_and(|(_, _, _, links)| *links > 1) {
        return Err(Failure::new("json.hard_linked", format!("{} has more than one name", input.path)));
    }
    let file_invalid = |detail: &str| Failure::new("json.file_invalid", format!("{}: {detail}", input.path));
    let mut members = match &held {
        Some((bytes, ..)) => match read(bytes).map_err(|detail| file_invalid(&detail))? {
            Node::Object(members) => members,
            _ => return Err(file_invalid("not a JSON object")),
        },
        None => Vec::new(),
    };
    let mut changes = 0;
    for (key, path) in input.keys.iter().zip(&pointers) {
        let conflict = || Failure::new("json.path_conflict", format!("{} {} passes a value that is not an object", input.path, key.pointer()));
        changes += u32::from(converge(&mut members, path, key).map_err(|()| conflict())?);
    }
    let document = Node::Object(members);
    if depth(&document) > DEPTH {
        return Err(Failure::new("json.too_deep", format!("{} would nest deeper than {DEPTH}", input.path)));
    }
    let conflict = || Failure::new("owned_revision_conflict", format!("{} changed outside this render", input.path));
    // A guard names bytes the file must still hold: a missing file holds none of them, whatever the keys ask.
    if input.from_sha256.is_some() && held.is_none() {
        return Err(conflict());
    }
    let bytes = match (&held, changes) {
        (None, 0) => return Ok(0),
        (Some((bytes, ..)), 0) => bytes.clone(),
        _ => {
            let mut text = String::new();
            write(&document, 0, &mut text);
            text.push('\n');
            text.into_bytes()
        }
    };
    if let Some(from) = &input.from_sha256 {
        if held.as_ref().is_some_and(|(current, ..)| *current != bytes && sha256(current) != *from) {
            return Err(conflict());
        }
    }
    if held.as_ref().is_some_and(|(current, current_ids, ..)| *current == bytes && *current_ids == ids) {
        return Ok(0);
    }
    // A new file moved in place: owner and mode are set on it, never on the inode the name held.
    fs::replace(&dest, &bytes, ids).map_err(|error| failed(format!("{}: {error}", input.path)))?;
    match fs::read_counted(&dest).map_err(|error| failed(error.to_string()))? {
        Some((current, current_ids, _, 1)) if current == bytes && current_ids == ids => {}
        _ => return Err(failed(format!("{} read-back", input.path))),
    }
    Ok(changes.max(1))
}

/// Checks the path, keys, guard digest and JSON Pointers before any lookup or write.
fn validate(path: &str, keys: &[Key], from_sha256: Option<&str>) -> Result<Vec<Vec<String>>, Failure> {
    if !absolute(path) || keys.is_empty() || from_sha256.is_some_and(|digest| !DIGEST.is_match(digest)) {
        return Err(invalid("json"));
    }
    if !keys.iter().all(|key| match key {
        Key::Present { value, .. } => exact(value),
        Key::Absent { .. } => true,
    }) {
        return Err(Failure::new("json.number_inexact", format!("{path}: a number the order decoder may have rounded")));
    }
    let pointers = keys.iter().map(|key| tokens(key.pointer()).ok_or_else(|| invalid("key pointer"))).collect::<Result<Vec<_>, _>>()?;
    // A key named twice, or inside another named key, has no one desired state.
    for (index, one) in pointers.iter().enumerate() {
        if pointers[index + 1..].iter().any(|other| one.starts_with(other) || other.starts_with(one)) {
            return Err(invalid("a key named twice or inside another"));
        }
    }
    Ok(pointers)
}

/// The file inside the container. `guest_ids` are the order's namespace owner, translated to host ids through the init's
/// `/proc/<pid>/uid_map` and `gid_map` so `fchown` and read-back act in the executor's user namespace. The entry's type,
/// link count and access list come from the guest inode before a byte is staged. The Node path is not used, and the Node's
/// name service is not asked.
fn json_at(system: &impl System, input: &Input<at::Ids>, guest_ids: Ids, pointers: &[Vec<String>], at: &at::At) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("json.ensure_failed", detail);
    let guest = at.guest(system).map_err(failed)?;
    let ids = guest.host_ids(guest_ids).map_err(failed)?;
    let place = guest.place(system, &input.path, guest::EDIT_BOUND).map_err(failed)?;
    let located = match place {
        None => None,
        Some(place) => match place.entry {
            guest::Entry::Other(kind) => return Err(failed(format!("{} is a {kind}, not a plain file", input.path))),
            guest::Entry::File(file) if file.links > 1 => return Err(Failure::new("json.hard_linked", format!("{} has more than one name", input.path))),
            guest::Entry::File(file) => Some((place.folder, place.leaf, Some(file))),
            guest::Entry::Absent => Some((place.folder, place.leaf, None)),
        },
    };
    let held = located.as_ref().and_then(|(_, _, file)| file.as_ref());
    let conflict = || Failure::new("owned_revision_conflict", format!("{} changed outside this render", input.path));
    let rendered = render_keys(&input.path, &input.keys, pointers, held.map(|file| file.bytes.as_slice()))?;
    if input.from_sha256.is_some() && held.is_none() {
        return Err(conflict());
    }
    let Some((bytes, changes)) = rendered else {
        return Ok(0);
    };
    if let Some(from) = &input.from_sha256 {
        if held.is_some_and(|file| file.bytes != bytes && sha256(&file.bytes) != *from) {
            return Err(conflict());
        }
    }
    if held.is_some_and(|file| file.bytes == bytes && Ids { uid: file.uid, gid: file.gid, mode: file.mode } == ids) {
        return Ok(0);
    }
    let Some((folder, leaf, held)) = located else {
        return Err(failed(format!("the parent of {} is not a folder", input.path)));
    };
    at.still(system, &guest).map_err(failed)?;
    let expected_acl = match guest::replace_entry(system, &folder, &leaf, &bytes, ids, held.as_ref(), guest::EDIT_BOUND).map_err(failed)? {
        guest::Swap::Conflict => return Err(conflict()),
        guest::Swap::Replaced(acl) => acl,
    };
    match guest::read_entry(system, &folder, &leaf, guest::EDIT_BOUND).map_err(failed)? {
        guest::Entry::File(after)
            if after.bytes == bytes && Ids { uid: after.uid, gid: after.gid, mode: after.mode } == ids && after.links == 1 && after.acl == expected_acl => {}
        _ => return Err(failed(format!("{} read-back", input.path))),
    }
    at.still(system, &guest).map_err(failed)?;
    Ok(changes.max(1))
}

/// Updates one stopped guest's JSON file through Incus without starting the guest.
fn json_stopped(system: &impl System, input: &Input<at::Ids>, ids: Ids, pointers: &[Vec<String>], at: &at::At) -> Result<u32, Failure> {
    use crate::at::{Held, Kind};
    if !at.valid() || !crate::bounded(&input.path) {
        return Err(invalid("stopped JSON path"));
    }
    let failure = || Failure::new("json.ensure_failed", "the stopped guest JSON could not be verified");
    let conflict = || Failure::new("owned_revision_conflict", "the observed JSON changed");
    let stopped = || {
        let reply = at::At::query_local(system, std::time::Duration::from_secs(10), &at.state()).map_err(|_| failure())?;
        let state: Value = serde_json::from_str(&reply).map_err(|_| failure())?;
        if state["status"] != "Stopped" {
            return Err(failure());
        }
        Ok(())
    };
    stopped()?;
    let read = || -> Result<Option<(Vec<u8>, Held)>, Failure> {
        match at.kind_within(system, &input.path, Some(crate::read::STAGED)).map_err(|_| failure())? {
            None => Ok(None),
            Some(Kind::File) => at.archived(system, &input.path, Some(crate::read::STAGED), |copy| {
                let (uid, gid, mode) = system.owner_of(copy)?;
                let bytes = std::fs::read(copy).map_err(|error| error.to_string())?;
                let revision = Held { sha256: sha256(&bytes), uid, gid, mode };
                Ok((bytes, revision))
            }).map_err(|_| failure()),
            _ => Err(failure()),
        }
    };
    let before = read()?;
    let text = before.as_ref().map(|(bytes, _)| bytes.as_slice());
    let Some((wanted, changes)) = render_keys(&input.path, &input.keys, pointers, text)? else {
        return Ok(0);
    };
    let wanted = zeroize::Zeroizing::new(wanted);
    if before.as_ref().is_some_and(|(bytes, held)| *bytes == *wanted
        && (held.uid, held.gid, held.mode) == (ids.uid, ids.gid, ids.mode))
    {
        return Ok(0);
    }
    if u64::try_from(wanted.len()).map_or(true, |length| length >= crate::read::STAGED)
        || input.from_sha256.as_ref().is_some_and(|digest| {
            before
                .as_ref()
                .is_none_or(|(_, held)| held.sha256 != *digest)
        })
        || read()? != before
    {
        return Err(conflict());
    }
    stopped()?;
    at.push(system, &input.path, &wanted, ids.uid, ids.gid, ids.mode).map_err(|_| failure())?;
    if !read()?.is_some_and(|(bytes, held)| bytes == *wanted
        && (held.uid, held.gid, held.mode) == (ids.uid, ids.gid, ids.mode))
    {
        return Err(failure());
    }
    Ok(changes.max(1))
}

/// The bytes to store, and how many keys changed. `None` when the file is missing and every named key is already absent.
fn render_keys(path: &str, keys: &[Key], pointers: &[Vec<String>], current: Option<&[u8]>) -> Result<Option<(Vec<u8>, u32)>, Failure> {
    let file_invalid = |detail: &str| Failure::new("json.file_invalid", format!("{path}: {detail}"));
    let mut members = match current {
        Some(bytes) => match read(bytes).map_err(|detail| file_invalid(&detail))? {
            Node::Object(members) => members,
            _ => return Err(file_invalid("not a JSON object")),
        },
        None => Vec::new(),
    };
    let mut changes = 0;
    for (key, pointer) in keys.iter().zip(pointers) {
        let conflict = || Failure::new("json.path_conflict", format!("{path} {} passes a value that is not an object", key.pointer()));
        changes += u32::from(converge(&mut members, pointer, key).map_err(|()| conflict())?);
    }
    let document = Node::Object(members);
    if depth(&document) > DEPTH {
        return Err(Failure::new("json.too_deep", format!("{path} would nest deeper than {DEPTH}")));
    }
    Ok(match (current, changes) {
        (None, 0) => None,
        (Some(bytes), 0) => Some((bytes.to_vec(), 0)),
        _ => {
            let mut text = String::new();
            write(&document, 0, &mut text);
            text.push('\n');
            Some((text.into_bytes(), changes))
        }
    })
}

/// Whether every number in a value is one the order decoder kept exactly: an integer it read as `i64` or `u64`. It
/// reads any other number (a fraction, an exponent, `-0`, an integer out of range) as `f64`, which can round the signed
/// text, so such a value is refused rather than written.
fn exact(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.is_i64() || number.is_u64(),
        Value::Array(items) => items.iter().all(exact),
        Value::Object(members) => members.values().all(exact),
        _ => true,
    }
}

/// The tokens of a JSON Pointer that names a key below the top: `/` first, no empty token, and `~` only as `~0` or `~1`.
fn tokens(pointer: &str) -> Option<Vec<String>> {
    let rest = pointer.strip_prefix('/')?;
    let tokens = rest
        .split('/')
        .map(|token| {
            let mut name = String::with_capacity(token.len());
            let mut chars = token.chars();
            while let Some(char) = chars.next() {
                match char {
                    '~' => name.push(match chars.next()? {
                        '0' => '~',
                        '1' => '/',
                        _ => return None,
                    }),
                    other => name.push(other),
                }
            }
            (!name.is_empty()).then_some(name)
        })
        .collect::<Option<Vec<_>>>()?;
    (tokens.len() < DEPTH).then_some(tokens)
}

/// Puts one key in its state and answers whether the document changed; `Err` when its path passes a value that is not an
/// object. A present key keeps its place among its siblings, a new one goes last, and a removed one leaves theirs as
/// they were.
fn converge(members: &mut Vec<Member>, path: &[String], key: &Key) -> Result<bool, ()> {
    let (last, parents) = path.split_last().ok_or(())?;
    let mut members = members;
    for name in parents {
        let index = match members.iter().position(|member| member.name == *name) {
            Some(index) => index,
            None if matches!(key, Key::Absent { .. }) => return Ok(false),
            None => {
                members.push(Member { name: name.clone(), spelled: quoted(name), value: Node::Object(Vec::new()) });
                members.len() - 1
            }
        };
        members = match &mut members[index].value {
            Node::Object(inner) => inner,
            _ => return Err(()),
        };
    }
    let index = members.iter().position(|member| member.name == *last);
    Ok(match (key, index) {
        (Key::Present { value, .. }, Some(index)) if same(&members[index].value, value) => false,
        (Key::Present { value, .. }, Some(index)) => {
            members[index].value = node(value);
            true
        }
        (Key::Present { value, .. }, None) => {
            members.push(Member { name: last.clone(), spelled: quoted(last), value: node(value) });
            true
        }
        (Key::Absent { .. }, Some(index)) => {
            members.remove(index);
            true
        }
        (Key::Absent { .. }, None) => false,
    })
}

/// Whether the file's value is the order's: numbers by their exact decimal value, strings by their text, objects by
/// their members in any order.
fn same(node: &Node, value: &Value) -> bool {
    match (node, value) {
        (Node::Scalar(text), Value::Number(number)) => decimal(text).is_some_and(|held| decimal(&number.to_string()) == Some(held)),
        (Node::Scalar(text), Value::String(wanted)) => text.starts_with('"') && serde_json::from_str::<String>(text).is_ok_and(|held| held == *wanted),
        (Node::Scalar(text), Value::Null) => text == "null",
        (Node::Scalar(text), Value::Bool(wanted)) => *text == wanted.to_string(),
        (Node::Array(items), Value::Array(wanted)) => items.len() == wanted.len() && items.iter().zip(wanted).all(|(item, wanted)| same(item, wanted)),
        (Node::Object(members), Value::Object(wanted)) => {
            members.len() == wanted.len() && members.iter().all(|member| wanted.get(&member.name).is_some_and(|wanted| same(&member.value, wanted)))
        }
        _ => false,
    }
}

/// A JSON number as its exact value: the sign, the significant digits and the power of ten, with zero as one value.
/// `None` for text that is not a number or an exponent too large to compare.
fn decimal(text: &str) -> Option<(bool, String, i128)> {
    let (negative, rest) = text.strip_prefix('-').map_or((false, text), |rest| (true, rest));
    let (mantissa, exponent) = rest.split_once(['e', 'E']).map_or((rest, "0"), |(mantissa, exponent)| (mantissa, exponent));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut power = exponent.strip_prefix('+').unwrap_or(exponent).parse::<i128>().ok()?.checked_sub(i128::try_from(fraction.len()).ok()?)?;
    let digits = format!("{whole}{fraction}");
    let digits = digits.trim_start_matches('0');
    let significant = digits.trim_end_matches('0');
    if significant.is_empty() {
        return Some((false, String::new(), 0));
    }
    power = power.checked_add(i128::try_from(digits.len() - significant.len()).ok()?)?;
    Some((negative, significant.to_owned(), power))
}

/// The order's value as a tree; `serde_json` writes each scalar, a number in its shortest exact form.
fn node(value: &Value) -> Node {
    match value {
        Value::Array(items) => Node::Array(items.iter().map(node).collect()),
        Value::Object(members) => Node::Object(members.iter().map(|(name, value)| Member { name: name.clone(), spelled: quoted(name), value: node(value) }).collect()),
        scalar => Node::Scalar(scalar.to_string()),
    }
}

fn quoted(name: &str) -> String {
    Value::String(name.to_owned()).to_string()
}

/// How deep objects and arrays nest, the value itself counted.
fn depth(node: &Node) -> usize {
    match node {
        Node::Scalar(_) => 0,
        Node::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        Node::Object(members) => 1 + members.iter().map(|member| depth(&member.value)).max().unwrap_or(0),
    }
}

/// Writes a value two-space indented, each scalar and name as spelled.
fn write(node: &Node, indent: usize, out: &mut String) {
    let pad = |out: &mut String, level: usize| out.extend(std::iter::repeat_n("  ", level));
    match node {
        Node::Scalar(text) => out.push_str(text),
        Node::Array(items) if items.is_empty() => out.push_str("[]"),
        Node::Object(members) if members.is_empty() => out.push_str("{}"),
        Node::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                out.push_str(if index == 0 { "\n" } else { ",\n" });
                pad(out, indent + 1);
                write(item, indent + 1, out);
            }
            out.push('\n');
            pad(out, indent);
            out.push(']');
        }
        Node::Object(members) => {
            out.push('{');
            for (index, member) in members.iter().enumerate() {
                out.push_str(if index == 0 { "\n" } else { ",\n" });
                pad(out, indent + 1);
                out.push_str(&member.spelled);
                out.push_str(": ");
                write(&member.value, indent + 1, out);
            }
            out.push('\n');
            pad(out, indent);
            out.push('}');
        }
    }
}

/// One JSON text (RFC 8259) as a tree, nested at most [`DEPTH`] deep, with no repeated name in an object.
fn read(bytes: &[u8]) -> Result<Node, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_owned())?;
    let mut reader = Reader { bytes: text.as_bytes(), at: 0 };
    let node = reader.value(0)?;
    reader.space();
    if reader.at != reader.bytes.len() {
        return Err(format!("text after the value at byte {}", reader.at));
    }
    Ok(node)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn space(&mut self) {
        while self.bytes.get(self.at).is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        self.space();
        let found = self.bytes.get(self.at) == Some(&byte);
        self.at += usize::from(found);
        found
    }

    fn error(&self, what: &str) -> String {
        format!("{what} at byte {}", self.at)
    }

    fn value(&mut self, level: usize) -> Result<Node, String> {
        self.space();
        match self.bytes.get(self.at) {
            Some(b'{' | b'[') if level >= DEPTH => Err(self.error("nested too deep")),
            Some(b'{') => {
                self.at += 1;
                let mut members: Vec<Member> = Vec::new();
                if self.eat(b'}') {
                    return Ok(Node::Object(members));
                }
                loop {
                    self.space();
                    let spelled = self.string()?;
                    let name = serde_json::from_str::<String>(&spelled).map_err(|_| self.error("a name that is not Unicode text"))?;
                    if members.iter().any(|member| member.name == name) {
                        return Err(self.error("a repeated name"));
                    }
                    if !self.eat(b':') {
                        return Err(self.error("no ':'"));
                    }
                    let value = self.value(level + 1)?;
                    members.push(Member { name, spelled, value });
                    if self.eat(b'}') {
                        return Ok(Node::Object(members));
                    }
                    if !self.eat(b',') {
                        return Err(self.error("no ',' or '}'"));
                    }
                }
            }
            Some(b'[') => {
                self.at += 1;
                let mut items = Vec::new();
                if self.eat(b']') {
                    return Ok(Node::Array(items));
                }
                loop {
                    items.push(self.value(level + 1)?);
                    if self.eat(b']') {
                        return Ok(Node::Array(items));
                    }
                    if !self.eat(b',') {
                        return Err(self.error("no ',' or ']'"));
                    }
                }
            }
            Some(b'"') => self.string().map(Node::Scalar),
            Some(_) => self.scalar().map(Node::Scalar),
            None => Err(self.error("no value")),
        }
    }

    /// A string's exact text, quotes included, checked against the grammar.
    fn string(&mut self) -> Result<String, String> {
        let start = self.at;
        if self.bytes.get(self.at) != Some(&b'"') {
            return Err(self.error("no string"));
        }
        self.at += 1;
        loop {
            match self.bytes.get(self.at) {
                Some(b'"') => break,
                Some(b'\\') => {
                    self.at += 1;
                    match self.bytes.get(self.at) {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {}
                        Some(b'u') if self.bytes.get(self.at + 1..self.at + 5).is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)) => self.at += 4,
                        _ => return Err(self.error("a bad escape")),
                    }
                }
                Some(0..0x20) | None => return Err(self.error("an unterminated string")),
                Some(_) => {}
            }
            self.at += 1;
        }
        self.at += 1;
        Ok(String::from_utf8_lossy(&self.bytes[start..self.at]).into_owned())
    }

    /// `null`, `true`, `false` or a number, as written.
    fn scalar(&mut self) -> Result<String, String> {
        let start = self.at;
        while self.bytes.get(self.at).is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'+' | b'.')) {
            self.at += 1;
        }
        let text = String::from_utf8_lossy(&self.bytes[start..self.at]).into_owned();
        if matches!(text.as_str(), "null" | "true" | "false") || number(&text) {
            Ok(text)
        } else {
            Err(format!("no value at byte {start}"))
        }
    }
}

/// Whether `text` is a JSON number: `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`.
fn number(text: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let rest = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent.strip_prefix(['+', '-']).unwrap_or(exponent))),
        None => (rest, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    digits(whole) && (whole == "0" || !whole.starts_with('0')) && fraction.is_none_or(digits) && exponent.is_none_or(digits)
}

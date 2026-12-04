//! One nftables table, and the counters on its rules.
//!
//! `nft.table.ensure` converges the table the order names in the `inet` family. Present writes the
//! order's sets, chains and rules. Absent deletes that table and no other. `nft.counter.read` reads
//! the anonymous counters on that same table. The order carries typed fields. This module builds every
//! `nft` argument and the script those arguments load.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::{invalid, strings, Failure, System};

const FAMILY: &str = "inet";
const LIMIT: u32 = 10;
const MAX_STDOUT: usize = 1_048_576;
const MAX_SETS: usize = 16;
const MAX_ELEMENTS: usize = 64;
const MAX_CHAINS: usize = 16;
const MAX_RULES: usize = 32;
const MAX_MATCHES: usize = 8;
const MAX_COUNTERS: usize = 256;
const GETENT: &str = "/usr/bin/getent";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestChain {
    at: crate::at::At,
    table: String,
    chain: String,
    base: String,
    first_rule: String,
}

/// Checks a guest inet chain's base policy and first rule, without returning the other rule text.
///
/// # Errors
///
/// Refuses invalid names or multiline expectations. A failed or truncated nftables read fails
/// the order, with no command output in the diagnostic.
pub fn nft_chain_read(system: &impl System, input: &Value) -> Result<Value, Failure> {
    if !crate::at::objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("guest chain"));
    }
    let input: GuestChain = crate::parse(input)?;
    let line = |value: &str| !value.is_empty() && value.len() <= 512
        && value.bytes().all(|byte| (b' '..=b'~').contains(&byte));
    if !input.at.valid() || !ident(&input.table) || !ident(&input.chain) || !line(&input.base) || !line(&input.first_rule) {
        return Err(invalid("guest chain"));
    }
    let args = strings(&[
        "/usr/sbin/nft", "--numeric", "--numeric-priority", "list", "chain", "inet", &input.table, &input.chain,
    ]);
    let failed = || {
        Failure::new(
            "nft.chain_read_failed",
            "guest nftables chain could not be read",
        )
    };
    let command_args = input.at.exec_local(Duration::from_secs(5), &args);
    let result = system
        .exec_bounded(5, &command_args, 16 * 1024)
        .map_err(|_| failed())?;
    if result.code != Some(0) || !result.stdout.ends_with(b"}\n") {
        return Err(failed());
    }
    let text = std::str::from_utf8(&result.stdout).map_err(|_| failed())?;
    Ok(serde_json::json!({"matched": guest_chain_matches(text, &input)}))
}

fn guest_chain_matches(text: &str, input: &GuestChain) -> bool {
    let mut lines = text.lines().map(str::trim);
    lines.next() == Some(format!("table inet {} {{", input.table).as_str())
        && lines.next() == Some(format!("chain {} {{", input.chain).as_str())
        && lines.next() == Some(input.base.as_str())
        && lines.next() == Some(input.first_rule.as_str())
}

#[cfg(test)]
#[test]
fn guest_chain_requires_the_guard_to_be_first_in_the_expected_base_chain() {
    let input: GuestChain = crate::parse(&serde_json::json!({
        "at": {"instance": {"project": "default", "name": "fixture"}},
        "table": "test_guard", "chain": "output",
        "base": "type filter hook output priority 0; policy accept;",
        "first_rule": "ip daddr 192.0.2.1 meta skuid 33 drop",
    })).unwrap();
    let yes = "table inet test_guard {\n chain output {\n type filter hook output priority 0; policy accept;\n ip daddr 192.0.2.1 meta skuid 33 drop\n }\n}\n";
    assert!(guest_chain_matches(yes, &input));
    assert!(!guest_chain_matches(&yes.replace("hook output", "hook input"), &input));
    assert!(!guest_chain_matches(&yes.replace("\n ip", "\n accept\n ip"), &input));
}

/// Anonymous counters on the rules of one table, in chain order and then rule order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Counters {
    /// One entry per counter on a rule.
    pub counters: Vec<Counter>,
}

/// One anonymous counter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Counter {
    /// The chain that holds the rule.
    pub chain: String,
    /// The rule's index in that chain, starting at 0.
    pub rule: u32,
    /// Packets the counter has seen.
    pub packets: u64,
    /// Bytes the counter has seen.
    pub bytes: u64,
}

/// Converges one `inet` table to the order, or deletes it.
///
/// Present reads the table and loads a new one only when the sets, chains, rules or flags differ. A
/// dormant table differs, because its base chains are unregistered. The load is one `nft` transaction
/// that replaces that table and leaves every other table in place. A repeat loads nothing, so its
/// counters stay, and the answer is `0`. A load answers `1`. Absent deletes the named table when it is
/// there and answers `1`, or `0` when it is already gone.
///
/// # Errors
///
/// `host.input_invalid` before `nft` runs, for an input outside the admitted shape. `nft.user_unknown`
/// when a rule names an account the host does not resolve. `nft.ensure_failed` when `nft` fails its
/// check or its command. `nft.not_converged` when the read-back is not the table asked for.
pub fn nft_table_ensure(system: &impl System, input: &Value) -> Result<u32, Failure> {
    let spec = spec(input)?;
    match spec {
        Spec::Absent { name } => remove(system, &name),
        Spec::Present { name, table } => install(system, &name, &table),
    }
}

/// Reads the anonymous counters of one `inet` table. A named counter reference is skipped. It changes nothing.
///
/// # Errors
///
/// `host.input_invalid` for an input other than the family and the table. `nft.table_absent` when that
/// table is not there. `nft.counter_read_failed` when the read fails or the table has more than 256 counters.
pub fn nft_counter_read(system: &impl System, input: &Value) -> Result<Counters, Failure> {
    let name = read_name(input)?;
    if !listed(system, &name, "nft.counter_read_failed")? {
        return Err(Failure::new("nft.table_absent", &name));
    }
    let json = nft_json(
        system,
        "nft.counter_read_failed",
        &["nft", "-j", "list", "table", FAMILY, &name],
        None,
    )?;
    counters(&json, &name)
}

fn spec(input: &Value) -> Result<Spec, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    let parsed: Input = serde_json::from_value(input.clone())
        .map_err(|_| invalid("the input does not match its contract"))?;
    if parsed.family != FAMILY {
        return Err(invalid("family"));
    }
    if !ident(&parsed.table) {
        return Err(invalid("table"));
    }
    match parsed.state.as_str() {
        "absent" => {
            if parsed.sets.is_some() || parsed.chains.is_some() {
                return Err(invalid("state"));
            }
            Ok(Spec::Absent { name: parsed.table })
        }
        "present" => present(parsed),
        _ => Err(invalid("state")),
    }
}

fn present(parsed: Input) -> Result<Spec, Failure> {
    let chains = parsed.chains.ok_or_else(|| invalid("chains"))?;
    let sets = parsed.sets.unwrap_or_default();
    if sets.len() > MAX_SETS || chains.len() > MAX_CHAINS {
        return Err(invalid("table"));
    }
    let mut set_names = Vec::new();
    let mut compiled_sets = Vec::new();
    for set in sets {
        let compiled = compile_set(&set)?;
        if set_names.contains(&compiled.name) {
            return Err(invalid("set"));
        }
        set_names.push(compiled.name.clone());
        compiled_sets.push(compiled);
    }
    let mut chain_names = Vec::new();
    let mut compiled_chains = Vec::new();
    for chain in &chains {
        if !ident(&chain.name) {
            return Err(invalid("chain"));
        }
        if chain_names.iter().any(|name| name == &chain.name) {
            return Err(invalid("chain"));
        }
        chain_names.push(chain.name.clone());
    }
    for chain in chains {
        let compiled = compile_chain(&chain, &set_names, &chain_names)?;
        compiled_chains.push(compiled);
    }
    Ok(Spec::Present {
        name: parsed.table,
        table: Table {
            flags: BTreeSet::new(),
            sets: compiled_sets,
            chains: compiled_chains,
        },
    })
}

fn compile_set(set: &SetIn) -> Result<Set, Failure> {
    if !ident(&set.name) || set.kind != "ipv4_addr" {
        return Err(invalid("set"));
    }
    if set.elements.len() > MAX_ELEMENTS {
        return Err(invalid("set"));
    }
    let mut elements = Vec::new();
    for element in &set.elements {
        let prefix = parse_prefix(element).ok_or_else(|| invalid("element"))?;
        if elements.contains(&prefix) {
            return Err(invalid("element"));
        }
        if prefix.len < 32 && !set.interval {
            return Err(invalid("element"));
        }
        elements.push(prefix);
    }
    elements.sort();
    Ok(Set {
        name: set.name.clone(),
        interval: set.interval,
        elements,
    })
}

fn compile_chain(chain: &ChainIn, sets: &[String], chains: &[String]) -> Result<Chain, Failure> {
    if chain.rules.len() > MAX_RULES {
        return Err(invalid("chain"));
    }
    let base = match (&chain.kind, &chain.hook, &chain.priority, &chain.policy) {
        (None, None, None, None) => None,
        (Some(kind), Some(hook), Some(priority), Some(policy)) => {
            Some(compile_base(kind, hook, priority, policy)?)
        }
        _ => return Err(invalid("chain")),
    };
    let mut rules = Vec::new();
    for rule in &chain.rules {
        rules.push(compile_rule(rule, sets, chains)?);
    }
    Ok(Chain {
        name: chain.name.clone(),
        base,
        rules,
    })
}

fn compile_base(
    kind: &str,
    hook: &str,
    priority: &PriorityIn,
    policy: &str,
) -> Result<Base, Failure> {
    if kind != "filter" {
        return Err(invalid("chain"));
    }
    let hook = match hook {
        "input" => Hook::Input,
        "output" => Hook::Output,
        "forward" => Hook::Forward,
        _ => return Err(invalid("chain")),
    };
    let policy = match policy {
        "accept" => Policy::Accept,
        "drop" => Policy::Drop,
        _ => return Err(invalid("chain")),
    };
    let (base_name, base_value) =
        base_priority(&priority.base).ok_or_else(|| invalid("priority"))?;
    if !(-100..=100).contains(&priority.offset) {
        return Err(invalid("priority"));
    }
    let priority_value = base_value
        .checked_add(priority.offset)
        .ok_or_else(|| invalid("priority"))?;
    Ok(Base {
        hook,
        priority: priority_value,
        standard: base_name,
        offset: priority.offset,
        policy,
    })
}

fn compile_rule(rule: &RuleIn, sets: &[String], chains: &[String]) -> Result<Rule, Failure> {
    if rule.matches.len() > MAX_MATCHES {
        return Err(invalid("rule"));
    }
    let mut matches = Vec::new();
    for one in &rule.matches {
        matches.push(compile_match(one, sets)?);
    }
    let statement = compile_statement(&rule.statement, chains)?;
    Ok(Rule {
        matches,
        counter: rule.counter,
        statement,
    })
}

fn compile_match(one: &MatchIn, sets: &[String]) -> Result<Match, Failure> {
    match one {
        MatchIn::Ip { ip } => Ok(Match::IpDaddr(compile_addr(&ip.daddr, sets)?)),
        MatchIn::Tcp { tcp } => Ok(Match::TcpDport(port(tcp.dport)?)),
        MatchIn::Th { th } => Ok(Match::ThDport(port(th.dport)?)),
        MatchIn::Iifname { iifname } => Ok(Match::Iifname {
            op: op(&iifname.op)?,
            name: iface(&iifname.name)?,
        }),
        MatchIn::Oifname { oifname } => Ok(Match::Oifname {
            op: op(&oifname.op)?,
            name: iface(&oifname.name)?,
        }),
        MatchIn::Meta { meta } => compile_meta(meta),
        MatchIn::Ct { ct } => Ok(Match::CtState {
            op: op(&ct.state.op)?,
            state: ct_state(&ct.state.value)?,
        }),
        MatchIn::Fib { fib } => {
            if fib.daddr != "local" {
                return Err(invalid("match"));
            }
            Ok(Match::FibLocal)
        }
    }
}

fn compile_meta(meta: &MetaIn) -> Result<Match, Failure> {
    match (&meta.skuid, &meta.l4proto, &meta.nfproto) {
        (Some(skuid), None, None) => Ok(Match::Skuid {
            op: op(&skuid.op)?,
            user: account(&skuid.user)?,
        }),
        (None, Some(protocols), None) => Ok(Match::L4 {
            protocols: protocols_of(protocols)?,
        }),
        (None, None, Some(proto)) => Ok(Match::Nfproto(nfproto(proto)?)),
        _ => Err(invalid("match")),
    }
}

fn compile_statement(statement: &StatementIn, chains: &[String]) -> Result<Statement, Failure> {
    match statement {
        StatementIn::Word(word) => match word.as_str() {
            "drop" => Ok(Statement::Drop),
            "return" => Ok(Statement::Return),
            _ => Err(invalid("statement")),
        },
        StatementIn::Reject { reject } => match reject.as_str() {
            "plain" => Ok(Statement::Reject),
            "tcp reset" => Ok(Statement::TcpReset),
            _ => Err(invalid("statement")),
        },
        StatementIn::Jump { jump } => {
            if chains.iter().any(|name| name == jump) {
                Ok(Statement::Jump(jump.clone()))
            } else {
                Err(invalid("statement"))
            }
        }
    }
}

fn compile_addr(daddr: &DaddrIn, sets: &[String]) -> Result<Addr, Failure> {
    match (&daddr.address, &daddr.set) {
        (Some(address), None) => {
            let prefix = parse_prefix(address).ok_or_else(|| invalid("address"))?;
            if prefix.len != 32 {
                return Err(invalid("address"));
            }
            Ok(Addr::Host(prefix.addr))
        }
        (None, Some(set)) if sets.contains(set) => Ok(Addr::Set(set.clone())),
        _ => Err(invalid("address")),
    }
}

fn install(system: &impl System, name: &str, table: &Table) -> Result<u32, Failure> {
    let table = resolve(system, table)?;
    let script = render(name, &table);
    if script.contains("flush ruleset") {
        return Err(Failure::new(
            "nft.ensure_failed",
            "the built script is not one table",
        ));
    }
    if listed(system, name, "nft.ensure_failed")?
        && read_model(system, name)? == Some(table.clone())
    {
        return Ok(0);
    }
    let (status, _) = nft(
        system,
        "nft.ensure_failed",
        &["nft", "--check", "--file", "-"],
        Some(script.as_bytes()),
    )?;
    if status != 0 {
        return Err(Failure::new(
            "nft.ensure_failed",
            format!("nft check exited {status}"),
        ));
    }
    let (status, _) = nft(
        system,
        "nft.ensure_failed",
        &["nft", "--file", "-"],
        Some(script.as_bytes()),
    )?;
    if status != 0 {
        return Err(Failure::new(
            "nft.ensure_failed",
            format!("nft exited {status}"),
        ));
    }
    if read_model(system, name)?.as_ref() != Some(&table) {
        return Err(Failure::new(
            "nft.not_converged",
            "the table read back differs",
        ));
    }
    Ok(1)
}

fn remove(system: &impl System, name: &str) -> Result<u32, Failure> {
    if !listed(system, name, "nft.ensure_failed")? {
        return Ok(0);
    }
    let (status, _) = nft(
        system,
        "nft.ensure_failed",
        &["nft", "delete", "table", FAMILY, name],
        None,
    )?;
    if status != 0 {
        return Err(Failure::new(
            "nft.ensure_failed",
            format!("nft exited {status}"),
        ));
    }
    if listed(system, name, "nft.ensure_failed")? {
        return Err(Failure::new(
            "nft.not_converged",
            "the table is still there",
        ));
    }
    Ok(1)
}

fn read_name(input: &Value) -> Result<String, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    let parsed: ReadIn = serde_json::from_value(input.clone())
        .map_err(|_| invalid("the input does not match its contract"))?;
    if parsed.family != FAMILY || !ident(&parsed.table) {
        return Err(invalid("table"));
    }
    Ok(parsed.table)
}

fn listed(system: &impl System, name: &str, code: &'static str) -> Result<bool, Failure> {
    let json = nft_json(system, code, &["nft", "-j", "list", "tables"], None)?;
    let Some(array) = json.get("nftables").and_then(Value::as_array) else {
        return Err(Failure::new(code, "nft json has no table list"));
    };
    Ok(array.iter().any(|object| {
        object.get("table").is_some_and(|table| {
            table.get("family").and_then(Value::as_str) == Some(FAMILY)
                && table.get("name").and_then(Value::as_str) == Some(name)
        })
    }))
}

fn read_model(system: &impl System, name: &str) -> Result<Option<Table>, Failure> {
    let json = nft_json(
        system,
        "nft.ensure_failed",
        &["nft", "-j", "list", "table", FAMILY, name],
        None,
    )?;
    match model(&json, name) {
        Model::Table(table) => Ok(Some(table)),
        Model::Foreign => Ok(None),
        Model::Broken(detail) => Err(Failure::new("nft.ensure_failed", detail)),
    }
}

fn nft_json(
    system: &impl System,
    code: &'static str,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Value, Failure> {
    let (status, stdout) = nft(system, code, argv, stdin)?;
    if status != 0 {
        return Err(Failure::new(code, format!("nft exited {status}")));
    }
    serde_json::from_slice(&stdout).map_err(|_| Failure::new(code, "nft json is unreadable"))
}

fn nft(
    system: &impl System,
    code: &'static str,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<(i32, Vec<u8>), Failure> {
    let argv = strings(argv);
    let (status, stdout) = system
        .status_input(LIMIT, &argv, stdin)
        .map_err(|detail| Failure::new(code, detail))?;
    if stdout.len() > MAX_STDOUT {
        return Err(Failure::new(code, "nft output is too large"));
    }
    let status = status.ok_or_else(|| Failure::new(code, "nft ended on a signal"))?;
    Ok((status, stdout))
}

fn counters(json: &Value, name: &str) -> Result<Counters, Failure> {
    let array = json
        .get("nftables")
        .and_then(Value::as_array)
        .ok_or_else(|| Failure::new("nft.counter_read_failed", "nft json has no list"))?;
    let mut index: BTreeMap<String, u32> = BTreeMap::new();
    let mut counters = Vec::new();
    for object in array {
        let Some(rule) = object.get("rule") else {
            continue;
        };
        if rule.get("family").and_then(Value::as_str) != Some(FAMILY)
            || rule.get("table").and_then(Value::as_str) != Some(name)
        {
            return Err(Failure::new(
                "nft.counter_read_failed",
                "nft listed another table",
            ));
        }
        let chain = rule
            .get("chain")
            .and_then(Value::as_str)
            .ok_or_else(|| Failure::new("nft.counter_read_failed", "a rule has no chain"))?;
        let rule_index = index.entry(chain.to_owned()).or_insert(0);
        let current = *rule_index;
        *rule_index = rule_index
            .checked_add(1)
            .ok_or_else(|| Failure::new("nft.counter_read_failed", "too many rules"))?;
        let Some(exprs) = rule.get("expr").and_then(Value::as_array) else {
            return Err(Failure::new(
                "nft.counter_read_failed",
                "a rule has no expressions",
            ));
        };
        for expr in exprs {
            let Some(counter) = expr.get("counter") else {
                continue;
            };
            // A named counter is a string reference. An anonymous counter is an object with counts.
            if counter.is_string() {
                continue;
            }
            if counters.len() == MAX_COUNTERS {
                return Err(Failure::new("nft.counter_read_failed", "too many counters"));
            }
            let packets = counter
                .get("packets")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    Failure::new("nft.counter_read_failed", "a counter has no packet count")
                })?;
            let bytes = counter
                .get("bytes")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    Failure::new("nft.counter_read_failed", "a counter has no byte count")
                })?;
            counters.push(Counter {
                chain: chain.to_owned(),
                rule: current,
                packets,
                bytes,
            });
        }
    }
    Ok(Counters { counters })
}

enum Spec {
    Absent { name: String },
    Present { name: String, table: Table },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Table {
    /// The flags `nft -j` reports. The table this action writes has none. `dormant` leaves its base chains unregistered.
    flags: BTreeSet<String>,
    sets: Vec<Set>,
    chains: Vec<Chain>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Set {
    name: String,
    interval: bool,
    elements: Vec<Prefix>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Prefix {
    addr: u32,
    len: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Chain {
    name: String,
    base: Option<Base>,
    rules: Vec<Rule>,
}

#[derive(Clone, Debug)]
struct Base {
    hook: Hook,
    priority: i32,
    standard: &'static str,
    offset: i32,
    policy: Policy,
}

impl PartialEq for Base {
    fn eq(&self, other: &Self) -> bool {
        // `nft list` answers the priority as one number. `filter` with offset `-10` and any other
        // spelling of that same number are one priority.
        self.hook == other.hook && self.priority == other.priority && self.policy == other.policy
    }
}

impl Eq for Base {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hook {
    Input,
    Output,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    Accept,
    Drop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    matches: Vec<Match>,
    counter: bool,
    statement: Statement,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Match {
    IpDaddr(Addr),
    TcpDport(u16),
    ThDport(u16),
    Iifname { op: Rel, name: String },
    Oifname { op: Rel, name: String },
    Skuid { op: Rel, user: String },
    L4 { protocols: Vec<Proto> },
    CtState { op: Rel, state: CtState },
    FibLocal,
    Nfproto(Nf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Addr {
    Host(u32),
    Set(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rel {
    Eq,
    Ne,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Proto {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtState {
    New,
    Established,
    Related,
    Invalid,
    Untracked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Nf {
    Ipv4,
    Ipv6,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Statement {
    Drop,
    Reject,
    TcpReset,
    Return,
    Jump(String),
}

enum Model {
    Table(Table),
    Foreign,
    Broken(&'static str),
}

fn resolve(system: &impl System, table: &Table) -> Result<Table, Failure> {
    let mut cache = BTreeMap::new();
    let mut resolved = table.clone();
    for chain in &mut resolved.chains {
        for rule in &mut chain.rules {
            for one in &mut rule.matches {
                if let Match::Skuid { user, .. } = one {
                    let id = account_id(system, &mut cache, user)?;
                    *user = id.to_string();
                }
            }
        }
    }
    Ok(resolved)
}

fn account_id(
    system: &impl System,
    cache: &mut BTreeMap<String, u32>,
    name: &str,
) -> Result<u32, Failure> {
    if let Some(id) = cache.get(name) {
        return Ok(*id);
    }
    let argv = strings(&[GETENT, "--", "passwd", name]);
    let (status, stdout) = system
        .status(LIMIT, &argv)
        .map_err(|detail| Failure::new("nft.ensure_failed", detail))?;
    match status {
        Some(0) => {}
        Some(2) => return Err(Failure::new("nft.user_unknown", name.to_owned())),
        Some(code) => {
            return Err(Failure::new(
                "nft.ensure_failed",
                format!("getent exited {code}"),
            ))
        }
        None => {
            return Err(Failure::new(
                "nft.ensure_failed",
                "getent ended on a signal",
            ))
        }
    }
    let text = String::from_utf8(stdout)
        .map_err(|_| Failure::new("nft.ensure_failed", "getent output is not text"))?;
    let id = text
        .split(':')
        .nth(2)
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| Failure::new("nft.ensure_failed", "getent passwd line"))?;
    cache.insert(name.to_owned(), id);
    Ok(id)
}

fn render(name: &str, table: &Table) -> String {
    let mut script =
        format!("table {FAMILY} {name}\ndelete table {FAMILY} {name}\ntable {FAMILY} {name} {{\n");
    for set in &table.sets {
        script.push_str(&render_set(set));
    }
    for chain in &table.chains {
        script.push_str(&render_chain(chain));
    }
    script.push_str("}\n");
    script
}

fn render_set(set: &Set) -> String {
    let mut body = format!("\tset {} {{\n\t\ttype ipv4_addr\n", set.name);
    if set.interval {
        body.push_str("\t\tflags interval\n");
    }
    if !set.elements.is_empty() {
        let elements = set
            .elements
            .iter()
            .map(|prefix| render_prefix(*prefix))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(body, "\t\telements = {{ {elements} }}").expect("a string accepts text");
    }
    body.push_str("\t}\n");
    body
}

fn render_chain(chain: &Chain) -> String {
    let mut body = format!("\tchain {} {{\n", chain.name);
    if let Some(base) = &chain.base {
        let hook = match base.hook {
            Hook::Input => "input",
            Hook::Output => "output",
            Hook::Forward => "forward",
        };
        let policy = match base.policy {
            Policy::Accept => "accept",
            Policy::Drop => "drop",
        };
        let priority = render_priority(base.standard, base.offset);
        writeln!(
            body,
            "\t\ttype filter hook {hook} {priority}; policy {policy};"
        )
        .expect("a string accepts text");
    }
    for rule in &chain.rules {
        let text = render_rule(rule);
        writeln!(body, "\t\t{text}").expect("a string accepts text");
    }
    body.push_str("\t}\n");
    body
}

fn render_priority(base: &str, offset: i32) -> String {
    match offset.cmp(&0) {
        std::cmp::Ordering::Equal => format!("priority {base}"),
        std::cmp::Ordering::Greater => format!("priority {base} + {offset}"),
        std::cmp::Ordering::Less => format!("priority {base} - {}", offset.unsigned_abs()),
    }
}

fn render_rule(rule: &Rule) -> String {
    let mut parts = Vec::new();
    for one in &rule.matches {
        parts.push(render_match(one));
    }
    if rule.counter {
        parts.push("counter".to_owned());
    }
    parts.push(render_statement(&rule.statement));
    parts.join(" ")
}

fn render_match(one: &Match) -> String {
    match one {
        Match::IpDaddr(Addr::Host(addr)) => format!("ip daddr {}", render_v4(*addr)),
        Match::IpDaddr(Addr::Set(set)) => format!("ip daddr @{set}"),
        Match::TcpDport(port) => format!("tcp dport {port}"),
        Match::ThDport(port) => format!("th dport {port}"),
        Match::Iifname { op, name } => iface_match("iifname", *op, name),
        Match::Oifname { op, name } => iface_match("oifname", *op, name),
        Match::Skuid { op, user } => match op {
            Rel::Eq => format!("meta skuid {user}"),
            Rel::Ne => format!("meta skuid != {user}"),
        },
        Match::L4 { protocols } => {
            let names = protocols
                .iter()
                .map(|proto| proto_name(*proto))
                .collect::<Vec<_>>()
                .join(", ");
            if protocols.len() == 1 {
                format!("meta l4proto {names}")
            } else {
                format!("meta l4proto {{ {names} }}")
            }
        }
        Match::CtState { op, state } => match op {
            Rel::Eq => format!("ct state {}", ct_name(*state)),
            Rel::Ne => format!("ct state != {}", ct_name(*state)),
        },
        Match::FibLocal => "fib daddr type local".to_owned(),
        Match::Nfproto(proto) => format!("meta nfproto {}", nf_name(*proto)),
    }
}

fn iface_match(key: &str, op: Rel, name: &str) -> String {
    match op {
        Rel::Eq => format!("{key} \"{name}\""),
        Rel::Ne => format!("{key} != \"{name}\""),
    }
}

fn render_statement(statement: &Statement) -> String {
    match statement {
        Statement::Drop => "drop".to_owned(),
        Statement::Reject => "reject".to_owned(),
        Statement::TcpReset => "reject with tcp reset".to_owned(),
        Statement::Return => "return".to_owned(),
        Statement::Jump(chain) => format!("jump {chain}"),
    }
}

fn render_prefix(prefix: Prefix) -> String {
    let address = render_v4(prefix.addr);
    if prefix.len == 32 {
        address
    } else {
        format!("{address}/{}", prefix.len)
    }
}

fn render_v4(addr: u32) -> String {
    let [a, b, c, d] = addr.to_be_bytes();
    format!("{a}.{b}.{c}.{d}")
}

fn proto_name(proto: Proto) -> &'static str {
    match proto {
        Proto::Tcp => "tcp",
        Proto::Udp => "udp",
    }
}

fn ct_name(state: CtState) -> &'static str {
    match state {
        CtState::New => "new",
        CtState::Established => "established",
        CtState::Related => "related",
        CtState::Invalid => "invalid",
        CtState::Untracked => "untracked",
    }
}

fn nf_name(proto: Nf) -> &'static str {
    match proto {
        Nf::Ipv4 => "ipv4",
        Nf::Ipv6 => "ipv6",
    }
}

fn model(json: &Value, name: &str) -> Model {
    let Some(array) = json.get("nftables").and_then(Value::as_array) else {
        return Model::Broken("nft json has no list");
    };
    let mut sets = Vec::new();
    let mut chains = Vec::new();
    let mut rules = Vec::new();
    let mut flags = BTreeSet::new();
    let mut saw_table = false;
    for object in array {
        let Some((key, value)) = sole(object) else {
            return Model::Foreign;
        };
        match key {
            "metainfo" => {}
            "table" => {
                if value.get("family").and_then(Value::as_str) != Some(FAMILY)
                    || value.get("name").and_then(Value::as_str) != Some(name)
                {
                    return Model::Broken("nft listed another table");
                }
                flags = match live_flags(value) {
                    Some(parsed) => parsed,
                    None => return Model::Foreign,
                };
                saw_table = true;
            }
            "set" => match live_set(value, name) {
                Some(set) => sets.push(set),
                None => return Model::Foreign,
            },
            "chain" => match live_chain(value, name) {
                Some(chain) => chains.push(chain),
                None => return Model::Foreign,
            },
            "rule" => match live_rule(value, name) {
                Some((chain, rule)) => rules.push((chain, rule)),
                None => return Model::Foreign,
            },
            _ => return Model::Foreign,
        }
    }
    if !saw_table {
        return Model::Broken("nft listed no table");
    }
    for (chain_name, rule) in rules {
        let Some(chain) = chains.iter_mut().find(|chain| chain.name == chain_name) else {
            return Model::Foreign;
        };
        chain.rules.push(rule);
    }
    Model::Table(Table {
        flags,
        sets,
        chains,
    })
}

/// The flags on a table object. None and an empty list are no flags. Any other shape is not a table this action can compare.
fn live_flags(value: &Value) -> Option<BTreeSet<String>> {
    match value.get("flags") {
        None => Some(BTreeSet::new()),
        Some(Value::Array(flags)) => flags
            .iter()
            .map(|flag| flag.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

fn live_set(value: &Value, table: &str) -> Option<Set> {
    if value.get("family").and_then(Value::as_str) != Some(FAMILY)
        || value.get("table").and_then(Value::as_str) != Some(table)
    {
        return None;
    }
    let name = value.get("name").and_then(Value::as_str)?.to_owned();
    if !ident(&name) || value.get("type").and_then(Value::as_str) != Some("ipv4_addr") {
        return None;
    }
    let interval = live_interval(value.get("flags"))?;
    let mut elements = Vec::new();
    match value.get("elem") {
        None => {}
        Some(Value::Array(items)) => {
            for item in items {
                elements.push(live_prefix(item)?);
            }
        }
        Some(item) => elements.push(live_prefix(item)?),
    }
    elements.sort();
    Some(Set {
        name,
        interval,
        elements,
    })
}

fn live_interval(flags: Option<&Value>) -> Option<bool> {
    match flags {
        None => Some(false),
        Some(Value::Array(flags)) if flags.is_empty() => Some(false),
        Some(Value::Array(flags)) if flags.len() == 1 && flags[0].as_str() == Some("interval") => {
            Some(true)
        }
        _ => None,
    }
}

fn live_prefix(value: &Value) -> Option<Prefix> {
    if let Some(text) = value.as_str() {
        return parse_prefix(text);
    }
    let prefix = value.get("prefix")?;
    let addr = parse_v4(prefix.get("addr").and_then(Value::as_str)?)?;
    let len = u8::try_from(prefix.get("len").and_then(Value::as_u64)?).ok()?;
    if len > 32 {
        return None;
    }
    let prefix = Prefix {
        addr: network(addr, len),
        len,
    };
    if prefix.addr != addr {
        return None;
    }
    Some(prefix)
}

fn live_chain(value: &Value, table: &str) -> Option<Chain> {
    if value.get("family").and_then(Value::as_str) != Some(FAMILY)
        || value.get("table").and_then(Value::as_str) != Some(table)
    {
        return None;
    }
    let name = value.get("name").and_then(Value::as_str)?.to_owned();
    if !ident(&name) {
        return None;
    }
    let kind = value.get("type").and_then(Value::as_str);
    let hook = value.get("hook").and_then(Value::as_str);
    let priority = value.get("prio");
    let policy = value.get("policy").and_then(Value::as_str);
    let base = match (kind, hook, priority, policy) {
        (None, None, None, None) => None,
        (Some("filter"), Some(hook), Some(priority), Some(policy)) => {
            let hook = match hook {
                "input" => Hook::Input,
                "output" => Hook::Output,
                "forward" => Hook::Forward,
                _ => return None,
            };
            let policy = match policy {
                "accept" => Policy::Accept,
                "drop" => Policy::Drop,
                _ => return None,
            };
            let priority = i32::try_from(priority.as_i64()?).ok()?;
            Some(Base {
                hook,
                priority,
                standard: "filter",
                offset: priority,
                policy,
            })
        }
        _ => return None,
    };
    Some(Chain {
        name,
        base,
        rules: Vec::new(),
    })
}

fn live_rule(value: &Value, table: &str) -> Option<(String, Rule)> {
    if value.get("family").and_then(Value::as_str) != Some(FAMILY)
        || value.get("table").and_then(Value::as_str) != Some(table)
    {
        return None;
    }
    let chain = value.get("chain").and_then(Value::as_str)?.to_owned();
    let exprs = value.get("expr").and_then(Value::as_array)?;
    let mut matches = Vec::new();
    let mut counter = false;
    let mut statement = None;
    for expr in exprs {
        if expr.get("counter").is_some() {
            if counter || statement.is_some() {
                return None;
            }
            counter = true;
            continue;
        }
        if statement.is_some() {
            return None;
        }
        if let Some(parsed) = live_statement(expr) {
            statement = Some(parsed);
            continue;
        }
        if counter {
            return None;
        }
        matches.push(live_match(expr)?);
    }
    Some((
        chain,
        Rule {
            matches,
            counter,
            statement: statement?,
        },
    ))
}

fn live_statement(expr: &Value) -> Option<Statement> {
    let (key, value) = sole(expr)?;
    match key {
        "drop" if value.is_null() => Some(Statement::Drop),
        "return" if value.is_null() => Some(Statement::Return),
        "jump" => Some(Statement::Jump(
            value.get("target").and_then(Value::as_str)?.to_owned(),
        )),
        "reject" => match value.get("type").and_then(Value::as_str)? {
            "tcp reset" => Some(Statement::TcpReset),
            "icmp" | "icmpv6" | "icmpx"
                if value.get("expr").and_then(Value::as_str) == Some("port-unreachable") =>
            {
                Some(Statement::Reject)
            }
            _ => None,
        },
        _ => None,
    }
}

fn live_match(expr: &Value) -> Option<Match> {
    let body = expr.get("match")?;
    let op = match body.get("op").and_then(Value::as_str)? {
        "==" => Rel::Eq,
        "!=" => Rel::Ne,
        _ => return None,
    };
    let left = body.get("left")?;
    let right = body.get("right")?;
    if let Some(payload) = left.get("payload") {
        let protocol = payload.get("protocol").and_then(Value::as_str)?;
        let field = payload.get("field").and_then(Value::as_str)?;
        return live_payload(protocol, field, op, right);
    }
    if let Some(meta) = left.get("meta") {
        return live_meta(meta.get("key").and_then(Value::as_str)?, op, right);
    }
    if left
        .get("ct")
        .and_then(|ct| ct.get("key"))
        .and_then(Value::as_str)
        == Some("state")
    {
        let state = ct_state(right.as_str()?).ok()?;
        return Some(Match::CtState { op, state });
    }
    let fib = left.get("fib")?;
    if op != Rel::Eq
        || fib.get("result").and_then(Value::as_str) != Some("type")
        || right.as_str() != Some("local")
    {
        return None;
    }
    let flags = fib.get("flags").and_then(Value::as_array)?;
    if flags.len() == 1 && flags[0].as_str() == Some("daddr") {
        Some(Match::FibLocal)
    } else {
        None
    }
}

fn live_payload(protocol: &str, field: &str, op: Rel, right: &Value) -> Option<Match> {
    if op != Rel::Eq {
        return None;
    }
    match (protocol, field) {
        ("ip", "daddr") => Some(Match::IpDaddr(live_addr(right)?)),
        ("tcp", "dport") => Some(Match::TcpDport(live_port(right)?)),
        ("th", "dport") => Some(Match::ThDport(live_port(right)?)),
        _ => None,
    }
}

fn live_addr(right: &Value) -> Option<Addr> {
    let text = right.as_str()?;
    if let Some(set) = text.strip_prefix('@') {
        if ident(set) {
            Some(Addr::Set(set.to_owned()))
        } else {
            None
        }
    } else {
        let prefix = parse_prefix(text)?;
        if prefix.len == 32 {
            Some(Addr::Host(prefix.addr))
        } else {
            None
        }
    }
}

fn live_meta(key: &str, op: Rel, right: &Value) -> Option<Match> {
    match key {
        "iifname" => Some(Match::Iifname {
            op,
            name: iface(right.as_str()?).ok()?,
        }),
        "oifname" => Some(Match::Oifname {
            op,
            name: iface(right.as_str()?).ok()?,
        }),
        "skuid" => {
            let uid = u32::try_from(right.as_u64()?).ok()?;
            Some(Match::Skuid {
                op,
                user: uid.to_string(),
            })
        }
        "l4proto" if op == Rel::Eq => Some(Match::L4 {
            protocols: live_protocols(right)?,
        }),
        "nfproto" if op == Rel::Eq => Some(Match::Nfproto(nfproto(right.as_str()?).ok()?)),
        _ => None,
    }
}

fn live_protocols(right: &Value) -> Option<Vec<Proto>> {
    let names = if let Some(text) = right.as_str() {
        vec![text]
    } else {
        right
            .get("set")?
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?
    };
    let mut protocols = names
        .iter()
        .map(|name| proto(name))
        .collect::<Option<Vec<_>>>()?;
    protocols.sort();
    protocols.dedup();
    if protocols.is_empty() || protocols.len() > 2 {
        None
    } else {
        Some(protocols)
    }
}

fn live_port(right: &Value) -> Option<u16> {
    u16::try_from(right.as_u64()?).ok()
}

fn sole(value: &Value) -> Option<(&str, &Value)> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object
        .iter()
        .next()
        .map(|(key, value)| (key.as_str(), value))
}

fn ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    (1..=64).contains(&name.len())
        && chars.all(|char| char.is_ascii_alphanumeric() || char == '_')
        && !keyword(name)
}

fn keyword(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept"
            | "add"
            | "arp"
            | "bridge"
            | "chain"
            | "comment"
            | "continue"
            | "counter"
            | "create"
            | "ct"
            | "define"
            | "delete"
            | "destroy"
            | "device"
            | "dnat"
            | "drop"
            | "element"
            | "elements"
            | "fib"
            | "flags"
            | "flowtable"
            | "flush"
            | "fwd"
            | "goto"
            | "handle"
            | "hook"
            | "icmp"
            | "iifname"
            | "include"
            | "inet"
            | "insert"
            | "interval"
            | "ip"
            | "ip6"
            | "jump"
            | "limit"
            | "list"
            | "log"
            | "map"
            | "mark"
            | "masquerade"
            | "meta"
            | "missing"
            | "netdev"
            | "oifname"
            | "policy"
            | "priority"
            | "queue"
            | "quota"
            | "redirect"
            | "reject"
            | "rename"
            | "replace"
            | "reset"
            | "return"
            | "rule"
            | "secmark"
            | "set"
            | "snat"
            | "synproxy"
            | "table"
            | "tcp"
            | "type"
            | "udp"
    )
}

fn iface(name: &str) -> Result<String, Failure> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(invalid("interface"));
    };
    if first.is_ascii_alphabetic()
        && (1..=15).contains(&name.len())
        && chars.all(|char| char.is_ascii_alphanumeric() || matches!(char, '_' | '.' | ':' | '-'))
    {
        Ok(name.to_owned())
    } else {
        Err(invalid("interface"))
    }
}

fn account(name: &str) -> Result<String, Failure> {
    if crate::NAME.is_match(name) {
        Ok(name.to_owned())
    } else {
        Err(invalid("user"))
    }
}

fn op(text: &str) -> Result<Rel, Failure> {
    match text {
        "==" => Ok(Rel::Eq),
        "!=" => Ok(Rel::Ne),
        _ => Err(invalid("match")),
    }
}

fn port(value: u64) -> Result<u16, Failure> {
    u16::try_from(value).map_err(|_| invalid("port"))
}

fn protocols_of(names: &[String]) -> Result<Vec<Proto>, Failure> {
    if names.is_empty() || names.len() > 2 {
        return Err(invalid("match"));
    }
    let mut protocols = Vec::new();
    for name in names {
        protocols.push(proto(name).ok_or_else(|| invalid("match"))?);
    }
    protocols.sort();
    if protocols.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid("match"));
    }
    Ok(protocols)
}

fn proto(name: &str) -> Option<Proto> {
    match name {
        "tcp" => Some(Proto::Tcp),
        "udp" => Some(Proto::Udp),
        _ => None,
    }
}

fn ct_state(name: &str) -> Result<CtState, Failure> {
    match name {
        "new" => Ok(CtState::New),
        "established" => Ok(CtState::Established),
        "related" => Ok(CtState::Related),
        "invalid" => Ok(CtState::Invalid),
        "untracked" => Ok(CtState::Untracked),
        _ => Err(invalid("match")),
    }
}

fn nfproto(name: &str) -> Result<Nf, Failure> {
    match name {
        "ipv4" => Ok(Nf::Ipv4),
        "ipv6" => Ok(Nf::Ipv6),
        _ => Err(invalid("match")),
    }
}

fn base_priority(name: &str) -> Option<(&'static str, i32)> {
    match name {
        "raw" => Some(("raw", -300)),
        "mangle" => Some(("mangle", -150)),
        "dstnat" => Some(("dstnat", -100)),
        "filter" => Some(("filter", 0)),
        "security" => Some(("security", 50)),
        "srcnat" => Some(("srcnat", 100)),
        _ => None,
    }
}

fn parse_prefix(text: &str) -> Option<Prefix> {
    let (address, len) = match text.split_once('/') {
        None => (text, 32),
        Some((address, len)) => {
            if len.is_empty()
                || (len.len() > 1 && len.starts_with('0'))
                || !len.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let len = len.parse::<u8>().ok()?;
            if len > 32 {
                return None;
            }
            (address, len)
        }
    };
    let addr = parse_v4(address)?;
    let network = network(addr, len);
    if network != addr {
        return None;
    }
    Some(Prefix { addr, len })
}

fn parse_v4(text: &str) -> Option<u32> {
    let mut parts = text.split('.');
    let mut addr = 0u32;
    for _ in 0..4 {
        let part = parts.next()?;
        if part.is_empty()
            || part.len() > 3
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let octet = part.parse::<u32>().ok()?;
        if octet > 255 {
            return None;
        }
        addr = addr.checked_shl(8)?.checked_add(octet)?;
    }
    if parts.next().is_some() {
        None
    } else {
        Some(addr)
    }
}

fn network(addr: u32, len: u8) -> u32 {
    if len == 0 {
        0
    } else {
        (addr >> (32 - u32::from(len))) << (32 - u32::from(len))
    }
}

fn de_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Err(serde::de::Error::custom("null is not a value"));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

fn de_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Err(serde::de::Error::custom("null is not a value"));
    }
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    family: String,
    table: String,
    state: String,
    #[serde(default, deserialize_with = "de_opt")]
    sets: Option<Vec<SetIn>>,
    #[serde(default, deserialize_with = "de_opt")]
    chains: Option<Vec<ChainIn>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadIn {
    family: String,
    table: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetIn {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    interval: bool,
    elements: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChainIn {
    name: String,
    #[serde(default, rename = "type", deserialize_with = "de_opt")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "de_opt")]
    hook: Option<String>,
    #[serde(default, deserialize_with = "de_opt")]
    priority: Option<PriorityIn>,
    #[serde(default, deserialize_with = "de_opt")]
    policy: Option<String>,
    #[serde(default, deserialize_with = "de_vec")]
    rules: Vec<RuleIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorityIn {
    base: String,
    offset: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleIn {
    #[serde(default, rename = "match", deserialize_with = "de_vec")]
    matches: Vec<MatchIn>,
    #[serde(default)]
    counter: bool,
    statement: StatementIn,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, untagged)]
enum MatchIn {
    Ip { ip: IpIn },
    Tcp { tcp: PortIn },
    Th { th: PortIn },
    Iifname { iifname: IfaceIn },
    Oifname { oifname: IfaceIn },
    Meta { meta: MetaIn },
    Ct { ct: CtIn },
    Fib { fib: FibIn },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IpIn {
    daddr: DaddrIn,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DaddrIn {
    #[serde(default, deserialize_with = "de_opt")]
    address: Option<String>,
    #[serde(default, deserialize_with = "de_opt")]
    set: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PortIn {
    dport: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IfaceIn {
    op: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetaIn {
    #[serde(default, deserialize_with = "de_opt")]
    skuid: Option<SkuidIn>,
    #[serde(default, deserialize_with = "de_opt")]
    l4proto: Option<Vec<String>>,
    #[serde(default, deserialize_with = "de_opt")]
    nfproto: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkuidIn {
    op: String,
    user: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CtIn {
    state: StateIn,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateIn {
    op: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FibIn {
    daddr: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, untagged)]
enum StatementIn {
    Reject { reject: String },
    Jump { jump: String },
    Word(String),
}

#[cfg(test)]
#[path = "nft_tests.rs"]
mod nft_tests;

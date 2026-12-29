//! `nf_tables` over netlink: the objects and expressions Orbit's table uses, the one atomic batch that replaces the table,
//! and the dumps the executor reads back.
//!
//! It follows the kernel UAPI headers `linux/netfilter/nf_tables.h` (`NFT_MSG_*`, `NFTA_*`, `NFT_META_*`, `NFT_CT_*`,
//! `NFT_PAYLOAD_*`, `NFT_REG*`, `NFT_SET_*`, `NFT_DYNSET_*`, `NFT_LOOKUP_*`, `NFT_CMP_*`), `linux/netfilter/nfnetlink.h` (`NFNL_SUBSYS_NFTABLES`,
//! `NFNL_MSG_BATCH_*`), `linux/netfilter.h` (`NF_DROP`, `NF_ACCEPT`, `NF_INET_*`, `NFPROTO_*`) and
//! `linux/netfilter/nf_conntrack_common.h` (`IP_CT_*` state bits, `IPS_DST_NAT`). The comment encoding is libnftnl's
//! user-data TLV layout (type, length, value), so `nft list` shows Orbit's comments; no library code is copied.
//!
//! Only the encoding is here, so it is testable anywhere; [`crate::kernel`] sends it.

use serde::{Deserialize, Serialize};

use crate::nl::{self, Writer};

/// `NFPROTO_INET`.
pub const FAMILY_INET: u8 = 1;
/// `NFPROTO_IPV4`.
pub const NFPROTO_IPV4: u8 = 2;
/// `NFPROTO_IPV6`.
pub const NFPROTO_IPV6: u8 = 10;

const SUBSYS: u16 = 10 << 8;
const BATCH_BEGIN: u16 = 0x10;
const BATCH_END: u16 = 0x11;
/// `NFT_MSG_NEWTABLE`.
pub const MSG_NEWTABLE: u16 = 0;
/// `NFT_MSG_GETTABLE`.
pub const MSG_GETTABLE: u16 = 1;
/// `NFT_MSG_DELTABLE`.
pub const MSG_DELTABLE: u16 = 2;
/// `NFT_MSG_NEWCHAIN`.
pub const MSG_NEWCHAIN: u16 = 3;
/// `NFT_MSG_GETCHAIN`.
pub const MSG_GETCHAIN: u16 = 4;
/// `NFT_MSG_NEWRULE`.
pub const MSG_NEWRULE: u16 = 6;
/// `NFT_MSG_GETRULE`.
pub const MSG_GETRULE: u16 = 7;
/// `NFT_MSG_NEWSET`.
pub const MSG_NEWSET: u16 = 9;
/// `NFT_MSG_GETSET`.
pub const MSG_GETSET: u16 = 10;
/// `NFT_MSG_NEWSETELEM`.
pub const MSG_NEWSETELEM: u16 = 12;
/// `NFT_MSG_GETSETELEM`.
pub const MSG_GETSETELEM: u16 = 13;
/// `NFT_MSG_DELSETELEM`.
pub const MSG_DELSETELEM: u16 = 14;

// NFTA_TABLE_*, NFTA_CHAIN_*, NFTA_HOOK_*, NFTA_RULE_*, NFTA_LIST_ELEM,
// NFTA_EXPR_*, NFTA_DATA_*, NFTA_VERDICT_*, NFTA_SET_*, NFTA_SET_DESC_*,
// NFTA_SET_ELEM_LIST_*, NFTA_SET_ELEM_*.
const TABLE_NAME: u16 = 1;
const TABLE_USERDATA: u16 = 6;
const CHAIN_TABLE: u16 = 1;
const CHAIN_NAME: u16 = 3;
const CHAIN_HOOK: u16 = 4;
const CHAIN_POLICY: u16 = 5;
const CHAIN_TYPE: u16 = 7;
const HOOK_HOOKNUM: u16 = 1;
const HOOK_PRIORITY: u16 = 2;
const RULE_TABLE: u16 = 1;
const RULE_CHAIN: u16 = 2;
const RULE_HANDLE: u16 = 3;
const RULE_EXPRESSIONS: u16 = 4;
const RULE_USERDATA: u16 = 7;
const LIST_ELEM: u16 = 1;
const EXPR_NAME: u16 = 1;
const EXPR_DATA: u16 = 2;
const DATA_VALUE: u16 = 1;
const DATA_VERDICT: u16 = 2;
const VERDICT_CODE: u16 = 1;
const SET_TABLE: u16 = 1;
const SET_NAME: u16 = 2;
const SET_FLAGS: u16 = 3;
const SET_KEY_TYPE: u16 = 4;
const SET_KEY_LEN: u16 = 5;
const SET_DESC: u16 = 9;
const SET_ID: u16 = 10;
const SET_TIMEOUT: u16 = 11;
const SET_USERDATA: u16 = 13;
const SET_DESC_SIZE: u16 = 1;
const ELEMENTS_TABLE: u16 = 1;
const ELEMENTS_SET: u16 = 2;
const ELEMENTS_LIST: u16 = 3;
const ELEMENT_KEY: u16 = 1;
const ELEMENT_TIMEOUT: u16 = 4;
const ELEMENT_EXPIRATION: u16 = 5;
const ELEMENT_USERDATA: u16 = 6;
const ELEMENT_EXPR: u16 = 7;
/// `NFT_SET_TIMEOUT`: elements expire.
const SET_TIMED: u32 = 0x10;
/// `NFT_SET_TIMEOUT | NFT_SET_EVAL`: elements expire, and rules add them.
const SET_DYNAMIC: u32 = SET_TIMED | 0x20;
/// `NFT_DYNSET_OP_UPDATE`: add the element, or restart the timeout of the one that is there.
const DYNSET_UPDATE: u32 = 1;

/// `nft`'s number for `ipv4_addr` as a set's key.
pub(crate) const TYPE_IPV4: u32 = 7;
/// `nft`'s number for `ipv6_addr` as a set's key.
pub(crate) const TYPE_IPV6: u32 = 8;
/// `nft`'s number for an interface name as a set's key.
pub(crate) const TYPE_IFNAME: u32 = 41;
/// `nft`'s number for `inet_service` as a set's key.
pub(crate) const TYPE_PORT: u32 = 13;
/// `nft`'s number for `ifname . ipv4_addr . ipv4_addr . inet_service`: six bits for each part.
pub(crate) const TYPE_GRANT: u32 =
    ((TYPE_IFNAME * 64 + TYPE_IPV4) * 64 + TYPE_IPV4) * 64 + TYPE_PORT;
/// libnftnl's user-data TLV that says a set's keys are in host byte order (type 0, `BYTEORDER_HOST_ENDIAN`). Without it
/// `nft list` shows an interface name as nothing.
const HOST_ORDER: [u8; 2] = [0, 4];

/// `NFT_REG_VERDICT`.
pub const REG_VERDICT: u32 = 0;
/// `NFT_REG32_00`: the first 32-bit register; `NFT_REG32_00 + n` is the n-th.
pub const REG32: u32 = 8;

macro_rules! codes {
    ($(#[$doc:meta])* $name:ident { $($(#[$cdoc:meta])* $const:ident = $value:expr;)* }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub struct $name(u32);

        impl $name {
            $($(#[$cdoc])* pub const $const: Self = Self($value);)*

            /// The wire value.
            #[must_use]
            pub const fn value(self) -> u32 {
                self.0
            }
        }
    };
}

codes! {
    /// `NFT_META_*` keys this crate loads.
    MetaKey {
        /// `NFT_META_IIFNAME` (16 bytes).
        IIFNAME = 6;
        /// Packet mark.
        MARK = 3;
        /// Ingress device group.
        IIFGROUP = 21;
        /// Bridge master of the ingress port.
        BRI_IIFNAME = 17;
        /// `NFT_META_OIFNAME` (16 bytes).
        OIFNAME = 7;
        /// `NFT_META_NFPROTO` (1 byte).
        NFPROTO = 15;
        /// `NFT_META_L4PROTO` (1 byte).
        L4PROTO = 16;
    }
}

codes! {
    /// `NFT_CT_*` keys this crate loads.
    CtKey {
        /// `NFT_CT_STATE` (host-order u32 bitmask).
        STATE = 0;
        /// Conntrack direction (one byte).
        DIRECTION = 1;
        /// `NFT_CT_STATUS` (host-order u32 bitmask).
        STATUS = 2;
        /// `NFT_CT_PROTOCOL` (1 byte, shared by both directions).
        PROTOCOL = 10;
        /// `NFT_CT_PROTO_DST` (2 bytes, network order; needs a direction).
        PROTO_DST = 12;
        /// `NFT_CT_SRC_IP` (4 bytes; needs a direction).
        SRC_IP = 19;
        /// `NFT_CT_DST_IP` (4 bytes; needs a direction).
        DST_IP = 20;
        /// `NFT_CT_SRC_IP6` (16 bytes; needs a direction).
        SRC_IP6 = 21;
    }
}

codes! {
    /// `NFT_PAYLOAD_*_HEADER` bases.
    Base {
        /// `NFT_PAYLOAD_NETWORK_HEADER`.
        NETWORK = 1;
        /// `NFT_PAYLOAD_TRANSPORT_HEADER`.
        TRANSPORT = 2;
    }
}

codes! {
    /// `NFT_CMP_*`.
    CmpOp {
        /// `NFT_CMP_EQ`.
        EQ = 0;
        /// `NFT_CMP_NEQ`.
        NEQ = 1;
        /// `NFT_CMP_LTE`.
        LTE = 3;
        /// `NFT_CMP_GTE`.
        GTE = 5;
    }
}

/// A rule's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Verdict {
    /// `NF_ACCEPT`.
    Accept,
    /// `NF_DROP`.
    Drop,
}

/// One expression of a rule, as Orbit's rules use them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Expr {
    /// `meta`: load a key into `dreg`.
    Meta {
        /// The key.
        key: MetaKey,
        /// The destination register.
        dreg: u32,
    },
    /// Copy the register to the packet mark.
    SetMark,
    /// `cmp`: compare `sreg` with `data`; a mismatch ends the rule.
    Cmp {
        /// The source register.
        sreg: u32,
        /// The comparison.
        op: CmpOp,
        /// The value, in the byte order of the loaded data.
        data: Vec<u8>,
    },
    /// `payload`: load `len` bytes at `offset` of a header into `dreg`.
    Payload {
        /// The destination register.
        dreg: u32,
        /// The header.
        base: Base,
        /// The offset in the header.
        offset: u32,
        /// The length.
        len: u32,
    },
    /// `bitwise`: `dreg = (sreg & mask) ^ xor`.
    Bitwise {
        /// The source and destination register.
        reg: u32,
        /// The mask; its length is the operand length.
        mask: Vec<u8>,
        /// The xor value, as long as the mask.
        xor: Vec<u8>,
    },
    /// `ct`: load a conntrack key into `dreg`; `direction` 0 is the original tuple.
    Ct {
        /// The destination register.
        dreg: u32,
        /// The key.
        key: CtKey,
        /// The tuple direction for tuple keys.
        direction: Option<u8>,
    },
    /// `counter`: packets and bytes.
    Counter,
    /// `dynset`: adds the element whose key starts at register `key` to a [`Set`], or restarts its timeout, and counts
    /// the packet on that element. A full set takes no new element, and the packet goes on either way.
    Record {
        /// The set's name.
        set: String,
        /// The first register of the key.
        key: u32,
    },
    /// `lookup`: ends the rule unless the value that starts at register `key` is an element of a [`Set`].
    Lookup {
        /// The set's name.
        set: String,
        /// The first register of the key.
        key: u32,
    },
    /// `immediate` into the verdict register.
    Verdict(Verdict),
    /// An expression this crate does not write, read back by its name.
    Other(String),
}

codes! {
    /// A base chain's hook.
    Hook {
        /// `NF_INET_LOCAL_IN`.
        INPUT = 1;
        /// Local output.
        OUTPUT = 3;
        /// Before routing.
        PREROUTING = 0;
        /// `NF_INET_FORWARD`.
        FORWARD = 2;
    }
}

/// One chain: a base chain with its hook, priority and policy, or a regular chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chain {
    /// The name.
    pub name: String,
    /// The hook, priority and whether the policy drops; `None` for a regular chain.
    pub base: Option<(Hook, i32, bool)>,
}

/// One rule: its chain, its comment and its expressions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// The chain.
    pub chain: String,
    /// The comment, shown by `nft list` and read back by the executor.
    pub comment: String,
    /// The expressions, in order.
    pub exprs: Vec<Expr>,
}

/// How a [`Set`] gets its elements, and whether they leave again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SetKind {
    /// The agent adds them ([`Ruleset::elements`]), and they stay until the next table.
    Fixed,
    /// The agent adds them, each with the time after which the kernel takes it out.
    Timed,
    /// Rules add them with [`Expr::Record`], each with its own counter, and they expire.
    Dynamic,
}

impl SetKind {
    const fn flags(self) -> u32 {
        match self {
            Self::Fixed => 0,
            Self::Timed => SET_TIMED,
            Self::Dynamic => SET_DYNAMIC,
        }
    }

    fn of(flags: u32) -> Option<Self> {
        [Self::Fixed, Self::Timed, Self::Dynamic]
            .into_iter()
            .find(|kind| kind.flags() == flags)
    }
}

/// A named set. Rules read it with [`Expr::Lookup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Set {
    /// The name.
    pub name: String,
    /// `nft`'s number for the key's type, which only tells `nft list` how to print it.
    pub key_type: u32,
    /// The key's length in bytes.
    pub key_len: u32,
    /// The most elements it holds; 0 for no limit.
    pub size: u32,
    /// How long an element lives after its last packet, in milliseconds; 0 where each element brings its own.
    pub timeout_ms: u64,
    /// Who fills it, and for how long.
    pub kind: SetKind,
}

/// One element of a [`Set`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Element {
    /// The key's bytes.
    pub key: Vec<u8>,
    /// The packets its counter holds, when it has one.
    pub packets: Option<u64>,
    /// The time left until it expires, in milliseconds. None for one that stays.
    pub expires_ms: Option<u64>,
    /// Its comment, shown by `nft list`.
    pub comment: Option<String>,
}

/// A whole table: its name, its comment (which carries the policy's identity), sets, chains and rules in order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ruleset {
    /// The table's name in the `inet` family.
    pub table: String,
    /// The table comment.
    pub comment: String,
    /// Its sets.
    pub sets: Vec<Set>,
    /// The elements it is loaded with, each with the name of its set.
    pub elements: Vec<(String, Element)>,
    /// Chains, in creation order.
    pub chains: Vec<Chain>,
    /// Rules, in order within each chain.
    pub rules: Vec<Rule>,
}

/// libnftnl's user-data TLV with one comment (type 0), as `nft` writes and reads it.
///
/// # Panics
///
/// When the comment is 255 bytes or longer; the policy refuses those first.
#[must_use]
pub fn comment_tlv(text: &str) -> Vec<u8> {
    let len = u8::try_from(text.len() + 1).expect("a comment is shorter than 255 bytes");
    let mut out = vec![0, len];
    out.extend_from_slice(text.as_bytes());
    out.push(0);
    out
}

/// The comment of a user-data TLV, when it has one.
#[must_use]
pub fn comment_of(mut udata: &[u8]) -> Option<String> {
    while let [kind, len, rest @ ..] = udata {
        let len = usize::from(*len);
        let value = rest.get(..len)?;
        let next = &rest[len..];
        if *kind == 0 {
            return nl::string(value);
        }
        udata = next;
    }
    None
}

fn nfgen(family: u8, res_id: u16) -> [u8; 4] {
    let id = res_id.to_be_bytes();
    [family, 0, id[0], id[1]]
}

fn data(w: &mut Writer, kind: u16, value: &[u8]) {
    w.open(kind);
    w.bytes(DATA_VALUE, value);
    w.close();
}

fn expr(w: &mut Writer, e: &Expr) {
    w.open(LIST_ELEM);
    let name = match e {
        Expr::Meta { .. } | Expr::SetMark => "meta",
        Expr::Cmp { .. } => "cmp",
        Expr::Payload { .. } => "payload",
        Expr::Bitwise { .. } => "bitwise",
        Expr::Ct { .. } => "ct",
        Expr::Counter => "counter",
        Expr::Record { .. } => "dynset",
        Expr::Lookup { .. } => "lookup",
        Expr::Verdict(_) => "immediate",
        Expr::Other(name) => name.as_str(),
    };
    w.string(EXPR_NAME, name);
    w.open(EXPR_DATA);
    match e {
        // NFTA_META_DREG 1, NFTA_META_KEY 2.
        Expr::Meta { key, dreg } => {
            w.be32(1, *dreg);
            w.be32(2, key.value());
        }
        Expr::SetMark => {
            w.be32(2, MetaKey::MARK.value());
            w.be32(3, REG32);
        }
        // NFTA_CMP_SREG 1, NFTA_CMP_OP 2, NFTA_CMP_DATA 3.
        Expr::Cmp {
            sreg,
            op,
            data: value,
        } => {
            w.be32(1, *sreg);
            w.be32(2, op.value());
            data(w, 3, value);
        }
        // NFTA_PAYLOAD_DREG 1, BASE 2, OFFSET 3, LEN 4.
        Expr::Payload {
            dreg,
            base,
            offset,
            len,
        } => {
            w.be32(1, *dreg);
            w.be32(2, base.value());
            w.be32(3, *offset);
            w.be32(4, *len);
        }
        // NFTA_BITWISE_SREG 1, DREG 2, LEN 3, MASK 4, XOR 5.
        Expr::Bitwise { reg, mask, xor } => {
            w.be32(1, *reg);
            w.be32(2, *reg);
            w.be32(3, u32::try_from(mask.len()).expect("a mask is short"));
            data(w, 4, mask);
            data(w, 5, xor);
        }
        // NFTA_CT_DREG 1, KEY 2, DIRECTION 3 (u8).
        Expr::Ct {
            dreg,
            key,
            direction,
        } => {
            w.be32(1, *dreg);
            w.be32(2, key.value());
            if let Some(direction) = direction {
                w.bytes(3, &[*direction]);
            }
        }
        // NFTA_COUNTER_BYTES 1, PACKETS 2.
        Expr::Counter => {
            w.be64(1, 0);
            w.be64(2, 0);
        }
        // NFTA_DYNSET_SET_NAME 1, OP 3, SREG_KEY 4, EXPR 7.
        Expr::Record { set, key } => {
            w.string(1, set);
            w.be32(3, DYNSET_UPDATE);
            w.be32(4, *key);
            w.open(7);
            w.string(EXPR_NAME, "counter");
            w.open(EXPR_DATA);
            w.be64(1, 0);
            w.be64(2, 0);
            w.close();
            w.close();
        }
        // NFTA_LOOKUP_SET 1, SREG 2.
        Expr::Lookup { set, key } => {
            w.string(1, set);
            w.be32(2, *key);
        }
        Expr::Verdict(verdict) => {
            w.be32(1, REG_VERDICT);
            w.open(2);
            w.open(DATA_VERDICT);
            match verdict {
                Verdict::Accept => w.be32(VERDICT_CODE, 1),
                Verdict::Drop => w.be32(VERDICT_CODE, 0),
            }
            w.close();
            w.close();
        }
        Expr::Other(_) => {}
    }
    w.close();
    w.close();
}

/// The one transaction that replaces the table: begin, add the table (a no-op when it exists), delete it, add it again
/// with its comment, its chains and rules, end. The kernel applies all of it or none of it, and no packet sees a
/// half-built table. With `ruleset: None` the batch only deletes `table` (add first, so a missing table is no error).
#[must_use]
pub fn replace_batch(table: &str, ruleset: Option<&Ruleset>, first_seq: u32) -> (Vec<u8>, u32) {
    replace_family(FAMILY_INET, table, ruleset, first_seq)
}

pub(crate) fn replace_family(
    family: u8,
    table: &str,
    ruleset: Option<&Ruleset>,
    first_seq: u32,
) -> (Vec<u8>, u32) {
    let mut w = Writer::new();
    let mut seq = first_seq;
    let mut next = || {
        let s = seq;
        seq += 1;
        s
    };
    w.begin(BATCH_BEGIN, nl::F_REQUEST, next(), &nfgen(0, 10));
    w.end();
    let table_msg = |w: &mut Writer, kind: u16, flags: u16, seq: u32, comment: Option<&str>| {
        w.begin(
            SUBSYS | kind,
            nl::F_REQUEST | nl::F_ACK | flags,
            seq,
            &nfgen(family, 0),
        );
        w.string(TABLE_NAME, table);
        if let Some(comment) = comment {
            w.bytes(TABLE_USERDATA, &comment_tlv(comment));
        }
        w.end();
    };
    table_msg(&mut w, MSG_NEWTABLE, nl::F_CREATE, next(), None);
    table_msg(&mut w, MSG_DELTABLE, 0, next(), None);
    if let Some(ruleset) = ruleset {
        table_msg(
            &mut w,
            MSG_NEWTABLE,
            nl::F_CREATE,
            next(),
            Some(&ruleset.comment),
        );
        for (id, set) in (1..).zip(&ruleset.sets) {
            w.begin(
                SUBSYS | MSG_NEWSET,
                nl::F_REQUEST | nl::F_ACK | nl::F_CREATE,
                next(),
                &nfgen(family, 0),
            );
            w.string(SET_TABLE, table);
            w.string(SET_NAME, &set.name);
            w.be32(SET_FLAGS, set.kind.flags());
            w.be32(SET_KEY_TYPE, set.key_type);
            w.be32(SET_KEY_LEN, set.key_len);
            w.be32(SET_ID, id);
            if set.timeout_ms > 0 {
                w.be64(SET_TIMEOUT, set.timeout_ms);
            }
            if set.size > 0 {
                w.open(SET_DESC);
                w.be32(SET_DESC_SIZE, set.size);
                w.close();
            }
            if set.key_type == TYPE_IFNAME {
                let order = [&HOST_ORDER[..], &1u32.to_ne_bytes()].concat();
                w.bytes(SET_USERDATA, &order);
            }
            w.end();
        }
        for elements in ruleset.elements.chunk_by(|a, b| a.0 == b.0) {
            let set = &elements[0].0;
            let elements = elements.iter().map(|(_, element)| element);
            set_elements(
                &mut w,
                MSG_NEWSETELEM,
                (family, table, set),
                next(),
                elements,
            );
        }
        for chain in &ruleset.chains {
            w.begin(
                SUBSYS | MSG_NEWCHAIN,
                nl::F_REQUEST | nl::F_ACK | nl::F_CREATE,
                next(),
                &nfgen(family, 0),
            );
            w.string(CHAIN_TABLE, table);
            w.string(CHAIN_NAME, &chain.name);
            if let Some((hook, priority, drop)) = chain.base {
                w.open(CHAIN_HOOK);
                w.be32(HOOK_HOOKNUM, hook.value());
                w.be32(HOOK_PRIORITY, u32::from_ne_bytes(priority.to_ne_bytes()));
                w.close();
                w.be32(CHAIN_POLICY, u32::from(!drop));
                w.string(CHAIN_TYPE, "filter");
            }
            w.end();
        }
        for rule in &ruleset.rules {
            w.begin(
                SUBSYS | MSG_NEWRULE,
                nl::F_REQUEST | nl::F_ACK | nl::F_CREATE | nl::F_APPEND,
                next(),
                &nfgen(family, 0),
            );
            w.string(RULE_TABLE, table);
            w.string(RULE_CHAIN, &rule.chain);
            w.open(RULE_EXPRESSIONS);
            for e in &rule.exprs {
                expr(&mut w, e);
            }
            w.close();
            w.bytes(RULE_USERDATA, &comment_tlv(&rule.comment));
            w.end();
        }
    }
    let end = next();
    w.begin(BATCH_END, nl::F_REQUEST, end, &nfgen(0, 10));
    w.end();
    (w.finish(), end)
}

/// One message that adds `elements` to a set, or deletes them.
fn set_elements<'a>(
    w: &mut Writer,
    kind: u16,
    (family, table, set): (u8, &str, &str),
    seq: u32,
    elements: impl IntoIterator<Item = &'a Element>,
) {
    let create = if kind == MSG_NEWSETELEM {
        nl::F_CREATE
    } else {
        0
    };
    w.begin(
        SUBSYS | kind,
        nl::F_REQUEST | nl::F_ACK | create,
        seq,
        &nfgen(family, 0),
    );
    w.string(ELEMENTS_TABLE, table);
    w.string(ELEMENTS_SET, set);
    w.open(ELEMENTS_LIST);
    for element in elements {
        w.open(LIST_ELEM);
        data(w, ELEMENT_KEY, &element.key);
        if let Some(left) = element.expires_ms.filter(|_| kind == MSG_NEWSETELEM) {
            w.be64(ELEMENT_TIMEOUT, left);
        }
        if let Some(comment) = element.comment.as_ref().filter(|_| kind == MSG_NEWSETELEM) {
            w.bytes(ELEMENT_USERDATA, &comment_tlv(comment));
        }
        w.close();
    }
    w.close();
    w.end();
}

/// The one transaction that puts `add` into a set and takes `remove` out, and leaves every other element and the rest of
/// the table alone. An added element takes the place of one with its key, whose time would otherwise stay. Each deletion
/// follows an addition of the same key: so it never fails because the kernel took the element out a moment ago.
#[must_use]
pub fn elements_batch(
    table: &str,
    set: &str,
    add: &[Element],
    remove: &[Element],
    first_seq: u32,
) -> (Vec<u8>, u32) {
    let mut w = Writer::new();
    let mut seq = first_seq;
    let mut next = || {
        let s = seq;
        seq += 1;
        s
    };
    w.begin(BATCH_BEGIN, nl::F_REQUEST, next(), &nfgen(0, 10));
    w.end();
    let to = (FAMILY_INET, table, set);
    for (element, stays) in remove
        .iter()
        .map(|element| (element, false))
        .chain(add.iter().map(|element| (element, true)))
    {
        set_elements(&mut w, MSG_NEWSETELEM, to, next(), [element]);
        set_elements(&mut w, MSG_DELSETELEM, to, next(), [element]);
        if stays {
            set_elements(&mut w, MSG_NEWSETELEM, to, next(), [element]);
        }
    }
    let end = next();
    w.begin(BATCH_END, nl::F_REQUEST, end, &nfgen(0, 10));
    w.end();
    (w.finish(), end)
}

/// A dump request for one message type in one family, with the table named when the kind filters by it.
#[must_use]
pub fn dump_request(kind: u16, family: u8, seq: u32, table: Option<&str>) -> Vec<u8> {
    let mut w = Writer::new();
    w.begin(
        SUBSYS | kind,
        nl::F_REQUEST | nl::F_DUMP,
        seq,
        &nfgen(family, 0),
    );
    if let Some(table) = table {
        w.string(RULE_TABLE, table);
    }
    w.end();
    w.finish()
}

/// A dump request for the elements of one set.
#[must_use]
pub fn elements_request(family: u8, seq: u32, table: &str, set: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.begin(
        SUBSYS | MSG_GETSETELEM,
        nl::F_REQUEST | nl::F_DUMP,
        seq,
        &nfgen(family, 0),
    );
    w.string(ELEMENTS_TABLE, table);
    w.string(ELEMENTS_SET, set);
    w.end();
    w.finish()
}

/// What a dump message holds, read from its attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Dumped {
    /// A table: its name and comment.
    Table {
        /// The name.
        name: String,
        /// The comment, when it has one.
        comment: Option<String>,
    },
    /// A chain and the table that owns it (Linux may dump every chain in the family).
    Chain {
        /// The table.
        table: String,
        /// The chain and its base-chain attributes.
        chain: Chain,
    },
    /// A rule: its chain, handle, comment, the packets of its first counter, and its expressions as far as this crate
    /// reads them back.
    Rule {
        /// The table.
        table: String,
        /// The chain.
        chain: String,
        /// The handle.
        handle: u64,
        /// The comment.
        comment: Option<String>,
        /// The first counter's packets, when it has one.
        packets: Option<u64>,
        /// The expressions, in order.
        exprs: Vec<Expr>,
    },
    /// A set of a [`SetKind`], and the table that owns it.
    Set {
        /// The table.
        table: String,
        /// The set.
        set: Set,
    },
    /// Some of a set's elements; a large set takes several messages.
    Elements(Vec<Element>),
}

/// One element as the kernel dumps it.
fn element(attrs: &[(u16, &[u8])]) -> Result<Element, &'static str> {
    let packets = nl::find(attrs, ELEMENT_EXPR)
        .map(|counter| {
            let counter = nl::attrs(counter)?;
            if nl::find(&counter, EXPR_NAME)
                .and_then(nl::string)
                .as_deref()
                != Some("counter")
            {
                return Err("a set element has another expression than a counter");
            }
            let counter = nl::attrs(nl::find(&counter, EXPR_DATA).unwrap_or_default())?;
            nl::find(&counter, 2)
                .and_then(nl::be64)
                .ok_or("a set element's counter has no packets")
        })
        .transpose()?;
    Ok(Element {
        key: data_value(attrs, ELEMENT_KEY)?,
        packets,
        expires_ms: nl::find(attrs, ELEMENT_EXPIRATION).and_then(nl::be64),
        comment: nl::find(attrs, ELEMENT_USERDATA).and_then(comment_of),
    })
}

/// The value of a nested `NFTA_DATA_VALUE`.
fn data_value(attrs: &[(u16, &[u8])], kind: u16) -> Result<Vec<u8>, &'static str> {
    let nested = nl::attrs(nl::find(attrs, kind).unwrap_or_default())?;
    Ok(nl::find(&nested, DATA_VALUE).unwrap_or_default().to_vec())
}

/// One expression read back, in the IR [`expr`] writes. An expression this crate does not write is [`Expr::Other`].
fn decode(name: &str, data: &[(u16, &[u8])]) -> Result<Expr, &'static str> {
    let num = |kind| nl::find(data, kind).and_then(nl::be32).unwrap_or(0);
    // Linux dumps aligned data registers as NFT_REG_1..4. Each aliases four REG32 slots.
    let reg = |kind| match num(kind) {
        legacy @ 1..=4 => REG32 + (legacy - 1) * 4,
        other => other,
    };
    Ok(match name {
        "meta" if num(2) == 3 && reg(3) == REG32 => Expr::SetMark,
        "meta" => match num(2) {
            3 => Expr::Meta {
                key: MetaKey::MARK,
                dreg: reg(1),
            },
            17 => Expr::Meta {
                key: MetaKey::BRI_IIFNAME,
                dreg: reg(1),
            },
            21 => Expr::Meta {
                key: MetaKey::IIFGROUP,
                dreg: reg(1),
            },
            6 => Expr::Meta {
                key: MetaKey::IIFNAME,
                dreg: reg(1),
            },
            7 => Expr::Meta {
                key: MetaKey::OIFNAME,
                dreg: reg(1),
            },
            15 => Expr::Meta {
                key: MetaKey::NFPROTO,
                dreg: reg(1),
            },
            16 => Expr::Meta {
                key: MetaKey::L4PROTO,
                dreg: reg(1),
            },
            _ => Expr::Other("meta".to_owned()),
        },
        "cmp" => {
            let op = match num(2) {
                0 => CmpOp::EQ,
                1 => CmpOp::NEQ,
                3 => CmpOp::LTE,
                5 => CmpOp::GTE,
                _ => return Ok(Expr::Other("cmp".to_owned())),
            };
            Expr::Cmp {
                sreg: reg(1),
                op,
                data: data_value(data, 3)?,
            }
        }
        "payload" => {
            let base = match num(2) {
                1 => Base::NETWORK,
                2 => Base::TRANSPORT,
                _ => return Ok(Expr::Other("payload".to_owned())),
            };
            Expr::Payload {
                dreg: reg(1),
                base,
                offset: num(3),
                len: num(4),
            }
        }
        "bitwise" if reg(1) == reg(2) && num(6) == 0 => Expr::Bitwise {
            reg: reg(2),
            mask: data_value(data, 4)?,
            xor: data_value(data, 5)?,
        },
        "ct" => {
            let key = match num(2) {
                0 => CtKey::STATE,
                1 => CtKey::DIRECTION,
                2 => CtKey::STATUS,
                10 => CtKey::PROTOCOL,
                12 => CtKey::PROTO_DST,
                19 => CtKey::SRC_IP,
                20 => CtKey::DST_IP,
                21 => CtKey::SRC_IP6,
                _ => return Ok(Expr::Other("ct".to_owned())),
            };
            Expr::Ct {
                dreg: reg(1),
                key,
                direction: nl::find(data, 3).and_then(|d| d.first().copied()),
            }
        }
        "counter" => Expr::Counter,
        "dynset" if num(3) == DYNSET_UPDATE => {
            let counter = nl::attrs(nl::find(data, 7).unwrap_or_default())?;
            if nl::find(&counter, EXPR_NAME)
                .and_then(nl::string)
                .as_deref()
                != Some("counter")
            {
                return Ok(Expr::Other("dynset".to_owned()));
            }
            Expr::Record {
                set: nl::find(data, 1).and_then(nl::string).unwrap_or_default(),
                key: reg(4),
            }
        }
        // NFTA_LOOKUP_DREG 3 and FLAGS 5 are a map's and an inverted lookup.
        "lookup" if nl::find(data, 3).is_none() && num(5) == 0 => Expr::Lookup {
            set: nl::find(data, 1).and_then(nl::string).unwrap_or_default(),
            key: reg(2),
        },
        "immediate" if num(1) == REG_VERDICT => {
            let nested = nl::attrs(nl::find(data, 2).unwrap_or_default())?;
            let verdict = nl::attrs(nl::find(&nested, DATA_VERDICT).unwrap_or_default())?;
            match nl::find(&verdict, VERDICT_CODE).and_then(nl::be32) {
                Some(1) => Expr::Verdict(Verdict::Accept),
                Some(0) => Expr::Verdict(Verdict::Drop),
                _ => Expr::Other("immediate".to_owned()),
            }
        }
        other => Expr::Other(other.to_owned()),
    })
}

/// Reads one dump message (after its `nfgenmsg`) of `kind`.
///
/// # Errors
///
/// Malformed attributes.
pub fn parse(kind: u16, payload: &[u8]) -> Result<Option<Dumped>, &'static str> {
    let attrs = nl::attrs(payload.get(4..).ok_or("short nf_tables message")?)?;
    let text = |kind| {
        nl::find(&attrs, kind)
            .and_then(nl::string)
            .unwrap_or_default()
    };
    Ok(match kind & 0xff {
        MSG_NEWTABLE => Some(Dumped::Table {
            name: text(TABLE_NAME),
            comment: nl::find(&attrs, TABLE_USERDATA).and_then(comment_of),
        }),
        MSG_NEWCHAIN => {
            let base = if let Some(hook) = nl::find(&attrs, CHAIN_HOOK) {
                let hook = nl::attrs(hook)?;
                let number = nl::find(&hook, HOOK_HOOKNUM)
                    .and_then(nl::be32)
                    .ok_or("missing chain hook")?;
                let priority = nl::find(&hook, HOOK_PRIORITY)
                    .and_then(nl::be32)
                    .ok_or("missing chain priority")?;
                let drop = match nl::find(&attrs, CHAIN_POLICY).and_then(nl::be32) {
                    Some(0) => true,
                    Some(1) => false,
                    _ => return Err("invalid chain policy"),
                };
                Some((
                    Hook(number),
                    i32::from_ne_bytes(priority.to_ne_bytes()),
                    drop,
                ))
            } else {
                None
            };
            Some(Dumped::Chain {
                table: text(CHAIN_TABLE),
                chain: Chain {
                    name: text(CHAIN_NAME),
                    base,
                },
            })
        }
        MSG_NEWRULE => {
            let mut packets = None;
            let mut exprs = Vec::new();
            if let Some(list) = nl::find(&attrs, RULE_EXPRESSIONS) {
                for (_, element) in nl::attrs(list)? {
                    let fields = nl::attrs(element)?;
                    let name = nl::find(&fields, EXPR_NAME)
                        .and_then(nl::string)
                        .unwrap_or_default();
                    let data = nl::attrs(nl::find(&fields, EXPR_DATA).unwrap_or_default())?;
                    if name == "counter" && packets.is_none() {
                        packets = nl::find(&data, 2).and_then(nl::be64);
                    }
                    exprs.push(decode(&name, &data)?);
                }
            }
            Some(Dumped::Rule {
                table: text(RULE_TABLE),
                chain: text(RULE_CHAIN),
                handle: nl::find(&attrs, RULE_HANDLE)
                    .and_then(nl::be64)
                    .unwrap_or(0),
                comment: nl::find(&attrs, RULE_USERDATA).and_then(comment_of),
                packets,
                exprs,
            })
        }
        MSG_NEWSET => {
            let num = |kind| nl::find(&attrs, kind).and_then(nl::be32).unwrap_or(0);
            let desc = nl::attrs(nl::find(&attrs, SET_DESC).unwrap_or_default())?;
            // The kernel leaves the flags out when there are none.
            SetKind::of(num(SET_FLAGS)).map(|kind| Dumped::Set {
                table: text(SET_TABLE),
                set: Set {
                    name: text(SET_NAME),
                    key_type: num(SET_KEY_TYPE),
                    key_len: num(SET_KEY_LEN),
                    size: nl::find(&desc, SET_DESC_SIZE)
                        .and_then(nl::be32)
                        .unwrap_or(0),
                    timeout_ms: nl::find(&attrs, SET_TIMEOUT)
                        .and_then(nl::be64)
                        .unwrap_or(0),
                    kind,
                },
            })
        }
        MSG_NEWSETELEM => Some(Dumped::Elements(
            nl::attrs(nl::find(&attrs, ELEMENTS_LIST).unwrap_or_default())?
                .into_iter()
                .map(|(_, value)| element(&nl::attrs(value)?))
                .collect::<Result<_, _>>()?,
        )),
        _ => None,
    })
}

/// Maximum attempts when the kernel marks a netfilter dump interrupted (`NLM_F_DUMP_INTR`).
#[cfg(any(test, target_os = "linux"))]
pub(crate) const DUMP_ATTEMPTS: usize = 5;

/// Linux `ENOENT` in netlink error payloads (a missing table is an empty answer).
#[cfg(any(test, target_os = "linux"))]
const LINUX_ENOENT: i32 = 2;
/// Linux `EIO` fallback for truncated error payloads or out-of-range errno values.
#[cfg(any(test, target_os = "linux"))]
const LINUX_EIO: i32 = 5;

#[cfg(any(test, target_os = "linux"))]
fn os_error(code: i32) -> std::io::Error {
    let raw = i32::try_from(code.unsigned_abs()).unwrap_or(LINUX_EIO);
    std::io::Error::from_raw_os_error(raw)
}

/// Reads one netfilter dump, checking `NLMSG_DONE`'s 4-byte errno and retrying up to
/// [`DUMP_ATTEMPTS`] times when the kernel sets [`nl::F_DUMP_INTR`] on any message.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn collect_dump<R, T>(
    mut next_seq: impl FnMut() -> u32,
    mut start: impl FnMut(u32) -> std::io::Result<R>,
    parse: impl Fn(u16, &[u8]) -> Result<Option<T>, &'static str>,
) -> Result<Vec<T>, crate::Failure>
where
    R: FnMut(&mut [u8]) -> std::io::Result<usize>,
{
    let read_failed =
        |e: &dyn std::fmt::Display| crate::Failure::new("firewall.read_failed", e.to_string());
    let mut recv = vec![0u8; 1 << 17];
    for attempt in 0..DUMP_ATTEMPTS {
        let seq = next_seq();
        let mut read = start(seq).map_err(|e| read_failed(&e))?;
        let mut out = Vec::new();
        let mut interrupted = false;
        loop {
            let n = read(&mut recv).map_err(|e| read_failed(&e))?;
            if n == 0 {
                return Err(read_failed(&"empty netlink datagram"));
            }
            if n == recv.len() {
                return Err(read_failed(&"netlink datagram filled the receive buffer"));
            }
            for message in nl::messages(&recv[..n]).map_err(|e| read_failed(&e))? {
                if message.seq != seq {
                    continue;
                }
                if message.flags & nl::F_DUMP_INTR != 0 {
                    interrupted = true;
                    break;
                }
                match message.kind {
                    nl::NLMSG_DONE => {
                        let errno = nl::done_errno(message.payload);
                        if errno == 0 {
                            return Ok(out);
                        }
                        return Err(read_failed(&os_error(errno)));
                    }
                    nl::NLMSG_ERROR => {
                        let (code, _) = nl::error(message.payload).unwrap_or((-LINUX_EIO, 0));
                        if code == 0 {
                            continue;
                        }
                        // A missing table is an empty answer.
                        if code == -LINUX_ENOENT {
                            return Ok(out);
                        }
                        return Err(read_failed(&os_error(code)));
                    }
                    kind => {
                        if let Some(dumped) =
                            parse(kind, message.payload).map_err(|e| read_failed(&e))?
                        {
                            out.push(dumped);
                        }
                    }
                }
            }
            if interrupted {
                if attempt + 1 < DUMP_ATTEMPTS {
                    break;
                }
                return Err(read_failed(&"interrupted netlink dump"));
            }
        }
    }
    Err(read_failed(&"interrupted netlink dump"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_round_trips_through_the_tlv() {
        assert_eq!(comment_tlv("ab"), vec![0, 3, b'a', b'b', 0]);
        assert_eq!(
            comment_of(&comment_tlv("orbit:x")).as_deref(),
            Some("orbit:x")
        );
        // Another TLV before the comment is skipped; a truncated one ends the walk.
        assert_eq!(comment_of(&[1, 1, 9, 0, 2, b'z', 0]).as_deref(), Some("z"));
        assert_eq!(comment_of(&[0, 9, b'a']), None);
    }

    #[test]
    fn the_batch_adds_deletes_and_adds_the_table_between_begin_and_end() {
        let ruleset = Ruleset {
            table: "t".into(),
            comment: "c".into(),
            sets: Vec::new(),
            elements: Vec::new(),
            chains: vec![Chain {
                name: "input".into(),
                base: Some((Hook::INPUT, 0, true)),
            }],
            rules: vec![Rule {
                chain: "input".into(),
                comment: "r".into(),
                exprs: vec![Expr::Verdict(Verdict::Accept)],
            }],
        };
        let (buf, end) = replace_batch("t", Some(&ruleset), 100);
        let kinds: Vec<_> = nl::messages(&buf)
            .unwrap()
            .iter()
            .map(|m| (m.kind, m.seq))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (BATCH_BEGIN, 100),
                (SUBSYS | MSG_NEWTABLE, 101),
                (SUBSYS | MSG_DELTABLE, 102),
                (SUBSYS | MSG_NEWTABLE, 103),
                (SUBSYS | MSG_NEWCHAIN, 104),
                (SUBSYS | MSG_NEWRULE, 105),
                (BATCH_END, 106),
            ]
        );
        assert_eq!(end, 106);
        let (delete, _) = replace_batch("t", None, 1);
        assert_eq!(
            nl::messages(&delete).unwrap().len(),
            4,
            "begin, add, delete, end"
        );
    }

    #[test]
    fn a_chain_carries_its_hook_signed_priority_and_policy() {
        let ruleset = Ruleset {
            table: "t".into(),
            comment: "c".into(),
            chains: vec![Chain {
                name: "forward".into(),
                base: Some((Hook::FORWARD, -1, true)),
            }],
            ..Ruleset::default()
        };
        let (buf, _) = replace_batch("t", Some(&ruleset), 1);
        let messages = nl::messages(&buf).unwrap();
        assert_eq!(
            parse(messages[4].kind, messages[4].payload).unwrap(),
            Some(Dumped::Chain {
                table: "t".into(),
                chain: ruleset.chains[0].clone()
            })
        );
        let attrs = nl::attrs(&messages[4].payload[4..]).unwrap();
        let hook = nl::attrs(nl::find(&attrs, CHAIN_HOOK).unwrap()).unwrap();
        assert_eq!(nl::find(&hook, HOOK_HOOKNUM), Some(&2u32.to_be_bytes()[..]));
        assert_eq!(
            nl::find(&hook, HOOK_PRIORITY),
            Some(&u32::MAX.to_be_bytes()[..])
        );
        assert_eq!(
            nl::find(&attrs, CHAIN_POLICY),
            Some(&0u32.to_be_bytes()[..]),
            "NF_DROP"
        );
        assert_eq!(nl::find(&attrs, CHAIN_TYPE), Some(&b"filter\0"[..]));
    }

    #[test]
    fn kernel_register_aliases_round_trip_and_a_different_bitwise_source_does_not() {
        let mask = [0xff, 0xff, 0, 0];
        let bitwise = |source| {
            let mut w = Writer::new();
            w.be32(1, source);
            w.be32(2, 1); // Linux dumps NFT_REG32_00 as NFT_REG_1.
            w.be32(3, 4);
            data(&mut w, 4, &mask);
            data(&mut w, 5, &[0; 4]);
            w.be32(6, 0); // NFT_BITWISE_BOOL
            decode("bitwise", &nl::attrs(&w.finish()).unwrap()).unwrap()
        };
        let expected = Expr::Bitwise {
            reg: REG32,
            mask: mask.to_vec(),
            xor: vec![0; 4],
        };
        assert_eq!(bitwise(1), expected);
        assert_eq!(bitwise(REG32), expected);
        assert_ne!(bitwise(REG32 + 1), expected);
    }

    #[test]
    fn retired_immediate_verdict_is_an_unknown_expression() {
        let mut attrs = Writer::new();
        attrs.open(2);
        attrs.open(DATA_VERDICT);
        attrs.be32(VERDICT_CODE, u32::from_ne_bytes((-4i32).to_ne_bytes()));
        attrs.close();
        attrs.close();
        let data = attrs.finish();
        let data = nl::attrs(&data).unwrap();
        assert_eq!(
            decode("immediate", &data).unwrap(),
            Expr::Other("immediate".into())
        );
    }

    #[test]
    fn a_rule_dump_gives_its_comment_handle_and_counter() {
        // Build a NEWRULE as the kernel would send it: nfgenmsg, then attributes.
        let mut w = Writer::new();
        w.begin(SUBSYS | MSG_NEWRULE, 0, 1, &nfgen(FAMILY_INET, 0));
        w.string(RULE_TABLE, "t");
        w.string(RULE_CHAIN, "input");
        w.be64(RULE_HANDLE, 42);
        w.open(RULE_EXPRESSIONS);
        w.open(LIST_ELEM);
        w.string(EXPR_NAME, "counter");
        w.open(EXPR_DATA);
        w.be64(1, 999);
        w.be64(2, 7);
        w.close();
        w.close();
        w.close();
        w.bytes(RULE_USERDATA, &comment_tlv("orbit:x"));
        w.end();
        let buf = w.finish();
        let message = &nl::messages(&buf).unwrap()[0];
        assert_eq!(
            parse(message.kind, message.payload).unwrap(),
            Some(Dumped::Rule {
                table: "t".into(),
                chain: "input".into(),
                handle: 42,
                comment: Some("orbit:x".into()),
                packets: Some(7),
                exprs: vec![Expr::Counter]
            })
        );
    }

    #[test]
    fn sets_their_elements_and_the_rules_that_name_them_round_trip() {
        let rule = |expr| Rule {
            chain: "input".into(),
            comment: "r".into(),
            exprs: vec![expr],
        };
        let ruleset = Ruleset {
            table: "t".into(),
            comment: "c".into(),
            sets: vec![
                Set {
                    name: "flows".into(),
                    key_type: 0x1c_730d,
                    key_len: 16,
                    size: 1024,
                    timeout_ms: 2_592_000_000,
                    kind: SetKind::Dynamic,
                },
                Set {
                    name: "ports".into(),
                    key_type: 13,
                    key_len: 2,
                    size: 0,
                    timeout_ms: 0,
                    kind: SetKind::Timed,
                },
                Set {
                    name: "peers".into(),
                    key_type: TYPE_IPV6,
                    key_len: 16,
                    size: 0,
                    timeout_ms: 0,
                    kind: SetKind::Fixed,
                },
            ],
            elements: [
                ("ports", vec![0, 22], Some(90_000)),
                ("peers", vec![0xfd; 16], None),
                ("peers", vec![0xfe; 16], None),
            ]
            .map(|(set, key, expires_ms)| {
                let packets = None;
                let element = Element {
                    key,
                    packets,
                    expires_ms,
                    comment: None,
                };
                (set.to_owned(), element)
            })
            .into(),
            chains: Vec::new(),
            rules: vec![
                rule(Expr::Record {
                    set: "flows".into(),
                    key: REG32,
                }),
                rule(Expr::Lookup {
                    set: "ports".into(),
                    key: REG32,
                }),
            ],
        };
        let (buf, _) = replace_batch("t", Some(&ruleset), 1);
        let messages = nl::messages(&buf).unwrap();
        let read: Vec<_> = messages
            .iter()
            .filter_map(|m| parse(m.kind, m.payload).unwrap())
            .filter(|dumped| matches!(dumped, Dumped::Set { .. } | Dumped::Rule { .. }))
            .map(|dumped| match dumped {
                Dumped::Set { table, set } => (table, Ok(set)),
                Dumped::Rule { table, exprs, .. } => (table, Err(exprs)),
                _ => unreachable!(),
            })
            .collect();
        let t = || "t".to_owned();
        assert_eq!(
            read,
            [
                (t(), Ok(ruleset.sets[0].clone())),
                (t(), Ok(ruleset.sets[1].clone())),
                (t(), Ok(ruleset.sets[2].clone())),
                (t(), Err(ruleset.rules[0].exprs.clone())),
                (t(), Err(ruleset.rules[1].exprs.clone())),
            ],
            "a set comes before the rule that names it"
        );
        // The element is sent with its timeout. A dump answers with what is left of it.
        let sent = messages
            .iter()
            .find(|m| m.kind == SUBSYS | MSG_NEWSETELEM)
            .unwrap();
        let attrs = nl::attrs(&sent.payload[4..]).unwrap();
        let list = nl::attrs(nl::find(&attrs, ELEMENTS_LIST).unwrap()).unwrap();
        let element = nl::attrs(list[0].1).unwrap();
        assert_eq!(data_value(&element, ELEMENT_KEY).unwrap(), [0, 22]);
        assert_eq!(
            nl::find(&element, ELEMENT_TIMEOUT).and_then(nl::be64),
            Some(90_000)
        );
        // One message holds all fixed elements of a set, and they read back as they were sent.
        let fixed: Vec<_> = messages
            .iter()
            .filter(|m| m.kind == SUBSYS | MSG_NEWSETELEM)
            .skip(1)
            .map(|m| parse(m.kind, m.payload).unwrap().unwrap())
            .collect();
        let peers = ruleset.elements[1..].iter().map(|(_, e)| e.clone());
        assert_eq!(fixed, [Dumped::Elements(peers.collect())]);
    }

    /// One `NFT_MSG_NEWSETELEM` as the kernel dumps it.
    fn elements_msg(seq: u32, elements: &[Element]) -> Vec<u8> {
        let mut w = Writer::new();
        w.begin(SUBSYS | MSG_NEWSETELEM, 0, seq, &nfgen(FAMILY_INET, 0));
        w.string(ELEMENTS_TABLE, "t");
        w.string(ELEMENTS_SET, "flows");
        w.open(ELEMENTS_LIST);
        for element in elements {
            w.open(LIST_ELEM);
            data(&mut w, ELEMENT_KEY, &element.key);
            w.open(ELEMENT_EXPR);
            w.string(EXPR_NAME, "counter");
            w.open(EXPR_DATA);
            w.be64(1, 999);
            w.be64(2, element.packets.unwrap());
            w.close();
            w.close();
            w.be64(ELEMENT_EXPIRATION, element.expires_ms.unwrap());
            w.close();
        }
        w.close();
        w.end();
        w.finish()
    }

    #[test]
    fn elements_round_trip_with_their_counter_and_expiry() {
        let elements = [
            Element {
                key: vec![10, 44, 0, 2, 10, 44, 0, 1, 6, 0, 0, 0, 0x15, 0x38, 0, 0],
                packets: Some(7),
                expires_ms: Some(2_591_999_000),
                comment: None,
            },
            Element {
                key: vec![1; 16],
                packets: Some(u64::MAX),
                expires_ms: Some(1),
                comment: None,
            },
        ];
        // The elements of one set can span messages.
        let mut datagram = elements_msg(5, &elements[..1]);
        datagram.extend(elements_msg(5, &elements[1..]));
        datagram.extend(done_msg(5, 0, 0));
        let (_, start) = feed_datagrams(vec![vec![datagram]]);
        assert_eq!(
            collect_dump(|| 5, start, parse).unwrap(),
            elements.map(|element| Dumped::Elements(vec![element]))
        );
        // An element without a counter has no zero packets, and one without an expiry stays.
        let mut bare = Writer::new();
        data(&mut bare, ELEMENT_KEY, &[1; 16]);
        assert_eq!(
            element(&nl::attrs(&bare.finish()).unwrap()).unwrap(),
            Element {
                key: vec![1; 16],
                packets: None,
                expires_ms: None,
                comment: None,
            }
        );
    }

    fn table_msg(seq: u32, flags: u16, name: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.begin(SUBSYS | MSG_NEWTABLE, flags, seq, &nfgen(FAMILY_INET, 0));
        w.string(TABLE_NAME, name);
        w.end();
        w.finish()
    }

    fn done_msg(seq: u32, flags: u16, errno: i32) -> Vec<u8> {
        let mut w = Writer::new();
        w.begin(nl::NLMSG_DONE, flags, seq, &errno.to_ne_bytes());
        w.end();
        w.finish()
    }

    type DatagramReader = Box<dyn FnMut(&mut [u8]) -> std::io::Result<usize>>;

    fn feed_datagrams(
        attempts: Vec<Vec<Vec<u8>>>,
    ) -> (
        std::rc::Rc<std::cell::Cell<usize>>,
        impl FnMut(u32) -> std::io::Result<DatagramReader>,
    ) {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let calls_ref = std::rc::Rc::clone(&calls);
        let mut iter = attempts.into_iter();
        let start = move |_seq: u32| {
            calls_ref.set(calls_ref.get() + 1);
            let mut datagrams = iter.next().unwrap_or_default().into_iter();
            let reader: DatagramReader = Box::new(move |buf: &mut [u8]| {
                let bytes = datagrams
                    .next()
                    .ok_or_else(|| std::io::Error::other("unexpected extra recv"))?;
                buf[..bytes.len()].copy_from_slice(&bytes);
                Ok(bytes.len())
            });
            Ok(reader)
        };
        (calls, start)
    }

    #[test]
    fn collect_dump_checks_nlmsg_done_errno() {
        let mut seq = 10u32;
        let next = || {
            seq += 1;
            seq
        };
        let mut ok_datagram = table_msg(11, 0, "orbit_firewall");
        ok_datagram.extend_from_slice(&done_msg(11, 0, 0));
        let (_, start) = feed_datagrams(vec![vec![ok_datagram]]);
        let dumped = collect_dump(next, start, parse).unwrap();
        assert_eq!(
            dumped,
            vec![Dumped::Table {
                name: "orbit_firewall".into(),
                comment: None,
            }]
        );

        let mut err_datagram = table_msg(12, 0, "orbit_firewall");
        err_datagram.extend_from_slice(&done_msg(12, 0, -12)); // -ENOMEM
        let (_, start) = feed_datagrams(vec![vec![err_datagram]]);
        let err = collect_dump(|| 12, start, parse).unwrap_err();
        assert_eq!(err.code, "firewall.read_failed");
        assert!(
            err.detail.contains("12"),
            "expected ENOMEM errno in detail: {}",
            err.detail
        );
    }

    #[test]
    fn collect_dump_retries_on_dump_intr_and_fails_after_bounded_attempts() {
        // Attempt 1: interrupted on a data message; attempt 2: interrupted on NLMSG_DONE;
        // attempt 3: clean dump — only attempt 3's table is returned.
        let mut seq = 100u32;
        let next = || {
            seq += 1;
            seq
        };
        let mut attempt_1 = table_msg(101, nl::F_DUMP_INTR, "stale_1");
        attempt_1.extend_from_slice(&done_msg(101, nl::F_DUMP_INTR, 0));

        let mut attempt_2 = table_msg(102, 0, "stale_2");
        attempt_2.extend_from_slice(&done_msg(102, nl::F_DUMP_INTR, 0));

        let mut attempt_3 = table_msg(103, 0, "fresh");
        attempt_3.extend_from_slice(&done_msg(103, 0, 0));

        let (calls, start) =
            feed_datagrams(vec![vec![attempt_1], vec![attempt_2], vec![attempt_3]]);
        let dumped = collect_dump(next, start, parse).unwrap();
        assert_eq!(calls.get(), 3);
        assert_eq!(
            dumped,
            vec![Dumped::Table {
                name: "fresh".into(),
                comment: None,
            }]
        );

        // Exhausting all retries returns a bounded read_failed error.
        let all_interrupted: Vec<Vec<Vec<u8>>> = (1..=u32::try_from(DUMP_ATTEMPTS).unwrap())
            .map(|s| vec![done_msg(s, nl::F_DUMP_INTR, 0)])
            .collect();
        let mut s = 0u32;
        let (calls, start) = feed_datagrams(all_interrupted);
        let err = collect_dump(
            || {
                s += 1;
                s
            },
            start,
            parse,
        )
        .unwrap_err();
        assert_eq!(calls.get(), DUMP_ATTEMPTS);
        assert_eq!(err.code, "firewall.read_failed");
        assert!(err.detail.contains("interrupted"), "{}", err.detail);
    }
}

//! A redirect namespace's table of names: each name its own target, or retired.
//!
//! Rules reshape a URL scheme; a table says "this name points here", for a few names or
//! for thousands. A `redirect` namespace names its table by IRI (`"table":
//! "urn:file:id.names.json"`), and the table is read through the kernel as a hosted
//! namespace's `source` is, so the registry entry stays small and changing one name
//! rewrites only the table.
//!
//! ```json
//! {"rows": [
//!   {"name": "report", "target": "https://example.org/report.pdf"},
//!   {"name": "old/page", "target": "https://example.org/page", "status": 301},
//!   {"name": "gone", "retired": "withdrawn by its author"}
//! ]}
//! ```
//!
//! An exact row answers first, then the rules, then the namespace's target. With
//! `"names": "exact"` there is no target: a name with no row and no rule is not held.
//!
//! A table is refused whole, naming the namespace and the row, for a repeated name, a
//! name not in canonical form or holding a space or a control character, a target a
//! rule would refuse, a status a rule may not have (or 301 or 308 where the namespace
//! pins a recovery key), an unknown or repeated key, a retired row with no reason, or
//! more bytes than `limits.max_table_bytes`. A table that cannot be read at all is
//! refused the same way. A refused table answers only for its own namespace: each name
//! under it answers a 500 that says only that the namespace's table is refused, and
//! every other namespace is served as before. The row and the reason go to the server's
//! log (once when first found; a table read as of a date is not logged), to `--check`,
//! and to the namespace's owner at [`ROWS_TEMPLATE`].
//!
//! The parsed table is kept by tenant, namespace and table IRI, with the content ID of
//! the document it was parsed from, so only the first read after the document changes
//! parses it again. A lookup asks [`ID_TEMPLATE`] for that content ID: when the table's
//! source is cacheable, the kernel answers it from cache until the table changes, so a
//! lookup neither reads nor hashes the table. When the source is not cacheable (the
//! standalone server without `--cache-files`), each lookup reads the table and hashes
//! its bytes, which costs time in proportion to its size; see the README.

use crate::history::{read_as_of, AsOf};
use crate::iri::{is_iri, name_segments};
use crate::registry::{Namespace, Registry, Strategy};
use crate::rules::{status_from_json, status_refusal, RedirectStatus, Rule};
use crate::tenant::tenant_of;
use ikigai_core::{
    ActionSpec, ArgSpec, AsyncFnEndpoint, ContentId, Description, Error, Invocation, InvokeFuture,
    Iri, ReprType, Representation, Result, Verb,
};
use serde::de::{Deserializer, MapAccess, SeqAccess, Visitor};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

/// One row of a table, by name: `urn:name:namespace:prefix:{prefix}:name:{name}`.
pub const ROW_TEMPLATE: &str = "urn:name:namespace:prefix:{prefix}:name:{name}";

/// Every row of a table: `urn:name:namespace:prefix:{prefix}:name`.
pub const ROWS_TEMPLATE: &str = "urn:name:namespace:prefix:{prefix}:name";

/// The content ID of the table a namespace names, as plain text:
/// `urn:name:table-id:prefix:{prefix}`. A lookup reads this rather than the table, so
/// while the kernel holds it, a lookup neither reads nor hashes the table.
pub const ID_TEMPLATE: &str = "urn:name:table-id:prefix:{prefix}";

const ID_PREFIX: &str = "urn:name:table-id:prefix:";
const APPLICATION_JSON: &str = "application/json";
const TEXT_PLAIN: &str = "text/plain;charset=utf-8";
const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";

/// The key a repeated key leaves in an object as it is read. It begins with NUL, which
/// no key a table may hold does.
const REPEATED: &str = "\u{0}repeated";

/// What one row answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// A redirect to `target`, with the row's own status if it names one.
    To {
        /// Where the name goes.
        target: String,
        /// The row's status; `None` means the namespace's.
        status: Option<RedirectStatus>,
    },
    /// The name is retired, for this reason: HTTP answers 410.
    Retired(String),
}

/// A namespace's table, parsed and checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Table {
    /// The separator a name's segments are joined by: `/` under a path, `:` under an IRI.
    separator: char,
    /// Each name, in canonical form, and what it answers.
    rows: HashMap<String, Answer>,
    /// The names in the order the table writes them, for listing.
    order: Vec<String>,
}

thread_local! {
    static PARSES: Cell<usize> = const { Cell::new(0) };
    static HASHES: Cell<usize> = const { Cell::new(0) };
    static LOGGED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Every line this thread has written to the log about a table: for tests of what the
/// log says, and how often.
#[doc(hidden)]
pub fn logged_on_this_thread() -> Vec<String> {
    LOGGED.with(|lines| lines.borrow().clone())
}

/// Write `line` to the server's log (standard error).
fn log(line: String) {
    eprintln!("{line}");
    LOGGED.with(|lines| lines.borrow_mut().push(line));
}

/// How many times this thread has hashed a table's bytes: for tests that a lookup over
/// a cacheable table does not.
#[doc(hidden)]
pub fn hashes_on_this_thread() -> usize {
    HASHES.with(Cell::get)
}

/// How many tables this thread has parsed: for tests that a cached read does not parse.
#[doc(hidden)]
pub fn parses_on_this_thread() -> usize {
    PARSES.with(Cell::get)
}

impl Table {
    /// The row for the segments below the prefix, if there is one: one hash probe.
    pub fn get(&self, below: &[&str]) -> Option<(&str, &Answer)> {
        let key = below.join(&self.separator.to_string()[..]);
        self.rows.get_key_value(&key).map(|(k, v)| (k.as_str(), v))
    }

    /// The row named `name`, as the table writes it.
    pub fn row(&self, name: &str) -> Option<&Answer> {
        self.rows.get(name)
    }

    /// How many rows it holds.
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// Whether it holds no rows.
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Parse the table of the namespace `prefix`, one that pins no recovery key,
    /// refusing it whole with the clause naming the row.
    pub fn parse(prefix: &str, bytes: &[u8]) -> std::result::Result<Table, String> {
        Table::parse_with(prefix, bytes, false)
    }

    /// Parse the table of `namespace`, refusing it whole with the clause naming the row.
    /// A namespace that pins a recovery key refuses a row answering 301 or 308.
    pub fn parse_for(namespace: &Namespace, bytes: &[u8]) -> std::result::Result<Table, String> {
        Table::parse_with(&namespace.prefix, bytes, namespace.recovery.is_some())
    }

    fn parse_with(prefix: &str, bytes: &[u8], pinned: bool) -> std::result::Result<Table, String> {
        PARSES.with(|n| n.set(n.get() + 1));
        let Strict(raw) =
            serde_json::from_slice(bytes).map_err(|e| format!("it is not JSON: {e}"))?;
        let object = raw
            .as_object()
            .ok_or("it must be an object holding \"rows\"")?;
        if let Some(key) = object.get(REPEATED) {
            return Err(format!(
                "it repeats the key {key}; a key appears once in an object"
            ));
        }
        if let Some(key) = object.keys().find(|k| *k != "rows") {
            return Err(format!(
                "it has the unknown key {key:?}; a table holds only \"rows\""
            ));
        }
        let rows = object
            .get("rows")
            .and_then(serde_json::Value::as_array)
            .ok_or("its \"rows\" must be a list")?;
        let separator = if is_iri(prefix) { ':' } else { '/' };
        let mut table = Table {
            separator,
            rows: HashMap::with_capacity(rows.len()),
            order: Vec::with_capacity(rows.len()),
        };
        for (place, row) in rows.iter().enumerate() {
            let place = place + 1;
            let name = row
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let refuse = |why: String| format!("row {place} ({name:?}) {why}");
            let fields = row
                .as_object()
                .ok_or_else(|| refuse("is not an object".into()))?;
            if let Some(key) = fields.get(REPEATED) {
                return Err(refuse(format!(
                    "repeats the key {key}; a key appears once in a row"
                )));
            }
            if let Some(key) = fields
                .keys()
                .find(|k| !matches!(k.as_str(), "name" | "target" | "status" | "retired"))
            {
                return Err(refuse(format!("has the unknown key {key:?}")));
            }
            if !matches!(fields.get("name"), Some(serde_json::Value::String(_))) {
                return Err(refuse("names no name".into()));
            }
            if let Some(what) = unaskable(name) {
                return Err(refuse(format!(
                    "holds {what} in its name, which no plain request can ask for"
                )));
            }
            if canonical(prefix, name).as_deref() != Some(name) {
                let wanted = canonical(prefix, name)
                    .map(|c| format!(": write {c:?}"))
                    .unwrap_or_default();
                return Err(refuse(format!("is not a name in canonical form{wanted}")));
            }
            let answer = match (fields.get("target"), fields.get("retired")) {
                (Some(_), Some(_)) => {
                    return Err(refuse("has both a target and retired: write one".into()))
                }
                (None, Some(reason)) => {
                    if fields.contains_key("status") {
                        return Err(refuse("is retired, so it has no status".into()));
                    }
                    match reason.as_str().map(str::trim) {
                        Some(reason) if !reason.is_empty() => Answer::Retired(reason.into()),
                        _ => return Err(refuse("is retired with no reason".into())),
                    }
                }
                (Some(target), None) => {
                    let target = target
                        .as_str()
                        .ok_or_else(|| refuse("has a target that is not a string".into()))?;
                    Rule {
                        pattern: "row".into(),
                        target: target.into(),
                        status: None,
                    }
                    .check()
                    .map_err(refuse)?;
                    let status = match fields.get("status") {
                        None => None,
                        Some(value) => Some(
                            status_from_json(value).ok_or_else(|| refuse(status_refusal(value)))?,
                        ),
                    };
                    if let Some(code) = status.map(|s| s.code()).filter(|c| matches!(c, 301 | 308))
                    {
                        if pinned {
                            return Err(refuse(format!(
                                "answers {code}, and the namespace pins a recovery key, so no \
                                 row can answer 301 or 308: a browser keeps a permanent \
                                 redirect and no later log can reach it; use 302 or 307"
                            )));
                        }
                    }
                    Answer::To {
                        target: target.into(),
                        status,
                    }
                }
                (None, None) => return Err(refuse("has neither a target nor retired".into())),
            };
            if table.rows.insert(name.to_string(), answer).is_some() {
                return Err(refuse("repeats a name an earlier row holds".into()));
            }
            table.order.push(name.to_string());
        }
        Ok(table)
    }

    /// The rows as JSON, in the table's order.
    fn to_json(&self, names: &[&str]) -> serde_json::Value {
        serde_json::Value::Array(
            names
                .iter()
                .filter_map(|name| self.rows.get(*name).map(|answer| row_json(name, answer)))
                .collect(),
        )
    }
}

/// What in `name` no plain request could ask for: a space, or a control character.
/// A newline would also split the tab-separated line a resolution is written as.
fn unaskable(name: &str) -> Option<String> {
    let found = name.chars().find(|c| c.is_whitespace() || c.is_control())?;
    Some(match found {
        ' ' => "a space".into(),
        '\n' => "a newline".into(),
        '\r' => "a carriage return".into(),
        '\t' => "a tab".into(),
        '\0' => "a NUL".into(),
        other => format!("the character U+{:04X}", u32::from(other)),
    })
}

/// JSON read as `serde_json::Value` is, except that an object which repeats a key
/// keeps the first value and records the key under [`REPEATED`], so the table is
/// refused rather than read with the last value silently winning.
struct Strict(serde_json::Value);

impl<'de> serde::Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, Into::into))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }

    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(Strict(value)) = seq.next_element()? {
            out.push(value);
        }
        Ok(serde_json::Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut out = serde_json::Map::new();
        let mut repeated = None;
        while let Some(key) = map.next_key::<String>()? {
            let Strict(value) = map.next_value()?;
            if out.contains_key(&key) {
                repeated.get_or_insert(key);
            } else {
                out.insert(key, value);
            }
        }
        if let Some(key) = repeated {
            out.insert(REPEATED.into(), serde_json::Value::String(key));
        }
        Ok(serde_json::Value::Object(out))
    }
}

fn row_json(name: &str, answer: &Answer) -> serde_json::Value {
    match answer {
        Answer::To { target, status } => {
            let mut row = serde_json::json!({ "name": name, "target": target });
            if let Some(status) = status {
                row["status"] = status.code().into();
            }
            row
        }
        Answer::Retired(reason) => serde_json::json!({ "name": name, "retired": reason }),
    }
}

/// The canonical spelling of `name` below `prefix`: its segments as a lookup joins them,
/// or `None` when it has none or one a request could never ask for (`.`, `..`).
fn canonical(prefix: &str, name: &str) -> Option<String> {
    let (iri, prefix_segments) = name_segments(prefix);
    let full = if iri {
        format!("{}:{name}", prefix.trim_end_matches(':'))
    } else {
        format!("{prefix}/{name}")
    };
    let (_, segments) = name_segments(&full);
    let below = segments.get(prefix_segments.len()..)?;
    if below.is_empty() || below.iter().any(|s| s == "." || s == "..") {
        return None;
    }
    Some(below.join(if iri { ":" } else { "/" }))
}

/// Hold `bytes`, the table `namespace` names, to `ceiling` and parse it: what a lookup
/// and `--check` both hold a table to. The refusal is the clause naming the row.
pub fn check(
    namespace: &Namespace,
    bytes: &[u8],
    ceiling: usize,
) -> std::result::Result<Table, String> {
    if bytes.len() > ceiling {
        return Err(format!(
            "it is {} bytes, over this host's {ceiling}-byte ceiling (raise \
             limits.max_table_bytes in the registry)",
            bytes.len()
        ));
    }
    Table::parse_for(namespace, bytes)
}

/// The refusal of the table `iri` that `prefix` names, with why: for the namespace's
/// owner, the server's log and `--check`. It names the row.
pub fn refusal(prefix: &str, iri: &str, why: &str) -> String {
    format!(
        "name: the table {iri} of the namespace {prefix:?} is refused, so no name under it \
         is answered until it is fixed: {why}"
    )
}

/// What anyone asking a name under a refused table is told: that the table is refused,
/// and nothing of its rows. The owner reads why at [`ROWS_TEMPLATE`].
fn public_refusal(prefix: &str, iri: &str) -> Error {
    Error::Endpoint(format!(
        "name: the table {iri} of the namespace {prefix:?} is refused, so no name under it \
         is answered until its owner fixes it"
    ))
}

/// The table IRI a namespace names, if it is a redirect that names one.
fn table_of(namespace: &Namespace) -> Option<&str> {
    match &namespace.strategy {
        Strategy::Redirect {
            table: Some(iri), ..
        } => Some(iri),
        _ => None,
    }
}

/// Why no table came back: it is refused (the clause, for the owner and the log), or
/// the read failed for a reason that is not the table's, such as a retry.
enum Failure {
    Refused(String),
    Failed(Error),
}

/// A parsed table is kept per tenant, namespace, table IRI, whether the namespace
/// pins a recovery key, the ceiling, and whether it was read as of a date: two tenants
/// that share a prefix and a file name never evict each other, a change to the pin or
/// the ceiling parses again, and a question about the past never evicts the current
/// table.
type Key = (Option<String>, String, String, bool, usize, bool);
type Outcome = std::result::Result<Arc<Table>, String>;

/// The tables already parsed (or refused), with the content ID each was read from, and
/// the current tables that could not be read and whose refusal is already in the log.
#[derive(Default)]
struct Kept {
    tables: HashMap<Key, (ContentId, Outcome)>,
    unreadable: HashSet<Key>,
}

fn kept() -> &'static Mutex<Kept> {
    static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();
    KEPT.get_or_init(Mutex::default)
}

/// How many parsed tables are kept, and how many unreadable ones remembered. Past it,
/// all are let go at once: each is parsed again when it is next read, and an unreadable
/// one is logged again.
const KEEP: usize = 256;

fn key(
    inv: &Invocation<'_>,
    namespace: &Namespace,
    iri: &str,
    ceiling: usize,
    at: Option<&AsOf>,
) -> Key {
    (
        tenant_of(inv.capability).map(str::to_string),
        namespace.prefix.clone(),
        iri.to_string(),
        namespace.recovery.is_some(),
        ceiling,
        at.is_some(),
    )
}

/// Write the refusal of the current table `iri` to the log, naming the tenant.
fn log_refusal(inv: &Invocation<'_>, namespace: &Namespace, iri: &str, why: &str) {
    let tenant = tenant_of(inv.capability)
        .map(|host| format!("tenant {host}: "))
        .unwrap_or_default();
    log(format!(
        "ikigai-name: {tenant}{}",
        refusal(&namespace.prefix, iri, why)
    ));
}

/// The table's bytes, now or as of a date. A table that cannot be read is refused as a
/// bad one is: a 500 for the names under it, never a 404 that says they are not held.
/// A current one that cannot be read is written to the log when it is first found, and
/// again only after the table has been read in between. One read as of a date is not
/// logged: the log speaks of what is served now, and the asker is told.
async fn fetch(
    inv: &Invocation<'_>,
    namespace: &Namespace,
    iri: &str,
    at: Option<&AsOf>,
    ceiling: usize,
) -> std::result::Result<Representation, Failure> {
    let read = read_table(inv, iri, at).await;
    if at.is_none() {
        let key = key(inv, namespace, iri, ceiling, at);
        let first = kept().lock().ok().is_some_and(|mut kept| match &read {
            Ok(_) => {
                kept.unreadable.remove(&key);
                false
            }
            Err(Failure::Refused(_)) => {
                if kept.unreadable.len() >= KEEP && !kept.unreadable.contains(&key) {
                    kept.unreadable.clear();
                }
                kept.unreadable.insert(key)
            }
            Err(Failure::Failed(_)) => false,
        });
        if let (true, Err(Failure::Refused(why))) = (first, &read) {
            log_refusal(inv, namespace, iri, why);
        }
    }
    read
}

async fn read_table(
    inv: &Invocation<'_>,
    iri: &str,
    at: Option<&AsOf>,
) -> std::result::Result<Representation, Failure> {
    let read = match at {
        Some(at) => read_as_of(inv, iri, at).await,
        None => match Iri::parse(iri) {
            Ok(parsed) => inv.source(&parsed).await,
            Err(e) => return Err(Failure::Refused(format!("its IRI is not one: {e}"))),
        },
    };
    read.map_err(|e| match e {
        Error::Unresolved(_)
        | Error::Conflict(_)
        | Error::NotFound(_)
        | Error::Gone(_)
        | Error::Denied(_)
        | Error::Endpoint(_)
        | Error::InvalidArgument { .. }
        | Error::MissingArgument(_) => Failure::Refused(format!("it cannot be read: {e}")),
        other => Failure::Failed(other),
    })
}

/// The table in `repr`: the one kept for its content ID, or parsed now and kept. A
/// refusal is kept too. A current one is written to the log once, when it is first
/// found; one read as of a date is kept apart from the current table and not logged.
fn outcome(
    inv: &Invocation<'_>,
    namespace: &Namespace,
    iri: &str,
    repr: &Representation,
    ceiling: usize,
    at: Option<&AsOf>,
) -> (ContentId, Outcome) {
    HASHES.with(|n| n.set(n.get() + 1));
    let id = repr.content_id();
    let key = key(inv, namespace, iri, ceiling, at);
    if let Some((held, outcome)) = kept().lock().ok().and_then(|k| k.tables.get(&key).cloned()) {
        if held == id {
            return (id, outcome);
        }
    }
    let outcome = check(namespace, &repr.bytes, ceiling).map(Arc::new);
    if let (Err(why), None) = (&outcome, at) {
        log_refusal(inv, namespace, iri, why);
    }
    if let Ok(mut kept) = kept().lock() {
        if kept.tables.len() >= KEEP && !kept.tables.contains_key(&key) {
            kept.tables.clear();
        }
        kept.tables.insert(key, (id, outcome.clone()));
    }
    (id, outcome)
}

/// The table `namespace` names, or `None` if it names none. A current read asks
/// [`ID_TEMPLATE`] first, and takes the kept table when the IDs agree.
async fn load(
    inv: &Invocation<'_>,
    namespace: &Namespace,
    at: Option<&AsOf>,
    ceiling: usize,
) -> std::result::Result<Option<Arc<Table>>, Failure> {
    let Some(iri) = table_of(namespace) else {
        return Ok(None);
    };
    if at.is_none() {
        let asked = Iri::parse(format!("{ID_PREFIX}{}", namespace.prefix));
        if let Ok(asked) = asked {
            if let Ok(answer) = inv.source(&asked).await {
                let key = key(inv, namespace, iri, ceiling, None);
                let held = kept().lock().ok().and_then(|k| k.tables.get(&key).cloned());
                if let Some((id, outcome)) = held {
                    if id.to_string().as_bytes() == answer.bytes.as_slice() {
                        return outcome.map(Some).map_err(Failure::Refused);
                    }
                }
            }
        }
    }
    let repr = fetch(inv, namespace, iri, at, ceiling).await?;
    outcome(inv, namespace, iri, &repr, ceiling, at)
        .1
        .map(Some)
        .map_err(Failure::Refused)
}

/// The table `namespace` names, read through the kernel and checked, or `None` if it
/// names none. A refused table answers a 500 that names the namespace and the table,
/// and no row: the row is for the owner, the log and `--check`.
pub(crate) async fn read(
    inv: &Invocation<'_>,
    namespace: &Namespace,
    at: Option<&AsOf>,
    ceiling: usize,
) -> Result<Option<Arc<Table>>> {
    load(inv, namespace, at, ceiling)
        .await
        .map_err(|failure| match failure {
            Failure::Refused(_) => {
                public_refusal(&namespace.prefix, table_of(namespace).unwrap_or_default())
            }
            Failure::Failed(e) => e,
        })
}

/// [`ID_TEMPLATE`]: the content ID of the table a namespace names. It reads the
/// registry and the table through the kernel, so the kernel keeps the answer only while
/// both stand, and parses the table into the kept tables as a lookup would.
pub(crate) fn id() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("table-id", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            let prefix = inv
                .bindings
                .get("prefix")
                .ok_or_else(|| Error::MissingArgument("prefix".into()))?;
            let registry = crate::load(inv).await?;
            let namespace = registry
                .namespaces
                .iter()
                .find(|ns| ns.prefix == *prefix && crate::resolution::visible(ns, inv.capability))
                .ok_or_else(|| crate::resolution::unclaimed(prefix, None))?;
            let iri = table_of(namespace).ok_or_else(|| {
                Error::NotFound(format!("name: the namespace {prefix:?} names no table"))
            })?;
            let ceiling = registry.limits.max_table_bytes;
            let repr = fetch(inv, namespace, iri, None, ceiling)
                .await
                .map_err(|failure| match failure {
                    Failure::Refused(_) => public_refusal(prefix, iri),
                    Failure::Failed(e) => e,
                })?;
            // A refused table has an ID too: the refusal is kept under it.
            let (id, _) = outcome(inv, namespace, iri, &repr, ceiling, None);
            Ok(Representation::new(
                ReprType::new("text/plain").with_param("charset", "utf-8"),
                id.to_string().into_bytes(),
            )
            .cacheable())
        })
    })
    .with_description(
        Description::new("table-id")
            .title("The content ID of a namespace's table of names")
            .summary(
                "What a lookup reads instead of the table: the table's content ID, kept by \
                 the kernel until the registry or the table changes. A private namespace is \
                 answered only to its owner.",
            )
            .action(
                ActionSpec::new(Verb::Source)
                    .summary("the content ID of the table a namespace names")
                    .input(binding("prefix", "the namespace, as claimed, e.g. acme"))
                    .output(TEXT_PLAIN),
            ),
    )
}

/// The namespace a row face reads, after holding the caller to its owner. A refused
/// table is refused to its owner with the row named.
async fn owned<'r>(
    inv: &Invocation<'_>,
    registry: &'r Registry,
) -> Result<(&'r Namespace, Arc<Table>)> {
    let prefix = inv
        .bindings
        .get("prefix")
        .ok_or_else(|| Error::MissingArgument("prefix".into()))?;
    crate::admin::refuse_reserved_prefix(prefix)?;
    let at = crate::admin::require_admin(registry, inv.capability, prefix, "reading the names of")?;
    let namespace = &registry.namespaces[at];
    let table = load(inv, namespace, None, registry.limits.max_table_bytes)
        .await
        .map_err(|failure| match failure {
            Failure::Refused(why) => Error::Endpoint(refusal(
                prefix,
                table_of(namespace).unwrap_or_default(),
                &why,
            )),
            Failure::Failed(e) => e,
        })?
        .ok_or_else(|| Error::NotFound(format!("name: the namespace {prefix:?} names no table")))?;
    Ok((namespace, table))
}

fn json(value: &serde_json::Value) -> Result<Representation> {
    Ok(Representation::new(
        ReprType::new(APPLICATION_JSON),
        serde_json::to_vec_pretty(value).map_err(|e| Error::Endpoint(format!("name: {e}")))?,
    )
    .cacheable())
}

/// [`ROW_TEMPLATE`]: one row, for the namespace's owner.
pub(crate) fn row() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("table-row", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            read_only(inv)?;
            let registry = crate::load(inv).await?;
            let (namespace, table) = owned(inv, &registry).await?;
            let name = inv
                .bindings
                .get("name")
                .ok_or_else(|| Error::MissingArgument("name".into()))?;
            let answer = table.row(name).ok_or_else(|| {
                Error::NotFound(format!(
                    "name: the table of {:?} has no row {name:?}",
                    namespace.prefix
                ))
            })?;
            json(&row_json(name, answer))
        })
    })
    .with_description(
        Description::new("table-row")
            .title("One row of a namespace's table of names")
            .summary(
                "The row's name and its target and status, or its retirement reason, as \
                 JSON. Needs the namespace's owner capability.",
            )
            .action(
                ActionSpec::new(Verb::Source)
                    .summary("read one row; needs the namespace's owner")
                    .requires(crate::admin::CAP_ADMIN_ANY)
                    .input(binding("prefix", "the namespace, as claimed, e.g. acme"))
                    .input(binding(
                        "name",
                        "the name below the prefix, e.g. report/2026",
                    ))
                    .output(APPLICATION_JSON),
            ),
    )
}

/// The resolver only reads a table: a change to a row is the console's (`console/`), and any
/// other verb here is refused rather than answered as a read.
fn read_only(inv: &Invocation<'_>) -> Result<()> {
    match inv.request.verb {
        Verb::Source | Verb::Meta | Verb::Exists => Ok(()),
        verb => Err(Error::Unsupported {
            verb: Some(verb),
            detail: "name: this server only reads a table of names; change a row with the \
                     names console"
                .into(),
        }),
    }
}

/// [`ROWS_TEMPLATE`]: every row, for the namespace's owner.
pub(crate) fn rows() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("table-rows", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            read_only(inv)?;
            let registry = crate::load(inv).await?;
            let (_, table) = owned(inv, &registry).await?;
            let names: Vec<&str> = table.order.iter().map(String::as_str).collect();
            json(&table.to_json(&names))
        })
    })
    .with_description(
        Description::new("table-rows")
            .title("Every row of a namespace's table of names")
            .summary(
                "The rows in the table's order, as a JSON list. Needs the namespace's owner \
                 capability.",
            )
            .action(
                ActionSpec::new(Verb::Source)
                    .summary("list the rows; needs the namespace's owner")
                    .requires(crate::admin::CAP_ADMIN_ANY)
                    .input(binding("prefix", "the namespace, as claimed, e.g. acme"))
                    .output(APPLICATION_JSON),
            ),
    )
}

fn binding(name: &str, summary: &str) -> ArgSpec {
    ArgSpec::new(name.to_string())
        .summary(summary.to_string())
        .binding()
        .class(XSD_STRING)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(bytes: &str) -> String {
        Table::parse("acme", bytes.as_bytes()).expect_err("refused")
    }

    #[test]
    fn rows_parse_and_look_up_by_segments() {
        let table = Table::parse(
            "acme",
            br#"{"rows":[
              {"name":"a","target":"https://x.example/a"},
              {"name":"b/c/d","target":"https://x.example/d","status":301},
              {"name":"old","retired":"withdrawn"}]}"#,
        )
        .expect("parses");
        assert_eq!(table.len(), 3);
        assert!(matches!(
            table.get(&["b", "c", "d"]),
            Some(("b/c/d", Answer::To { .. }))
        ));
        assert_eq!(
            table.get(&["old"]).map(|r| r.1),
            Some(&Answer::Retired("withdrawn".into()))
        );
        assert_eq!(table.get(&["nope"]), None);
    }

    #[test]
    fn an_iri_namespace_joins_its_names_with_colons() {
        let table = Table::parse(
            "urn:urnid:acme:",
            br#"{"rows":[{"name":"a:b","target":"https://x.example/"}]}"#,
        )
        .expect("parses");
        assert!(table.get(&["a", "b"]).is_some());
    }

    #[test]
    fn every_refusal_names_the_row() {
        for (bytes, want) in [
            (
                r#"{"rows":[{"name":"a","target":"https://x.example/"},{"name":"a","target":"https://y.example/"}]}"#,
                "row 2 (\"a\") repeats",
            ),
            (
                r#"{"rows":[{"name":"/a//b","target":"https://x.example/"}]}"#,
                "row 1 (\"/a//b\") is not a name in canonical form: write \"a/b\"",
            ),
            (
                r#"{"rows":[{"name":"a/..","target":"https://x.example/"}]}"#,
                "row 1 (\"a/..\") is not a name in canonical form",
            ),
            (
                r#"{"rows":[{"name":"a","target":"not a url"}]}"#,
                "row 1 (\"a\") its target",
            ),
            (
                r#"{"rows":[{"name":"a","target":"https://x.example/{y}"}]}"#,
                "row 1 (\"a\") its target uses {y}",
            ),
            (
                r#"{"rows":[{"name":"a","target":"https://x.example/","status":404}]}"#,
                "row 1 (\"a\") its status 404",
            ),
            (
                r#"{"rows":[{"name":"a","target":"https://x.example/","color":1}]}"#,
                "row 1 (\"a\") has the unknown key \"color\"",
            ),
            (r#"{"rows":[],"extra":1}"#, "unknown key \"extra\""),
            (
                r#"{"rows":[{"name":"a","retired":""}]}"#,
                "row 1 (\"a\") is retired with no reason",
            ),
            (
                r#"{"rows":[{"name":"a"}]}"#,
                "row 1 (\"a\") has neither a target nor retired",
            ),
            (
                r#"{"rows":[{"name":"a","retired":"x","name":"b"}]}"#,
                "row 1 (\"a\") repeats the key \"name\"",
            ),
            (
                r#"{"rows":[{"name":"a","target":"https://x.example/"}],"rows":[]}"#,
                "it repeats the key \"rows\"",
            ),
            (
                r#"{"rows":[{"name":"a\nb","target":"https://x.example/"}]}"#,
                "row 1 (\"a\\nb\") holds a newline in its name",
            ),
        ] {
            let got = refused(bytes);
            assert!(got.contains(want), "{bytes}: {got}");
        }
    }
}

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
//! name not in canonical form, a target a rule would refuse, a status a rule may not
//! have, an unknown key, a retired row with no reason, or more bytes than
//! `limits.max_table_bytes`. A refused table answers only for its own namespace: each
//! name under it answers that refusal, and every other namespace is served as before.
//!
//! The parsed table is kept by the content ID of the document it was read from, so a
//! lookup is one hash probe and only the first read after the document changes parses
//! it again.

use crate::history::{read_as_of, AsOf};
use crate::iri::{is_iri, name_segments};
use crate::registry::{Namespace, Registry, Strategy};
use crate::rules::{status_from_json, status_refusal, RedirectStatus, Rule};
use ikigai_core::{
    ActionSpec, ArgSpec, AsyncFnEndpoint, ContentId, Description, Error, Invocation, InvokeFuture,
    Iri, ReprType, Representation, Result, Verb,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// One row of a table, by name: `urn:name:namespace:prefix:{prefix}:name:{name}`.
pub const ROW_TEMPLATE: &str = "urn:name:namespace:prefix:{prefix}:name:{name}";

/// Every row of a table: `urn:name:namespace:prefix:{prefix}:name`.
pub const ROWS_TEMPLATE: &str = "urn:name:namespace:prefix:{prefix}:name";

const APPLICATION_JSON: &str = "application/json";
const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";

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

    /// Parse the table of the namespace `prefix` whose own status is `status`, refusing
    /// it whole with the clause naming the row.
    pub fn parse(prefix: &str, bytes: &[u8]) -> std::result::Result<Table, String> {
        let raw: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| format!("it is not JSON: {e}"))?;
        let object = raw
            .as_object()
            .ok_or("it must be an object holding \"rows\"")?;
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
            if let Some(key) = fields
                .keys()
                .find(|k| !matches!(k.as_str(), "name" | "target" | "status" | "retired"))
            {
                return Err(refuse(format!("has the unknown key {key:?}")));
            }
            if !matches!(fields.get("name"), Some(serde_json::Value::String(_))) {
                return Err(refuse("names no name".into()));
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

type Kept = HashMap<(String, String), (ContentId, Arc<Table>)>;

/// The tables already parsed, by namespace and table IRI, with the content ID read.
fn kept() -> &'static Mutex<Kept> {
    static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();
    KEPT.get_or_init(Mutex::default)
}

/// How many parsed tables are kept before the oldest are let go.
const KEEP: usize = 256;

/// The table `namespace` names, read through the kernel and checked, or `None` if it
/// names none. A refusal names the namespace, the table and the row.
pub(crate) async fn read(
    inv: &Invocation<'_>,
    namespace: &Namespace,
    at: Option<&AsOf>,
    ceiling: usize,
) -> Result<Option<Arc<Table>>> {
    let Strategy::Redirect {
        table: Some(iri), ..
    } = &namespace.strategy
    else {
        return Ok(None);
    };
    let prefix = &namespace.prefix;
    let refused = |why: String| {
        Error::Endpoint(format!(
            "name: the table {iri} of the namespace {prefix:?} is refused, so no name under it \
             is answered until it is fixed: {why}"
        ))
    };
    let repr = match at {
        Some(at) => read_as_of(inv, iri, at).await?,
        None => {
            inv.source(&Iri::parse(iri).map_err(|e| refused(e.to_string()))?)
                .await?
        }
    };
    if repr.bytes.len() > ceiling {
        return Err(refused(format!(
            "it is {} bytes, over this host's {ceiling}-byte ceiling (raise \
             limits.max_table_bytes in the registry)",
            repr.bytes.len()
        )));
    }
    let id = repr.content_id();
    let key = (prefix.clone(), iri.clone());
    if let Some((held, table)) = kept().lock().ok().and_then(|k| k.get(&key).cloned()) {
        if held == id {
            return Ok(Some(table));
        }
    }
    let table = Arc::new(Table::parse(prefix, &repr.bytes).map_err(refused)?);
    if let Ok(mut kept) = kept().lock() {
        if kept.len() >= KEEP && !kept.contains_key(&key) {
            kept.clear();
        }
        kept.insert(key, (id, table.clone()));
    }
    Ok(Some(table))
}

/// The namespace a row face reads, after holding the caller to its owner.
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
    let table = read(inv, namespace, None, registry.limits.max_table_bytes)
        .await?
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

/// [`ROWS_TEMPLATE`]: every row, for the namespace's owner.
pub(crate) fn rows() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("table-rows", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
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
                r#"{"rows":[{"name":"a","target":"https://x.example/","colour":1}]}"#,
                "row 1 (\"a\") has the unknown key \"colour\"",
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
        ] {
            let got = refused(bytes);
            assert!(got.contains(want), "{bytes}: {got}");
        }
    }
}

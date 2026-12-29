//! The resources: a domain, its names, its history, and the questions asked of them.
//!
//! Every write is a Sink on a domain's history, whoever asked for it and by whichever address, so
//! the kernel cuts that one name and everything a domain shows recomputes. `PUT` and `DELETE` on
//! a name are that Sink with the name filled in.

use std::net::IpAddr;
use std::sync::Arc;

use ikigai_core::{
    ActionSpec, ArgRef, ArgSpec, AsyncFnEndpoint, Description, EndpointSpace, Error, Exact,
    FnEndpoint, Invocation, InvokeFuture, Iri, ReprType, Representation, Request, UriTemplate,
    Verb,
};
use ikigai_fn::html::{form_pairs, url_segment};
use serde_json::{json, Value};

use crate::store::{self, Answer, Change, Plan, Problem, Proposal, Row, State, Store};
use crate::view::View;

/// Every domain the caller may read, and where one is added.
pub const DOMAIN: &str = "urn:name:domain";
/// One domain is this plus its host.
pub const DOMAIN_NAME: &str = "urn:name:domain:name:";
/// Reading a domain needs this plus its host.
pub const CAP_READ: &str = "urn:cap:name:domain:read:";
/// Changing a domain's names needs this plus its host.
pub const CAP_WRITE: &str = "urn:cap:name:domain:write:";
/// Adding a domain needs this.
pub const CAP_ADD: &str = "urn:cap:name:domain:add";
/// Putting a domain live or suspending it needs this: the resolver's operator.
pub const CAP_OPERATE: &str = "urn:cap:name:domain:operate";
/// A host's addresses are this plus the host: the one name here that asks the network.
pub const ADDRESS: &str = "urn:name:console:address:host:";

pub(crate) const HTML: &str = "text/html";
const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";
const STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
const INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

/// Looks a host's addresses up. The program uses the system's; a test gives its own.
pub type Lookup = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<IpAddr>> + Send>>
        + Send
        + Sync,
>;

pub(crate) fn iri(text: impl Into<String>) -> Result<Iri, Error> {
    Iri::parse(text.into()).map_err(|e| Error::Endpoint(e.to_string()))
}

fn template(text: &str) -> UriTemplate {
    UriTemplate::parse(text).expect("a template")
}

fn json_rep(value: &Value) -> Result<Representation, Error> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| Error::Endpoint(e.to_string()))?;
    Ok(Representation::new(ReprType::new(JSON), bytes).cacheable())
}

fn wants_page(inv: &Invocation<'_>) -> Result<bool, Error> {
    Ok(inv.optional_str("as")?.is_some_and(|f| f.starts_with(HTML)))
}

/// The page for `view`, under the caller's capability.
async fn page(inv: &Invocation<'_>, view: &View) -> Result<Representation, Error> {
    let mut request = Request::new(Verb::Source, iri(format!("urn:name:console:page:{view}"))?);
    if let Some(theme) = inv.optional_str("theme")? {
        request = request.with_arg("theme", ArgRef::Inline(theme.into()));
    }
    inv.issue(request).await
}

/// The host a request names, when the caller may read it. One the caller may not read is
/// answered as one that does not exist, so asking finds nothing out.
pub(crate) fn readable(inv: &Invocation<'_>) -> Result<String, Error> {
    let given = inv.bindings.get("host").unwrap_or_default();
    let missing = || Error::NotFound(format!("no domain {given}"));
    let host = store::host(given).map_err(|_| missing())?;
    if host != given || !inv.capability.satisfies(&format!("{CAP_READ}{host}")) {
        return Err(missing());
    }
    Ok(host)
}

fn writable(inv: &Invocation<'_>, host: &str) -> Result<(), Error> {
    let scope = format!("{CAP_WRITE}{host}");
    if inv.capability.satisfies(&scope) {
        return Ok(());
    }
    Err(Error::Denied(ikigai_core::Denial::lacking(
        format!("you may look at {host} and not change it"),
        vec![scope],
    )))
}

/// The thread everything about a domain's names hangs from: its history.
fn history(host: &str) -> String {
    format!("{DOMAIN_NAME}{host}:change")
}

// ---- links ------------------------------------------------------------------------------

/// A domain's address in the console, for people and programs.
pub fn domain_href(host: &str) -> String {
    format!("/domain/name/{host}")
}

/// A name's address in the API: `/domain/name/{host}/namespace/prefix/id/name/brian`.
pub fn name_href(host: &str, name: &str) -> String {
    let (prefix, rest) = name.split_once('/').unwrap_or((name, ""));
    format!(
        "{}/namespace/prefix/{}/name/{}",
        domain_href(host),
        url_segment(prefix),
        url_segment(rest)
    )
}

/// A change's address.
pub fn change_href(host: &str, id: u64) -> String {
    format!("{}/change/id/{id}", domain_href(host))
}

// ---- JSON -------------------------------------------------------------------------------

fn with(mut base: Value, more: Value) -> Value {
    if let (Some(base), Value::Object(more)) = (base.as_object_mut(), more) {
        base.extend(more);
    }
    base
}

fn answer_json(answer: &Answer) -> Value {
    serde_json::to_value(answer).unwrap_or_default()
}

fn row_json(host: &str, row: &Row) -> Value {
    with(
        json!({
            "name": row.name,
            "address": format!("https://{host}/{}", row.name),
            "version": row.version,
            "changed": (!row.at.is_empty()).then_some(&row.at),
            "href": name_href(host, &row.name),
        }),
        answer_json(&row.answer),
    )
}

fn change_json(host: &str, change: &Change) -> Value {
    with(
        serde_json::to_value(change).unwrap_or_default(),
        json!({"href": change_href(host, change.id)}),
    )
}

/// A plan, or the problem with it, as the trial answers it.
pub(crate) fn plan_json(host: &str, plan: &Plan) -> Value {
    json!({
        "name": plan.name,
        "address": format!("https://{host}/{}", plan.name),
        "before": plan.before,
        "after": plan.after,
        "changes": plan.before.as_ref() != Some(&plan.after),
        "version": plan.version,
        "undoes": plan.undoes,
        "warnings": plan.warnings,
    })
}

// ---- what a request asks for ------------------------------------------------------------

const FIELDS: [(&str, &str, &str); 6] = [
    ("name", STRING, "the name, such as id/brian"),
    ("target", STRING, "where it should point: a web address"),
    (
        "status",
        INTEGER,
        "the status it answers with; the one it has, or 303 for a new name",
    ),
    (
        "reason",
        STRING,
        "why it is retired; a reason and no target retires the name",
    ),
    ("undo", INTEGER, "the number of a change to undo, alone"),
    (
        "version",
        STRING,
        "the version you read; refused when the name has changed since",
    ),
];

fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Result<Proposal, Problem> {
    let mut p = Proposal::default();
    for (key, value) in pairs {
        let value = value.trim().to_string();
        if value.is_empty() {
            continue;
        }
        let number = |part: &'static str| Problem {
            part,
            sentence: format!("{value} is not a number"),
            conflict: false,
        };
        match key.as_str() {
            "name" => p.name = Some(value),
            "target" => p.target = Some(value),
            "status" => p.status = Some(value.parse().map_err(|_| number("status"))?),
            "reason" => p.reason = Some(value),
            "undo" => p.undo = Some(value.parse().map_err(|_| number("undo"))?),
            "version" => p.version = Some(value),
            // Anything else in a form (a button's own name) is not part of a change.
            _ => {}
        }
    }
    Ok(p)
}

fn named(inv: &Invocation<'_>) -> Result<Vec<(String, String)>, Error> {
    let mut pairs = Vec::new();
    for (field, _, _) in FIELDS {
        if let Some(value) = inv.optional_str(field)? {
            pairs.push((field.to_string(), value.to_string()));
        }
    }
    Ok(pairs)
}

/// A body's shape.
enum Body {
    Form(Vec<(String, String)>),
    Json(Value),
    None,
}

fn body(inv: &Invocation<'_>) -> Result<Body, Error> {
    let wrong = |name: &str, detail: String| Error::InvalidArgument {
        name: name.into(),
        detail,
    };
    let Some(text) = inv
        .optional_str("content")?
        .filter(|t| !t.trim().is_empty())
    else {
        return Ok(Body::None);
    };
    let given = inv.optional_str("content-type")?.unwrap_or(JSON);
    let kind = given.split(';').next().unwrap_or_default().trim();
    if kind.eq_ignore_ascii_case(FORM) {
        let pairs = form_pairs(text).map_err(|e| wrong("content", e.to_string()))?;
        return Ok(Body::Form(pairs));
    }
    if !kind.eq_ignore_ascii_case(JSON) {
        return Err(wrong("content-type", format!("send {JSON} or {FORM}")));
    }
    serde_json::from_str(text)
        .map(Body::Json)
        .map_err(|e| wrong("content", format!("not JSON: {e}")))
}

fn proposal(value: Value) -> Result<Proposal, Error> {
    serde_json::from_value(value).map_err(|e| Error::InvalidArgument {
        name: "content".into(),
        detail: e.to_string(),
    })
}

fn stamped<'a>(inv: &'a Invocation<'_>) -> Result<(&'a str, &'a str), Error> {
    // The door states both on every write, off the connection.
    Ok((
        inv.inline_str("received")?,
        inv.optional_str("principal")?.unwrap_or("unknown"),
    ))
}

fn answer_write(answer: &Value) -> Result<Representation, Error> {
    let bytes = serde_json::to_vec_pretty(answer).map_err(|e| Error::Endpoint(e.to_string()))?;
    Ok(Representation::new(ReprType::new(JSON), bytes))
}

// ---- contracts --------------------------------------------------------------------------

fn about(id: &str, title: &str, summary: &str) -> Description {
    Description::new(id)
        .title(title)
        .summary(summary)
        .verb(Verb::Meta)
}

fn arg(name: &str, class: &str, summary: &str) -> ArgSpec {
    ArgSpec::new(name).class(class).summary(summary)
}

fn host_arg() -> ArgSpec {
    arg("host", STRING, "the domain, such as id.example.org").binding()
}

fn theme_arg() -> ArgSpec {
    arg("theme", STRING, "the page's palette").optional()
}

fn read(summary: &str) -> ActionSpec {
    ActionSpec::new(Verb::Source)
        .summary(summary)
        .requires(format!("{CAP_READ}*"))
        .input(host_arg())
}

fn paged(action: ActionSpec) -> ActionSpec {
    action.input(theme_arg()).output(JSON).output(HTML)
}

fn write(verb: Verb, summary: &str) -> ActionSpec {
    ActionSpec::new(verb)
        .summary(summary)
        .requires(format!("{CAP_READ}*"))
        .requires(format!("{CAP_WRITE}*"))
        .input(host_arg())
        .output(JSON)
}

fn provenance(action: ActionSpec) -> ActionSpec {
    action
        .input(arg(
            "received",
            STRING,
            "when, RFC 3339; the door states it",
        ))
        .input(arg("principal", STRING, "who; the door states it").optional())
}

fn content(action: ActionSpec, summary: &str) -> ActionSpec {
    action
        .input(arg("content", STRING, summary).optional())
        .input(arg("content-type", STRING, "the body's type: JSON or a form").optional())
}

// ---- the endpoints ----------------------------------------------------------------------

/// Every resource over `store`. `resolver` is the host a new domain's DNS record names.
pub fn space(store: Arc<Store>, resolver: String, lookup: Lookup) -> EndpointSpace {
    let at = |tail: &str| template(&format!("{DOMAIN_NAME}{{host}}{tail}"));
    EndpointSpace::new()
        .bind(Exact::new(DOMAIN), domains(store.clone()))
        .bind(at(":setup"), setup(store.clone(), resolver))
        .bind(at(":trial"), trial(store.clone()))
        .bind(at(":resolution"), resolution(store.clone()))
        .bind(at(":export"), export(store.clone()))
        .bind(at(":change:id:{id}"), change(store.clone()))
        .bind(at(":change"), changes(store.clone()))
        .bind(
            at(":namespace:prefix:{prefix}:name:{name}"),
            one_name(store.clone()),
        )
        .bind(at(":name"), names(store.clone()))
        .bind(at(""), domain(store))
        .bind(template(&format!("{ADDRESS}{{host}}")), address(lookup))
}

async fn domain_json(inv: &Invocation<'_>, store: &Store, host: &str) -> Result<Value, Error> {
    inv.depends_on(DOMAIN);
    inv.depends_on(history(host));
    let domain = store.domain(host)?;
    let rows = store.rows(host)?;
    let retired = rows
        .iter()
        .filter(|r| matches!(r.answer, Answer::Retired { .. }))
        .count();
    let changed = rows.iter().map(|r| r.at.as_str()).max().unwrap_or_default();
    Ok(json!({
        "name": domain.name,
        "state": domain.state,
        "since": (!domain.since.is_empty()).then_some(domain.since),
        "names": rows.len() - retired,
        "retired": retired,
        "changed": (!changed.is_empty()).then_some(changed),
        "may": {
            "change": inv.capability.satisfies(&format!("{CAP_WRITE}{host}")),
            "operate": inv.capability.satisfies(CAP_OPERATE),
        },
        "href": domain_href(host),
        "links": {
            "name": format!("{}/name", domain_href(host)),
            "change": format!("{}/change", domain_href(host)),
            "trial": format!("{}/trial", domain_href(host)),
            "resolution": format!("{}/resolution", domain_href(host)),
            "setup": format!("{}/setup", domain_href(host)),
            "export": format!("{}/export", domain_href(host)),
        },
    }))
}

fn domains(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("domain", move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        let store = store.clone();
        Box::pin(async move {
            if inv.request.verb == Verb::Sink {
                let (at, by) = stamped(inv)?;
                let pairs = match body(inv)? {
                    Body::Form(pairs) => pairs,
                    Body::Json(Value::Object(map)) => map
                        .into_iter()
                        .filter_map(|(k, v)| Some((k, v.as_str()?.to_string())))
                        .collect(),
                    Body::Json(_) => {
                        return Err(Error::InvalidArgument {
                            name: "content".into(),
                            detail: "send an object with a domain".into(),
                        })
                    }
                    Body::None => Vec::new(),
                };
                let field = |name: &str| {
                    pairs
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.as_str())
                };
                let given = match inv.optional_str("domain")? {
                    Some(d) => d,
                    None => field("domain").unwrap_or_default(),
                };
                let host = store::host(given)?;
                let word = match inv.optional_str("state")? {
                    Some(s) => Some(s),
                    None => field("state"),
                };
                let state = word
                    .map(|w| {
                        State::parse(w).ok_or_else(|| Error::InvalidArgument {
                            name: "state".into(),
                            detail: "a domain is waiting, live or suspended".into(),
                        })
                    })
                    .transpose()?;
                if state.is_some() && !inv.capability.satisfies(CAP_OPERATE) {
                    return Err(Error::Denied(ikigai_core::Denial::lacking(
                        "putting a domain live or suspending it is for the resolver's operator",
                        vec![CAP_OPERATE.into()],
                    )));
                }
                let known = store.hosts()?.contains(&host);
                if known && !inv.capability.satisfies(&format!("{CAP_READ}{host}")) {
                    // Said as it is: a domain is public the moment it answers.
                    return Err(Error::Conflict(format!("{host} is already here")));
                }
                let domain = store.put_domain(&host, state, at, by)?;
                let answer = json!({
                    "name": domain.name,
                    "state": domain.state,
                    "since": domain.since,
                    "href": domain_href(&host),
                });
                return answer_write(&answer);
            }
            if wants_page(inv)? {
                return page(inv, &View::new("domains")).await;
            }
            inv.depends_on(DOMAIN);
            let mut listed = Vec::new();
            for host in store.hosts()? {
                if inv.capability.satisfies(&format!("{CAP_READ}{host}")) {
                    listed.push(domain_json(inv, &store, &host).await?);
                }
            }
            json_rep(&json!({ "domain": listed }))
        })
    })
    .with_description(
        about(
            "domain",
            "Domains",
            "The domains you may read. Send one to add it.",
        )
        .action(paged(
            ActionSpec::new(Verb::Source).summary("the domains you may read"),
        ))
        .action(provenance(content(
            ActionSpec::new(Verb::Sink)
                .summary("add a domain, or put one in another state")
                .requires(CAP_ADD)
                .input(arg("domain", STRING, "the domain, such as id.example.org").optional())
                .input(
                    arg("state", STRING, "for the operator: the state to put it in")
                        .one_of(["waiting", "live", "suspended"])
                        .optional(),
                )
                .output(JSON),
            "the same, as a form or a JSON object",
        ))),
    )
}

fn domain(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "domain-name",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let store = store.clone();
            Box::pin(async move {
                if inv.request.verb == Verb::Sink {
                    // `PUT /domain/name/{host}` is the set's own Sink with the host filled in.
                    let (at, by) = stamped(inv)?;
                    let mut request = Request::new(Verb::Sink, iri(DOMAIN)?)
                        .with_arg(
                            "domain",
                            ArgRef::Inline(inv.bindings.get("host").unwrap_or_default().into()),
                        )
                        .with_arg("received", ArgRef::Inline(at.into()))
                        .with_arg("principal", ArgRef::Inline(by.into()));
                    if let Body::Json(value) = body(inv)? {
                        if let Some(state) = value.get("state").and_then(Value::as_str) {
                            request = request.with_arg("state", ArgRef::Inline(state.into()));
                        }
                    }
                    return inv.issue(request).await;
                }
                let host = readable(inv)?;
                if wants_page(inv)? {
                    let view = View::new("domain").host(&host);
                    return page(
                        inv,
                        &match inv.optional_str("q")?.map(str::trim) {
                            Some(q) if !q.is_empty() => view.arg(q),
                            _ => view,
                        },
                    )
                    .await;
                }
                json_rep(&domain_json(inv, &store, &host).await?)
            })
        },
    )
    .with_description(
        about(
            "domain-name",
            "A domain",
            "One domain: its state, and how many names it has.",
        )
        .action(paged(read("the domain").input(
            arg("q", STRING, "show only names holding this, on the page").optional(),
        )))
        .action(provenance(content(
            ActionSpec::new(Verb::Sink)
                .summary("add this domain, or put it in another state")
                .requires(CAP_ADD)
                .input(host_arg())
                .output(JSON),
            "for the operator: {\"state\": \"live\"}",
        ))),
    )
}

fn names(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "domain-names",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let store = store.clone();
            Box::pin(async move {
                let host = readable(inv)?;
                inv.depends_on(history(&host));
                let q = inv
                    .optional_str("q")?
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase();
                let rows: Vec<Value> = store
                    .rows(&host)?
                    .iter()
                    .filter(|r| {
                        let target = match &r.answer {
                            Answer::Live { target, .. } => target.to_lowercase(),
                            _ => String::new(),
                        };
                        q.is_empty() || r.name.to_lowercase().contains(&q) || target.contains(&q)
                    })
                    .map(|r| row_json(&host, r))
                    .collect();
                json_rep(&json!({ "name": rows }))
            })
        },
    )
    .with_description(
        about(
            "domain-names",
            "A domain's names",
            "Every name, and what it answers.",
        )
        .action(
            read("the names")
                .input(arg("q", STRING, "only names or addresses holding this").optional())
                .output(JSON),
        ),
    )
}

fn one_name(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("domain-name-name", move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        let store = store.clone();
        Box::pin(async move {
            let host = readable(inv)?;
            let part = |key: &str| -> Result<String, Error> {
                ikigai_fn::html::percent_decode(inv.bindings.get(key).unwrap_or_default(), false)
                    .map_err(|e| Error::InvalidArgument { name: key.into(), detail: e.to_string() })
            };
            let rest = part("name")?;
            let name = if rest.is_empty() {
                part("prefix")?
            } else {
                format!("{}/{rest}", part("prefix")?)
            };
            if !inv.request.verb.is_mutating() {
                if wants_page(inv)? {
                    return page(inv, &View::new("name").host(&host).arg(&name)).await;
                }
                inv.depends_on(history(&host));
                return json_rep(&row_json(&host, &store.row(&host, &name)?));
            }
            writable(inv, &host)?;
            let (at, by) = stamped(inv)?;
            let mut request = Request::new(Verb::Sink, iri(history(&host))?)
                .with_arg("name", ArgRef::Inline(name.clone().into()))
                .with_arg("received", ArgRef::Inline(at.into()))
                .with_arg("principal", ArgRef::Inline(by.into()));
            let delete = inv.request.verb == Verb::Delete;
            let mut given = named(inv)?;
            if delete {
                // What is piped to a delete is the reason, as words.
                let piped = inv.optional_str("content")?.map(str::trim);
                if let Some(reason) = piped.filter(|r| !r.is_empty()) {
                    given.retain(|(k, _)| k != "reason");
                    given.push(("reason".into(), reason.into()));
                }
            } else if let Body::Json(value) = body(inv)? {
                let p = proposal(value)?;
                if p.name.is_some() || p.undo.is_some() {
                    return Err(Error::InvalidArgument {
                        name: "content".into(),
                        detail: "the address already says which name; send target, status and version".into(),
                    });
                }
                given.extend(p.target.map(|v| ("target".to_string(), v)));
                given.extend(p.status.map(|v| ("status".to_string(), v.to_string())));
                given.extend(p.reason.map(|v| ("reason".to_string(), v)));
                given.extend(p.version.map(|v| ("version".to_string(), v)));
            }
            if delete && !given.iter().any(|(k, _)| k == "reason") {
                given.push(("reason".into(), "withdrawn by its owner".into()));
            }
            for (key, value) in given {
                if key != "name" && key != "undo" && !(delete && key == "target") {
                    request = request.with_arg(key.as_str(), ArgRef::Inline(value.into_bytes()));
                }
            }
            inv.issue(request).await?;
            json_rep(&row_json(&host, &store.row(&host, &name)?)).map(|r| r.with_expiry(ikigai_core::Expiry::Always))
        })
    })
    .with_description({
        let bound = |action: ActionSpec| {
            action
                .input(arg("prefix", STRING, "the name's first part, such as id").binding())
                .input(arg("name", STRING, "the rest of the name; %2F between parts").binding())
        };
        about(
            "domain-name-name",
            "A name",
            "One name: where it points, or why it is retired. Put to add or point it; delete to \
             retire it, for good.",
        )
        .action(paged(bound(read("the name"))))
        .action(provenance(content(
            bound(write(Verb::Sink, "add the name, or point it somewhere else")),
            "{\"target\": \"https://…\", \"status\": 303, \"version\": \"…\"}",
        )))
        .action(provenance(
            bound(write(Verb::Delete, "retire the name: it answers 410 from now on"))
                .input(arg("reason", STRING, FIELDS[3].2).optional())
                .input(arg("content", STRING, "the reason, when it is piped").optional())
                .input(arg("version", STRING, FIELDS[5].2).optional()),
        ))
    })
}

fn changes(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "domain-change",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let store = store.clone();
            Box::pin(async move {
                let host = readable(inv)?;
                if inv.request.verb != Verb::Sink {
                    if wants_page(inv)? {
                        return page(inv, &View::new("history").host(&host)).await;
                    }
                    let all = store.changes(&host)?;
                    let list: Vec<Value> =
                        all.iter().rev().map(|c| change_json(&host, c)).collect();
                    return json_rep(&json!({ "change": list }));
                }
                writable(inv, &host)?;
                let (at, by) = stamped(inv)?;
                let proposals = match body(inv)? {
                    Body::None => vec![from_pairs(named(inv)?)?],
                    Body::Form(pairs) => vec![from_pairs(pairs)?],
                    // One change, or a list that is made whole or not at all.
                    Body::Json(Value::Object(mut map)) if map.contains_key("change") => {
                        match map.remove("change") {
                            Some(Value::Array(list)) if map.is_empty() => {
                                list.into_iter().map(proposal).collect::<Result<_, _>>()?
                            }
                            _ => {
                                return Err(Error::InvalidArgument {
                                    name: "content".into(),
                                    detail: "change is a list of changes, alone".into(),
                                })
                            }
                        }
                    }
                    Body::Json(value) => vec![proposal(value)?],
                };
                let made = store.commit(&host, &proposals, at, by)?;
                let made: Vec<Value> = made.iter().map(|c| change_json(&host, c)).collect();
                answer_write(&json!({ "change": made }))
            })
        },
    )
    .with_description({
        let mut sink = write(
            Verb::Sink,
            "make a change: point a name, retire it, or undo a change",
        );
        for (name, class, summary) in FIELDS {
            sink = sink.input(arg(name, class, summary).optional());
        }
        about(
            "domain-change",
            "A domain's history",
            "Every change, newest first: who, when, before and after. Send one to make it.",
        )
        .action(paged(read("the history")))
        .action(provenance(content(
            sink,
            "one change, or {\"change\": [ … ]}, made whole or not at all",
        )))
    })
}

fn change(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "domain-change-id",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let store = store.clone();
            Box::pin(async move {
                let host = readable(inv)?;
                let id = inv.bindings.get("id").unwrap_or_default().to_string();
                inv.depends_on(history(&host));
                let found = store
                    .changes(&host)?
                    .into_iter()
                    .find(|c| c.id.to_string() == id)
                    .ok_or_else(|| Error::NotFound(format!("no change {id} on {host}")))?;
                if wants_page(inv)? {
                    return page(inv, &View::new("change").host(&host).arg(&id)).await;
                }
                json_rep(&change_json(&host, &found))
            })
        },
    )
    .with_description(
        about(
            "domain-change-id",
            "A change",
            "One change: who, when, before and after.",
        )
        .action(paged(
            read("the change").input(arg("id", INTEGER, "its number").binding()),
        )),
    )
}

fn trial(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "domain-trial",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let store = store.clone();
            Box::pin(async move {
                let host = readable(inv)?;
                let pairs = named(inv)?;
                if wants_page(inv)? {
                    let asked: Vec<String> = pairs
                        .iter()
                        .map(|(k, v)| format!("{k}={}", url_segment(v)))
                        .collect();
                    return page(inv, &View::new("trial").host(&host).arg(&asked.join("&"))).await;
                }
                inv.depends_on(history(&host));
                let plan = store
                    .trial(&host, &from_pairs(pairs)?)?
                    .map_err(Error::from)?;
                json_rep(&plan_json(&host, &plan))
            })
        },
    )
    .with_description({
        let mut action = read("what the change would do; writes nothing");
        for (name, class, summary) in FIELDS {
            action = action.input(arg(name, class, summary).optional());
        }
        about(
            "domain-trial",
            "Try a change",
            "What a change would do, before and after, without making it.",
        )
        .action(paged(action))
    })
}

fn resolution(store: Arc<Store>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "domain-resolution",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let store = store.clone();
            Box::pin(async move {
                let host = readable(inv)?;
                let given = inv
                    .optional_str("name")?
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if wants_page(inv)? {
                    let view = View::new("try").host(&host);
                    return page(
                        inv,
                        &if given.is_empty() {
                            view
                        } else {
                            view.arg(&given)
                        },
                    )
                    .await;
                }
                inv.depends_on(history(&host));
                let bare = given
                    .strip_prefix(&format!("https://{host}"))
                    .unwrap_or(&given)
                    .trim_matches('/')
                    .to_string();
                if bare.is_empty() {
                    return Err(Problem {
                        part: "name",
                        sentence: "give a name, such as id/brian".into(),
                        conflict: false,
                    }
                    .into());
                }
                let answer = match store.resolve(&host, &bare)? {
                    Some((by, answer)) => with(
                        json!({"name": bare, "answers": true, "by": by}),
                        answer_json(&answer),
                    ),
                    None => json!({"name": bare, "answers": false}),
                };
                json_rep(&answer)
            })
        },
    )
    .with_description(
        about(
            "domain-resolution",
            "Try a name",
            "What the resolver answers for a name, from its registry. Follows nothing.",
        )
        .action(paged(read("the answer").input(
            arg("name", STRING, "the name, or its whole address").optional(),
        ))),
    )
}

fn export(store: Arc<Store>) -> FnEndpoint {
    FnEndpoint::new("domain-export", move |inv: &Invocation<'_>| {
        let host = readable(inv)?;
        inv.depends_on(DOMAIN);
        inv.depends_on(history(&host));
        json_rep(&json!({
            "domain": store.domain(&host)?,
            "registry": store.registry(&host)?,
            "change": store.changes(&host)?,
        }))
    })
    .with_description(
        about(
            "domain-export",
            "Everything about a domain",
            "The registry as any copy of the resolver reads it, and the whole history.",
        )
        .action(read("the registry and the history").output(JSON)),
    )
}

fn setup(store: Arc<Store>, resolver: String) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("domain-setup", move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        let (store, resolver) = (store.clone(), resolver.clone());
        Box::pin(async move {
            let host = readable(inv)?;
            if wants_page(inv)? {
                return page(inv, &View::new("setup").host(&host)).await;
            }
            inv.depends_on(DOMAIN);
            let domain = store.domain(&host)?;
            let mut found: Vec<Vec<IpAddr>> = Vec::new();
            for at in [&host, &resolver] {
                let answer = inv
                    .issue(Request::new(Verb::Source, iri(format!("{ADDRESS}{at}"))?))
                    .await?;
                found.push(serde_json::from_slice(&answer.bytes).unwrap_or_default());
            }
            let points = !found[0].is_empty() && found[0].iter().all(|a| found[1].contains(a));
            json_rep(&json!({
                "domain": host,
                "resolver": resolver,
                "record": {"type": "CNAME", "name": format!("{host}."), "value": format!("{resolver}.")},
                "address": {"found": found[0], "wanted": found[1], "ok": points},
                "state": domain.state,
                "ok": points && domain.state == State::Live,
            }))
        })
    })
    .with_description(
        about(
            "domain-setup",
            "A domain's setup",
            "What is done and what is still missing before a domain's names answer.",
        )
        .action(paged(read("what is done and what is missing"))),
    )
}

fn address(lookup: Lookup) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "host-address",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let lookup = lookup.clone();
            Box::pin(async move {
                let host = store::host(inv.bindings.get("host").unwrap_or_default())?;
                let mut found = lookup(host).await;
                found.sort();
                found.dedup();
                // Asked again each time: the page is watched while the record is being made.
                Ok(json_rep(&json!(found))?.with_expiry(ikigai_core::Expiry::Always))
            })
        },
    )
    .with_description(
        about(
            "host-address",
            "A host's addresses",
            "What DNS answers for a host, now.",
        )
        .action(
            ActionSpec::new(Verb::Source)
                .summary("the addresses")
                .requires(CAP_ADDRESS)
                .input(host_arg())
                .output(JSON),
        ),
    )
}

/// Asking DNS about a host needs this.
pub const CAP_ADDRESS: &str = "urn:cap:name:console:address";

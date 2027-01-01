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

use crate::dns::{Ask, Limits, Proofs, Recent, Records};
use crate::store::{self, Answer, Change, Plan, Problem, Proposal, Resolved, Row, State, Store};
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
const TAR: &str = "application/x-tar";
const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";
const STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
const INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

pub use crate::dns::Lookup;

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

/// A name's address in the API: `/domain/name/{host}/namespace/prefix/id/name/brian`. A registry
/// set up by hand may hold a prefix that is not a name the console works with, such as a whole
/// vocabulary's; that has none.
pub fn name_href(host: &str, name: &str) -> Option<String> {
    let (prefix, rest) = name.split_once('/')?;
    (store::name(name, host).as_deref() == Ok(name)).then(|| {
        format!(
            "{}/namespace/prefix/{}/name/{}",
            domain_href(host),
            url_segment(prefix),
            url_segment(rest)
        )
    })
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
        "href": name_href(host, &plan.name),
        "address": format!("https://{host}/{}", plan.name),
        "before": plan.before,
        "after": plan.after,
        "changes": plan.before.as_ref() != Some(&plan.after),
        "version": plan.version,
        "undoes": plan.undoes,
        "warnings": plan.warnings,
        "asked": plan.asked,
        "asked_count": plan.asked_count,
        "also": plan.also,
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
            kind: store::Kind::Wrong,
            sentence: format!("{value} is not a number"),
        };
        match key.as_str() {
            "name" => p.name = Some(value),
            "target" => p.target = Some(value),
            "status" => p.status = Some(value.parse().map_err(|_| number("status"))?),
            "reason" => p.reason = Some(value),
            "undo" => p.undo = Some(value.parse().map_err(|_| number("undo"))?),
            "version" => p.version = Some(value),
            _ => {
                return Err(Problem::wrong(
                    "content",
                    format!(
                    "a change has no {key}; it has name, target, status, reason, undo and version"
                ),
                ))
            }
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

/// A domain and a state, as a body gives them; anything else in it is refused.
fn domain_fields(body: Body) -> Result<(Option<String>, Option<String>), Error> {
    let wrong = |detail: String| Error::InvalidArgument {
        name: "content".into(),
        detail,
    };
    let pairs: Vec<(String, String)> = match body {
        Body::None => Vec::new(),
        Body::Form(pairs) => pairs,
        Body::Json(Value::Object(map)) => map
            .into_iter()
            .map(|(k, v)| match v {
                Value::String(v) => Ok((k, v)),
                _ => Err(wrong(format!("{k} is text"))),
            })
            .collect::<Result<_, _>>()?,
        Body::Json(_) => {
            return Err(wrong(
                "send an object, such as {\"state\": \"live\"}".into(),
            ))
        }
    };
    let (mut host, mut state) = (None, None);
    for (key, value) in pairs {
        match key.as_str() {
            "domain" => host = Some(value),
            "state" => state = Some(value),
            _ => {
                return Err(wrong(format!(
                    "a domain has no {key} to set; it has domain and state"
                )))
            }
        }
    }
    Ok((host, state))
}

/// How many a list gives when it is not asked, and the most it gives.
pub const PAGE: usize = 100;
const MOST: usize = 1000;

fn limit(inv: &Invocation<'_>) -> Result<usize, Error> {
    match inv.optional_str("limit")? {
        None => Ok(PAGE),
        Some(n) => match n.trim().parse() {
            Ok(n) if (1..=MOST).contains(&n) => Ok(n),
            _ => Err(Error::InvalidArgument {
                name: "limit".into(),
                detail: format!("a list gives 1 to {MOST} at a time"),
            }),
        },
    }
}

/// The address of what follows, with the question it continues.
fn next_href(at: &str, asked: &[(&str, &str)]) -> String {
    let asked: Vec<String> = asked
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={}", url_segment(v)))
        .collect();
    format!("{at}?{}", asked.join("&"))
}

fn stamped<'a>(inv: &'a Invocation<'_>) -> Result<(std::borrow::Cow<'a, str>, &'a str), Error> {
    // The door states both on every write, off the connection.
    let by = inv.optional_str("principal")?.unwrap_or("unknown");
    // The QUIC door names its caller and states no time, so whatever `received` a remote caller
    // sent is not believed: the time is this program's own.
    if by.starts_with(crate::remote::PRINCIPAL) {
        return Ok((crate::remote::now().into(), by));
    }
    Ok((inv.inline_str("received")?.into(), by))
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

fn limit_arg() -> ArgSpec {
    arg(
        "limit",
        INTEGER,
        "how many at most: 100 unless you say, and 1000 at most",
    )
    .optional()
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
            "when, RFC 3339; the door states it, and refuses one sent",
        ))
        .input(
            arg(
                "principal",
                STRING,
                "who; the door states it, and refuses one sent",
            )
            .optional(),
        )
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
    let dns = Arc::new(Dns {
        proofs: Proofs::open(&store.own_dir()).map(Arc::new).map_err(|e| {
            // Said to the operator; a caller is told only that the key cannot be read.
            eprintln!("ikigai-name-console: {e}");
        }),
        limits: Limits::default(),
        recent: Recent::default(),
        lookup,
        resolver: resolver.clone(),
    });
    EndpointSpace::new()
        .bind(Exact::new(DOMAIN), domains(store.clone()))
        .bind(at(":setup"), setup(store.clone(), resolver, dns.clone()))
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
        .bind(template(&format!("{ADDRESS}{{host}}")), address(dns))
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
        "left": store
            .left(host)?
            .into_iter()
            .map(|(prefix, why)| json!({"prefix": prefix, "why": why}))
            .collect::<Vec<_>>(),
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
                let at: &str = &at;
                let (host, word) = domain_fields(body(inv)?)?;
                let given = inv.optional_str("domain")?.map(str::to_string).or(host);
                let host = store::host(given.as_deref().unwrap_or_default())?;
                let word = inv.optional_str("state")?.map(str::to_string).or(word);
                let state = word
                    .map(|w| {
                        State::parse(&w).ok_or_else(|| Error::InvalidArgument {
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
                let after = inv.optional_str("after")?.unwrap_or_default();
                return page(inv, &View::new("domains").arg(after)).await;
            }
            inv.depends_on(DOMAIN);
            let (after, limit) = (inv.optional_str("after")?.unwrap_or_default(), limit(inv)?);
            let mut mine = store.hosts()?.into_iter().filter(|host| {
                host.as_str() > after && inv.capability.satisfies(&format!("{CAP_READ}{host}"))
            });
            let mut listed = Vec::new();
            for host in mine.by_ref().take(limit) {
                listed.push(match domain_json(inv, &store, &host).await {
                    Ok(domain) => domain,
                    // One domain that cannot be read is said to be, and the others are shown.
                    Err(e) => json!({
                        "name": host,
                        "problem": e.to_string(),
                        "href": domain_href(&host),
                    }),
                });
            }
            let next = mine.next().and_then(|_| {
                let last = listed.last()?["name"].as_str()?.to_string();
                Some(next_href(
                    "/domain",
                    &[("after", &last), ("limit", &limit.to_string())],
                ))
            });
            json_rep(&json!({ "domain": listed, "next": next }))
        })
    })
    .with_description(
        about(
            "domain",
            "Domains",
            "The domains you may read. Send one to add it.",
        )
        .action(paged(
            ActionSpec::new(Verb::Source)
                .summary("the domains you may read, by name")
                .input(arg("after", STRING, "only those after this one").optional())
                .input(limit_arg()),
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

/// What a page is asked, as its view carries it: `q=brian&after=id%2Fann`.
fn asked(inv: &Invocation<'_>, keys: &[&str]) -> Result<String, Error> {
    let mut given = Vec::new();
    for key in keys {
        if let Some(value) = inv
            .optional_str(key)?
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            given.push(format!("{key}={}", url_segment(value)));
        }
    }
    Ok(given.join("&"))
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
                    let at: &str = &at;
                    let mut request = Request::new(Verb::Sink, iri(DOMAIN)?)
                        .with_arg(
                            "domain",
                            ArgRef::Inline(inv.bindings.get("host").unwrap_or_default().into()),
                        )
                        .with_arg("received", ArgRef::Inline(at.into()))
                        .with_arg("principal", ArgRef::Inline(by.into()));
                    let (named, state) = domain_fields(body(inv)?)?;
                    if named.is_some() {
                        return Err(Error::InvalidArgument {
                            name: "content".into(),
                            detail: "the address already says which domain; send its state".into(),
                        });
                    }
                    if let Some(state) = inv.optional_str("state")?.map(str::to_string).or(state) {
                        request = request.with_arg("state", ArgRef::Inline(state.into()));
                    }
                    return inv.issue(request).await;
                }
                let host = readable(inv)?;
                if wants_page(inv)? {
                    let view = View::new("domain").host(&host);
                    return page(inv, &view.arg(&asked(inv, &["q", "after"])?)).await;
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
        .action(paged(
            read("the domain")
                .input(arg("q", STRING, "show only names holding this, on the page").optional())
                .input(
                    arg(
                        "after",
                        STRING,
                        "show the names after this one, on the page",
                    )
                    .optional(),
                ),
        ))
        .action(provenance(content(
            ActionSpec::new(Verb::Sink)
                .summary("add this domain, or put it in another state")
                .requires(CAP_ADD)
                .input(host_arg())
                .input(
                    arg("state", STRING, "for the operator: the state to put it in")
                        .one_of(["waiting", "live", "suspended"])
                        .optional(),
                )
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
                let (after, limit) = (inv.optional_str("after")?.unwrap_or_default(), limit(inv)?);
                let all = store.rows(&host)?;
                let mut found = all
                    .iter()
                    .filter(|r| {
                        let target = match &r.answer {
                            Answer::Live { target, .. } => target.to_lowercase(),
                            _ => String::new(),
                        };
                        q.is_empty() || r.name.to_lowercase().contains(&q) || target.contains(&q)
                    })
                    .filter(|r| r.name.as_str() > after);
                let rows: Vec<&Row> = found.by_ref().take(limit).collect();
                let next = found.next().and_then(|_| {
                    let at = format!("{}/name", domain_href(&host));
                    let limit = limit.to_string();
                    let more = [
                        ("q", q.as_str()),
                        ("after", &rows.last()?.name),
                        ("limit", &limit),
                    ];
                    Some(next_href(&at, &more))
                });
                let rows: Vec<Value> = rows.into_iter().map(|r| row_json(&host, r)).collect();
                json_rep(&json!({ "name": rows, "next": next }))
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
            read("the names, in order")
                .input(arg("q", STRING, "only names or addresses holding this").optional())
                .input(arg("after", STRING, "only names after this one").optional())
                .input(limit_arg())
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
            // The name is exactly what the address says, or the answer would be about another.
            if store::name(&name, &host)? != name {
                return Err(Error::InvalidArgument {
                    name: "name".into(),
                    detail: format!("{name} is not a name's own address; leave out the last /"),
                });
            }
            let (at, by) = stamped(inv)?;
            let at: &str = &at;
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
            } else {
                let p = match body(inv)? {
                    Body::Json(value) => proposal(value)?,
                    Body::Form(pairs) => from_pairs(pairs)?,
                    Body::None => Proposal::default(),
                };
                if p.name.is_some() || p.undo.is_some() {
                    return Err(Error::InvalidArgument {
                        name: "content".into(),
                        detail: "the address already says which name; send target, status and version".into(),
                    });
                }
                // The body, over anything the address also says.
                given.retain(|(k, _)| match k.as_str() {
                    "target" => p.target.is_none(),
                    "status" => p.status.is_none(),
                    "reason" => p.reason.is_none(),
                    "version" => p.version.is_none(),
                    _ => true,
                });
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
            bound(write(Verb::Sink, "add the name, or point it somewhere else"))
                .input(arg("target", STRING, FIELDS[1].2).optional())
                .input(arg("status", INTEGER, FIELDS[2].2).optional())
                .input(arg("reason", STRING, FIELDS[3].2).optional())
                .input(arg("version", STRING, FIELDS[5].2).optional()),
            "the same, as a form or JSON: {\"target\": \"https://…\", \"status\": 303}",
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
                        let view = View::new("history").host(&host);
                        return page(inv, &view.arg(&asked(inv, &["name", "before"])?)).await;
                    }
                    let name = inv.optional_str("name")?.map(str::trim).unwrap_or_default();
                    let limit = limit(inv)?;
                    let before = inv
                        .optional_str("before")?
                        .map(str::trim)
                        .filter(|b| !b.is_empty());
                    let before = before
                        .map(|b| {
                            b.parse().map_err(|_| Error::InvalidArgument {
                                name: "before".into(),
                                detail: format!("{b} is not the number of a change"),
                            })
                        })
                        .transpose()?;
                    let only = (!name.is_empty()).then_some(name);
                    let (list, more) = store.newest(&host, only, before, limit)?;
                    let next = list.last().filter(|_| more).map(|c| {
                        let at = format!("{}/change", domain_href(&host));
                        let (id, limit) = (c.id.to_string(), limit.to_string());
                        next_href(&at, &[("name", name), ("before", &id), ("limit", &limit)])
                    });
                    let list: Vec<Value> = list.iter().map(|c| change_json(&host, c)).collect();
                    return json_rep(&json!({ "change": list, "next": next }));
                }
                writable(inv, &host)?;
                let (at, by) = stamped(inv)?;
                let at: &str = &at;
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
        .action(paged(
            read("the history")
                .input(arg("name", STRING, "only the changes to this name").optional())
                .input(arg("before", INTEGER, "only changes older than this one").optional())
                .input(limit_arg()),
        ))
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
                let number = id.parse().ok().filter(|n: &u64| n.to_string() == id);
                let found = number
                    .map(|n| store.change(&host, n))
                    .transpose()?
                    .flatten()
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
                // Not kept: it reads the tables and the counted names, which change unannounced.
                let plan = store
                    .trial(&host, &from_pairs(pairs)?)?
                    .map_err(Error::from)?;
                let bytes = serde_json::to_vec_pretty(&plan_json(&host, &plan))
                    .map_err(|e| Error::Endpoint(e.to_string()))?;
                Ok(Representation::new(ReprType::new(JSON), bytes))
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
                inv.depends_on(DOMAIN);
                inv.depends_on(history(&host));
                // What the server would be asked: no host, no query, and %-escapes read.
                let bare = given
                    .strip_prefix(&format!("https://{host}"))
                    .unwrap_or(&given)
                    .trim_start_matches('/');
                let bare = bare.split(['?', '#']).next().unwrap_or_default();
                let bare = bare.trim_end_matches('/');
                let bare = ikigai_fn::html::percent_decode(bare, false)
                    .map_err(|e| Problem::wrong("name", e.to_string()))?;
                if bare.is_empty() {
                    return Err(Problem::wrong("name", "give a name, such as id/brian").into());
                }
                let state = store.domain(&host)?.state;
                let base = json!({"name": bare, "domain": state});
                let found = |answers: Value, by: String, why: &str| {
                    with(
                        base.clone(),
                        json!({"answers": answers, "by": by, "why": why}),
                    )
                };
                let answer = match store.resolve(&host, &bare)? {
                    Resolved::Answers { by, answer } => with(
                        with(base, json!({"answers": true, "by": by})),
                        answer_json(&answer),
                    ),
                    Resolved::Nothing => with(base, json!({"answers": false})),
                    Resolved::Private { by } => found(false.into(), by, "private"),
                    Resolved::Broken { by } => found(false.into(), by, "broken"),
                    Resolved::Elsewhere { by } => found(Value::Null, by, "elsewhere"),
                };
                json_rep(&answer)
            })
        },
    )
    .with_description(
        about(
            "domain-resolution",
            "Try a name",
            "What the resolver answers for a name once its domain is live, from the registry. \
             Follows nothing.",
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
        if !inv.optional_str("as")?.is_some_and(|kind| kind.eq_ignore_ascii_case(JSON)) {
            return Ok(Representation::new(ReprType::new(TAR), store.archive(&host)?));
        }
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
            "Download the registry, tables, documents and history as a tar archive. JSON includes only the domain record, registry and history.",
        )
        .action(read("a copy of the domain").output(TAR).output(JSON)),
    )
}

/// What the setup of a domain asks DNS with.
pub(crate) struct Dns {
    proofs: Result<Arc<Proofs>, ()>,
    limits: Limits,
    recent: Recent,
    lookup: Lookup,
    resolver: String,
}

/// Whether a name is a CNAME for the resolver, and for nothing else.
fn is_resolver(cname: &[String], resolver: &str) -> bool {
    !cname.is_empty() && cname.iter().all(|c| c.eq_ignore_ascii_case(resolver))
}

/// Whether a name is a CNAME for anything but the resolver.
fn leads_away(cname: &[String], resolver: &str) -> bool {
    !cname.is_empty() && !is_resolver(cname, resolver)
}

/// What may be said of the addresses a host answers: none when it is a CNAME for anything but
/// the resolver, for that name may be one inside the machine's own network.
fn sayable(found: &Records, resolver: &str) -> Vec<IpAddr> {
    if leads_away(&found.cname, resolver) {
        Vec::new()
    } else {
        found.addresses.clone()
    }
}

impl Dns {
    /// The answers for `names`: the last few seconds' when every one is there, or asked now
    /// when `who` and `host` may ask again, or the seconds to wait.
    async fn ask(
        &self,
        who: &str,
        host: &str,
        names: &[(String, Ask)],
    ) -> Result<Vec<Records>, u64> {
        let kept: Vec<Option<Records>> =
            names.iter().map(|(n, a)| self.recent.get(n, *a)).collect();
        if kept.iter().all(Option::is_some) {
            return Ok(kept.into_iter().flatten().collect());
        }
        self.limits.take(who, host)?;
        let asked = names.iter().map(|(n, a)| (self.lookup)(n.clone(), *a));
        let found = futures::future::join_all(asked).await;
        for ((n, a), r) in names.iter().zip(&found) {
            self.recent.put(n, *a, r);
        }
        Ok(found)
    }
}

/// Who the door says is asking: the person at this machine, or a client over QUIC.
fn person(inv: &Invocation<'_>) -> Result<String, Error> {
    if let Some(named) = inv.capability.principal() {
        return Ok(named.to_string());
    }
    Ok(inv
        .optional_str("principal")?
        .unwrap_or("unknown")
        .to_string())
}

/// How a check came out, in one word a page turns into a sentence.
fn word(ok: bool, found_any: bool, failed: bool) -> &'static str {
    match (ok, found_any, failed) {
        (true, _, _) => "ok",
        (_, _, true) => "unknown",
        (_, true, _) => "wrong",
        _ => "missing",
    }
}

fn setup(store: Arc<Store>, resolver: String, dns: Arc<Dns>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "domain-setup",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let (store, resolver, dns) = (store.clone(), resolver.clone(), dns.clone());
            Box::pin(async move {
                // A caller who may not read the domain is told what a domain nobody added tells,
                // before any question is asked.
                let host = readable(inv)?;
                if wants_page(inv)? {
                    return page(inv, &View::new("setup").host(&host)).await;
                }
                inv.depends_on(DOMAIN);
                let domain = store.domain(&host)?;
                let who = person(inv)?;
                let proofs = dns.proofs.as_ref().map_err(|()| {
                    Error::Endpoint(
                        "the console's proof key cannot be read: the operator's log says why"
                            .into(),
                    )
                })?;
                let proof_name = format!("{}.{host}", crate::dns::PROOF_LABEL);
                // DNS allows 253 characters in a name: a longer one is never asked about.
                let too_long = proof_name.len() > 253;
                let value = proofs.value(&host, &who);
                let mut names = vec![(host.clone(), Ask::Points), (resolver.clone(), Ask::Points)];
                if !too_long {
                    names.push((proof_name.clone(), Ask::Txt));
                }
                let (asked, again) = match dns.ask(&who, &host, &names).await {
                    Ok(mut found) => {
                        let txt = if too_long {
                            Records::default()
                        } else {
                            found.pop().unwrap_or_default()
                        };
                        let wanted = found.pop().unwrap_or_default();
                        let at = found.pop().unwrap_or_default();
                        (Some((at, wanted, txt)), None)
                    }
                    Err(wait) => (None, Some(wait)),
                };
                let (at, wanted, txt) = asked.clone().unwrap_or_default();
                let failed = asked.is_none();
                // Every record is compared, then what is shown is cut.
                let proved = !too_long && txt.txt.contains(&value);
                let cname_ok = is_resolver(&at.cname, &resolver);
                // Every address found is one of the resolver's: right, through any chain of CNAMEs.
                let address_ok = !at.addresses.is_empty()
                    && at.addresses.iter().all(|a| wanted.addresses.contains(a));
                let points = cname_ok || address_ok;
                let zone_top = if failed { None } else { at.zone_top };
                let kind = |a: &IpAddr| if a.is_ipv4() { "A" } else { "AAAA" };
                let cname_row = json!({
                    "type": "CNAME", "name": format!("{host}."), "value": format!("{resolver}."),
                    "when": "not the top of its zone",
                });
                let address_rows = wanted.addresses.iter().map(|a| {
                    json!({
                        "type": kind(a), "name": format!("{host}."), "value": a.to_string(),
                        "when": "the top of its zone",
                    })
                });
                // The resolver's addresses are not known when nobody was asked: the row says so.
                let address_rows: Vec<Value> = if wanted.addresses.is_empty() {
                    vec![json!({
                        "type": "A", "name": format!("{host}."), "value": null,
                        "when": "the top of its zone",
                    })]
                } else {
                    address_rows.collect()
                };
                let records: Vec<Value> = match zone_top {
                    Some(false) => vec![cname_row],
                    Some(true) => address_rows,
                    None => std::iter::once(cname_row).chain(address_rows).collect(),
                };
                let ok = points && proved && domain.state == State::Live;
                let checks_failed: Vec<&String> = at
                    .failed
                    .iter()
                    .chain(&wanted.failed)
                    .chain(&txt.failed)
                    .collect();
                let (found_shown, found_more) = crate::dns::shown(&sayable(&at, &resolver));
                let (txt_shown, txt_more) = crate::dns::shown(&txt.txt);
                let proof_says = if too_long {
                    "too_long"
                } else {
                    word(
                        proved,
                        !txt.txt.is_empty() || !txt.cname.is_empty(),
                        failed || !txt.failed.is_empty(),
                    )
                };
                let rep = json_rep(&json!({
                    "domain": host,
                    "resolver": resolver,
                    "records": records,
                    "points": {
                        "zone_top": zone_top,
                        "cname": crate::dns::shown(&at.cname).0,
                        "says": word(points, !at.cname.is_empty() || !at.addresses.is_empty(),
                            failed || !at.failed.is_empty() || !wanted.failed.is_empty()),
                        "ok": points,
                    },
                    "address": {
                        "found": found_shown,
                        "more": found_more,
                        // Said of the CNAME alone, so it does not tell whether that name exists.
                        "hidden": leads_away(&at.cname, &resolver),
                        "wanted": wanted.addresses,
                        "ok": address_ok,
                    },
                    "proof": {
                        "record": {"type": "TXT", "name": format!("{proof_name}."), "value": value},
                        "found": txt_shown,
                        "more": txt_more,
                        "cname": crate::dns::shown(&txt.cname).0,
                        "says": proof_says,
                        "ok": proved,
                    },
                    "asked": !failed,
                    "retry_after": again,
                    "failed": checks_failed,
                    "state": domain.state,
                    "ok": ok,
                }))?;
                Ok(rep.with_expiry(ikigai_core::Expiry::Always))
            })
        },
    )
    .with_description(
        about(
            "domain-setup",
            "A domain's setup",
            "What is done and what is still missing before a domain's names answer: the TXT \
             record at _ikigai-name.{host} that proves the caller controls the domain (`proof`: \
             its record, what DNS holds there, a `cname` found there, how many `more` records \
             there were than are shown, and `says` ok, missing, wrong, unknown, or too_long for \
             a domain whose record would have a name DNS does not allow), the \
             records that point the domain at the resolver (`records`: a CNAME, or one A or AAAA \
             record for each of the resolver's addresses at the top of a zone, or both, each \
             saying `when` it applies, when the top is not known; an address row's `value` is \
             null when the resolver's addresses are not known yet; and `points`, whose \
             `zone_top` is true, false or null for not known; `address` says what was found, and \
             `hidden` when the domain is a CNAME for another name, whose addresses are not \
             given), and whether the operator serves it. \
             When the caller or the domain asked too often, `asked` is false and `retry_after` \
             is the seconds to wait. A domain the caller may not read is not found, and DNS is \
             not asked.",
        )
        .action(paged(read("what is done and what is missing"))),
    )
}

fn address(dns: Arc<Dns>) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(
        "host-address",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let dns = dns.clone();
            Box::pin(async move {
                let host = store::host(inv.bindings.get("host").unwrap_or_default())?;
                // One host at a time, as reading a domain: a caller asks about its own domains
                // and the resolver's host, and the console's DNS is no tool for any other.
                let scope = format!("{CAP_ADDRESS}{host}");
                if !inv.capability.satisfies(&scope) {
                    return Err(Error::Denied(ikigai_core::Denial::lacking(
                        format!("you may not ask where {host} points"),
                        vec![scope],
                    )));
                }
                let names = [(host.clone(), Ask::Points)];
                let found: Records = dns
                    .ask(&person(inv)?, &host, &names)
                    .await
                    .map_err(|wait| {
                        Error::Unavailable(format!(
                            "too many DNS questions: ask again in {wait} seconds"
                        ))
                    })?
                    .pop()
                    .unwrap_or_default();
                let (addresses, more) = crate::dns::shown(&sayable(&found, &dns.resolver));
                let found = json!({
                    "addresses": addresses,
                    "more": more,
                    "cname": crate::dns::shown(&found.cname).0,
                    "zone_top": found.zone_top,
                    "failed": found.failed,
                });
                // Asked again each time: the page is watched while the record is being made.
                Ok(json_rep(&json!(found))?.with_expiry(ikigai_core::Expiry::Always))
            })
        },
    )
    .with_description(
        about(
            "host-address",
            "A host's addresses",
            "What DNS answers for a host, now: its addresses, its CNAME and whether it is \
             the top of a zone.",
        )
        .action(
            ActionSpec::new(Verb::Source)
                .summary("the addresses")
                .requires(format!("{CAP_ADDRESS}*"))
                .input(host_arg())
                .output(JSON),
        ),
    )
}

/// Asking DNS about a host needs this, followed by the host.
pub const CAP_ADDRESS: &str = "urn:cap:name:console:address:";

/// The address grants of a caller who reads `hosts`: each of them, and the resolver's host,
/// which a domain's setup compares them with. A caller who reads no domain asks about nothing.
pub fn address_grants<'a>(
    hosts: impl IntoIterator<Item = &'a String>,
    resolver: &str,
) -> Vec<String> {
    let mut scopes: Vec<String> = hosts
        .into_iter()
        .map(|h| format!("{CAP_ADDRESS}{h}"))
        .collect();
    if !scopes.is_empty() {
        scopes.push(format!("{CAP_ADDRESS}{resolver}"));
    }
    scopes
}

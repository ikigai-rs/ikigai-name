//! What each page says, as UI models: kinds and text, no markup. The html face draws them, and
//! any other face of ikigai-ui can. Each reads the same resources a program reads.

use std::collections::BTreeMap;

use ikigai_core::{
    ActionSpec, ArgRef, ArgSpec, AsyncFnEndpoint, Description, EndpointSpace, Error, Invocation,
    InvokeFuture, ReprType, Representation, Request, UriTemplate, Verb,
};
use ikigai_ui::model::{Node, Value as Prop};
use serde_json::Value;

use crate::data::{change_href, domain_href, iri, name_href, DOMAIN, DOMAIN_NAME};
use crate::store::{DEFAULT_STATUS, STATUSES};
use crate::view::View;

const MODEL: &str = "application/vnd.ikigai.ui+json";

// ---- building ---------------------------------------------------------------------------

fn node(kind: &str, properties: &[(&str, &str)], children: Vec<Node>) -> Node {
    let mut map = BTreeMap::new();
    for (key, value) in properties {
        if !value.is_empty() {
            map.insert(key.to_string(), Prop::Text(value.to_string()));
        }
    }
    Node {
        kind: kind.into(),
        hint: BTreeMap::new(),
        replacement: None,
        properties: map,
        children,
    }
}

fn heading(level: i64, text: &str) -> Node {
    let mut n = node("heading", &[("content", text)], vec![]);
    n.properties.insert("level".into(), Prop::Number(level));
    n
}

fn text(content: &str) -> Node {
    node("text", &[("content", content)], vec![])
}

fn link(label: &str, href: &str) -> Node {
    node("link", &[("label", label), ("href", href)], vec![])
}

/// A link, or only its words when there is nowhere to go.
fn linked(label: &str, href: Option<&str>) -> Node {
    match href.filter(|h| !h.is_empty()) {
        Some(href) => link(label, href),
        None => text(label),
    }
}

fn field(name: &str, label: &str, input: &str, value: &str, about: &str, error: &str) -> Node {
    let given = [
        ("name", name),
        ("label", label),
        ("input", input),
        ("value", value),
        ("description", about),
        ("error", error),
    ];
    node("field", &given, vec![])
}

fn hidden(name: &str, value: &str) -> Node {
    field(name, name, "hidden", value, "", "")
}

fn button(label: &str) -> Node {
    node("button", &[("label", label)], vec![])
}

/// A form that asks: it opens a page and changes nothing.
fn ask(label: &str, about: &str, action: &str, children: Vec<Node>) -> Node {
    let given = [
        ("label", label),
        ("description", about),
        ("action", action),
        ("method", "get"),
    ];
    node("form", &given, children)
}

/// A form that writes.
fn save(label: &str, about: &str, action: &str, children: Vec<Node>) -> Node {
    let given = [
        ("label", label),
        ("description", about),
        ("action", action),
        ("method", "post"),
    ];
    node("form", &given, children)
}

fn row(header: &str, cells: Vec<Node>) -> Node {
    let label = cells
        .iter()
        .find_map(|c| {
            ["content", "label"]
                .iter()
                .find_map(|k| match c.properties.get(*k) {
                    Some(Prop::Text(t)) => Some(t.clone()),
                    _ => None,
                })
        })
        .unwrap_or_else(|| "row".into());
    node("group", &[("label", &label), ("header", header)], cells)
}

fn table(caption: &str, columns: &[&str], rows: Vec<Node>) -> Node {
    let mut all = Vec::new();
    if !columns.is_empty() {
        all.push(row("column", columns.iter().map(|c| text(c)).collect()));
    }
    all.extend(rows);
    node("table", &[("caption", caption)], all)
}

fn page(label: &str, children: Vec<Node>) -> Node {
    node("group", &[("label", label)], children)
}

fn nav(host: &str) -> Node {
    let at = domain_href(host);
    node(
        "nav",
        &[("label", host)],
        vec![
            link(host, &at),
            link("Try a name", &format!("{at}/resolution")),
            link("History", &format!("{at}/change")),
            link("Setup", &format!("{at}/setup")),
        ],
    )
}

fn status_choice(chosen: u64) -> Node {
    let chosen = chosen.to_string();
    let options = STATUSES
        .iter()
        .map(|(code, label)| {
            node(
                "option",
                &[("label", label), ("value", &code.to_string())],
                vec![],
            )
        })
        .collect();
    let given = [
        ("name", "status"),
        ("label", "How it answers"),
        ("value", chosen.as_str()),
        (
            "description",
            "Use 303 for a page about the thing named. Browsers may remember a permanent move. \
             With 307 or 308, a form sent by POST stays a POST.",
        ),
    ];
    node("choice", &given, options)
}

// ---- words ------------------------------------------------------------------------------

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// `2026-12-29T21:03:11Z` as `29 Dec 2026, 21:03 UTC`; anything else as it is.
fn when(at: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts = (|| {
        let (year, month, day) = (at.get(..4)?, at.get(5..7)?, at.get(8..10)?);
        let month = MONTHS.get(month.parse::<usize>().ok()?.checked_sub(1)?)?;
        let day: u8 = day.parse().ok()?;
        Some(format!("{day} {month} {year}, {} UTC", at.get(11..16)?))
    })();
    parts.unwrap_or_else(|| at.to_string())
}

fn count(n: u64, one: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        n => format!("{n} {one}s"),
    }
}

/// An answer in words, as a table's cells say it.
fn answer(v: &Value) -> String {
    match s(v, "state") {
        "live" => format!("Goes to {}{}", s(v, "target"), manner(v)),
        "retired" => format!("Retired: {}", s(v, "reason")),
        "managed" => format!("Set up in the registry file ({})", s(v, "how")),
        _ => "Nothing".into(),
    }
}

/// How a name sends people on, when it is not the usual way.
fn manner(v: &Value) -> String {
    match v["status"].as_u64() {
        Some(code) if code != u64::from(DEFAULT_STATUS) => format!(" (answers {code})"),
        _ => String::new(),
    }
}

/// The names of a change's request that were not saved, in words, or nothing.
fn unsaved(c: &Value) -> Option<String> {
    let names: Vec<&str> = c["unsaved"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    match names.len() {
        0 => None,
        1 => Some(format!("{} was not changed", names[0])),
        _ => Some(format!("{} were not changed", names.join(", "))),
    }
}

/// What a change did, and what of its request was not saved, in words.
fn did_all(c: &Value) -> String {
    match unsaved(c) {
        Some(lost) => format!("{}. Part of the same request was not saved: {lost}", did(c)),
        None => did(c),
    }
}

/// What a change did, in words.
fn did(c: &Value) -> String {
    if let Some(undone) = c["undoes"].as_u64() {
        return format!("Undid change {undone}");
    }
    let (before, after) = (&c["before"], &c["after"]);
    match (s(before, "state"), s(after, "state")) {
        ("", _) => "Added",
        (_, "retired") => "Retired",
        _ if s(before, "target") == s(after, "target") => "Answers another way",
        _ => "Pointed elsewhere",
    }
    .into()
}

/// What a page is asked: `q=brian&after=id%2Fann`.
fn asked(arg: &str) -> Result<Vec<(String, String)>, Error> {
    ikigai_fn::html::form_pairs(arg).map_err(|e| Error::InvalidArgument {
        name: "content".into(),
        detail: e.to_string(),
    })
}

fn pick<'a>(pairs: &'a [(String, String)], key: &str) -> &'a str {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map_or("", |(_, v)| v.as_str())
}

/// The way to the rest of a list, on this console's own page of it.
fn more(list: &Value, page: &str, label: &str) -> Option<Node> {
    let (_, rest) = s(list, "next").split_once('?')?;
    // The page has its own length, so only where to go on from is kept.
    let kept: Vec<&str> = rest
        .split('&')
        .filter(|p| !p.starts_with("limit="))
        .collect();
    Some(link(label, &format!("{page}?{}", kept.join("&"))))
}

// ---- reading ----------------------------------------------------------------------------

async fn get(inv: &Invocation<'_>, name: &str, args: &[(&str, &str)]) -> Result<Value, Error> {
    let mut request = Request::new(Verb::Source, iri(name)?);
    for (key, value) in args {
        request = request.with_arg(*key, ArgRef::Inline(value.as_bytes().to_vec()));
    }
    let answer = inv.issue(request).await?;
    serde_json::from_slice(&answer.bytes).map_err(|e| Error::Endpoint(format!("{name}: {e}")))
}

fn of(host: &str, tail: &str) -> String {
    format!("{DOMAIN_NAME}{host}{tail}")
}

fn name_iri(host: &str, name: &str) -> String {
    let (prefix, rest) = name.split_once('/').unwrap_or((name, ""));
    of(
        host,
        &format!(
            ":namespace:prefix:{}:name:{}",
            ikigai_fn::html::url_segment(prefix),
            ikigai_fn::html::url_segment(rest)
        ),
    )
}

/// A refusal a page can say beside the field it is about; anything else is the page's own error.
fn refusal(e: Error) -> Result<(String, String), Error> {
    match e {
        Error::InvalidArgument { name, detail } => Ok((name.to_string(), detail)),
        Error::Conflict(sentence) | Error::NotFound(sentence) => Ok(("name".into(), sentence)),
        other => Err(other),
    }
}

// ---- the screens ------------------------------------------------------------------------

/// Every kind of screen, which is every page a `/part/{view}` address can show. A kind not here
/// answers nothing, so a test that walks this list walks every screen.
pub const SCREENS: &[&str] = &[
    "domains-list",
    "add",
    "head",
    "names",
    "point",
    "name-head",
    "name-now",
    "name-change",
    "trial",
    "try",
    "history-head",
    "changes",
    "change",
    "setup",
    "saved",
    "added",
];

async fn screen(inv: &Invocation<'_>, view: &View) -> Result<Node, Error> {
    let host = view.host.as_str();
    let arg = view.arg.as_str();
    if !SCREENS.contains(&view.kind.as_str()) {
        return Err(Error::NotFound(format!("no page {}", view.kind)));
    }
    match view.kind.as_str() {
        "domains-list" => domains(inv, arg).await,
        "add" => Ok(add("", "")),
        "head" => {
            get(inv, &of(host, ""), &[]).await?;
            Ok(page(host, vec![nav(host), heading(1, host)]))
        }
        "names" => names(inv, host, arg).await,
        "point" => {
            let d = get(inv, &of(host, ""), &[]).await?;
            if d["may"]["change"] != true {
                return Ok(page(
                    "Changes",
                    vec![text("You may look at these names, and not change them.")],
                ));
            }
            Ok(page(
                "Add a name",
                vec![point_form(host, &Asked::default(), "Add a name", "")],
            ))
        }
        "name-head" => {
            let n = get(inv, &name_iri(host, arg), &[]).await?;
            Ok(page(arg, vec![nav(host), heading(1, s(&n, "name"))]))
        }
        "name-now" => name_now(inv, host, arg).await,
        "name-change" => name_change(inv, host, arg).await,
        "trial" => trial(inv, host, arg).await,
        "try" => try_name(inv, host, arg).await,
        "history-head" => {
            get(inv, &of(host, ""), &[]).await?;
            Ok(page(host, vec![nav(host), heading(1, "History")]))
        }
        "changes" => changes(inv, host, arg).await,
        "change" => change(inv, host, arg).await,
        "setup" => setup(inv, host).await,
        "saved" => saved(inv, host, arg).await,
        "added" => Ok(page(
            "Added",
            vec![
                node(
                    "status",
                    &[("content", &format!("{host} is added."))],
                    vec![],
                ),
                link("Set it up", &format!("{}/setup", domain_href(host))),
            ],
        )),
        _ => Err(Error::NotFound(format!("no page {}", view.kind))),
    }
}

fn add(value: &str, error: &str) -> Node {
    page(
        "Add a domain",
        vec![
            heading(2, "Add a domain"),
            text(
                "Use a domain you control. A new subdomain, such as id.example.org, is the usual \
                 choice: names live there, and the rest of your site is not touched.",
            ),
            save(
                "Which domain?",
                "",
                "/add",
                vec![
                    field(
                        "domain",
                        "Domain",
                        "text",
                        value,
                        "Such as id.example.org.",
                        error,
                    ),
                    button("Add the domain"),
                ],
            ),
        ],
    )
}

async fn domains(inv: &Invocation<'_>, after: &str) -> Result<Node, Error> {
    let all = get(inv, DOMAIN, &[("after", after)]).await?;
    let rows: Vec<Node> = list(&all, "domain")
        .iter()
        .map(|d| {
            if !s(d, "problem").is_empty() {
                return row(
                    "row",
                    vec![
                        text(s(d, "name")),
                        text("Cannot be read"),
                        text("Unknown"),
                        text("Unknown"),
                    ],
                );
            }
            row(
                "row",
                vec![
                    link(s(d, "name"), s(d, "href")),
                    text(state_word(s(d, "state"))),
                    text(&d["names"].to_string()),
                    text(&match s(d, "changed") {
                        "" => "None here yet".to_string(),
                        at => when(at),
                    }),
                ],
            )
        })
        .collect();
    let mut said = vec![heading(1, "Domains")];
    if rows.is_empty() && after.is_empty() {
        said.push(node(
            "image",
            &[("src", "/look/empty"), ("alt", "No domains yet")],
            vec![],
        ));
        said.push(text(
            "Nothing here yet. Add a domain, and every name you make on it keeps its address \
             while the page behind it moves.",
        ));
    } else {
        said.push(table(
            "Your domains",
            &["Domain", "State", "Names", "Last change"],
            rows,
        ));
        said.extend(more(&all, "/domain", "More domains"));
    }
    Ok(page("Domains", said))
}

fn state_word(state: &str) -> &'static str {
    match state {
        "live" => "Switched on",
        "suspended" => "Suspended",
        _ => "Waiting for setup",
    }
}

async fn names(inv: &Invocation<'_>, host: &str, arg: &str) -> Result<Node, Error> {
    let pairs = asked(arg)?;
    let (q, after) = (pick(&pairs, "q"), pick(&pairs, "after"));
    let d = get(inv, &of(host, ""), &[]).await?;
    let found = get(inv, &of(host, ":name"), &[("q", q), ("after", after)]).await?;
    let total = d["names"].as_u64().unwrap_or(0) + d["retired"].as_u64().unwrap_or(0);
    let mut line = format!(
        "{}. {}",
        state_word(s(&d, "state")),
        count(d["names"].as_u64().unwrap_or(0), "name")
    );
    if d["retired"].as_u64().unwrap_or(0) > 0 {
        line += &format!(", and {} retired", d["retired"]);
    }
    line.push('.');
    let mut said = vec![text(&line)];
    let setup = format!("{}/setup", domain_href(host));
    match s(&d, "state") {
        "waiting" => said.push(link("Finish the setup, so these names answer", &setup)),
        "live" => said.push(link("Check that its DNS points here", &setup)),
        _ => {}
    }
    // A table this console cannot read or would not write: its names are shown nowhere here.
    for left in d["left"].as_array().into_iter().flatten() {
        said.push(text(&format!(
            "The table of {} is left alone, and its names are not shown or changed here: {}.",
            s(left, "prefix"),
            s(left, "why").trim_end_matches('.')
        )));
    }
    said.push(heading(2, "Names"));
    if total > 5 {
        said.push(ask(
            "Find a name",
            "",
            &domain_href(host),
            vec![
                field("q", "Name or address holds", "search", q, "", ""),
                button("Find"),
            ],
        ));
    }
    let rows: Vec<Node> = list(&found, "name")
        .iter()
        .map(|n| {
            row(
                "row",
                vec![
                    linked(s(n, "name"), n["href"].as_str()),
                    text(&match s(n, "state") {
                        "live" => format!("{}{}", s(n, "target"), manner(n)),
                        "retired" => s(n, "reason").to_string(),
                        _ => answer(n),
                    }),
                    text(match s(n, "state") {
                        "live" => "In use",
                        "retired" => "Retired",
                        _ => "Not changed here",
                    }),
                ],
            )
        })
        .collect();
    if rows.is_empty() {
        said.push(text(&if q.is_empty() {
            "No names yet. Add the first one below.".to_string()
        } else {
            format!("No name or address here holds \u{201c}{q}\u{201d}.")
        }));
    } else {
        let caption = if q.is_empty() {
            format!("Names on {host}")
        } else {
            format!("Names holding \u{201c}{q}\u{201d}")
        };
        said.push(table(
            &caption,
            &["Name", "Points at, or why not", "State"],
            rows,
        ));
        said.extend(more(&found, &domain_href(host), "More names"));
    }
    Ok(page("Names", said))
}

/// What someone filled in, to give it back when it is refused.
#[derive(Default)]
struct Asked {
    name: String,
    target: String,
    status: u64,
    problem: Option<(String, String)>,
}

impl Asked {
    fn error(&self, part: &str) -> &str {
        match &self.problem {
            Some((p, sentence)) if p == part => sentence,
            _ => "",
        }
    }
}

/// The form that asks what pointing a name would do. `fixed` is the name, when it is settled.
fn point_form(host: &str, asked: &Asked, label: &str, fixed: &str) -> Node {
    let mut parts = Vec::new();
    if fixed.is_empty() {
        parts.push(field(
            "name",
            "Name",
            "text",
            &asked.name,
            &format!("Two parts or more, such as id/brian. It will be https://{host}/ plus this."),
            asked.error("name"),
        ));
    } else {
        parts.push(hidden("name", fixed));
    }
    parts.push(field(
        "target",
        "Points at",
        "url",
        &asked.target,
        "The whole web address, starting with https://.",
        asked.error("target"),
    ));
    parts.push(status_choice(if asked.status == 0 {
        DEFAULT_STATUS.into()
    } else {
        asked.status
    }));
    parts.push(button("Check it"));
    ask(
        label,
        "You see what will happen before anything changes.",
        &format!("{}/trial", domain_href(host)),
        parts,
    )
}

async fn name_now(inv: &Invocation<'_>, host: &str, name: &str) -> Result<Node, Error> {
    let n = get(inv, &name_iri(host, name), &[]).await?;
    let past = [("name", name), ("limit", "20")];
    let past = get(inv, &of(host, ":change"), &past).await?;
    let mut facts = vec![
        row(
            "row",
            vec![text("Address"), link(s(&n, "address"), s(&n, "address"))],
        ),
        row("row", vec![text("Now"), text(&answer(&n))]),
    ];
    if let Some(code) = n["status"]
        .as_u64()
        .or((s(&n, "state") == "retired").then_some(410))
    {
        let code = code.to_string();
        facts.push(row("row", vec![text("HTTP status"), text(&code)]));
    }
    if !s(&n, "changed").is_empty() {
        facts.push(row(
            "row",
            vec![text("Last change"), text(&when(s(&n, "changed")))],
        ));
    }
    let mut said = vec![table("Now", &[], facts)];
    let rows: Vec<Node> = list(&past, "change").iter().map(change_row).collect();
    if !rows.is_empty() {
        said.push(table(
            "Its history",
            &["When", "What", "After that", "By"],
            rows,
        ));
        let whole = format!("{}/change", domain_href(host));
        said.extend(more(&past, &whole, "Earlier changes to it"));
    }
    Ok(page("Now and before", said))
}

async fn name_change(inv: &Invocation<'_>, host: &str, name: &str) -> Result<Node, Error> {
    let d = get(inv, &of(host, ""), &[]).await?;
    let n = get(inv, &name_iri(host, name), &[]).await?;
    if d["may"]["change"] != true {
        return Ok(page(
            "Changes",
            vec![text("You may look at this name, and not change it.")],
        ));
    }
    Ok(match s(&n, "state") {
        "live" => {
            let asked = Asked {
                target: s(&n, "target").into(),
                status: n["status"].as_u64().unwrap_or(0),
                ..Asked::default()
            };
            page(
                "Change it",
                vec![
                    heading(2, "Change it"),
                    point_form(host, &asked, "Point it somewhere else", name),
                    retire_form(host, name, "", ""),
                ],
            )
        }
        "retired" => page(
            "Retired",
            vec![text(
                "A retired name is kept and never used again. If retiring it was a mistake, open \
                 that change above and undo it.",
            )],
        ),
        _ => page(
            "Changes",
            vec![text(
                "This name is set up in the registry file in a way this console shows and does \
                 not change.",
            )],
        ),
    })
}

fn retire_form(host: &str, name: &str, reason: &str, error: &str) -> Node {
    ask(
        "Retire it",
        "People who follow it are told it is gone, and why. The name is never given out again.",
        &format!("{}/trial", domain_href(host)),
        vec![
            hidden("name", name),
            field(
                "reason",
                "Reason",
                "text",
                reason,
                "Shown to anyone who follows the name.",
                error,
            ),
            button("Check it"),
        ],
    )
}

async fn trial(inv: &Invocation<'_>, host: &str, arg: &str) -> Result<Node, Error> {
    // A domain that is not here is not a problem with the change.
    let d = get(inv, &of(host, ""), &[]).await?;
    let pairs = asked(arg)?;
    let given = |key: &str| pick(&pairs, key);
    let args: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut said = vec![nav(host)];
    let plan = match get(inv, &of(host, ":trial"), &args).await {
        Ok(plan) => plan,
        Err(e) => {
            let (part, sentence) = refusal(e)?;
            said.push(heading(1, "That cannot be done"));
            said.push(text(&format!("{}.", capital(&sentence))));
            if given("undo").is_empty() && !given("reason").is_empty() {
                said.push(heading(2, "Try again"));
                let error = if part == "reason" { &sentence } else { "" };
                said.push(retire_form(host, given("name"), given("reason"), error));
            } else if given("undo").is_empty() {
                let asked = Asked {
                    name: given("name").into(),
                    target: given("target").into(),
                    status: given("status").parse().unwrap_or(0),
                    problem: Some((part, sentence)),
                };
                said.push(heading(2, "Try again"));
                said.push(point_form(host, &asked, "The name", ""));
            }
            return Ok(page("That cannot be done", said));
        }
    };
    let name = s(&plan, "name");
    if plan["changes"] != true {
        said.push(heading(1, "Nothing to change"));
        said.push(text(&format!(
            "{name} already does that: {}.",
            answer(&plan["after"])
        )));
        said.push(link("Back to the name", s(&plan, "href")));
        return Ok(page("Nothing to change", said));
    }
    said.push(heading(1, "Check the change"));
    said.push(table(
        &format!("https://{host}/{name}"),
        &[],
        vec![
            row("row", vec![text("Now"), text(&answer(&plan["before"]))]),
            row("row", vec![text("After"), text(&answer(&plan["after"]))]),
        ],
    ));
    let notes: Vec<Node> = list(&plan, "warnings")
        .iter()
        .filter_map(Value::as_str)
        .map(text)
        .collect();
    if !notes.is_empty() {
        said.push(node("list", &[("label", "Good to know")], notes));
    }
    if d["may"]["change"] == true {
        said.push(heading(2, "Go ahead?"));
        let mut parts: Vec<Node> = ["name", "target", "status", "reason", "undo"]
            .into_iter()
            .filter(|key| !given(key).is_empty())
            .map(|key| hidden(key, given(key)))
            .collect();
        parts.push(hidden("version", s(&plan, "version")));
        parts.push(button("Make the change"));
        said.push(save(
            "Nothing has changed yet",
            "It takes effect at once, and you can undo it from the history.",
            &format!("{}/save", domain_href(host)),
            parts,
        ));
    }
    said.push(link("Leave it as it is", &domain_href(host)));
    Ok(page("Check the change", said))
}

fn capital(sentence: &str) -> String {
    // A sentence that opens with a name (`id/brian`) keeps it as it is written.
    let first = sentence.split(' ').next().unwrap_or_default();
    if first.contains('/') || first.contains('.') {
        return sentence.trim_end_matches('.').to_string();
    }
    let mut chars = sentence.trim_end_matches('.').chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

async fn try_name(inv: &Invocation<'_>, host: &str, name: &str) -> Result<Node, Error> {
    get(inv, &of(host, ""), &[]).await?;
    let mut said = vec![nav(host), heading(1, "Try a name")];
    if !name.is_empty() {
        let found = get(inv, &of(host, ":resolution"), &[("name", name)]).await?;
        let says = match s(&found, "why") {
            "private" => "Nothing: its entry is private".to_string(),
            "broken" => "An error: its address cannot be used as it is written".into(),
            "elsewhere" => "It depends: its entry is set up in the registry file, and only the \
                            resolver can say"
                .into(),
            _ => answer(&found),
        };
        let mut facts = vec![row("row", vec![text("Answer"), text(&says)])];
        if !s(&found, "by").is_empty() && s(&found, "by") != s(&found, "name") {
            facts.push(row("row", vec![text("Because of"), text(s(&found, "by"))]));
        }
        said.push(table(
            &format!("https://{host}/{}", s(&found, "name")),
            &[],
            facts,
        ));
        if s(&found, "domain") != "live" {
            said.push(text(&format!(
                "{}. Nobody gets this answer until it is switched on.",
                match s(&found, "domain") {
                    "suspended" => format!("{host} is suspended"),
                    _ => format!("{host} is waiting for setup"),
                }
            )));
        }
    }
    said.push(heading(
        2,
        if name.is_empty() {
            "Which name?"
        } else {
            "Another?"
        },
    ));
    said.push(ask(
        "Ask what a name answers",
        "This reads your registry. It does not visit the address.",
        &format!("{}/resolution", domain_href(host)),
        vec![
            field(
                "name",
                "Name",
                "text",
                name,
                "Such as id/brian, or the whole address.",
                "",
            ),
            button("Try it"),
        ],
    ));
    Ok(page("Try a name", said))
}

fn change_row(c: &Value) -> Node {
    row(
        "row",
        vec![
            link(&when(s(c, "at")), s(c, "href")),
            text(&did_all(c)),
            text(&answer(&c["after"])),
            text(who(s(c, "by"))),
        ],
    )
}

fn who(by: &str) -> &str {
    by.rsplit(':').next().unwrap_or(by)
}

async fn changes(inv: &Invocation<'_>, host: &str, arg: &str) -> Result<Node, Error> {
    let pairs = asked(arg)?;
    let (name, before) = (pick(&pairs, "name"), pick(&pairs, "before"));
    let mut args = vec![("name", name)];
    if !before.is_empty() {
        args.push(("before", before));
    }
    let all = get(inv, &of(host, ":change"), &args).await?;
    let rows: Vec<Node> = list(&all, "change")
        .iter()
        .map(|c| {
            row(
                "row",
                vec![
                    link(&when(s(c, "at")), s(c, "href")),
                    text(s(c, "name")),
                    text(&did_all(c)),
                    text(who(s(c, "by"))),
                ],
            )
        })
        .collect();
    let at = format!("{}/change", domain_href(host));
    let mut said = vec![if !rows.is_empty() {
        let caption = match name {
            "" => "Newest first".to_string(),
            name => format!("Changes to {name}, newest first"),
        };
        table(&caption, &["When", "Name", "What", "By"], rows)
    } else if before.is_empty() && name.is_empty() {
        text("No changes yet. Each one you make is kept here, with a way to undo it.")
    } else {
        text("No changes here.")
    }];
    said.extend(more(&all, &at, "Earlier changes"));
    if !before.is_empty() || !name.is_empty() {
        said.push(link("The newest changes to every name", &at));
    }
    said.push(link(
        "Download the domain and its history (tar archive)",
        &format!("{}/export", domain_href(host)),
    ));
    Ok(page("History", said))
}

async fn change(inv: &Invocation<'_>, host: &str, id: &str) -> Result<Node, Error> {
    let c = get(inv, &of(host, &format!(":change:id:{id}")), &[]).await?;
    let d = get(inv, &of(host, ""), &[]).await?;
    let name = s(&c, "name");
    let mut facts = vec![
        row(
            "row",
            vec![text("Name"), linked(name, name_href(host, name).as_deref())],
        ),
        row("row", vec![text("Before"), text(&answer(&c["before"]))]),
        row("row", vec![text("After"), text(&answer(&c["after"]))]),
        row("row", vec![text("When"), text(&when(s(&c, "at")))]),
        row("row", vec![text("By"), text(who(s(&c, "by")))]),
    ];
    if let Some(lost) = unsaved(&c) {
        facts.push(row(
            "row",
            vec![
                text("Not saved"),
                text(&format!("Part of the same request: {lost}")),
            ],
        ));
    }
    if let Some(undone) = c["undoes"].as_u64() {
        facts.push(row(
            "row",
            vec![
                text("Undoes"),
                link(&format!("Change {undone}"), &change_href(host, undone)),
            ],
        ));
    }
    let mut said = vec![
        nav(host),
        heading(1, &format!("Change {id}")),
        table(&did(&c), &[], facts),
    ];
    let newest = [("name", name), ("limit", "1")];
    let all = get(inv, &of(host, ":change"), &newest).await?;
    let latest = list(&all, "change")
        .first()
        .is_some_and(|x| x["id"] == c["id"]);
    if latest && d["may"]["change"] == true {
        said.push(heading(2, "Was it a mistake?"));
        said.push(ask(
            "Undo it",
            if c["before"].is_null() {
                "The name was new, so undoing this retires it."
            } else {
                "The name goes back to what it answered before."
            },
            &format!("{}/trial", domain_href(host)),
            vec![hidden("undo", id), button("Check the undo")],
        ));
    } else if !latest {
        said.push(text(&format!(
            "{name} has changed since, so this change cannot be undone by itself."
        )));
    }
    Ok(page(&format!("Change {id}"), said))
}

/// What to type where a DNS service adds the domain it manages to each name by itself. That is
/// the zone, which for `id.example.org` is most often `example.org` and not the host.
fn short_names(host: &str, top: bool) -> String {
    let label = crate::dns::PROOF_LABEL;
    match host.split_once('.') {
        Some((first, parent)) if !top && parent.contains('.') => format!(
            "Many DNS services add the domain they manage to each name by themselves. Leave that \
             part out there: if yours manages {parent}, type {label}.{first} for the TXT record \
             and {first} for the other."
        ),
        _ => format!(
            "Many DNS services add {host} to each name by themselves. Leave that part out there: \
             type {label} for the TXT record, and @ or nothing for the others."
        ),
    }
}

async fn setup(inv: &Invocation<'_>, host: &str) -> Result<Node, Error> {
    let set = get(inv, &of(host, ":setup"), &[]).await?;
    // Each value DNS gave is shown in quotation marks, so where it begins and ends is plain.
    let quoted = |v: &Value, more: &Value, empty: &str| {
        let all: Vec<String> = v
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| match x {
                        Value::String(t) => Some(format!("\u{201C}{t}\u{201D}")),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let more = more.as_u64().unwrap_or(0);
        match (all.is_empty(), more) {
            (true, _) => empty.to_string(),
            (false, 0) => all.join(", "),
            (false, n) => format!("{} and {n} more not shown", all.join(", ")),
        }
    };
    let plain = |v: &Value| -> String {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    let asked = set["asked"] != false;
    let again = set["retry_after"].as_u64().unwrap_or(60);
    let not_asked =
        format!("Not checked: DNS was asked too often. Check again in {again} seconds.");
    // No name server to ask is the operator's to mend, and waiting does not help.
    let unable = list(&set, "failed")
        .iter()
        .filter_map(Value::as_str)
        .find(|f| f.starts_with(crate::dns::UNABLE));
    let unknown = match unable {
        Some(why) => format!(
            "Not known. {why}. The operator can name a server with --dns, or start the console \
             again once this machine has DNS settings."
        ),
        None => "Not known: DNS did not answer in time, or refused. Check again in a minute."
            .to_string(),
    };
    let proof = &set["proof"];
    let proof_name = s(&proof["record"], "name");
    let proved = match s(proof, "says") {
        "ok" => "Done".to_string(),
        "too_long" => format!(
            "Too long. {proof_name} is longer than the 253 characters DNS allows, so this \
             domain cannot be proved; add a shorter one."
        ),
        _ if !asked => not_asked.clone(),
        "unknown" => unknown.clone(),
        "wrong" if !list(proof, "cname").is_empty() => format!(
            "Wrong. {proof_name} is a CNAME for {}, and a TXT record reached through a CNAME is \
             not accepted. Remove the CNAME and add the TXT record below.",
            quoted(&proof["cname"], &Value::Null, "nothing")
        ),
        "wrong" => format!(
            "Wrong. {proof_name} holds {}, and none of them is the value below. Change one of \
             them to the value below, or add a TXT record with it; the others can stay.",
            quoted(&proof["found"], &proof["more"], "nothing")
        ),
        _ => format!("Missing. {proof_name} has no TXT record yet: add the one below."),
    };
    let points = &set["points"];
    let address = &set["address"];
    let found = if address["hidden"] == true {
        "addresses not shown, as they are another name's".to_string()
    } else {
        quoted(&address["found"], &address["more"], "no address")
    };
    let wanted = plain(&address["wanted"]);
    let wanted = if wanted.is_empty() {
        "the resolver's addresses".to_string()
    } else {
        wanted
    };
    let top = &points["zone_top"];
    let pointed = match s(points, "says") {
        "ok" => "Done".to_string(),
        _ if !asked => not_asked.clone(),
        "unknown" => unknown.clone(),
        "wrong" if !list(points, "cname").is_empty() => format!(
            "Wrong. {host} is a CNAME for {}, and should be one for {}. Change it to the record \
             below, or remove it and add the record below.",
            quoted(&points["cname"], &Value::Null, "nothing"),
            s(&set, "resolver")
        ),
        "wrong" => format!(
            "Wrong. {host} answers {found}, and should answer {wanted}. Change the record, or \
             remove it and add the one below."
        ),
        _ if *top == true => {
            format!("Missing. {host} has no address record, and should answer {wanted}.")
        }
        _ => format!("Missing. {host} has no record that points here: add the one below."),
    };
    let live = s(&set, "state") == "live";
    let served = match (live, s(&set, "state")) {
        (true, _) => "Done",
        (_, "suspended") => "Suspended by the operator",
        _ => "Waiting for the operator",
    };
    let done = set["ok"] == true;
    let mut said = vec![
        nav(host),
        heading(1, "Setup"),
        if done {
            node(
                "status",
                &[("content", &format!("{host} is set up."))],
                vec![],
            )
        } else if !asked {
            node("status", &[("content", &not_asked)], vec![])
        } else {
            text("Three things have to be true before names here answer.")
        },
        table(
            "Where it stands",
            &["Step", "State"],
            vec![
                row(
                    "row",
                    vec![
                        text("A TXT record shows the domain is yours"),
                        text(&proved),
                    ],
                ),
                row("row", vec![text("Your DNS points here"), text(&pointed)]),
                row("row", vec![text("The resolver serves it"), text(served)]),
            ],
        ),
    ];
    let mut records = Vec::new();
    // Said for each record only when there is a choice: a column more is hard to read on a phone.
    let choice = points["ok"] != true && top.is_null();
    let mut record = |mut cells: Vec<Node>, when: String| {
        if choice {
            cells.push(text(&when));
        }
        records.push(row("row", cells));
    };
    if proof["ok"] != true && s(proof, "says") != "too_long" {
        record(
            vec![
                text("TXT"),
                text(proof_name),
                text(s(&proof["record"], "value")),
            ],
            "Always".to_string(),
        );
    }
    if points["ok"] != true {
        for r in list(&set, "records") {
            let when = match s(r, "when") {
                "the top of its zone" => format!("{host} is the top of its zone"),
                _ => format!("{host} is not the top of its zone"),
            };
            record(
                vec![
                    text(s(r, "type")),
                    text(s(r, "name")),
                    text(match &r["value"] {
                        Value::String(v) => v,
                        _ => "the resolver's address, not known yet: check again",
                    }),
                ],
                when,
            );
        }
    }
    if !records.is_empty() {
        said.push(heading(2, "Add these records"));
        said.push(text(
            "Where you manage your domain's DNS, add each record below, copying its name and \
             value as they are. It can take a few minutes, sometimes longer, before everyone \
             sees them. Other TXT records beside this one can stay.",
        ));
        said.push(text(&short_names(host, top == &Value::Bool(true))));
        if points["ok"] != true && *top == true {
            said.push(text(&format!(
                "{host} is the top of its zone, where DNS allows no CNAME record. Add an address \
                 record for each of the resolver's addresses, as below, or a record your DNS \
                 service offers in its place (ALIAS, ANAME or flattening).",
            )));
        } else if points["ok"] != true && top.is_null() {
            said.push(text(&format!(
                "It is not known whether {host} is the top of its zone. If it is (if it is the \
                 domain you registered, with nothing before it), DNS allows no CNAME there: add \
                 the address records. If it is not, add the CNAME record alone."
            )));
        }
        let columns = ["Type", "Name", "Value", "Add it when"];
        let shown = if choice { 4 } else { 3 };
        said.push(table("DNS records", &columns[..shown], records));
        said.push(text(
            "The TXT value was made for you and this domain: someone else adding the same \
             domain is given a different one.",
        ));
    }
    said.push(link("Check again", &format!("{}/setup", domain_href(host))));
    Ok(page("Setup", said))
}

async fn saved(inv: &Invocation<'_>, host: &str, id: &str) -> Result<Node, Error> {
    if id.is_empty() {
        return Ok(page(
            "Nothing to change",
            vec![
                node(
                    "status",
                    &[("content", "Nothing to change: it already does that.")],
                    vec![],
                ),
                link("Back to the names", &domain_href(host)),
            ],
        ));
    }
    let c = get(inv, &of(host, &format!(":change:id:{id}")), &[]).await?;
    let name = s(&c, "name");
    let line = format!(
        "Saved. {name}: {}.",
        answer(&c["after"]).trim_end_matches('.')
    );
    Ok(page(
        "Saved",
        vec![
            node("status", &[("content", &line)], vec![]),
            linked(&format!("Open {name}"), name_href(host, name).as_deref()),
        ],
    ))
}

/// `urn:iki:ui:screen:name:name-console~{view}`: every screen, as a model.
pub fn space() -> EndpointSpace {
    EndpointSpace::new().bind(
        UriTemplate::parse("urn:iki:ui:screen:name:name-console~{view}").expect("a template"),
        AsyncFnEndpoint::new(
            "name-console-screen",
            |inv: &Invocation<'_>| -> InvokeFuture<'_> {
                Box::pin(async move {
                    let given = inv.bindings.get("view").unwrap_or_default();
                    let view = View::parse(given)
                        .ok_or_else(|| Error::NotFound(format!("no page {given}")))?;
                    let node = screen(inv, &view).await?;
                    let bytes =
                        serde_json::to_vec(&node).map_err(|e| Error::Endpoint(e.to_string()))?;
                    Ok(Representation::new(ReprType::new(MODEL), bytes).cacheable())
                })
            },
        )
        .with_description(
            Description::new("name-console-screen")
                .title("A console screen")
                .summary("What one page, or a part of one, says, as a UI model.")
                .verb(Verb::Meta)
                .action(
                    ActionSpec::new(Verb::Source)
                        .summary("the screen")
                        .input(
                            ArgSpec::new("view")
                                .class("http://www.w3.org/2001/XMLSchema#string")
                                .summary("which one: a kind, a domain and what it is asked")
                                .binding()
                                .example("domains-list"),
                        )
                        .output(MODEL),
                ),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_reads_as_a_person_writes_it() {
        assert_eq!(when("2026-12-29T21:03:11Z"), "29 Dec 2026, 21:03 UTC");
        assert_eq!(when("2026-13-29T21:03:11Z"), "2026-13-29T21:03:11Z");
        assert_eq!(when("then"), "then");
    }
}

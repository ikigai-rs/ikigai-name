//! The pages: a template per page over the screens, inside ikigai-ui's shell, and the two forms
//! that write from one.

use std::sync::Arc;

use ikigai_core::{
    ActionSpec, ArgRef, ArgSpec, AsyncFnEndpoint, Description, EndpointSpace, Error, Exact,
    FnEndpoint, Invocation, InvokeFuture, Iri, ReprType, Representation, Request, Space,
    UriTemplate, Verb,
};
use serde_json::Value;

use crate::data::{iri, DOMAIN, DOMAIN_NAME, HTML};
use crate::look::Look;
use crate::view::View;

const BASE: &str = "urn:name:console:";
const STRING: &str = "http://www.w3.org/2001/XMLSchema#string";

const TEMPLATES: [(&str, &str, &str); 9] = [
    (
        "domains",
        "Domains",
        include_str!("../assets/page/domains.html"),
    ),
    ("domain", "", include_str!("../assets/page/domain.html")),
    ("name", "", include_str!("../assets/page/name.html")),
    (
        "trial",
        "Check a change",
        include_str!("../assets/page/trial.html"),
    ),
    ("try", "Try a name", include_str!("../assets/page/try.html")),
    (
        "history",
        "History",
        include_str!("../assets/page/history.html"),
    ),
    ("change", "", include_str!("../assets/page/change.html")),
    ("setup", "Setup", include_str!("../assets/page/setup.html")),
    ("part", "", include_str!("../assets/page/part.html")),
];

fn html(text: impl Into<Vec<u8>>) -> Representation {
    Representation::new(ReprType::new(HTML), text)
}

fn viewed(inv: &Invocation<'_>) -> Result<View, Error> {
    let given = inv.bindings.get("view").unwrap_or_default();
    View::parse(given).ok_or_else(|| Error::NotFound(format!("no page {given}")))
}

fn contract(id: &str, summary: &str) -> Description {
    serving(id, summary, HTML)
}

fn serving(id: &str, summary: &str, media: &str) -> Description {
    Description::new(id)
        .title(summary)
        .summary(summary)
        .verb(Verb::Meta)
        .action(
            ActionSpec::new(Verb::Source)
                .summary(summary)
                .input(
                    ArgSpec::new("view")
                        .class(STRING)
                        .summary("which page: a kind, a domain and what it is asked")
                        .binding()
                        .example("domains"),
                )
                .output(media),
        )
}

fn fill(template: &'static str, id: &'static str, summary: &'static str) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new(id, move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            let view = viewed(inv)?;
            let kind = if template.is_empty() {
                view.kind.as_str()
            } else {
                template
            };
            // The page's question, to hand to its parts: `{host}` or `{host}~{hex}`.
            let whole = view.to_string();
            let tail = whole.split_once('~').map_or("", |(_, tail)| tail);
            let request = Request::new(Verb::Source, iri(format!("{BASE}compose:{kind}"))?)
                .with_arg("view", ArgRef::Inline(whole.clone().into()))
                .with_arg("host", ArgRef::Inline(view.host.clone().into()))
                .with_arg("tail", ArgRef::Inline(tail.into()));
            // Said again because it is this answer's own: a page nobody cached hears no change.
            Ok(html(inv.issue(request).await?.bytes).cacheable())
        })
    })
    .with_description(contract(id, summary))
}

fn title(look: Arc<Look>) -> FnEndpoint {
    FnEndpoint::new("name-console-title", move |inv: &Invocation<'_>| {
        let view = viewed(inv)?;
        let fixed = TEMPLATES
            .iter()
            .find(|(k, _, _)| *k == view.kind)
            .map_or("", |(_, t, _)| *t);
        let own = match view.kind.as_str() {
            "change" => format!("Change {}", view.arg),
            "name" => view.arg.clone(),
            _ => fixed.to_string(),
        };
        let parts: Vec<&str> = [own.as_str(), view.host.as_str(), look.name.as_str()]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        Ok(Representation::new(ReprType::new("text/plain"), parts.join(" \u{b7} ")).cacheable())
    })
    .with_description(serving(
        "name-console-title",
        "A page's title",
        "text/plain",
    ))
}

/// A write from a page: hand the form to `to`, then say what happened in the form's place.
fn write(id: &'static str, summary: &'static str, add: bool) -> AsyncFnEndpoint {
    let mut action = ActionSpec::new(Verb::Sink)
        .summary(summary)
        .input(ArgSpec::new("content").class(STRING).summary("the form"))
        .input(
            ArgSpec::new("content-type")
                .class(STRING)
                .summary("a form's type")
                .optional(),
        )
        .input(
            ArgSpec::new("received")
                .class(STRING)
                .summary("when; the door states it"),
        )
        .input(
            ArgSpec::new("principal")
                .class(STRING)
                .summary("who; the door states it")
                .optional(),
        )
        .output(HTML);
    action = if add {
        action.requires(crate::data::CAP_ADD)
    } else {
        action
            .requires(format!("{}*", crate::data::CAP_WRITE))
            .input(
                ArgSpec::new("host")
                    .class(STRING)
                    .summary("the domain")
                    .binding(),
            )
    };
    AsyncFnEndpoint::new(id, move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            let host = inv.bindings.get("host").unwrap_or_default().to_string();
            let to = if add {
                DOMAIN.to_string()
            } else {
                format!("{DOMAIN_NAME}{host}:change")
            };
            let mut request = Request::new(Verb::Sink, iri(to)?);
            for key in ["content", "content-type", "received", "principal"] {
                if let Some(value) = inv.optional_str(key)? {
                    request = request.with_arg(key, ArgRef::Inline(value.as_bytes().to_vec()));
                }
            }
            let answer = inv.issue(request).await?;
            let answer: Value = serde_json::from_slice(&answer.bytes)
                .map_err(|e| Error::Endpoint(e.to_string()))?;
            let view = if add {
                View::new("added").host(answer["name"].as_str().unwrap_or_default())
            } else {
                let made = answer["change"]
                    .as_array()
                    .and_then(|c| c.last())
                    .map(|c| c["id"].to_string());
                View::new("saved")
                    .host(&host)
                    .arg(&made.unwrap_or_default())
            };
            let said = inv
                .issue(Request::new(
                    Verb::Source,
                    iri(format!("urn:iki:ui:html:screen:name-console~{view}"))?,
                ))
                .await?;
            Ok(html(said.bytes))
        })
    })
    .with_description(
        Description::new(id)
            .title(summary)
            .summary(summary)
            .verb(Verb::Meta)
            .action(action),
    )
}

fn header(look: Arc<Look>) -> FnEndpoint {
    use ikigai_fn::html::{attr, html_text};
    let mut links = String::from("<li><a href=\"/domain\">Domains</a></li>");
    for (label, href) in &look.links {
        links += &format!(
            "<li><a href=\"{}\">{}</a></li>",
            attr(href),
            html_text(label)
        );
    }
    let markup = include_str!("../assets/header.html")
        .replace("{name}", &html_text(&look.name))
        .replace("{links}", &links);
    FnEndpoint::new("name-console-header", move |_: &Invocation<'_>| {
        Ok(html(markup.clone()).cacheable())
    })
    .with_description(
        Description::new("name-console-header")
            .title("The console's header")
            .summary("The mark, the name and the ways out.")
            .verb(Verb::Meta)
            .action(
                ActionSpec::new(Verb::Source)
                    .summary("the header")
                    .output(HTML),
            ),
    )
}

/// Every page name, over `look`.
pub fn space(look: Arc<Look>) -> Vec<Arc<dyn Space>> {
    let template = |text: &str| UriTemplate::parse(text).expect("a template");
    let mut names = EndpointSpace::new()
        .bind(Exact::new(format!("{BASE}header")), header(look.clone()))
        .bind(
            template(&format!("{BASE}title:{{view}}")),
            title(look.clone()),
        )
        .bind(
            template(&format!("{BASE}fragment:{{view}}")),
            fill("", "name-console-page", "A page's content"),
        )
        .bind(
            template(&format!("{BASE}part:{{view}}")),
            fill(
                "part",
                "name-console-part",
                "A part of a page that keeps itself up to date",
            ),
        )
        .bind(
            template(&format!("{BASE}save:{{host}}")),
            write(
                "name-console-save",
                "make the change a page's form asks for",
                false,
            ),
        )
        .bind(
            Exact::new(format!("{BASE}add")),
            write(
                "name-console-add",
                "add the domain a page's form names",
                true,
            ),
        );
    for (kind, _, text) in TEMPLATES {
        let at = format!("{BASE}template:{kind}");
        let source = Iri::parse(at.clone()).expect("an IRI");
        names = names
            .bind(
                Exact::new(at),
                FnEndpoint::new(
                    format!("name-console-template-{kind}"),
                    move |_: &Invocation<'_>| Ok(html(text).cacheable()),
                )
                .with_description(
                    Description::new(format!("name-console-template-{kind}"))
                        .title("A page template")
                        .summary("Markup with markers, and nothing of the reader's in it.")
                        .verb(Verb::Meta)
                        .action(
                            ActionSpec::new(Verb::Source)
                                .summary("the template")
                                .output(HTML),
                        ),
                ),
            )
            .bind(
                Exact::new(format!("{BASE}compose:{kind}")),
                ikigai_fn::compose_over(source).named(format!("console-compose-{kind}")),
            );
    }
    let family = ikigai_ui::Pages::new("name-console", BASE)
        .stylesheet("/ui/base.css")
        .stylesheet("/look/console.css")
        .script("/look/console.js")
        .push("/_ikigai/push")
        .build()
        .expect("a valid family");
    vec![
        Arc::new(crate::look::space(look)),
        Arc::new(names),
        Arc::new(family),
    ]
}

//! The documentation face, proved through the real SPARQL module.
//!
//! The unit tests parse a hand-written `sparql-results+json` fixture, which
//! proves the merge logic but not that the query is right or that the format is
//! what the engine actually emits. This test runs the real thing: a Turtle
//! graph bound as a resource, `ikigai-sparql` resolving it through the kernel,
//! and `urn:name:docs` rendering whatever comes back.

use futures::executor::block_on;
use ikigai_core::{
    ArgRef, Capability, Endpoint, Exact, FnEndpoint, Invocation, Iri, Kernel, ReprType,
    Representation, Request, Result, Verb,
};
use std::sync::Arc;

/// A vocabulary in the shape ResMUD's actually takes: a class hierarchy, and a
/// property whose domain is what makes the border rule work.
const VOCAB: &str = r#"
@prefix rm:   <https://iriref.org/resmud/core#> .
@prefix rdf:  <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .

rm:Thing  a rdfs:Class ; rdfs:comment "Anything that can exist in a world." .
rm:Item   a rdfs:Class ; rdfs:subClassOf rm:Thing .
rm:Weapon a rdfs:Class ; rdfs:subClassOf rm:Item ;
    rdfs:comment "The class a violence-free realm refuses at its border." .

rm:damage a rdf:Property ;
    rdfs:domain rm:Weapon ;
    rdfs:range xsd:integer ;
    rdfs:comment "Declaring damage entails rm:Weapon." .
"#;

const REGISTRY: &str = r#"{"namespaces":[{"prefix":"resmud",
    "owner":"urn:cap:name:admin:resmud",
    "strategy":"hosted","source":"urn:test:vocab"}]}"#;

/// Cacheable, standing in for a file-backed source with a watcher — which is
/// what production has, and the only setting in which a downstream face's own
/// cacheability is observable rather than masked by the meet.
fn serving(media: &'static str, body: &'static str) -> FnEndpoint {
    FnEndpoint::new("fixture", move |_: &Invocation<'_>| {
        Ok(Representation::new(ReprType::new(media), body.as_bytes().to_vec()).cacheable())
    })
}

/// Bound explicitly rather than by combining module spaces, so the test states
/// exactly what the docs face depends on: the real SPARQL engine, a registry,
/// and a graph to read.
fn kernel() -> Kernel {
    let space = ikigai_sparql::space()
        .bind(Exact::new("urn:name:docs"), ikigai_name::docs())
        .bind(Exact::new("urn:name:document"), ikigai_name::document())
        .bind(
            ikigai_core::UriTemplate::parse(ikigai_name::DOC_TEMPLATE).unwrap(),
            ikigai_name::doc(),
        )
        .bind(Exact::new("urn:test:vocab"), serving("text/turtle", VOCAB))
        .bind(
            Exact::new("urn:name:registry-source"),
            serving("application/json", REGISTRY),
        );
    Kernel::new(Arc::new(space))
}

fn get(args: &[(&str, &str)]) -> Result<String> {
    let mut request = Request::new(Verb::Source, Iri::parse("urn:name:docs").unwrap());
    for (name, value) in args {
        request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
    }
    let repr = block_on(kernel().issue(request, &Capability::root()))?;
    Ok(String::from_utf8(repr.bytes.clone()).expect("utf-8"))
}

#[test]
fn the_page_documents_every_term_in_the_vocabulary() {
    let html = get(&[("prefix", "resmud")]).expect("renders");
    for term in ["Thing", "Item", "Weapon", "damage"] {
        assert!(html.contains(term), "{term} is missing from the page");
    }
    assert!(html.contains("4 terms"), "counts them: {html}");
    assert!(
        html.contains("Anything that can exist in a world."),
        "carries rdfs:comment through"
    );
}

/// The htmx path: one term, as a fragment rather than a page.
#[test]
fn a_term_request_returns_a_fragment_carrying_its_schema() {
    let html = get(&[("prefix", "resmud"), ("term", "damage")]).expect("renders");
    assert!(
        !html.contains("<!doctype"),
        "a fragment, not a page: {html}"
    );
    assert!(html.contains("id=\"detail\""), "swaps into the pane");
    assert!(html.contains("Weapon"), "shows the domain");
    assert!(html.contains("integer"), "shows the range");
    assert!(
        html.contains("Declaring damage entails"),
        "shows the comment"
    );
}

/// The page's own links (ledger #2737): `view=page` answers the whole page with
/// the term's detail in the region, so following a term works without htmx.
#[test]
fn a_term_with_view_page_is_the_page_with_its_detail() {
    let html = get(&[("prefix", "resmud"), ("term", "damage"), ("view", "page")]).expect("renders");
    assert!(html.starts_with("<!doctype html>"), "a page: {html}");
    assert!(
        html.contains("<h2>damage</h2>"),
        "the term's detail: {html}"
    );
    assert!(html.contains("4 terms"), "with the whole list: {html}");
    assert!(!html.contains("Choose a term"), "{html}");
    let fragment = get(&[("prefix", "resmud"), ("term", "damage")]).expect("renders");
    assert!(
        html.contains(&format!("{fragment}</main>")),
        "the region is the fragment `term=` alone answers: {html}"
    );
}

#[test]
fn an_unknown_view_is_refused_naming_both() {
    let err = get(&[("prefix", "resmud"), ("term", "damage"), ("view", "modal")])
        .expect_err("not a view");
    let shown = err.to_string();
    assert!(
        matches!(err, ikigai_core::Error::InvalidArgument { .. }),
        "got: {err:?}"
    );
    assert!(
        shown.contains("fragment") && shown.contains("page"),
        "names the views: {shown}"
    );
}

#[test]
fn a_subclass_shows_what_it_descends_from() {
    let html = get(&[("prefix", "resmud"), ("term", "Weapon")]).expect("renders");
    assert!(html.contains("Item"), "names its parent: {html}");
}

#[test]
fn an_unknown_term_is_not_found() {
    let err = get(&[("prefix", "resmud"), ("term", "Quokka")]).expect_err("no such term");
    assert!(
        matches!(err, ikigai_core::Error::NotFound(_)),
        "got: {err:?}"
    );
}

#[test]
fn an_unclaimed_namespace_is_not_found() {
    let err = get(&[("prefix", "nobody")]).expect_err("unclaimed");
    assert!(
        matches!(err, ikigai_core::Error::NotFound(_)),
        "got: {err:?}"
    );
}

/// The theme argument reaches the stylesheet, so a chooser selection actually
/// changes the page rather than only the form's state: the page links the
/// theme's stylesheet, and that stylesheet carries the theme's palette.
#[test]
fn the_theme_argument_changes_the_rendered_palette() {
    let auto = get(&[("prefix", "resmud")]).expect("renders");
    assert!(auto.contains("href=\"/-/style?theme=auto\""), "{auto}");
    assert!(
        style("auto").contains("prefers-color-scheme"),
        "auto follows the system"
    );

    let contrast = get(&[("prefix", "resmud"), ("theme", "contrast")]).expect("renders");
    assert!(
        contrast.contains("href=\"/-/style?theme=contrast\""),
        "{contrast}"
    );
    let sheet = style("contrast");
    assert!(
        !sheet.contains("prefers-color-scheme:dark"),
        "an explicit choice is not overridden by the system"
    );
    assert!(
        sheet.contains("#ffe066"),
        "the high-contrast accent is present"
    );
}

/// The stylesheet, as `urn:name:style` answers it for `theme`.
fn style(theme: &str) -> String {
    let kernel = Kernel::new(Arc::new(
        ikigai_core::EndpointSpace::new().bind(Exact::new("urn:name:style"), ikigai_name::style()),
    ));
    let repr = block_on(
        kernel.issue(
            Request::new(Verb::Source, Iri::parse("urn:name:style").unwrap())
                .with_arg("theme", ArgRef::Inline(theme.as_bytes().to_vec())),
            &Capability::root(),
        ),
    )
    .expect("a stylesheet");
    assert_eq!(repr.repr_type.media_type, "text/css");
    String::from_utf8(repr.bytes).expect("utf-8")
}

/// Declared = enforced, and the manifold must not over-offer: docs reads
/// public vocabulary, so it declares no capability.
#[test]
fn docs_declares_its_contract() {
    let described = format!("{:?}", ikigai_name::docs().describe());
    assert!(described.contains("prefix"), "declares prefix: {described}");
    assert!(described.contains("theme"), "declares theme");
    assert!(described.contains("text/html"), "declares its output");
}

// --- the negotiated face ----------------------------------------------------

fn document(args: &[(&str, &str)]) -> Result<Representation> {
    let mut request = Request::new(Verb::Source, Iri::parse("urn:name:document").unwrap());
    for (name, value) in args {
        request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
    }
    block_on(kernel().issue(request, &Capability::root()))
}

/// The point of the negotiated face: **one IRI, more than one answer**. A term's
/// identity is its IRI, so a per-format suffix would fork `rm:Weapon` into
/// several different terms.
#[test]
fn one_path_answers_turtle_and_html_from_the_same_iri() {
    let turtle = document(&[("path", "resmud/core")]).expect("turtle");
    assert!(turtle.repr_type.media_type.starts_with("text/turtle"));
    assert!(String::from_utf8_lossy(&turtle.bytes).contains("rm:Weapon"));

    let html = document(&[("path", "resmud/core"), ("as", "text/html")]).expect("html");
    assert!(html.repr_type.media_type.starts_with("text/html"));
    let body = String::from_utf8_lossy(&html.bytes);
    assert!(body.contains("<!doctype html>"), "a page: {body}");
    assert!(body.contains("Weapon"), "documents the vocabulary's terms");
}

/// The HTML reached through negotiation must be the same page the docs face
/// serves directly — otherwise there are two renderings to keep in step.
#[test]
fn the_negotiated_html_is_the_documentation_face() {
    let negotiated = document(&[("path", "resmud"), ("as", "text/html")]).expect("html");
    let direct = get(&[("prefix", "resmud")]).expect("html");
    assert_eq!(
        String::from_utf8_lossy(&negotiated.bytes),
        direct,
        "one rendering, reached two ways"
    );
}

/// A term asked for at the document's own IRI (the page's link on the
/// standalone server) is always the page with that term's detail.
#[test]
fn a_term_survives_negotiation_as_a_page() {
    let negotiated =
        document(&[("path", "resmud"), ("as", "text/html"), ("term", "Weapon")]).expect("html");
    let direct = get(&[("prefix", "resmud"), ("term", "Weapon"), ("view", "page")]).expect("html");
    assert_eq!(String::from_utf8_lossy(&negotiated.bytes), direct);
}

#[test]
fn the_theme_survives_negotiation() {
    let repr = document(&[
        ("path", "resmud"),
        ("as", "text/html"),
        ("theme", "contrast"),
    ])
    .expect("renders");
    assert!(
        String::from_utf8_lossy(&repr.bytes).contains("/-/style?theme=contrast"),
        "the high-contrast stylesheet is the one the page links"
    );
}

/// ★ The regression guard for the finding that prompted this: the documentation
/// page was unconditionally uncacheable, so every view re-ran the SPARQL query
/// even when nothing had changed. Nothing in the types says otherwise — only a
/// measurement does.
#[test]
fn the_documentation_page_is_cacheable_when_its_sources_are() {
    let html = document(&[("path", "resmud"), ("as", "text/html")]).expect("renders");
    assert_eq!(
        html.expiry,
        ikigai_core::Expiry::Never,
        "a pure render over cacheable sources must be cacheable"
    );
}

/// The other direction, which the kernel enforces for us: a volatile source
/// must still make the page volatile, however pure the render is. Marking a
/// face cacheable is a claim about the computation, never about the inputs.
#[test]
fn a_volatile_source_still_makes_the_page_volatile() {
    let volatile = FnEndpoint::new("volatile-vocab", |_: &Invocation<'_>| {
        // No `.cacheable()` — the default is uncacheable.
        Ok(Representation::new(
            ReprType::new("text/turtle"),
            VOCAB.as_bytes().to_vec(),
        ))
    });
    let space = ikigai_sparql::space()
        .bind(Exact::new("urn:name:docs"), ikigai_name::docs())
        .bind(Exact::new("urn:name:document"), ikigai_name::document())
        .bind(Exact::new("urn:test:vocab"), volatile)
        .bind(
            Exact::new("urn:name:registry-source"),
            serving("application/json", REGISTRY),
        );
    let kernel = Kernel::new(Arc::new(space));
    let repr = block_on(
        kernel.issue(
            Request::new(Verb::Source, Iri::parse("urn:name:docs").unwrap())
                .with_arg("prefix", ArgRef::Inline(b"resmud".to_vec())),
            &Capability::root(),
        ),
    )
    .expect("renders");
    assert_eq!(
        repr.expiry,
        ikigai_core::Expiry::Always,
        "the meet with a volatile dependency must win"
    );
}

#[path = "support/optional.rs"]
mod optional;

#[test]
fn unreadable_page_options_are_refused() {
    let kernel = kernel();
    let docs = Request::new(Verb::Source, Iri::parse("urn:name:docs").unwrap())
        .with_arg("prefix", ArgRef::Inline(b"resmud".to_vec()));
    let document = Request::new(Verb::Source, Iri::parse("urn:name:document").unwrap())
        .with_arg("path", ArgRef::Inline(b"resmud".to_vec()))
        .with_arg("as", ArgRef::Inline(b"text/html".to_vec()));
    let bound = Request::new(Verb::Source, Iri::parse("urn:name:doc:resmud").unwrap())
        .with_arg("as", ArgRef::Inline(b"text/html".to_vec()));
    for request in [&document, &bound] {
        optional::refuses_unreadable(&kernel, request.clone(), "as");
    }
    optional::refuses_unreadable(&kernel, docs.clone(), "view");
    for request in [docs, document, bound] {
        for field in ["theme", "term"] {
            optional::refuses_unreadable(&kernel, request.clone(), field);
        }
    }
}

#[test]
fn unreadable_style_theme_is_refused() {
    let kernel = Kernel::new(Arc::new(ikigai_name::space()));
    let request = Request::new(Verb::Source, Iri::parse("urn:name:style").unwrap());
    let auto = block_on(kernel.issue(request.clone(), &Capability::root())).unwrap();
    assert_eq!(auto.bytes, style("auto").as_bytes());
    optional::refuses_unreadable(&kernel, request, "theme");
}

#[test]
fn an_invalid_theme_names_the_choices() {
    for theme in ["", "chartreuse"] {
        let style = Kernel::new(Arc::new(ikigai_name::space()));
        let request = Request::new(Verb::Source, Iri::parse("urn:name:style").unwrap())
            .with_arg("theme", ArgRef::Inline(theme.as_bytes().to_vec()));
        for result in [
            get(&[("prefix", "resmud"), ("theme", theme)]).map(|_| ()),
            document(&[("path", "resmud"), ("as", "text/html"), ("theme", theme)]).map(|_| ()),
            block_on(style.issue(request, &Capability::root())).map(|_| ()),
        ] {
            assert!(
                matches!(&result, Err(ikigai_core::Error::InvalidArgument { name, detail }) if name == "theme" && detail.contains("auto") && detail.contains("contrast")),
                "{result:?}"
            );
        }
    }
}

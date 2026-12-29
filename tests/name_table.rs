//! A redirect namespace's table of names, through the kernel: each row its own target,
//! a retired row, `"names": "exact"`, a row over a rule, a private namespace, a bad
//! table that takes down only its own namespace, and the owner's row faces.

use futures::executor::block_on;
use ikigai_core::{
    ArgRef, Capability, Error, Exact, FnEndpoint, Invocation, Iri, Kernel, ReprType,
    Representation, Request, Verb,
};
use ikigai_name::admin::admin_scope;
use ikigai_name::REGISTRY_IRI;
use std::sync::{Arc, RwLock};
use std::time::Instant;

const REGISTRY: &str = r#"{"namespaces":[
  {"prefix":"open","owner":"urn:cap:name:admin:open","strategy":"redirect",
   "target":"https://open.example/","status":302,"table":"urn:test:open-names",
   "rules":[{"match":"a/{x}","target":"https://rule.example/{x}"}]},
  {"prefix":"exact","owner":"urn:cap:name:admin:exact","strategy":"redirect",
   "names":"exact","table":"urn:test:exact-names",
   "rules":[{"match":"r/{x}","target":"https://rule.example/{x}"}]},
  {"prefix":"hidden","owner":"urn:cap:name:admin:hidden","strategy":"redirect",
   "names":"exact","table":"urn:test:hidden-names","public":false},
  {"prefix":"other","owner":"urn:cap:name:admin:other","strategy":"redirect",
   "target":"https://other.example/"}
]}"#;

const OPEN_NAMES: &str = r#"{"rows":[
  {"name":"a/b","target":"https://row.example/ab"},
  {"name":"x/y/z","target":"https://row.example/xyz","status":308},
  {"name":"gone","retired":"withdrawn by its author"}
]}"#;

const EXACT_NAMES: &str = r#"{"rows":[{"name":"held","target":"https://row.example/held"}]}"#;

struct World {
    kernel: Kernel,
    open: Arc<RwLock<String>>,
}

fn source(id: &'static str, text: Arc<RwLock<String>>) -> FnEndpoint {
    FnEndpoint::new(id, move |_: &Invocation<'_>| {
        Ok(Representation::new(
            ReprType::new("application/json"),
            text.read().unwrap().as_bytes().to_vec(),
        ))
    })
}

fn world_with(registry: &str, open: &str) -> World {
    let open = Arc::new(RwLock::new(open.to_string()));
    let fixed = |s: &str| Arc::new(RwLock::new(s.to_string()));
    let space = ikigai_name::space()
        .bind(
            Exact::new(REGISTRY_IRI),
            source("registry-source", fixed(registry)),
        )
        .bind(
            Exact::new("urn:test:open-names"),
            source("open-names", open.clone()),
        )
        .bind(
            Exact::new("urn:test:exact-names"),
            source("exact-names", fixed(EXACT_NAMES)),
        )
        .bind(
            Exact::new("urn:test:hidden-names"),
            source("hidden-names", fixed(EXACT_NAMES)),
        );
    World {
        kernel: Kernel::new(Arc::new(space)),
        open,
    }
}

fn world() -> World {
    world_with(REGISTRY, OPEN_NAMES)
}

fn issue(
    kernel: &Kernel,
    iri: &str,
    args: &[(&str, &str)],
    cap: &Capability,
) -> Result<String, Error> {
    let mut request = Request::new(Verb::Source, Iri::parse(iri).unwrap());
    for (name, value) in args {
        request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
    }
    let repr = block_on(kernel.issue(request, cap))?;
    Ok(String::from_utf8(repr.bytes.clone()).unwrap())
}

fn line(w: &World, path: &str) -> Result<String, Error> {
    issue(
        &w.kernel,
        "urn:name:resolve",
        &[("path", path)],
        &Capability::root(),
    )
}

fn redirect(w: &World, path: &str) -> Result<(u16, String), Error> {
    let repr = block_on(
        w.kernel.issue(
            Request::new(Verb::Source, Iri::parse("urn:name:document").unwrap())
                .with_arg("path", ArgRef::Inline(path.as_bytes().to_vec())),
            &Capability::root(),
        ),
    )?;
    let redirect = repr.as_redirect().expect("a redirect");
    Ok((
        redirect.status.code(),
        redirect.location.as_str().to_string(),
    ))
}

#[test]
fn a_row_answers_with_the_namespace_status() {
    let w = world();
    assert_eq!(
        line(&w, "open/a/b").unwrap(),
        "open\tredirect\thttps://row.example/ab\t302\trow:a/b\n"
    );
    assert_eq!(
        redirect(&w, "open/a/b").unwrap(),
        (302, "https://row.example/ab".into())
    );
}

#[test]
fn a_row_with_its_own_status_and_three_segments() {
    let w = world();
    assert_eq!(
        line(&w, "open/x/y/z").unwrap(),
        "open\tredirect\thttps://row.example/xyz\t308\trow:x/y/z\n"
    );
    assert_eq!(
        redirect(&w, "open/x/y/z").unwrap(),
        (308, "https://row.example/xyz".into())
    );
}

#[test]
fn a_row_answers_before_a_rule_and_the_rule_before_the_target() {
    let w = world();
    // `a/b` is both a row and a match of `a/{x}`: the row answers.
    assert!(line(&w, "open/a/b").unwrap().contains("row:a/b"));
    assert_eq!(
        line(&w, "open/a/c").unwrap(),
        "open\tredirect\thttps://rule.example/c\t302\ta/{x}\n"
    );
    // No row, no rule, no "names": "exact": today's default target.
    assert_eq!(
        line(&w, "open/nothing").unwrap(),
        "open\tredirect\thttps://open.example/\t302\n"
    );
}

#[test]
fn a_retired_row_is_gone() {
    let w = world();
    for err in [
        line(&w, "open/gone").unwrap_err(),
        redirect(&w, "open/gone").unwrap_err(),
    ] {
        assert!(
            matches!(&err, Error::Gone(m) if m.contains("\"gone\"") && m.contains("withdrawn by its author")),
            "{err:?}"
        );
    }
}

#[test]
fn with_names_exact_a_name_with_no_row_and_no_rule_is_not_found() {
    let w = world();
    assert!(line(&w, "exact/held").unwrap().contains("row:held"));
    assert!(line(&w, "exact/r/1").unwrap().contains("r/{x}"));
    for err in [
        line(&w, "exact/missing").unwrap_err(),
        redirect(&w, "exact/missing").unwrap_err(),
    ] {
        assert!(
            matches!(&err, Error::NotFound(m) if m.contains("\"exact/missing\"") && m.contains("\"exact\"")),
            "{err:?}"
        );
    }
}

#[test]
fn a_private_namespace_with_a_table_is_unclaimed_to_a_stranger() {
    let w = world();
    let stranger = Capability::scoped(["urn:cap:name:admin:other"]);
    let owner = Capability::scoped([admin_scope("hidden")]);
    let err = issue(
        &w.kernel,
        "urn:name:resolve",
        &[("path", "hidden/held")],
        &stranger,
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::NotFound(m) if m.contains("no namespace claims")),
        "{err:?}"
    );
    let out = issue(
        &w.kernel,
        "urn:name:resolve",
        &[("path", "hidden/held")],
        &owner,
    )
    .unwrap();
    assert!(out.contains("row:held"), "{out}");
}

#[test]
fn the_resolution_says_a_row_answered_in_every_face() {
    let w = world();
    let iri = "urn:name:resolution:iri:open/a/b";
    let json: serde_json::Value =
        serde_json::from_str(&issue(&w.kernel, iri, &[], &Capability::root()).unwrap()).unwrap();
    assert_eq!(json["row"], "a/b");
    let turtle = issue(
        &w.kernel,
        iri,
        &[("as", "text/turtle")],
        &Capability::root(),
    )
    .unwrap();
    assert!(turtle.contains("name:row \"a/b\""), "{turtle}");
    let text = issue(&w.kernel, iri, &[("as", "text/plain")], &Capability::root()).unwrap();
    assert!(text.ends_with("\trow:a/b\n"), "{text}");
}

#[test]
fn a_bad_table_refuses_only_its_own_namespace() {
    let w = world();
    *w.open.write().unwrap() =
        r#"{"rows":[{"name":"a","target":"https://x.example/"},{"name":"a","target":"https://y.example/"}]}"#.into();
    let err = line(&w, "open/a/b").unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("urn:test:open-names")
            && m.contains("\"open\"") && m.contains("row 2 (\"a\") repeats")),
        "{err:?}"
    );
    // Every other namespace is served as before.
    assert!(line(&w, "exact/held").unwrap().contains("row:held"));
    assert_eq!(
        line(&w, "other/x").unwrap(),
        "other\tredirect\thttps://other.example/\t302\n"
    );
    // Fixed, it answers again on the next read.
    *w.open.write().unwrap() = OPEN_NAMES.into();
    assert!(line(&w, "open/a/b").unwrap().contains("row:a/b"));
}

#[test]
fn a_table_over_the_ceiling_is_refused() {
    let registry = REGISTRY.replace(
        r#"{"namespaces""#,
        r#"{"limits":{"max_table_bytes":64},"namespaces""#,
    );
    let w = world_with(&registry, OPEN_NAMES);
    let err = line(&w, "open/a/b").unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("64-byte ceiling") && m.contains("max_table_bytes")),
        "{err:?}"
    );
    assert!(line(&w, "other/x").is_ok());
}

#[test]
fn the_registry_refuses_a_redirect_with_terms_or_no_target() {
    for (entry, want) in [
        (
            r#"{"prefix":"t","owner":"o","strategy":"redirect","names":"terms","target":"https://t.example/"}"#,
            "must be any or exact",
        ),
        (
            r#"{"prefix":"t","owner":"o","strategy":"redirect","table":"urn:x"}"#,
            "names no target",
        ),
        (
            r#"{"prefix":"t","owner":"o","strategy":"redirect","target":"https://t.example/","table":7}"#,
            "must be the IRI of a document",
        ),
    ] {
        let json = format!(r#"{{"namespaces":[{entry}]}}"#);
        let err = ikigai_name::Registry::from_json(json.as_bytes())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("\"t\"") && err.contains(want),
            "{entry}: {err}"
        );
    }
}

#[test]
fn the_owner_reads_one_row_and_lists_them() {
    let w = world();
    let owner = Capability::scoped([admin_scope("open")]);
    let row: serde_json::Value = serde_json::from_str(
        &issue(
            &w.kernel,
            "urn:name:namespace:prefix:open:name:x/y/z",
            &[],
            &owner,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        row,
        serde_json::json!({"name":"x/y/z","target":"https://row.example/xyz","status":308})
    );
    let rows: serde_json::Value = serde_json::from_str(
        &issue(
            &w.kernel,
            "urn:name:namespace:prefix:open:name",
            &[],
            &owner,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert_eq!(
        rows[2],
        serde_json::json!({"name":"gone","retired":"withdrawn by its author"})
    );
    let other = Capability::scoped([admin_scope("other")]);
    let err = issue(
        &w.kernel,
        "urn:name:namespace:prefix:open:name",
        &[],
        &other,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Denied(_)), "{err:?}");
    let err = issue(
        &w.kernel,
        "urn:name:namespace:prefix:open:name:nope",
        &[],
        &owner,
    )
    .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
}

/// The measurement in the pull request: `cargo test --release --all-features --test
/// name_table -- --ignored --nocapture ten_thousand_rows`.
#[test]
#[ignore = "a measurement, run by hand"]
fn ten_thousand_rows() {
    let table = |salt: &str| {
        let rows: Vec<String> = (0..10_000)
            .map(|i| format!(r#"{{"name":"n/{i}","target":"https://row.example/{salt}/{i}"}}"#))
            .collect();
        format!(r#"{{"rows":[{}]}}"#, rows.join(","))
    };
    let w = world_with(REGISTRY, &table("a"));
    let time = |label: &str, n: u32, f: &dyn Fn(u32)| {
        let start = Instant::now();
        for i in 0..n {
            f(i);
        }
        println!("{label}: {:?} per read over {n}", start.elapsed() / n);
    };
    time("first read (parses the table)", 1, &|_| {
        line(&w, "open/n/1").unwrap();
    });
    time("cached read (table unchanged)", 1000, &|i| {
        line(&w, &format!("open/n/{}", i * 7 % 10_000)).unwrap();
    });
    *w.open.write().unwrap() = table("b");
    time("first read after the table changes", 1, &|_| {
        assert!(line(&w, "open/n/9999").unwrap().contains("/b/9999"));
    });
    let parse = table("c");
    time("uncached read (parse alone)", 20, &|_| {
        ikigai_name::table::Table::parse("open", parse.as_bytes()).unwrap();
    });
}

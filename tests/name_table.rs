//! A redirect namespace's table of names, through the kernel: each row its own target,
//! a retired row, `"names": "exact"`, a row over a rule, a private namespace, a bad
//! table that takes down only its own namespace, and the owner's row faces.

use futures::executor::block_on;
use ikigai_core::{
    ArgRef, Capability, Error, Exact, FnEndpoint, Invocation, Iri, Kernel, ReprType,
    Representation, Request, Verb,
};
use ikigai_name::admin::admin_scope;
use ikigai_name::tenant::{tenant_of, tenant_scope};
use ikigai_name::REGISTRY_IRI;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    registry: Arc<RwLock<String>>,
    open: Arc<RwLock<String>>,
    /// How many times the `open` table was read through the kernel.
    open_reads: Arc<AtomicUsize>,
}

/// A source that is also a Sink, as the operator's registry file is: a write replaces it.
fn source(id: &'static str, text: Arc<RwLock<String>>) -> FnEndpoint {
    FnEndpoint::new(id, move |inv: &Invocation<'_>| respond(inv, &text))
}

fn respond(inv: &Invocation<'_>, text: &RwLock<String>) -> Result<Representation, Error> {
    if inv.request.verb == Verb::Sink {
        *text.write().unwrap() = String::from_utf8_lossy(inv.inline_arg("content")?).into();
        return Ok(Representation::new(
            ReprType::new("text/plain"),
            b"stored".to_vec(),
        ));
    }
    Ok(Representation::new(
        ReprType::new("application/json"),
        text.read().unwrap().as_bytes().to_vec(),
    ))
}

fn world_with(registry: &str, open: &str) -> World {
    world_built(registry, open, false)
}

/// The world, with the `open` table's source cacheable (`--cache-files`) or not.
fn world_built(registry: &str, open: &str, cacheable: bool) -> World {
    let open = Arc::new(RwLock::new(open.to_string()));
    let registry = Arc::new(RwLock::new(registry.to_string()));
    let open_reads = Arc::new(AtomicUsize::new(0));
    let fixed = |s: &str| Arc::new(RwLock::new(s.to_string()));
    let counted = {
        let (open, reads) = (open.clone(), open_reads.clone());
        FnEndpoint::new("open-names", move |_: &Invocation<'_>| {
            reads.fetch_add(1, Ordering::SeqCst);
            let repr = Representation::new(
                ReprType::new("application/json"),
                open.read().unwrap().as_bytes().to_vec(),
            );
            Ok(if cacheable {
                repr.cacheable().depends_on("urn:test:open-names")
            } else {
                repr
            })
        })
    };
    let space = ikigai_name::space()
        .bind(Exact::new(REGISTRY_IRI), {
            let registry = registry.clone();
            FnEndpoint::new("registry-source", move |inv: &Invocation<'_>| {
                let repr = respond(inv, &registry)?;
                Ok(if cacheable {
                    repr.cacheable().depends_on(REGISTRY_IRI)
                } else {
                    repr
                })
            })
        })
        .bind(Exact::new("urn:test:open-names"), counted)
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
        registry,
        open,
        open_reads,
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

/// A stranger is told that the namespace's table is refused and nothing of its rows;
/// the owner reads the row and why (ledger #5412, second round, point 12).
#[test]
fn a_bad_table_refuses_only_its_own_namespace() {
    let w = world();
    *w.open.write().unwrap() =
        r#"{"rows":[{"name":"a","target":"https://x.example/"},{"name":"a","target":"https://secret.example/"}]}"#.into();
    let err = line(&w, "open/a/b").unwrap_err();
    let Error::Endpoint(public) = &err else {
        panic!("a 500, never a 404: {err:?}")
    };
    assert!(
        public.contains("urn:test:open-names")
            && public.contains("\"open\"")
            && public.contains("is refused"),
        "{public}"
    );
    assert!(
        !public.contains("row") && !public.contains("secret.example") && !public.contains("\"a\""),
        "a stranger reads no row: {public}"
    );
    // Every other namespace is served as before.
    assert!(line(&w, "exact/held").unwrap().contains("row:held"));
    assert_eq!(
        line(&w, "other/x").unwrap(),
        "other\tredirect\thttps://other.example/\t302\n"
    );
    // The owner reads the row and why.
    let owner = Capability::scoped([admin_scope("open")]);
    let err = issue(
        &w.kernel,
        "urn:name:namespace:prefix:open:name",
        &[],
        &owner,
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("row 2 (\"a\") repeats")),
        "{err:?}"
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
        matches!(&err, Error::Endpoint(m) if m.contains("is refused")),
        "{err:?}"
    );
    let owner = Capability::scoped([admin_scope("open")]);
    let err = issue(
        &w.kernel,
        "urn:name:namespace:prefix:open:name",
        &[],
        &owner,
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("64-byte ceiling") && m.contains("max_table_bytes")),
        "{err:?}"
    );
    assert!(line(&w, "other/x").is_ok());
}

/// Point 3: a table that cannot be read answers what a bad one does, a 500 naming the
/// namespace and the table, for every name under it: a retired name is never a 404
/// that says it is simply not held, and never redirects.
#[test]
fn a_missing_table_is_refused_and_never_not_found() {
    let registry = REGISTRY.replace("urn:test:open-names", "urn:test:no-such-table");
    let w = world_with(&registry, OPEN_NAMES);
    for path in ["open/gone", "open/a/b", "open/nothing"] {
        for err in [line(&w, path).unwrap_err(), redirect(&w, path).unwrap_err()] {
            assert!(
                matches!(&err, Error::Endpoint(m) if m.contains("urn:test:no-such-table")
                    && m.contains("\"open\"") && m.contains("is refused")),
                "{path}: {err:?}"
            );
        }
    }
    let owner = Capability::scoped([admin_scope("open")]);
    let err = issue(
        &w.kernel,
        "urn:name:namespace:prefix:open:name",
        &[],
        &owner,
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("cannot be read")),
        "{err:?}"
    );
    assert!(line(&w, "other/x").is_ok());
}

/// Point 2: a namespace that pins a recovery key cannot answer 301 or 308 from a row,
/// as it cannot from its own status or a rule. The table is refused, naming the row.
#[test]
fn a_pinned_namespace_refuses_a_permanent_row() {
    let pin = "ed25519:3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
    let registry = REGISTRY.replace(
        r#""target":"https://open.example/","#,
        &format!(r#""target":"https://open.example/","recovery":"{pin}","#),
    );
    let w = world_with(&registry, OPEN_NAMES);
    let err = line(&w, "open/a/b").unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("is refused")),
        "{err:?}"
    );
    let owner = Capability::scoped([admin_scope("open")]);
    let err = issue(
        &w.kernel,
        "urn:name:namespace:prefix:open:name",
        &[],
        &owner,
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("row 2 (\"x/y/z\") answers 308")
            && m.contains("recovery key")),
        "{err:?}"
    );
    // The same table under no pin is served.
    let w = world();
    assert!(line(&w, "open/x/y/z").unwrap().contains("\t308\t"));
}

/// Point 10: `{"rows": [a retired row], "rows": []}` is refused, not read as empty.
#[test]
fn a_repeated_key_refuses_the_table() {
    let w = world_with(
        REGISTRY,
        r#"{"rows":[{"name":"gone","retired":"withdrawn"}],"rows":[]}"#,
    );
    let err = line(&w, "open/gone").unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("is refused")),
        "{err:?}"
    );
    let owner = Capability::scoped([admin_scope("open")]);
    let err = issue(
        &w.kernel,
        "urn:name:namespace:prefix:open:name",
        &[],
        &owner,
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("repeats the key \"rows\"")),
        "{err:?}"
    );
}

/// Point 5: over a cacheable source, the kernel keeps the table's content ID, so a
/// lookup neither reads nor hashes the table until it changes.
#[test]
fn a_cacheable_table_is_read_once_until_it_changes() {
    // Its own tenant: the parsed tables are kept per process, and other tests read
    // other tables under the same prefix and IRI.
    let me = Capability::scoped([tenant_scope("cached.example").unwrap()]);
    let line = |w: &World, path: &str| issue(&w.kernel, "urn:name:resolve", &[("path", path)], &me);
    let w = world_built(REGISTRY, OPEN_NAMES, true);
    // A different name each time, so no lookup is a cached resolution. The kernel
    // admits an answer to its cache on the second ask, so two lookups warm it.
    assert!(line(&w, "open/a/b").unwrap().contains("row:a/b"));
    assert!(line(&w, "open/x/y/z").unwrap().contains("row:x/y/z"));
    let hashed = ikigai_name::table::hashes_on_this_thread();
    for i in 0..100 {
        assert!(line(&w, &format!("open/n{i}"))
            .unwrap()
            .contains("open.example"));
    }
    assert_eq!(
        ikigai_name::table::hashes_on_this_thread(),
        hashed,
        "no lookup hashes the table"
    );
    assert_eq!(
        w.open_reads.load(Ordering::SeqCst),
        1,
        "read once for 102 lookups"
    );
    let parsed = ikigai_name::table::parses_on_this_thread();
    *w.open.write().unwrap() = OPEN_NAMES.replace("row.example/ab", "row.example/changed");
    w.kernel.cut("urn:test:open-names");
    assert!(line(&w, "open/a/b")
        .unwrap()
        .contains("row.example/changed"));
    assert_eq!(w.open_reads.load(Ordering::SeqCst), 2);
    assert_eq!(ikigai_name::table::hashes_on_this_thread(), hashed + 1);
    assert_eq!(ikigai_name::table::parses_on_this_thread(), parsed + 1);
    // Uncached, each lookup reads the table, and parses it only once.
    let me = Capability::scoped([tenant_scope("uncached.example").unwrap()]);
    let line = |w: &World, path: &str| issue(&w.kernel, "urn:name:resolve", &[("path", path)], &me);
    let w = world();
    let parsed = ikigai_name::table::parses_on_this_thread();
    for i in 0..10 {
        line(&w, &format!("open/n{i}")).unwrap();
    }
    assert_eq!(w.open_reads.load(Ordering::SeqCst), 10);
    // The cost the README states: uncached, each lookup hashes the table's bytes.
    assert!(ikigai_name::table::parses_on_this_thread() <= parsed + 1);
}

/// Point 6: two tenants with one prefix and one table IRI keep a parsed table each,
/// so reading them in turn parses neither again.
#[test]
fn two_tenants_with_one_prefix_and_one_table_name_keep_their_own() {
    let registry = r#"{"namespaces":[{"prefix":"shared","owner":"urn:cap:name:admin:shared",
        "strategy":"redirect","names":"exact","table":"urn:test:shared-names"}]}"#;
    let per_tenant = FnEndpoint::new("shared-names", |inv: &Invocation<'_>| {
        let host = tenant_of(inv.capability).unwrap_or("none").to_string();
        Ok(Representation::new(
            ReprType::new("application/json"),
            format!(r#"{{"rows":[{{"name":"n","target":"https://{host}/n"}}]}}"#).into_bytes(),
        ))
    });
    let kernel = Kernel::new(Arc::new(
        ikigai_name::space()
            .bind(
                Exact::new(REGISTRY_IRI),
                source("registry-source", Arc::new(RwLock::new(registry.into()))),
            )
            .bind(Exact::new("urn:test:shared-names"), per_tenant),
    ));
    let as_tenant = |host: &str| Capability::scoped([tenant_scope(host).unwrap()]);
    let read = |host: &str| {
        issue(
            &kernel,
            "urn:name:resolve",
            &[("path", "shared/n")],
            &as_tenant(host),
        )
        .unwrap()
    };
    assert!(read("a.example").contains("https://a.example/n"));
    assert!(read("b.example").contains("https://b.example/n"));
    let parsed = ikigai_name::table::parses_on_this_thread();
    for _ in 0..3 {
        assert!(read("a.example").contains("https://a.example/n"));
        assert!(read("b.example").contains("https://b.example/n"));
    }
    assert_eq!(
        ikigai_name::table::parses_on_this_thread(),
        parsed,
        "reading the tenants in turn parses neither table again"
    );
}

/// Point 11: a name no plain request can ask for is refused, naming the row.
#[test]
fn a_name_with_a_space_or_control_character_is_refused() {
    for (name, what) in [
        ("a b", "a space"),
        ("a\\nb", "a newline"),
        ("a\\tb", "a tab"),
        ("a\\u0000b", "a NUL"),
    ] {
        let table = format!(r#"{{"rows":[{{"name":"{name}","target":"https://x.example/"}}]}}"#);
        let err = ikigai_name::table::Table::parse("open", table.as_bytes()).unwrap_err();
        assert!(err.contains("row 1") && err.contains(what), "{name}: {err}");
    }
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

fn sink(w: &World, iri: &str, args: &[(&str, &str)], cap: &Capability) -> Result<String, Error> {
    let mut request = Request::new(Verb::Sink, Iri::parse(iri).unwrap());
    for (name, value) in args {
        request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
    }
    let repr = block_on(w.kernel.issue(request, cap))?;
    Ok(String::from_utf8(repr.bytes.clone()).unwrap())
}

/// Point 1: `urn:name:admin` replaces a strategy whole. An update that names no table
/// for a namespace that has one is refused and writes nothing, so a name the table
/// retires stays 410; naming the table keeps it, and an empty `table=` drops it.
#[test]
fn administering_keeps_the_table_or_refuses_and_writes_nothing() {
    let w = world();
    let owner = Capability::scoped([admin_scope("open")]);
    let update = |extra: &[(&str, &str)]| {
        let mut args = vec![
            ("prefix", "open"),
            ("strategy", "redirect"),
            ("target", "https://open.example/"),
        ];
        args.extend_from_slice(extra);
        sink(&w, "urn:name:admin", &args, &owner)
    };
    let before = w.registry.read().unwrap().clone();
    let err = update(&[]).unwrap_err();
    assert!(
        matches!(&err, Error::InvalidArgument { name, detail } if name == "table"
            && detail.contains("urn:test:open-names") && detail.contains("nothing was written")),
        "{err:?}"
    );
    assert_eq!(*w.registry.read().unwrap(), before, "nothing written");
    assert!(matches!(line(&w, "open/gone").unwrap_err(), Error::Gone(_)));

    assert_eq!(
        update(&[("table", "urn:test:open-names")]).unwrap(),
        "updated open\n"
    );
    assert!(matches!(line(&w, "open/gone").unwrap_err(), Error::Gone(_)));
    assert!(line(&w, "open/a/b").unwrap().contains("row:a/b"));

    // `names: exact` is held the same way.
    let exact = Capability::scoped([admin_scope("exact")]);
    let args = [
        ("prefix", "exact"),
        ("strategy", "redirect"),
        ("table", "urn:test:exact-names"),
    ];
    let err = sink(&w, "urn:name:admin", &args, &exact).unwrap_err();
    assert!(
        matches!(&err, Error::InvalidArgument { name, .. } if name == "names"),
        "{err:?}"
    );
    let mut kept = args.to_vec();
    kept.push(("names", "exact"));
    sink(&w, "urn:name:admin", &kept, &exact).unwrap();
    assert!(matches!(
        line(&w, "exact/missing").unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(line(&w, "exact/held").unwrap().contains("row:held"));

    // Said outright, the table is dropped, and the retired name redirects again.
    update(&[("table", "")]).unwrap();
    assert_eq!(
        line(&w, "open/gone").unwrap(),
        "open\tredirect\thttps://open.example/\t302\n"
    );
}

/// A claim may name a table and `names=exact`, with no target.
#[test]
fn a_claim_records_a_table_and_names_exact() {
    let w = world();
    let claimant = Capability::scoped([ikigai_name::CAP_CLAIM]);
    sink(
        &w,
        "urn:name:claim",
        &[
            ("prefix", "fresh"),
            ("strategy", "redirect"),
            ("names", "exact"),
            ("table", "urn:test:exact-names"),
        ],
        &claimant,
    )
    .unwrap();
    assert!(line(&w, "fresh/held").unwrap().contains("row:held"));
    assert!(matches!(
        line(&w, "fresh/other").unwrap_err(),
        Error::NotFound(_)
    ));
    // Without exact, a target is still needed.
    let err = sink(
        &w,
        "urn:name:claim",
        &[
            ("prefix", "fresh2"),
            ("strategy", "redirect"),
            ("table", "urn:test:exact-names"),
        ],
        &claimant,
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::MissingArgument(name) if name == "target"),
        "{err:?}"
    );
}

/// Point 9: the documentation face gives an exact namespace with no target a sentence
/// of its own, not "served by its owner at  —".
#[test]
fn the_documentation_face_of_an_exact_namespace_names_no_empty_target() {
    let w = world();
    let err = issue(
        &w.kernel,
        "urn:name:docs",
        &[("prefix", "exact")],
        &Capability::root(),
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::Endpoint(m) if m.contains("answers only the names its owner lists")
            && !m.contains(" at  ")),
        "{err:?}"
    );
}

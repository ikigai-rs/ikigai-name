//! The module recipe over the console's own resources. ikigai-ui's are walked in its repository,
//! and so is ikigai-fn's template composer (`console-compose-*` here), which declares no contract
//! of its own: what it fills in is walked through the page's parts.

use std::sync::Arc;

use ikigai_conformance::{Check, Fixture, Suite};
use ikigai_core::Verb;
use ikigai_name_console::store::{Proposal, Store};
use ikigai_name_console::{kernel, look::Look};

const HOST: &str = "id.example.org";

fn suite() -> Suite {
    let mut suite = Suite::new().own("domain*").own("name-console-*");
    // What each question is asked of: a domain with one name and one change.
    for id in [
        "domain-name",
        "domain-names",
        "domain-change",
        "domain-setup",
        "domain-export",
    ] {
        suite = suite.fixture(Fixture::new(id, Verb::Source).binding("host", HOST));
    }
    let about = |id: &str, verb| Fixture::new(id, verb).binding("host", HOST);
    let new = r#"{"name": "id/new", "target": "https://example.org/new"}"#;
    suite = suite
        .fixture(about("domain-export", Verb::Source).arg("as", "application/json"))
        .fixture(about("domain-change", Verb::Sink).arg("content", new))
        .fixture(about("domain-change-id", Verb::Source).binding("id", "1"))
        .fixture(about("domain-resolution", Verb::Source).arg("name", "id/a"))
        .fixture(
            about("domain-trial", Verb::Source)
                .arg("name", "id/a")
                .arg("target", "https://example.org/b"),
        )
        .fixture(about("domain-name", Verb::Sink).arg("content", r#"{"state": "live"}"#))
        .fixture(
            Fixture::new("domain", Verb::Sink).arg("content", r#"{"domain": "names.example.net"}"#),
        )
        .fixture(
            Fixture::new("name-console-add", Verb::Sink)
                .arg("content", r#"{"domain": "more.example.net"}"#),
        )
        .fixture(about("name-console-save", Verb::Sink).arg("content", new));
    for verb in [Verb::Source, Verb::Sink, Verb::Delete] {
        let one = about("domain-name-name", verb)
            .binding("prefix", "id")
            .binding("name", "a");
        suite = suite.fixture(match verb {
            Verb::Sink => one.arg("content", r#"{"target": "https://example.org/c"}"#),
            _ => one,
        });
    }
    // The pages: the same questions, spelled in one part (`view.rs`).
    suite = suite.fixture(
        Fixture::new("name-console-part", Verb::Source).binding("view", format!("names~{HOST}")),
    );
    // It passes on what it shows, and each part shows a resource with a gate of its own.
    suite = suite.opt_out_check(
        "name-console-part",
        Check::Enforced,
        "which grant it needs depends on the part; the resource it shows declares and enforces it",
    );
    // Compiled in, or read once at the start: nothing can change them while the console runs.
    for id in ["script", "look", "header", "title"] {
        suite = suite.pure(format!("name-console-{id}"));
    }
    for kind in [
        "domains", "domain", "name", "trial", "try", "history", "change", "setup", "part",
    ] {
        suite = suite.pure(format!("name-console-template-{kind}"));
    }
    suite
}

#[test]
fn the_resources_conform() {
    let at = std::env::temp_dir().join(format!("name-console-conform-{}", std::process::id()));
    std::fs::create_dir_all(&at).unwrap();
    let store = Arc::new(Store::open(&at).unwrap());
    let when = "2026-12-29T10:00:00Z";
    store.put_domain(HOST, None, when, "t").unwrap();
    let first = Proposal {
        name: Some("id/a".into()),
        target: Some("https://example.org/a".into()),
        ..Proposal::default()
    };
    store.commit(HOST, &[first], when, "t").unwrap();
    let kernel = kernel(
        store,
        Look::default(),
        "resolver.example".into(),
        Arc::new(|_, _| Box::pin(async { Default::default() })),
    );
    let report = suite().run_blocking(&kernel);
    std::fs::remove_dir_all(&at).unwrap();
    assert!(report.is_clean(), "{report}");
}

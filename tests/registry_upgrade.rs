//! A registry as an older release wrote it loads and round-trips unchanged, and a
//! downgrade that drops the delegation fields leaves a registry that still loads.

use ikigai_name::{Registry, Strategy};
use serde::Serialize;

const FIXTURES: [(&str, &str); 2] = [
    ("0.9.0", include_str!("fixtures/registry-0.9.0.json")),
    // The head of 0.10.0 before the pin and the stored head: the same shape.
    ("0.10.0", include_str!("fixtures/registry-0.10.0.json")),
];

#[test]
fn an_older_registry_loads_and_round_trips_without_the_new_fields() {
    for (tag, text) in FIXTURES {
        let registry =
            Registry::from_json(text.as_bytes()).unwrap_or_else(|e| panic!("{tag}: {e}"));
        assert_eq!(registry.namespaces.len(), 3, "{tag}");
        assert!(
            registry
                .namespaces
                .iter()
                .all(|n| n.recovery.is_none() && n.head.is_none()),
            "{tag}: neither field appears from nothing"
        );
        let written = serde_json::to_string_pretty(&registry).unwrap();
        assert!(
            !written.contains("recovery") && !written.contains("\"head\""),
            "{tag}: {written}"
        );
        let before: serde_json::Value = serde_json::from_str(text).unwrap();
        let after: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(before, after, "{tag}: written back as it was read");
        // Idempotent: a second round trip changes nothing.
        let again = Registry::from_json(written.as_bytes()).unwrap();
        assert_eq!(again, registry, "{tag}");
        // A redirect namespace still answers from its target.
        let acme = registry.lookup("acme/x").unwrap();
        assert_eq!(
            acme.redirection("acme/x").unwrap().target,
            "https://old.example/",
            "{tag}"
        );
    }
}

/// A namespace as 0.10.0 before part 2, and every older tag, wrote it: no `recovery`, no `head`.
#[derive(Serialize)]
struct OldNamespace {
    prefix: String,
    owner: String,
    #[serde(flatten)]
    strategy: Strategy,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    public: bool,
}

#[derive(Serialize)]
struct OldRegistry {
    namespaces: Vec<OldNamespace>,
    limits: serde_json::Value,
}

#[test]
fn a_downgrade_drops_the_pin_and_the_head_and_nothing_refuses_to_load() {
    let pin = "ed25519:3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
    let digest = format!("sha256:{}", "ab".repeat(32));
    let current = format!(
        r#"{{"namespaces":[{{"prefix":"acme","owner":"o","strategy":"redirect",
        "target":"https://old.example/","recovery":"{pin}",
        "head":{{"seq":2,"digest":"{digest}","resolver":"https://new.example/","recovery":"{pin}"}}}}]}}"#
    );
    let registry = Registry::from_json(current.as_bytes()).expect("the current shape");
    assert_eq!(
        registry.namespaces[0].redirection("acme/x").unwrap().target,
        "https://new.example/x"
    );
    // An older binary reads the registry and writes it back: the two fields are gone.
    let old = OldRegistry {
        namespaces: registry
            .namespaces
            .iter()
            .map(|n| OldNamespace {
                prefix: n.prefix.clone(),
                owner: n.owner.clone(),
                strategy: n.strategy.clone(),
                repository: None,
                public: n.public,
            })
            .collect(),
        limits: serde_json::json!({"max_document_bytes": 8388608}),
    };
    let written = serde_json::to_vec_pretty(&old).unwrap();
    let reloaded = Registry::from_json(&written).expect("still loads");
    assert!(reloaded.namespaces[0].recovery.is_none() && reloaded.namespaces[0].head.is_none());
    // The namespace answers from `target` again, which is what a downgrade costs.
    assert_eq!(
        reloaded.namespaces[0].redirection("acme/x").unwrap().target,
        "https://old.example/"
    );
}

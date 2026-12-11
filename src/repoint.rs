//! `urn:name:repoint`: move a delegated namespace by a log the holder signed.
//!
//! The Sink declares **no capability** and enforces none. What gates it is the holder's
//! Ed25519 signature, checked by [`delegation::repoint`] against the key pinned on the
//! namespace (`recovery`) and the head already stored. A caller with no grant can re-point
//! with a valid log and cannot with an invalid one. Because anyone may call it, it is
//! bounded: a log holds at most [`MAX_RECORDS`] records and [`MAX_LOG_BYTES`] bytes, and
//! each namespace takes a limited number of attempts per window ([`RateLimit`]), counting
//! refused attempts too, so garbage cannot be tried for free.
//!
//! The log comes inline as `log` (a JSON array of records) or from `from`, an IRI the
//! caller's own capability may source (where the holder published it: their site, a git
//! raw URL, an IPFS gateway). Fetching is the caller's reach, not this endpoint's.
//!
//! Accepting a newer head rewrites the registry entry through the same compare-and-swap
//! Sink the admin actions use. That write is to the resource every answer was read from,
//! so the kernel cuts the dependency and cached resolutions recompute.

use crate::delegation::{self, Delegation, Repoint, StoredHead};
use crate::resolution::unclaimed;
use crate::{load_versioned, REGISTRY_IRI};
use ikigai_core::{
    ActionSpec, ArgRef, ArgSpec, AsyncFnEndpoint, Description, Error, Invocation, InvokeFuture,
    Iri, ReprType, Representation, Request, Result, Verb,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The Sink's address.
pub const REPOINT_IRI: &str = "urn:name:repoint";

/// The most records a log may hold.
pub const MAX_RECORDS: usize = 256;
/// The most bytes a log may be, inline or fetched.
pub const MAX_LOG_BYTES: usize = 128 * 1024;

const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";

/// How many attempts one namespace takes in a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    /// Attempts allowed in `window`.
    pub attempts: usize,
    /// The window.
    pub window: Duration,
}

impl Default for RateLimit {
    fn default() -> Self {
        RateLimit {
            attempts: 6,
            window: Duration::from_secs(60),
        }
    }
}

#[derive(Default)]
struct Attempts(Mutex<HashMap<String, Vec<Instant>>>);

impl Attempts {
    /// Record an attempt for `namespace`, or say how long until one is allowed.
    fn take(&self, namespace: &str, limit: RateLimit) -> std::result::Result<(), Duration> {
        let now = Instant::now();
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Names nobody claims are rejected before this point, so the map is bounded by
        // the registry.
        let seen = all.entry(namespace.to_owned()).or_default();
        seen.retain(|at| now.duration_since(*at) < limit.window);
        if seen.len() >= limit.attempts {
            return Err(limit.window.saturating_sub(now.duration_since(seen[0])));
        }
        seen.push(now);
        Ok(())
    }
}

fn invalid(name: &str, detail: String) -> Error {
    Error::InvalidArgument {
        name: name.into(),
        detail,
    }
}

fn refusal(e: delegation::DelegationError) -> Error {
    use delegation::DelegationError as D;
    match e {
        // Bad signature, bad link or bad record: the log is not the holder's.
        D::Record { .. } | D::Empty { .. } => Error::Denied(e.to_string().into()),
        // Valid, but not a continuation of what is held.
        D::Rollback { .. } | D::Fork { .. } => Error::Conflict(e.to_string()),
    }
}

async fn log_bytes(inv: &Invocation<'_>) -> Result<Vec<u8>> {
    let bytes = if let Ok(from) = inv.inline_str("from") {
        let iri = Iri::parse(from.trim()).map_err(|e| invalid("from", e.to_string()))?;
        inv.source(&iri).await?.bytes.to_vec()
    } else {
        inv.inline_arg("log")
            .or_else(|_| inv.inline_arg("content"))
            .map_err(|_| Error::MissingArgument("log".into()))?
            .to_vec()
    };
    if bytes.len() > MAX_LOG_BYTES {
        return Err(invalid(
            "log",
            format!(
                "name: the log is {} bytes, over the bound of {MAX_LOG_BYTES}",
                bytes.len()
            ),
        ));
    }
    Ok(bytes)
}

/// `urn:name:repoint` with the default [`RateLimit`].
pub fn repoint() -> AsyncFnEndpoint {
    repoint_limited(RateLimit::default())
}

/// `urn:name:repoint` with `limit`.
pub fn repoint_limited(limit: RateLimit) -> AsyncFnEndpoint {
    let attempts = Arc::new(Attempts::default());
    AsyncFnEndpoint::new("repoint", move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        let attempts = attempts.clone();
        Box::pin(async move {
            let prefix = inv
                .inline_str("namespace")
                .map_err(|_| Error::MissingArgument("namespace".into()))?
                .trim()
                .to_string();
            let (mut registry, token) = load_versioned(inv).await?;
            // A private namespace is answered as one nobody claims: nothing here
            // checks a capability, so it must not be findable by asking.
            let at = registry
                .namespaces
                .iter()
                .position(|ns| ns.prefix == prefix && ns.public)
                .ok_or_else(|| unclaimed(&prefix, None))?;
            let Some(pin) = registry.namespaces[at].recovery.clone() else {
                return Err(invalid(
                    "namespace",
                    format!("name: {prefix:?} pins no recovery key, so it cannot be re-pointed by a log"),
                ));
            };
            if let Err(wait) = attempts.take(&prefix, limit) {
                return Err(Error::RetryAfter {
                    delay: Some(wait),
                    detail: format!(
                        "name: rate limited: {:?} takes {} attempts per {} seconds",
                        prefix,
                        limit.attempts,
                        limit.window.as_secs()
                    ),
                });
            }
            let bytes = log_bytes(inv).await?;
            let not_a_list =
                |e: serde_json::Error| invalid("log", format!("name: the log is not a JSON list of records: {e}"));
            let records: Vec<serde_json::Value> = serde_json::from_slice(&bytes).map_err(not_a_list)?;
            if records.len() > MAX_RECORDS {
                return Err(invalid(
                    "log",
                    format!(
                        "name: the log has {} records, over the bound of {MAX_RECORDS}",
                        records.len()
                    ),
                ));
            }
            let log: Vec<Delegation> = records
                .into_iter()
                .map(serde_json::from_value)
                .collect::<std::result::Result<_, _>>()
                .map_err(not_a_list)?;
            let pin = delegation::RecoveryKey::parse(&pin)
                .map_err(|e| Error::Endpoint(format!("name: {prefix:?}: {e}")))?;
            let held = registry.namespaces[at]
                .head
                .as_ref()
                .map(|h| h.to_head(&prefix))
                .transpose()
                .map_err(|e| Error::Endpoint(format!("name: {prefix:?}: {e}")))?;
            match delegation::repoint(held.as_ref(), &pin, &prefix, &log).map_err(refusal)? {
                Repoint::Unchanged(head) => Ok(message(format!(
                    "unchanged {prefix}\t{}\t{}\n",
                    head.seq, head.resolver
                ))),
                Repoint::Moved(head) => {
                    registry.namespaces[at].head = Some(StoredHead::of(&head));
                    let body = serde_json::to_vec_pretty(&registry)
                        .map_err(|e| Error::Endpoint(format!("name: {e}")))?;
                    let iri = Iri::parse(REGISTRY_IRI)
                        .map_err(|e| Error::Endpoint(format!("name: {e}")))?;
                    let write = Request::new(Verb::Sink, iri)
                        .with_arg("content", ArgRef::Inline(body))
                        .with_arg("if-match", ArgRef::Inline(token.to_string().into_bytes()));
                    // The holder's signature authorizes this write, not the caller's grant, so
                    // a host that gates the registry store binds this endpoint a grant for it
                    // (`Kernel::with_grants`) and the write goes under that. A host that binds
                    // none writes under the caller's authority, which a gated store refuses.
                    if inv.grant().is_some() {
                        inv.issue_granted(write).await?;
                    } else {
                        inv.issue(write).await?;
                    }
                    Ok(message(format!(
                        "repointed {prefix}\t{}\t{}\n",
                        head.seq, head.resolver
                    )))
                }
            }
        })
    })
    .with_description(
        Description::new("repoint")
            .title("Re-point a delegated namespace")
            .summary(
                "Moves a namespace that pins a holder recovery key to the resolver named by a \
                 log the holder signed. No capability is needed: the signature is the gate. A \
                 refusal says whether the signature, the chain, a fork, an older log, the size \
                 bound or the rate limit stopped it.",
            )
            .action(
                ActionSpec::new(Verb::Sink)
                    .summary("accept a signed delegation log for a namespace")
                    .input(
                        ArgSpec::new("namespace")
                            .summary("the claimed prefix, exactly as the registry writes it")
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("log")
                            .summary("the whole log from seq 0, as a JSON list of records")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("content")
                            .summary("the log, when piped or sent as the body (the fallback for `log`)")
                            .optional()
                            .class(XSD_STRING),
                    )
                    .input(
                        ArgSpec::new("from")
                            .summary(
                                "instead of log: an IRI the caller may read, where the holder \
                                 published the log",
                            )
                            .optional()
                            .class(XSD_STRING),
                    )
                    .output("text/plain;charset=utf-8"),
            ),
    )
}

fn message(text: String) -> Representation {
    Representation::new(
        ReprType::new("text/plain").with_param("charset", "utf-8"),
        text.into_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::RecoveryKey;
    use crate::registry::Registry;
    use crate::space;
    use futures::executor::block_on;
    use ikigai_core::{Capability, Endpoint, Exact, FnEndpoint, Kernel};

    const SECRET: [u8; 32] = [7; 32];
    const NEXT: [u8; 32] = [9; 32];

    #[derive(Clone, Default)]
    struct Store(Arc<Mutex<String>>);

    impl Store {
        fn with_pin() -> Store {
            let pin = RecoveryKey::from_secret(&SECRET);
            Store(Arc::new(Mutex::new(format!(
                r#"{{"namespaces":[{{"prefix":"acme","owner":"urn:cap:name:admin:acme",
                "strategy":"redirect","target":"https://old.example/","recovery":"{pin}"}}]}}"#
            ))))
        }
        fn read(&self) -> Registry {
            Registry::from_json(self.0.lock().unwrap().as_bytes()).expect("valid registry")
        }
        fn endpoint(&self) -> FnEndpoint {
            let cell = self.0.clone();
            FnEndpoint::new("registry-source", move |inv: &Invocation<'_>| {
                let mut current = cell.lock().unwrap();
                if inv.request.verb == Verb::Sink {
                    let token = Representation::new(
                        ReprType::new("application/json"),
                        current.as_bytes().to_vec(),
                    )
                    .content_id()
                    .to_string();
                    if inv.inline_str("if-match")? != token {
                        return Err(Error::Conflict("changed".into()));
                    }
                    *current = String::from_utf8_lossy(inv.inline_arg("content")?).into_owned();
                    return Ok(message("stored".into()));
                }
                Ok(Representation::new(
                    ReprType::new("application/json"),
                    current.clone().into_bytes(),
                ))
            })
        }
    }

    fn kernel_with(store: &Store, log_at: Option<String>) -> Kernel {
        let mut space = space().bind(Exact::new(REGISTRY_IRI), store.endpoint());
        if let Some(text) = log_at {
            space = space.bind(
                Exact::new("urn:test:published-log"),
                FnEndpoint::new("log", move |_: &Invocation<'_>| {
                    Ok(Representation::new(
                        ReprType::new("application/json"),
                        text.clone().into_bytes(),
                    ))
                }),
            );
        }
        Kernel::new(Arc::new(space))
    }

    fn kernel(store: &Store) -> Kernel {
        kernel_with(store, None)
    }

    /// A caller holding no grant at all.
    fn nobody() -> Capability {
        Capability::scoped(Vec::<String>::new())
    }

    fn call(k: &Kernel, target: &str, args: &[(&str, &str)]) -> Result<String> {
        let mut request = Request::new(Verb::Sink, Iri::parse(target).unwrap());
        for (name, value) in args {
            request = request.with_arg(*name, ArgRef::Inline(value.as_bytes().to_vec()));
        }
        let repr = block_on(k.issue(request, &nobody()))?;
        Ok(String::from_utf8(repr.bytes.to_vec()).unwrap())
    }

    fn resolve(k: &Kernel) -> String {
        let request = Request::new(Verb::Source, Iri::parse("urn:name:resolve").unwrap())
            .with_arg("path", ArgRef::Inline(b"acme/x".to_vec()));
        let repr = block_on(k.issue(request, &Capability::root())).expect("resolves");
        String::from_utf8(repr.bytes.to_vec()).unwrap()
    }

    fn log(hosts: &[&str]) -> Vec<Delegation> {
        let next = RecoveryKey::from_secret(&NEXT);
        let mut log: Vec<Delegation> = Vec::new();
        for (i, host) in hosts.iter().enumerate() {
            // Record 0 is signed by the pin; later ones name NEXT as the key for the one after,
            // and record 1 is signed by the key record 0 named.
            let secret = if i < 2 { &SECRET } else { &NEXT };
            let named = if i == 0 {
                RecoveryKey::from_secret(&SECRET)
            } else {
                next
            };
            let record = Delegation::signed(secret, "acme", log.last(), host, &named);
            log.push(record);
        }
        log
    }

    fn json(log: &[Delegation]) -> String {
        serde_json::to_string(log).unwrap()
    }

    #[test]
    fn no_grant_re_points_with_a_valid_log_and_not_with_an_invalid_one() {
        let store = Store::with_pin();
        let k = kernel(&store);
        let good = log(&["https://new.example/"]);
        let mut forged = good.clone();
        forged[0].sig = "00".repeat(64);
        let err = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&forged))],
        )
        .expect_err("a bad signature");
        assert!(matches!(&err, Error::Denied(_)), "{err:?}");
        assert!(
            err.to_string().contains("record 0"),
            "names the record: {err}"
        );
        assert_eq!(store.read().namespaces[0].head, None, "nothing stored");

        let out = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&good))],
        )
        .expect("valid log, no grant");
        assert!(
            out.starts_with("repointed acme\t0\thttps://new.example/"),
            "{out}"
        );
        let head = store.read().namespaces[0].head.clone().expect("stored");
        assert_eq!(
            (head.seq, head.resolver.as_str()),
            (0, "https://new.example/")
        );
    }

    #[test]
    fn a_cached_answer_changes_after_a_re_point() {
        let store = Store::with_pin();
        let k = kernel(&store);
        assert_eq!(resolve(&k), "acme\tredirect\thttps://old.example/\t302\n");
        assert_eq!(resolve(&k), "acme\tredirect\thttps://old.example/\t302\n");
        let l = log(&["https://new.example/"]);
        call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&l))],
        )
        .unwrap();
        assert_eq!(resolve(&k), "acme\tredirect\thttps://new.example/\t302\n");
        let l = log(&["https://new.example/", "https://newer.example/"]);
        call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&l))],
        )
        .unwrap();
        assert_eq!(resolve(&k), "acme\tredirect\thttps://newer.example/\t302\n");
    }

    #[test]
    fn a_fork_and_an_older_log_keep_the_stored_head_by_name() {
        let store = Store::with_pin();
        let k = kernel(&store);
        let two = log(&["https://a.example/", "https://b.example/"]);
        call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&two))],
        )
        .unwrap();
        let older = log(&["https://a.example/"]);
        let err = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&older))],
        )
        .expect_err("older");
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
        assert!(err.to_string().contains("move the namespace back"), "{err}");
        let fork = log(&["https://a.example/", "https://evil.example/"]);
        let err = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&fork))],
        )
        .expect_err("fork");
        assert!(err.to_string().contains("different record"), "{err}");
        assert_eq!(
            store.read().namespaces[0].head.as_ref().unwrap().resolver,
            "https://b.example/"
        );
        let same = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &json(&two))],
        )
        .unwrap();
        assert!(same.starts_with("unchanged"), "{same}");
    }

    #[test]
    fn an_oversized_log_is_refused_before_it_is_read() {
        let k = kernel(&Store::with_pin());
        let big = format!("[{}]", vec!["{}"; MAX_RECORDS + 1].join(","));
        let err = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &big)],
        )
        .expect_err("too many records");
        assert!(err.to_string().contains("over the bound"), "{err}");
        let huge = " ".repeat(MAX_LOG_BYTES + 1);
        let err = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", &huge)],
        )
        .expect_err("too many bytes");
        assert!(err.to_string().contains("over the bound"), "{err}");
    }

    #[test]
    fn attempts_are_rate_limited_and_the_refusal_says_so() {
        let store = Store::with_pin();
        let k = kernel(&store);
        let allowed = RateLimit::default().attempts;
        let args = [("namespace", "acme"), ("log", "[]")];
        for _ in 0..allowed {
            let err = call(&k, "urn:name:repoint", &args).expect_err("empty log");
            assert!(matches!(err, Error::Denied(_)), "{err:?}");
        }
        let err = call(&k, "urn:name:repoint", &args).expect_err("third attempt");
        assert!(matches!(err, Error::RetryAfter { .. }), "{err:?}");
        assert!(err.to_string().contains("rate limited"), "{err}");
        // A per-endpoint limit of two, to show the knob is the endpoint's.
        let limited = Attempts::default();
        let two = RateLimit {
            attempts: 2,
            window: Duration::from_secs(600),
        };
        assert!(limited.take("a", two).is_ok() && limited.take("a", two).is_ok());
        assert!(limited.take("a", two).is_err() && limited.take("b", two).is_ok());
    }

    #[test]
    fn the_log_is_fetched_from_where_the_holder_published_it() {
        let store = Store::with_pin();
        let published = json(&log(&["https://fetched.example/"]));
        let k = kernel_with(&store, Some(published));
        // `from` is read under the caller's own capability: the sink adds no reach.
        let out = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "acme"), ("from", "urn:test:published-log")],
        )
        .expect("fetched");
        assert!(out.contains("https://fetched.example/"), "{out}");
        assert_eq!(
            resolve(&k),
            "acme\tredirect\thttps://fetched.example/\t302\n"
        );
    }

    #[test]
    fn a_namespace_without_a_pin_or_unclaimed_is_refused() {
        let k = kernel(&Store::with_pin());
        let err = call(
            &k,
            "urn:name:repoint",
            &[("namespace", "nobody"), ("log", "[]")],
        )
        .unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "{err:?}");
        let plain = Store(Arc::new(Mutex::new(
            r#"{"namespaces":[{"prefix":"acme","owner":"o","strategy":"redirect","target":"https://o.example/"}]}"#.into(),
        )));
        let err = call(
            &kernel(&plain),
            "urn:name:repoint",
            &[("namespace", "acme"), ("log", "[]")],
        )
        .unwrap_err();
        assert!(err.to_string().contains("pins no recovery key"), "{err}");
    }

    #[test]
    fn the_sink_declares_no_capability_and_enforces_none() {
        let described = format!("{:?}", repoint().describe());
        assert!(
            !described.contains("urn:cap:"),
            "declares none: {described}"
        );
    }

    const PIN: &str = "ed25519:3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";

    fn load(
        extra: &str,
        strategy: &str,
    ) -> std::result::Result<Registry, crate::registry::LoadError> {
        Registry::from_json(
            format!(r#"{{"namespaces":[{{"prefix":"acme","owner":"o",{strategy}{extra}}}]}}"#)
                .as_bytes(),
        )
    }

    const REDIRECT: &str = r#""strategy":"redirect","target":"https://a.example/""#;

    #[test]
    fn the_loader_validates_the_pin_and_refuses_a_permanent_redirect() {
        let pin = format!(r#","recovery":"{PIN}""#);
        // Older shape: no pin, loads as before, writes back without the new fields.
        let old = load("", REDIRECT).expect("older registry");
        assert!(old.namespaces[0].recovery.is_none() && old.namespaces[0].head.is_none());
        let again = serde_json::to_string(&old).unwrap();
        assert!(
            !again.contains("recovery") && !again.contains("head"),
            "{again}"
        );
        load(&pin, REDIRECT).expect("pinned");
        for (extra, strategy, why) in [
            (
                pin.clone(),
                r#""strategy":"redirect","target":"https://a.example/","status":301"#,
                "301 or 308",
            ),
            (
                pin.clone(),
                r#""strategy":"redirect","target":"https://a.example/","status":308"#,
                "301 or 308",
            ),
            (
                pin.clone(),
                r#""strategy":"redirect","target":"https://a.example/","rules":[{"match":"a/{x}","target":"https://b.example/{x}","status":301}]"#,
                "301 or 308",
            ),
            (
                r#","recovery":"nope""#.to_string(),
                REDIRECT,
                "recovery key",
            ),
            (
                pin.clone(),
                r#""strategy":"hosted","source":"urn:file:x""#,
                "only a redirect",
            ),
            (
                r#","head":{"seq":0,"digest":"x","resolver":"https://r.example/","recovery":"y"}"#
                    .to_string(),
                REDIRECT,
                "no recovery key",
            ),
        ] {
            let err = load(&extra, strategy).expect_err(why);
            assert!(
                err.to_string().contains(why) && err.to_string().contains("acme"),
                "{why}: {err}"
            );
        }
    }
}

//! The set of domains a server answers for, as data (ledger #5413).
//!
//! `--tenant HOST` names a domain on the command line, so adding one is a unit change
//! and a restart. A domain set is the same thing held as data the server reads through
//! the kernel: `urn:name:domain` lists every domain, and `urn:name:domain:name:{host}`
//! is one domain's record, both read from `urn:name:domain-source`, which the host binds
//! (the standalone server binds it to the file `--domains` names).
//!
//! ```json
//! {"domains": [
//!   {"host": "iriref.org", "state": "live",    "since": "2026-12-01T09:00:00Z"},
//!   {"host": "urnid.org",  "state": "waiting", "since": "2026-12-29T20:00:00Z"}
//! ]}
//! ```
//!
//! A domain is in one state at a time, and `since` is when it entered it:
//!
//! - `waiting`: known, not yet served. Its host is refused like any unknown host.
//! - `live`: served, and a TLS proxy may get it a certificate.
//! - `suspended`: no longer served, but expected back.
//! - `left`: gone for good; kept so the record says when.
//!
//! A host is lowercase with no port, as `--tenant` takes it, and is named once. A set
//! that breaks either rule is refused whole, so a mistyped edit never takes down the
//! domains it did not touch: the server keeps the last set it accepted.

use std::collections::BTreeMap;

use ikigai_core::{
    ActionSpec, ArgSpec, AsyncFnEndpoint, Description, EndpointSpace, Error, Exact, Invocation,
    InvokeFuture, Iri, ReprType, Representation, UriTemplate, Verb,
};
use serde::{Deserialize, Serialize};

use crate::tenant::normalize_host;

/// Where the domain set is read from, which a host binds.
pub const DOMAIN_SOURCE_IRI: &str = "urn:name:domain-source";
/// Every domain and its state.
pub const DOMAINS_IRI: &str = "urn:name:domain";
/// One domain's record.
pub const DOMAIN_TEMPLATE: &str = "urn:name:domain:name:{host}";

/// What a domain is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Known, not yet served.
    Waiting,
    /// Served, and allowed a certificate.
    Live,
    /// Not served, for now.
    Suspended,
    /// Not served, for good.
    Left,
}

impl State {
    /// The state as the set spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Live => "live",
            State::Suspended => "suspended",
            State::Left => "left",
        }
    }
}

/// One domain's record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Domain {
    /// The host, lowercase, with no port.
    pub host: String,
    /// What it is doing now.
    pub state: State,
    /// When it entered that state, in UTC.
    pub since: String,
}

/// Every domain, by host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Domains {
    /// The records, keyed by host.
    pub by_host: BTreeMap<String, Domain>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    domains: Vec<Domain>,
}

impl Domains {
    /// Parse and check a domain set. The refusal names the record it is about.
    ///
    /// ```
    /// use ikigai_name::domain::{Domains, State};
    ///
    /// let set = Domains::parse(br#"{"domains":[
    ///     {"host":"iriref.org","state":"live","since":"2026-12-01"}]}"#).unwrap();
    /// assert_eq!(set.state("iriref.org"), Some(State::Live));
    /// assert_eq!(set.by_host["iriref.org"].since, "2026-12-01T23:59:59Z");
    /// assert!(Domains::parse(br#"{"domains":[
    ///     {"host":"IRIREF.org","state":"live","since":"2026-12-01"}]}"#).is_err());
    /// ```
    pub fn parse(bytes: &[u8]) -> Result<Domains, String> {
        let wire: Wire =
            serde_json::from_slice(bytes).map_err(|e| format!("the domain set is not one: {e}"))?;
        let mut by_host = BTreeMap::new();
        for (n, mut domain) in wire.domains.into_iter().enumerate() {
            let place = n + 1;
            let host = domain.host.clone();
            if normalize_host(&host).as_deref() != Some(host.as_str()) || host.contains(':') {
                return Err(format!(
                    "domain {place} ({host:?}) is not a lowercase host name with no port, \
                     like iriref.org"
                ));
            }
            domain.since = crate::history::parse_as_of(&domain.since)
                .map(|at| at.to_string())
                .ok_or_else(|| {
                    format!(
                        "domain {place} ({host}) has since {:?}, which is not a date \
                         (2026-12-29) or an RFC 3339 instant (2026-12-29T20:00:00Z)",
                        domain.since
                    )
                })?;
            if by_host.insert(host.clone(), domain).is_some() {
                return Err(format!("domain {place} ({host}) is named twice"));
            }
        }
        Ok(Domains { by_host })
    }

    /// The state of `host`, if the set names it.
    pub fn state(&self, host: &str) -> Option<State> {
        self.by_host.get(host).map(|domain| domain.state)
    }

    /// When `host` entered its state.
    pub fn since(&self, host: &str) -> Option<&str> {
        self.by_host.get(host).map(|domain| domain.since.as_str())
    }

    /// The hosts that are `live`.
    pub fn live(&self) -> impl Iterator<Item = &str> {
        self.by_host
            .values()
            .filter(|domain| domain.state == State::Live)
            .map(|domain| domain.host.as_str())
    }

    /// The set as JSON, in host order.
    pub fn to_json(&self) -> Vec<u8> {
        let wire = Wire {
            domains: self.by_host.values().cloned().collect(),
        };
        serde_json::to_vec_pretty(&wire).expect("a domain set serializes")
    }
}

fn json(body: Vec<u8>) -> Representation {
    Representation::new(ReprType::new("application/json"), body)
}

async fn load(inv: &Invocation<'_>) -> ikigai_core::Result<Domains> {
    let source = Iri::parse(DOMAIN_SOURCE_IRI).expect("DOMAIN_SOURCE_IRI is a valid IRI");
    let bytes = inv.source(&source).await?;
    Domains::parse(&bytes.bytes).map_err(|e| Error::Endpoint(format!("name: {e}")))
}

/// `urn:name:domain`: every domain and its state.
pub fn list() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("domains", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move { Ok(json(load(inv).await?.to_json())) })
    })
    .with_description(
        Description::new("domains")
            .title("The domains this server answers for")
            .summary(
                "Every domain and its state (waiting, live, suspended or left) and since when, \
                 read through the kernel from urn:name:domain-source.",
            )
            .verb(Verb::Source)
            .output("application/json"),
    )
}

/// `urn:name:domain:name:{host}`: one domain's record.
pub fn record() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("domain", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            let host = inv
                .bindings
                .get("host")
                .ok_or_else(|| Error::MissingArgument("host".into()))?
                .to_string();
            let domains = load(inv).await?;
            let domain = domains.by_host.get(&host).ok_or_else(|| {
                Error::NotFound(format!("name: no domain {host:?} in the domain set"))
            })?;
            Ok(json(
                serde_json::to_vec_pretty(domain).expect("a domain serializes"),
            ))
        })
    })
    .with_description(
        Description::new("domain")
            .title("One domain's record")
            .summary("A domain's state and since when, from urn:name:domain.")
            .action(
                ActionSpec::new(Verb::Source)
                    .summary("read one domain's record")
                    .input(
                        ArgSpec::new("host")
                            .summary("the domain, a lowercase host name")
                            .class("http://www.w3.org/2001/XMLSchema#string")
                            .binding(),
                    )
                    .output("application/json"),
            ),
    )
}

/// The two domain faces, for a host that binds [`DOMAIN_SOURCE_IRI`] beside them.
pub fn space() -> EndpointSpace {
    EndpointSpace::new()
        .bind(Exact::new(DOMAINS_IRI), list())
        .bind(
            UriTemplate::parse(DOMAIN_TEMPLATE).expect("DOMAIN_TEMPLATE is a valid template"),
            record(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use ikigai_core::{Capability, FnEndpoint, Kernel, Request};
    use std::sync::Arc;

    const SET: &str = r#"{"domains":[
        {"host":"urnid.org","state":"waiting","since":"2026-12-29T20:00:00+01:00"},
        {"host":"iriref.org","state":"live","since":"2026-12-01T09:00:00Z"}]}"#;

    #[test]
    fn a_set_reads_each_state_and_normalizes_since() {
        let set = Domains::parse(SET.as_bytes()).expect("a set");
        assert_eq!(set.state("iriref.org"), Some(State::Live));
        assert_eq!(set.state("urnid.org"), Some(State::Waiting));
        assert_eq!(set.state("idref.org"), None);
        assert_eq!(set.by_host["urnid.org"].since, "2026-12-29T19:00:00Z");
        assert_eq!(set.live().collect::<Vec<_>>(), ["iriref.org"]);
        for state in ["waiting", "live", "suspended", "left"] {
            let text = format!(
                r#"{{"domains":[{{"host":"a.example","state":"{state}","since":"2026-01-01"}}]}}"#
            );
            let set = Domains::parse(text.as_bytes()).expect(state);
            assert_eq!(set.by_host["a.example"].state.as_str(), state);
        }
    }

    #[test]
    fn a_bad_set_is_refused_whole_naming_the_record() {
        let refused = |text: &str| Domains::parse(text.as_bytes()).unwrap_err();
        let one = |host: &str, state: &str, since: &str| {
            format!(r#"{{"domains":[{{"host":"{host}","state":"{state}","since":"{since}"}}]}}"#)
        };
        assert!(refused(&one("A.example", "live", "2026-01-01")).contains("domain 1"));
        assert!(refused(&one("a.example:443", "live", "2026-01-01")).contains("no port"));
        assert!(refused(&one("../a", "live", "2026-01-01")).contains("lowercase host"));
        assert!(refused(&one("a.example", "gone", "2026-01-01")).contains("not one"));
        assert!(refused(&one("a.example", "live", "yesterday")).contains("\"yesterday\""));
        let twice = r#"{"domains":[
            {"host":"a.example","state":"live","since":"2026-01-01"},
            {"host":"a.example","state":"left","since":"2026-01-02"}]}"#;
        assert!(refused(twice).contains("domain 2 (a.example) is named twice"));
        assert!(refused(r#"{"domains":[],"extra":1}"#).contains("not one"));
    }

    #[test]
    fn the_faces_read_the_source_through_the_kernel() {
        let source = FnEndpoint::new("domain-source", |_: &Invocation<'_>| {
            Ok(json(SET.as_bytes().to_vec()))
        });
        let kernel = Kernel::new(Arc::new(
            space().bind(Exact::new(DOMAIN_SOURCE_IRI), source),
        ));
        let get = |iri: &str| {
            block_on(kernel.issue(
                Request::new(Verb::Source, Iri::parse(iri).unwrap()),
                &Capability::root(),
            ))
        };
        let all = get(DOMAINS_IRI).expect("the list");
        let all = Domains::parse(&all.bytes).expect("the list parses back");
        assert_eq!(all.by_host.len(), 2);
        let one = get("urn:name:domain:name:iriref.org").expect("one record");
        let one: Domain = serde_json::from_slice(&one.bytes).expect("a record");
        assert_eq!(one.state, State::Live);
        assert!(matches!(
            get("urn:name:domain:name:idref.org"),
            Err(Error::NotFound(_))
        ));
    }
}

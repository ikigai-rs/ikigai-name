//! The console: pages and an API for the owner of a domain of persistent names.
//!
//! It is a separate program from the resolver. The resolver answers names and may write nothing;
//! this changes the registry file the resolver reads, and keeps the history of every change. Either
//! runs without the other.
//!
//! | name | HTTP | what it is |
//! |---|---|---|
//! | `urn:name:domain` | `/domain` | the domains you may read; a Sink adds one |
//! | `urn:name:domain:name:{host}` | `/domain/name/{host}` | one domain |
//! | `…:name` | `…/name` | its names, `q=` to filter |
//! | `…:namespace:prefix:{p}:name:{n}` | `…/namespace/prefix/{p}/name/{n}` | one name: GET, PUT, DELETE |
//! | `…:change` | `…/change` | **the atom**: the history; a Sink makes a change |
//! | `…:change:id:{n}` | `…/change/id/{n}` | one change |
//! | `…:trial` | `…/trial` | what a change would do; writes nothing |
//! | `…:resolution` | `…/resolution` | what the resolver answers for a name |
//! | `…:setup` | `…/setup` | what is done and missing before names answer |
//! | `…:export` | `…/export` | the registry and the history |
//!
//! Each answers JSON to a program and a page to a browser, from the same resource, and
//! `?description` on any of them answers its OpenAPI description.

pub mod data;
pub mod door;
pub mod look;
pub mod page;
pub mod remote;
pub mod screen;
pub mod store;
pub mod view;

use std::sync::Arc;

use ikigai_core::{Fallback, Kernel, Space};

/// The kernel over `store`, looking like `look`. `resolver` is the host whose address a domain
/// must share, and `lookup` asks DNS.
pub fn kernel(
    store: Arc<store::Store>,
    look: look::Look,
    resolver: String,
    lookup: data::Lookup,
) -> Kernel {
    let mut spaces = page::space(Arc::new(look));
    spaces.push(Arc::new(data::space(store, resolver, lookup)) as Arc<dyn Space>);
    spaces.push(Arc::new(screen::space()));
    spaces.push(Arc::new(ikigai_ui::space()));
    Kernel::with_meta_renderer(
        Arc::new(Fallback::new(spaces)),
        Arc::new(ikigai_vocab::TurtleRenderer),
    )
}

/// The system's own DNS lookup.
pub fn system_lookup() -> data::Lookup {
    Arc::new(|host| {
        Box::pin(async move {
            let asked = tokio::net::lookup_host((host, 443));
            match tokio::time::timeout(std::time::Duration::from_secs(5), asked).await {
                Ok(Ok(found)) => found.map(|a| a.ip()).collect(),
                _ => Vec::new(),
            }
        })
    })
}

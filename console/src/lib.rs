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
//! | `…:export` | `…/export` | a tar archive, or the registry and history as JSON |
//!
//! Except for the export, each answers JSON to a program and a page to a browser, from the same resource, and
//! `?description` on any of them answers its OpenAPI description.

pub mod data;
pub mod dns;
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
/// must share, and `lookup` asks DNS: see [`dns`].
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

/// DNS through the machine's own name servers, or `servers` when the operator names them.
pub fn system_lookup(servers: &[std::net::SocketAddr]) -> Result<data::Lookup, String> {
    match dns::resolver(servers) {
        Ok(lookup) => Ok(lookup),
        // No DNS settings and no --dns: the console starts, and setup says it cannot ask.
        Err(why) if servers.is_empty() => {
            eprintln!("ikigai-name-console: DNS cannot be asked: {why}; name a server with --dns");
            Ok(dns::unable(why))
        }
        Err(why) => Err(why),
    }
}

//! A redirect namespace's document path declares no faces to the door (ledger #3774).
//!
//! `ikigai-web` negotiates BEFORE it invokes a resource, against the faces the resource's
//! description declares. The document endpoint declares Turtle and HTML, which is the truth
//! for a hosted namespace on this server: it binds no transreptor, so any other type is a
//! `406` the door rightly answers. A `redirect` namespace serves no representation at all,
//! though, and its only answer is a status and a `Location`, so `Accept` has nothing to
//! choose between. Negotiating anyway made `Accept: application/rdf+xml` a `406` for a path
//! whose redirect a client asking for RDF/XML is exactly the one that wants to follow.
//!
//! The door reads a resource's description by probing the space with a `Meta` request, and
//! the space is where the path is known. So this overlay answers that probe, for a path a
//! `redirect` namespace holds, with the same endpoint described without output types: the
//! door then never refuses, hands the endpoint the client's preferred type (which a
//! redirect ignores), and the endpoint answers its redirect. Every other request, and every
//! other namespace, resolves exactly as before. Deciding by namespace kind rather than by
//! dropping the document's declarations is what keeps a hosted namespace's `406`.
//!
//! The probe carries no capability and no `Host`, so the server scopes the request's own
//! host in [`HOST`] around the door's answer (`EdgeConfig::around_fn`), and the overlay
//! reads that host's registry alone: one domain's answers never depend on another's
//! (ledger #5413). With no host in scope on a server with tenants it keeps the strict
//! faces. It relaxes a path only when it is a PUBLIC redirect: a namespace that is not
//! public keeps the door's refusal, so a caller cannot tell it from a name nobody claims.
//! The door's description is computed on each probe, never cached, so none crosses hosts.
//!
//! The registry is read here with `std::fs`, because a space resolves synchronously and the
//! kernel's reads are not. The probe shares the endpoint's byte comparison, so even
//! edits preserving both length and modification time take effect.

use ikigai_core::{
    Description, Endpoint, Invocation, Representation, Request, Resolution, Result, Scope, Space,
    SpaceEntry, Verb,
};
use ikigai_name::registry::{Registry, Strategy};
use std::path::PathBuf;
use std::sync::Arc;

/// The IRI prefix the public document routes resolve under (see `routes`).
const DOC_PREFIX: &str = "urn:name:doc:";

/// The registry file to read for a request to a host, if that host is served.
pub type Registries = Arc<dyn Fn(Option<&str>) -> Option<PathBuf> + Send + Sync>;

tokio::task_local! {
    /// The host of the request being answered, as the door admitted it.
    pub static HOST: Option<String>;
}

/// The overlay: `inner` with redirect paths described without faces.
pub struct RedirectFaces {
    inner: Arc<dyn Space>,
    registries: Registries,
}

impl RedirectFaces {
    /// Wrap `inner`, reading the registry file `registries` names for a request's host:
    /// its own, or the root's one for a server with no tenants.
    pub fn new(inner: Arc<dyn Space>, registries: Registries) -> RedirectFaces {
        RedirectFaces { inner, registries }
    }

    /// Whether `name` is a public redirect in the registry of the request's own host. A
    /// registry that cannot be read keeps the strict faces.
    fn redirects(&self, name: &str) -> bool {
        let host = HOST.try_with(Clone::clone).ok().flatten();
        let Some(file) = (self.registries)(host.as_deref()) else {
            return false;
        };
        let Some(registry) = std::fs::read(file)
            .ok()
            .and_then(|bytes| Registry::cached(&bytes).ok())
        else {
            return false;
        };
        matches!(
            registry.lookup(name),
            Some(ns) if ns.public && matches!(ns.strategy, Strategy::Redirect { .. })
        )
    }
}

impl Space for RedirectFaces {
    fn resolve(&self, request: &Request, scope: &Scope) -> Resolution {
        let resolution = self.inner.resolve(request, scope);
        // Only the door's probe for a description: an invocation resolves untouched, so
        // what runs, its floor and its cache key are the endpoint's own.
        if request.verb != Verb::Meta || !request.target.as_str().starts_with(DOC_PREFIX) {
            return resolution;
        }
        let redirect = match &resolution {
            Resolution::Hit(hit) => hit
                .bindings
                .get("path")
                .is_some_and(|path| self.redirects(path.trim())),
            Resolution::Miss => false,
        };
        if !redirect {
            return resolution;
        }
        resolution.map_endpoint(|endpoint| Arc::new(Faceless(endpoint)) as Arc<dyn Endpoint>)
    }

    fn entries(&self) -> Option<Vec<SpaceEntry>> {
        self.inner.entries()
    }

    fn id(&self) -> Option<ikigai_core::Iri> {
        self.inner.id()
    }

    fn topology(&self) -> ikigai_core::Topology {
        self.inner.topology()
    }
}

/// An endpoint described without output types for `Source`, and otherwise itself.
struct Faceless(Arc<dyn Endpoint>);

#[async_trait::async_trait]
impl Endpoint for Faceless {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        self.0.invoke(inv).await
    }

    async fn invoke_body(&self, inv: &Invocation<'_>) -> Result<Representation<ikigai_core::Body>> {
        self.0.invoke_body(inv).await
    }

    fn name(&self) -> &str {
        self.0.name()
    }

    fn describe(&self) -> Description {
        let mut description = self.0.describe();
        description.outputs.clear();
        for action in description
            .actions
            .iter_mut()
            .filter(|a| a.verb == Verb::Source)
        {
            action.outputs.clear();
        }
        description
    }

    fn forwards(&self) -> Option<ikigai_core::Forward> {
        self.0.forwards()
    }

    fn confinement(&self) -> Option<ikigai_core::Topology> {
        self.0.confinement()
    }
}

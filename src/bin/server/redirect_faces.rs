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
//! The probe carries no capability and no `Host`, so the overlay reads every registry this
//! server serves and relaxes a path only when it is a PUBLIC redirect in each registry that
//! claims it. A namespace that is not public keeps the door's refusal, so a caller cannot
//! tell it from a name nobody claims; and a prefix two tenants hold differently keeps the
//! strict faces for both rather than let one tenant's claim change another's answers.
//!
//! The registry is read here with `std::fs`, because a space resolves synchronously and the
//! kernel's reads are not. It is re-parsed only when the file's length or modification time
//! changes, so an edit takes effect on the next request, as it does for the endpoint.

use ikigai_core::{
    Description, Endpoint, Invocation, Representation, Request, Resolution, Result, Scope, Space,
    SpaceEntry, Verb,
};
use ikigai_name::registry::{Registry, Strategy};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// The IRI prefix the public document routes resolve under (see `routes`).
const DOC_PREFIX: &str = "urn:name:doc:";

/// The overlay: `inner` with redirect paths described without faces.
pub struct RedirectFaces {
    inner: Arc<dyn Space>,
    registries: Vec<PathBuf>,
    parsed: Mutex<HashMap<PathBuf, Parsed>>,
}

/// One registry file as last read: the stamp it was read at, and what it held.
struct Parsed {
    stamp: (u64, Option<SystemTime>),
    registry: Option<Arc<Registry>>,
}

impl RedirectFaces {
    /// Wrap `inner`, reading the registry files at `registries`: one per tenant, or the
    /// root's one for a server with no tenants.
    pub fn new(inner: Arc<dyn Space>, registries: Vec<PathBuf>) -> RedirectFaces {
        RedirectFaces {
            inner,
            registries,
            parsed: Mutex::new(HashMap::new()),
        }
    }

    /// The registry at `file` as it stands now, or `None` if it cannot be read or parsed.
    fn registry(&self, file: &PathBuf) -> Option<Arc<Registry>> {
        let meta = std::fs::metadata(file).ok()?;
        let stamp = (meta.len(), meta.modified().ok());
        let mut parsed = self.parsed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(held) = parsed.get(file).filter(|held| held.stamp == stamp) {
            return held.registry.clone();
        }
        let registry = std::fs::read(file)
            .ok()
            .and_then(|bytes| Registry::from_json(&bytes).ok())
            .map(Arc::new);
        parsed.insert(
            file.clone(),
            Parsed {
                stamp,
                registry: registry.clone(),
            },
        );
        registry
    }

    /// Whether `name` is a public redirect in every registry that claims it, and in one
    /// at least. A registry that cannot be read keeps the strict faces.
    fn redirects(&self, name: &str) -> bool {
        let mut claimed = false;
        for file in &self.registries {
            let Some(registry) = self.registry(file) else {
                return false;
            };
            match registry.lookup(name) {
                None => {}
                Some(ns) if ns.public && matches!(ns.strategy, Strategy::Redirect { .. }) => {
                    claimed = true;
                }
                Some(_) => return false,
            }
        }
        claimed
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

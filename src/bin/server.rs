//! `ikigai-name-server` — the standalone resolver.
//!
//! A host, in the ikigai sense: it binds concrete endpoints into a kernel and
//! puts an HTTP face on it. The library knows nothing about files, ports or
//! HTTP; all of that is decided here, which is why the same module can be
//! embedded in a larger host without dragging any of it along.
//!
//! ## The Cargo feature list is the module manifest
//!
//! This binary links `ikigai-name`, `ikigai-fs`, `ikigai-sparql`, `ikigai-web`
//! and `ikigai-ui` (for its vendored htmx) — and nothing else. There is no calendar, no exec, no secrets
//! module compiled in, so a flaw in one cannot be reached from here. That is
//! linkage-gating rather than config-gating: what this process cannot do is a
//! property of how it was built, not of a file someone might edit. The `git`
//! feature is one addition, and it is a different build (see below). The `history`
//! feature is the other: it links `ikigai-repo` for `--history git`, the only exec in
//! the server, held by a kernel no request reaches except through
//! `urn:name:history-source` (see `server/history.rs`).
//!
//! ## The public surface is two routes, and the page's two assets
//!
//! ```text
//! /-/style       → urn:name:style      the documentation page's stylesheet
//! /-/htmx        → urn:iki:ui:htmx     the vendored htmx it loads
//! /{ns}          → urn:name:doc:{ns}
//! /{ns}/{doc}    → urn:name:doc:{ns}/{doc}
//! /{ns}/{a}/{b}… → urn:name:doc:{ns}/{a}/{b}…    to MAX_SEGMENTS segments
//! ```
//!
//! The asset routes come first and begin with `-`, which no namespace can hold
//! (a prefix cannot begin with `-`), so they never shadow a document. The
//! page's term links and theme form are relative to the page itself, so they
//! reach the namespace document it was served from and need no route of their
//! own (ledger #2737).
//!
//! Served `routes_only`, so a path not listed 404s before it can reach a
//! resource. Administration is deliberately absent from the HTTP surface: claim
//! and retire are Sinks reached over a local or authenticated transport, not
//! from the open internet.
//!
//! The trailing `{path}` in `urn:name:doc:{path}` captures the remainder of the
//! IRI including slashes, which is what lets an HTTP path become a resource
//! identity rather than a query parameter — `rm:Weapon` is
//! `https://iriref.org/resmud/core#Weapon`, and the resolver has to be reachable
//! at exactly that path.
//!
//! ## Counting names, if asked to
//!
//! With `--count-names`, each name resolved is counted per namespace and month
//! ([`ikigai_name::stat`]), in `seen/` beside the registry, or in each tenant's
//! `seen/` so that a split still copies its counts. A background task holds the only
//! write scope in this process, on that directory alone, and no request holds it. The
//! counts are not routed: their reader is an administrator, and this server has no
//! authenticated transport, the same reason administration is absent.
//!
//! ## Repositories, if asked to, and if built to
//!
//! With the `git` feature and `--git`, a namespace can be served from a file in a git
//! repository ([`ikigai_name::git`]): an HTTP client, the secret store and the validator
//! are then linked, the last good copies live in `git/` beside the registry, and a
//! background timer and a signed `POST` to `/-/git/{prefix}` are the only things holding
//! a write scope, on that directory alone. A request still reads, and nothing else. A
//! binary built without the feature cannot do any of this, whatever it is told.
//!
//! ## Tenants, by `Host`
//!
//! With `--tenant HOST` (repeated), each host is a separate set of identifiers,
//! held in `--root/HOST` exactly as a single-tenant `--root` holds them: its own
//! `registry.json`, and its own documents named relative to that directory.
//! Moving a tenant to its own machine is therefore a copy of the directory and a
//! DNS change, with nothing in it rewritten.
//!
//! The `Host` header picks the tenant and nothing else does: not a query argument,
//! and not `X-Forwarded-Host`, which a client can write. A proxy in front must
//! pass `Host` through. A host that is not a tenant is refused before a route is
//! matched. The tenant is minted into the request's capability
//! ([`ikigai_name::tenant`]), which is what partitions the kernel's cache, and the
//! capability's file scope covers that tenant's directory alone.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ikigai_core::{
    ActionSpec, ArgRef, ArgSpec, AsyncFnEndpoint, Body, Capability, Description, Endpoint,
    EndpointSpace, Error, Exact, Invocation, InvokeFuture, Iri, Kernel, Representation, Request,
    Result, SystemClock, UriTemplate, Verb,
};
use ikigai_fs::FileEndpoint;
use ikigai_name::docs::{HTMX_PATH, STYLE_IRI, STYLE_PATH};
use ikigai_name::tenant::{normalize_host, tenant_of, tenant_scope};
use ikigai_name::{CAP_FLUSH, FLUSH_IRI, REGISTRY_IRI, SEEN_TEMPLATE};
use ikigai_web::{
    fixed_cap, AdmitFn, Answering, CapFn, EdgeConfig, HttpRequest, Refusal, Route, RouteTable,
};

#[path = "server/domains.rs"]
mod domains;
#[cfg(feature = "git")]
#[path = "server/git.rs"]
mod git;
#[cfg(feature = "history")]
#[path = "server/history.rs"]
mod history;
#[path = "server/redirect_faces.rs"]
mod redirect_faces;
#[cfg(feature = "git")]
#[path = "server/target_health.rs"]
mod target_health;

/// What this host was told to do. Flags and a config root only — no environment
/// variables, which are the banned third channel.
struct Options {
    listen: SocketAddr,
    root: PathBuf,
    registry: String,
    cache_files: bool,
    check: bool,
    report: Option<String>,
    report_as: String,
    tenants: Vec<String>,
    count_names: bool,
    flush_every: Option<u64>,
    #[cfg_attr(not(feature = "git"), allow(dead_code))]
    target_health_every: Option<u64>,
    #[cfg_attr(not(feature = "git"), allow(dead_code))]
    target_health_net: Vec<String>,
    git: bool,
    /// The domain set file under `--root`, if `--domains` named one.
    domains: Option<String>,
    /// Where the certificate permission answers, if `--ask-listen` named it.
    ask_listen: Option<SocketAddr>,
    /// The history source kind `--history` named, if any; spelled as given, and read
    /// only by a build with the `history` feature.
    #[cfg_attr(not(feature = "history"), allow(dead_code))]
    history: Option<String>,
    #[cfg_attr(not(feature = "git"), allow(dead_code))]
    git_every: Option<u64>,
    #[cfg_attr(not(feature = "git"), allow(dead_code))]
    secrets: Option<PathBuf>,
    #[cfg_attr(not(feature = "git"), allow(dead_code))]
    git_forges: Vec<String>,
}

/// How often repositories are read if no webhook says to, when `--git` is on.
#[cfg(feature = "git")]
const GIT_EVERY_SECONDS: u64 = 900;

/// How often names go to disk by default, which is also the most a crash can lose.
const FLUSH_EVERY_SECONDS: u64 = 60;

fn usage() -> ! {
    eprintln!(
        "ikigai-name-server — resolve curated IRIs\n\n\
         USAGE:\n  \
           ikigai-name-server [--listen ADDR] [--root DIR] [--registry NAME] [--tenant HOST]...\n\n\
         OPTIONS:\n  \
           --listen ADDR    address to bind (default 127.0.0.1:8080)\n  \
           --root DIR       directory urn:file:* resolves within (default .)\n  \
           --registry NAME  the registry file within --root (default registry.json)\n  \
           --report MONTH   print stored monthly counts, then exit without listening or writing\n  \
           --as TYPE        report as text/plain (default) or text/turtle\n  \
           --check          validate the registry and read its hosted documents, then exit;\n                   \
                            opens no port and writes nothing\n  \
           --cache-files    cache file reads; correct only if every change to\n                   \
                            --root is followed by a restart (a deploy is; an\n                   \
                            editor is not)\n  \
           --tenant HOST    answer for HOST from the directory --root/HOST, and\n                   \
                            refuse any host not named; repeat for each host\n                   \
                            (default: one set of namespaces in --root, for any host)\n  \
           --domains FILE   also answer for each live domain in FILE, a domain set under\n                   \
                            --root, from --root/HOST; read every 2s, so a domain\n                   \
                            becomes live or is suspended without a restart\n  \
           --ask-listen ADDR\n                   \
                            with --domains, answer a TLS proxy's certificate question,\n                   \
                            GET /certificate?domain=HOST, on this loopback address\n  \
           --count-names    count the distinct names each namespace resolves per\n                   \
                            month, in seen/ under --root or each tenant's directory\n  \
           --flush-every SECONDS\n                   \
                            with --count-names, how often to store them (default 60)\n  \
           --target-health-every SECONDS\n                   \
                            check redirect target bases at startup and this often\n                   \
                            (needs a build with the git feature)\n  \
           --target-health-net HOST\n                   \
                            allow checks to this host; repeat for each host\n  \
           --git            serve namespaces from git repositories, with their last\n                   \
                            good copies in git/ under --root or each tenant's\n                   \
                            directory (needs a build with the git feature)\n  \
           --git-every SECONDS\n                   \
                            with --git, how often to read them if no webhook says\n                   \
                            to (default 900)\n  \
           --secrets DIR    with --git, a directory holding the tokens and webhook\n                   \
                            keys, outside --root (default: the system's secret store)\n  \
           --git-forge HOST=KIND[@API]\n                   \
                            with --git, read repositories on HOST too; KIND is github,\n                   \
                            gitlab or forgejo, and API is where its API is; repeatable\n  \
           --history KIND   answer as-of from this kind of history source; KIND is git:\n                   \
                            --root, or each tenant's directory, must be the top of\n                   \
                            its own git repository (needs a build with the history\n                   \
                            feature, on Unix; default: none, and as-of is refused\n                   \
                            with 501)\n"
    );
    std::process::exit(2)
}

fn options() -> Options {
    let mut listen = "127.0.0.1:8080".to_string();
    let mut root = PathBuf::from(".");
    let mut registry = "registry.json".to_string();
    let mut cache_files = false;
    let mut check = false;
    let mut report = None;
    let mut report_as = "text/plain".to_string();
    let mut tenants = Vec::new();
    let mut count_names = false;
    let mut flush_every = None;
    let mut target_health_every = None;
    let mut target_health_net = Vec::new();
    let mut git = false;
    let mut git_every = None;
    let mut secrets = None;
    let mut git_forges = Vec::new();
    let mut history = None;
    let mut domains = None;
    let mut ask_listen = None;

    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        // A missing value is a hard stop rather than a silent default: an
        // operator who typed `--listen` meant to set it, and quietly binding
        // somewhere else is worse than refusing to start.
        let mut value = || args.next().unwrap_or_else(|| usage());
        match flag.as_str() {
            "--listen" => listen = value(),
            "--root" => root = PathBuf::from(value()),
            "--registry" => registry = value(),
            "--cache-files" => cache_files = true,
            "--check" => check = true,
            "--report" => report = Some(value()),
            "--as" => report_as = value(),
            "--tenant" => tenants.push(value()),
            "--count-names" => count_names = true,
            "--flush-every" => {
                let seconds = value();
                match seconds.parse() {
                    Ok(seconds) if seconds > 0 => flush_every = Some(seconds),
                    _ => {
                        eprintln!(
                            "ikigai-name-server: --flush-every `{seconds}` is not a whole number \
                             of seconds above zero"
                        );
                        std::process::exit(2)
                    }
                }
            }
            "--target-health-every" => {
                let seconds = value();
                match seconds.parse() {
                    Ok(seconds) if seconds > 0 => target_health_every = Some(seconds),
                    _ => {
                        eprintln!("ikigai-name-server: --target-health-every `{seconds}` is not a whole number of seconds above zero");
                        std::process::exit(2)
                    }
                }
            }
            "--target-health-net" => {
                let host = value();
                let Some(host) = (!host.contains(':'))
                    .then(|| ikigai_name::tenant::normalize_host(&host))
                    .flatten()
                else {
                    eprintln!("ikigai-name-server: --target-health-net needs a DNS host or IPv4 address without a port");
                    std::process::exit(2)
                };
                target_health_net.push(host);
            }
            "--git" => git = true,
            "--git-every" => {
                let seconds = value();
                match seconds.parse() {
                    Ok(seconds) if seconds > 0 => git_every = Some(seconds),
                    _ => {
                        eprintln!(
                            "ikigai-name-server: --git-every `{seconds}` is not a whole number \
                             of seconds above zero"
                        );
                        std::process::exit(2)
                    }
                }
            }
            "--secrets" => secrets = Some(PathBuf::from(value())),
            "--git-forge" => git_forges.push(value()),
            "--history" => history = Some(value()),
            "--domains" => domains = Some(value()),
            "--ask-listen" => {
                let addr = value();
                match addr.parse() {
                    Ok(addr) => ask_listen = Some(addr),
                    Err(e) => {
                        eprintln!(
                            "ikigai-name-server: --ask-listen `{addr}` is not an address: {e}"
                        );
                        std::process::exit(2)
                    }
                }
            }
            "-h" | "--help" => usage(),
            other => {
                eprintln!("ikigai-name-server: unknown option `{other}`");
                usage()
            }
        }
    }

    if (check && report.is_some()) || (report.is_none() && report_as != "text/plain") {
        eprintln!("ikigai-name-server: use --report MONTH with --as, and separately from --check");
        std::process::exit(2)
    }
    let listen = listen.parse().unwrap_or_else(|e| {
        eprintln!("ikigai-name-server: `{listen}` is not an address: {e}");
        std::process::exit(2)
    });
    if flush_every.is_some() && !count_names {
        eprintln!("ikigai-name-server: --flush-every needs --count-names");
        std::process::exit(2)
    }
    if !git && (git_every.is_some() || secrets.is_some() || !git_forges.is_empty()) {
        eprintln!("ikigai-name-server: --git-every, --secrets and --git-forge need --git");
        std::process::exit(2)
    }
    if target_health_every.is_some() != !target_health_net.is_empty() {
        eprintln!("ikigai-name-server: --target-health-every and --target-health-net HOST are needed together");
        std::process::exit(2)
    }
    if target_health_every.is_some() && !cfg!(feature = "git") {
        eprintln!("ikigai-name-server: target health checks need a build with the git feature, which links the outbound HTTP client");
        std::process::exit(2)
    }
    if git && !cfg!(feature = "git") {
        eprintln!(
            "ikigai-name-server: --git needs a build with the git feature, and this one links \
             no HTTP client and no secret store; rebuild with --features git"
        );
        std::process::exit(2)
    }
    if let Some(kind) = &history {
        if !matches!(kind.as_str(), "git") {
            eprintln!(
                "ikigai-name-server: --history `{kind}` is not a kind of history source; \
                 the kinds are: git"
            );
            std::process::exit(2)
        }
        if !cfg!(feature = "history") {
            eprintln!(
                "ikigai-name-server: --history needs a build with the history feature, and \
                 this one links no git; rebuild with --features history"
            );
            std::process::exit(2)
        }
    }
    if ask_listen.is_some() && domains.is_none() {
        eprintln!(
            "ikigai-name-server: --ask-listen needs --domains: it answers for the domain set"
        );
        std::process::exit(2)
    }
    if domains.is_some() {
        let with = [
            (check, "--check"),
            (report.is_some(), "--report"),
            (git, "--git"),
            (history.is_some(), "--history"),
            (target_health_every.is_some(), "--target-health-every"),
        ];
        if let Some((_, flag)) = with.iter().find(|(on, _)| *on) {
            eprintln!(
                "ikigai-name-server: --domains does not combine with {flag} yet, which reads \
                 each tenant once at startup; name the hosts with --tenant instead"
            );
            std::process::exit(2)
        }
    }
    Options {
        listen,
        domains,
        ask_listen,
        root,
        registry,
        cache_files,
        check,
        report,
        report_as,
        tenants,
        count_names,
        flush_every,
        target_health_every,
        target_health_net,
        git,
        git_every,
        secrets,
        git_forges,
        history,
    }
}

/// `urn:file:*` for a server with tenants: the same path means a different file
/// for each, because each tenant's files are jailed to its own directory. A
/// request naming no tenant reads nothing.
struct TenantFiles {
    served: domains::Shared,
}

impl TenantFiles {
    fn jail(&self, inv: &Invocation<'_>) -> Result<Arc<FileEndpoint>> {
        let served = domains::snapshot(&self.served);
        tenant_of(inv.capability)
            .and_then(|tenant| served.hosts.get(tenant))
            .map(|host| host.jail.clone())
            .ok_or_else(|| {
                Error::Denied(
                    format!(
                        "name: {} is read only on behalf of a tenant",
                        inv.request.target.as_str()
                    )
                    .into(),
                )
            })
    }
}

#[async_trait]
impl Endpoint for TenantFiles {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        self.jail(inv)?.invoke(inv).await
    }

    async fn invoke_body(&self, inv: &Invocation<'_>) -> Result<Representation<Body>> {
        self.jail(inv)?.invoke_body(inv).await
    }

    fn name(&self) -> &str {
        "tenant-files"
    }

    fn describe(&self) -> Description {
        match domains::snapshot(&self.served).hosts.values().next() {
            Some(host) => host.jail.describe(),
            None => Description::new("tenant-files"),
        }
    }
}

/// Each tenant's directory, canonicalized once for its jail and its ACL (see the
/// note in `main`). A bad name, a repeat, a missing directory, or two tenants
/// sharing files stops the server rather than serving something else: tenants
/// that can read each other's files are not separate.
fn tenant_dirs(root: &std::path::Path, names: &[String]) -> BTreeMap<String, PathBuf> {
    let refuse = |why: String| -> ! {
        eprintln!("ikigai-name-server: {why}");
        std::process::exit(2)
    };
    let mut dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    for name in names {
        let host = match normalize_host(name) {
            Some(host) if host == *name => host,
            _ => refuse(format!(
                "--tenant `{name}` is not a lowercase host name with no port, like iriref.org"
            )),
        };
        if dirs.contains_key(&host) {
            refuse(format!("--tenant {host} is named twice"));
        }
        let wanted = root.join(&host);
        let dir = wanted.canonicalize().unwrap_or_else(|e| {
            refuse(format!(
                "cannot resolve the directory for tenant {host}, {}: {e}",
                wanted.display()
            ))
        });
        if let Some((other, _)) = dirs
            .iter()
            .find(|(_, held)| dir.starts_with(held) || held.starts_with(&dir))
        {
            refuse(format!(
                "tenants {other} and {host} share files; give each its own directory"
            ));
        }
        dirs.insert(host, dir);
    }
    dirs
}

/// The tenant a request's `Host` names, if it carries exactly one that parses.
/// A request with two is a request two hosts could read differently.
fn request_host(req: &HttpRequest) -> Option<String> {
    let mut hosts = req.headers.iter().filter(|(name, _)| name == "host");
    let host = hosts.next()?;
    if hosts.next().is_some() {
        return None;
    }
    normalize_host(&host.1)
}

/// Refuse a request for a host this server does not answer for, before a route
/// is matched, so `OPTIONS` and `?description` disclose nothing to it either.
fn admit_tenants(served: domains::Shared) -> AdmitFn {
    Arc::new(move |req| match request_host(req) {
        Some(host) if domains::snapshot(&served).hosts.contains_key(&host) => None,
        Some(host) => Some(Refusal {
            status: 421,
            reason: format!("name: this server does not answer for {host:?}"),
        }),
        None => Some(Refusal {
            status: 400,
            reason: "name: this request needs exactly one Host header naming a host".to_string(),
        }),
    })
}

/// How `--git` was told to read repositories, or a refusal to start.
#[cfg(feature = "git")]
fn git_host(options: &Options, root: &std::path::Path, tenanted: bool) -> git::GitHost {
    let refuse = |why: String| -> ! {
        eprintln!("ikigai-name-server: {why}");
        std::process::exit(2)
    };
    let mut forges = ikigai_name::git::known_forges();
    for text in &options.git_forges {
        match git::parse_forge(text) {
            Some(forge) => forges.push(forge),
            None => refuse(format!(
                "--git-forge `{text}` is not HOST=KIND or HOST=KIND@API, with KIND one of \
                 github, gitlab or forgejo"
            )),
        }
    }
    let secrets: Arc<dyn ikigai_secret::Backend> = match &options.secrets {
        Some(dir) => {
            if let Err(e) = std::fs::create_dir_all(dir) {
                refuse(format!("cannot make --secrets {}: {e}", dir.display()));
            }
            let dir = dir.canonicalize().unwrap_or_else(|e| {
                refuse(format!("cannot resolve --secrets {}: {e}", dir.display()))
            });
            if let Err(why) = git::check_secrets_outside(root, &dir) {
                refuse(why);
            }
            Arc::new(ikigai_secret::FileBackend::new(dir))
        }
        None => ikigai_secret::default_backend(),
    };
    git::GitHost {
        forges,
        secrets,
        tenanted,
    }
}

/// Admit what the tenants admit, and of the webhook's path only a signed push.
#[cfg(feature = "git")]
fn admit_pushes(host: Arc<git::GitHost>, tenants: Option<AdmitFn>) -> AdmitFn {
    Arc::new(move |req| {
        tenants
            .as_ref()
            .and_then(|admit| admit(req))
            .or_else(|| host.admit(req))
    })
}

/// The capability for a request: its tenant, and reading that tenant's directory.
/// Anything else gets no authority at all, should it ever pass admission.
fn tenant_caps(served: domains::Shared) -> CapFn {
    Arc::new(move |req| {
        let scopes = request_host(req).and_then(|host| {
            domains::snapshot(&served)
                .hosts
                .get(&host)
                .map(|host| host.scopes.clone())
        });
        Capability::scoped(scopes.unwrap_or_default())
    })
}

/// Bind `urn:name:registry-source` onto a file, by resolving it through the
/// kernel rather than reading it here.
///
/// Going through `urn:file:*` is what makes an edit take effect without a
/// restart: the read carries the file's golden thread, so writing the registry
/// cuts it and every derived answer recomputes. Reading it with `std::fs` would
/// work exactly once per process lifetime.
pub(crate) fn registry_alias(name: String) -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("registry-source", move |inv: &Invocation<'_>| {
        let target = format!("urn:file:{name}");
        Box::pin(async move {
            let iri = Iri::parse(&target).map_err(|e| Error::Endpoint(format!("name: {e}")))?;
            inv.source(&iri).await
        }) as InvokeFuture<'_>
    })
    .with_description(
        Description::new("registry-source")
            .title("The registry file")
            .verb(Verb::Source)
            .output("application/json"),
    )
}

/// A prefix as part of a file's name, flat though it can hold `/`. Everything but letters,
/// digits, `-` and `_` is written `~XX`, so a prefix cannot climb out or reach another's file.
fn file_part(prefix: &str) -> String {
    let mut name = String::new();
    for byte in prefix.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("~{byte:02X}"));
        }
    }
    name
}

/// The file behind a store key: active names under `seen/`, other partitions
/// under `seen/partitions/`.
fn seen_file(key: &str) -> Option<String> {
    // `-` cannot begin a namespace. Partition files therefore cannot collide
    // with any active-name file, even if a prefix contains partition delimiters.
    let (dir, key) = match key.strip_prefix("-stat:") {
        Some(key) => ("seen/partitions", key),
        None => (SEEN_DIR, key),
    };
    let (prefix, period) = match key.split_once(":period:") {
        Some((prefix, period)) => (prefix, period),
        None => (key, "periods"),
    };
    if prefix.is_empty()
        || !period
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some(format!(
        "urn:file:{dir}/{}.{period}.json",
        file_part(prefix)
    ))
}

const SEEN_DIR: &str = "seen";

/// Bind the seen sets onto files, through the kernel, as the registry is.
///
/// The compare and the replace are two steps, which the store's contract allows only
/// because this process has one writer: the flush task runs one flush at a time. Two
/// processes must not count into one directory.
fn seen_files() -> AsyncFnEndpoint {
    AsyncFnEndpoint::new("seen-source", |inv: &Invocation<'_>| -> InvokeFuture<'_> {
        Box::pin(async move {
            let key = inv
                .bindings
                .get("key")
                .ok_or_else(|| Error::MissingArgument("key".into()))?;
            let file = seen_file(key).ok_or_else(|| Error::InvalidArgument {
                name: "key".into(),
                detail: format!("{key:?} names no set of names"),
            })?;
            let iri = Iri::parse(&file).map_err(|e| Error::Endpoint(format!("name: {e}")))?;
            if inv.request.verb != Verb::Sink {
                return inv.source(&iri).await;
            }
            let expected = inv.optional_str("if-match")?;
            let current = match inv.source(&iri).await {
                Ok(current) => Some(current.content_id().to_string()),
                Err(Error::NotFound(_)) => None,
                Err(e) => return Err(e),
            };
            if current.as_deref() != expected {
                return Err(Error::Conflict(format!(
                    "name: {file} changed since it was read; read it again"
                )));
            }
            let content = inv.inline_arg("content")?.to_vec();
            inv.issue(Request::new(Verb::Sink, iri).with_arg("content", ArgRef::Inline(content)))
                .await
        })
    })
    .with_description(
        Description::new("seen-source")
            .title("The names a namespace resolved, in files")
            .action(
                ActionSpec::new(Verb::Source)
                    .summary("read a stored set")
                    .requires("urn:cap:fs:read:*")
                    .input(ArgSpec::new("key").summary("the set").binding())
                    .output("application/json"),
            )
            .action(
                ActionSpec::new(Verb::Sink)
                    .summary("conditionally replace a stored set")
                    .requires("urn:cap:fs:write:*")
                    .input(ArgSpec::new("key").summary("the set").binding())
                    .input(ArgSpec::new("content").summary("the whole set, as JSON"))
                    .input(
                        ArgSpec::new("if-match")
                            .summary("the content ID being replaced; absent means none exists")
                            .optional(),
                    ),
            ),
    )
}

/// The capability that flushes into `dir`'s `seen/`, which the first write makes: the
/// only write scope in this process.
fn flush_capability(dir: &std::path::Path, tenant: Option<&str>) -> Capability {
    let mut scopes = vec![
        CAP_FLUSH.to_string(),
        format!("urn:cap:fs:read:{}", dir.display()),
        format!("urn:cap:fs:write:{}", dir.join(SEEN_DIR).display()),
    ];
    scopes.extend(tenant.and_then(tenant_scope));
    Capability::scoped(scopes)
}

/// Store the buffered names on a timer, for as long as the server runs. A failure is
/// logged and the names stay buffered for the next tick; no request ever waits on this.
/// The capabilities are read on each tick, so a domain `--domains` adds is counted.
fn spawn_flushes(
    kernel: Arc<Kernel>,
    capabilities: impl Fn() -> Vec<Capability> + Send + 'static,
    every: Duration,
) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(every);
        loop {
            ticks.tick().await;
            for capability in capabilities() {
                flush_now(&kernel, &capability).await;
            }
        }
    });
}

/// Store the names buffered under `capability` now, logging what is not stored.
async fn flush_now(kernel: &Kernel, capability: &Capability) {
    let target = Iri::parse(FLUSH_IRI).expect("FLUSH_IRI is a valid IRI");
    let request = Request::new(Verb::Sink, target);
    match kernel.issue(request, capability).await {
        Ok(answer) => {
            if !answer.bytes.ends_with(b"dropped: 0\n") {
                eprint!(
                    "ikigai-name-server: {}",
                    String::from_utf8_lossy(&answer.bytes)
                );
            }
        }
        Err(e) => eprintln!("ikigai-name-server: {e}"),
    }
}

/// The most path segments a name is served at over HTTP; a longer path is a 404.
const MAX_SEGMENTS: usize = 16;

fn routes(with_git: bool) -> RouteTable {
    let route = |pattern: &str, iri: &str| Route {
        pattern: pattern.to_string(),
        iri_template: iri.to_string(),
        redirect: None,
        cap: None,
        cors: None,
        csp: None,
    };
    // Most specific first: first match wins. The page's assets, at paths no
    // namespace can claim (see the module docs).
    let mut table = vec![
        route(STYLE_PATH, STYLE_IRI),
        route(HTMX_PATH, "urn:iki:ui:htmx"),
    ];
    // A repository's push webhook, under the same `-`. Admission has refused anything
    // here but a signed POST by the time a route is matched.
    if with_git {
        table.push(route(
            "/-/git/{ns}/{doc}",
            "urn:name:git-refresh:{ns}/{doc}",
        ));
        table.push(route("/-/git/{ns}", "urn:name:git-refresh:{ns}"));
    }
    // A name's resolution, as data, for a resolver delegating to this one. Raw, like
    // the document routes below: the variable IS a name, `:` and all.
    table.push(route(
        "/-/resolution/iri/{+iri}/{+rest}",
        "urn:name:resolution:iri:{+iri}/{+rest}",
    ));
    table.push(route(
        "/-/resolution/iri/{+iri}",
        "urn:name:resolution:iri:{+iri}",
    ));
    // Raw, so `/urn:urnid:acme:thing` reaches the document face as the IRI it is:
    // a strict variable refuses `:`. Every value is only a name the registry is asked
    // about, and `%2F` decodes to the `/` the longer routes would have joined. A route
    // variable takes one segment, so there is a route per depth, each matching its own.
    for depth in 1..=MAX_SEGMENTS {
        let path: Vec<String> = (1..=depth).map(|n| format!("{{+s{n}}}")).collect();
        let path = path.join("/");
        table.push(route(&format!("/{path}"), &format!("urn:name:doc:{path}")));
    }
    RouteTable::new(table)
}

/// Validate through the same registry face as serving, then read every hosted or
/// mirrored source and every redirect's table, including private namespaces. Only the file read capability
/// is granted: no owner, write, network, secret, timer or listener is needed.
async fn check_site(dir: &std::path::Path, registry: &str, tenant: Option<&str>) -> Result<()> {
    let names = EndpointSpace::new()
        .bind(
            Exact::new(REGISTRY_IRI),
            registry_alias(registry.to_string()),
        )
        .bind(
            Exact::new("urn:name:registry"),
            ikigai_name::registry_endpoint(),
        );
    let kernel = Kernel::new(Arc::new(ikigai_core::Fallback::new(vec![
        Arc::new(names),
        Arc::new(ikigai_fs::space(dir)),
    ])));
    let mut scopes = vec![format!("urn:cap:fs:read:{}", dir.display())];
    scopes.extend(tenant.and_then(tenant_scope));
    let capability = Capability::scoped(scopes);
    let request = Request::new(
        Verb::Source,
        Iri::parse("urn:name:registry").expect("a valid IRI"),
    );
    // This face calls the loader before returning anything. Keep its refusal
    // intact, including the namespace and rule, rather than summarize it here.
    let loaded = kernel.issue(request, &capability).await?;
    let registry = ikigai_name::registry::Registry::cached(&loaded.bytes)
        .map_err(|e| Error::Endpoint(format!("name: {e}")))?;
    for namespace in &registry.namespaces {
        let source = match &namespace.strategy {
            ikigai_name::registry::Strategy::Hosted { source, .. } => source,
            ikigai_name::registry::Strategy::Mirror { origin } => origin,
            ikigai_name::registry::Strategy::Redirect {
                table: Some(table), ..
            } => {
                check_table(&kernel, &capability, &registry, namespace, table).await?;
                continue;
            }
            _ => continue,
        };
        let prefix = &namespace.prefix;
        let iri = Iri::parse(source).map_err(|e| {
            Error::Endpoint(format!("name: {prefix:?} has a bad source {source:?}: {e}"))
        })?;
        let stored = kernel
            .issue(Request::new(Verb::Source, iri), &capability)
            .await
            .map_err(|e| {
                Error::Endpoint(format!(
                    "name: {prefix:?} cannot read its document {source:?}: {e}"
                ))
            })?;
        // Like document(), the ceiling bounds the bytes served, after reading;
        // this does not parse Turtle, render HTML or fetch remote repositories.
        let ceiling = registry.limits.max_document_bytes;
        if stored.bytes.len() > ceiling {
            return Err(Error::Endpoint(format!(
                "name: {prefix:?} is {} bytes, over this host's {ceiling}-byte ceiling \
                 (raise limits.max_document_bytes in the registry)",
                stored.bytes.len()
            )));
        }
    }
    Ok(())
}

/// Read the table a redirect namespace names and hold it to what serving holds it to:
/// `limits.max_table_bytes` and every row. The refusal names the namespace, the table
/// and the row, as the owner and the log are told.
async fn check_table(
    kernel: &Kernel,
    capability: &Capability,
    registry: &ikigai_name::registry::Registry,
    namespace: &ikigai_name::registry::Namespace,
    table: &str,
) -> Result<()> {
    let refused =
        |why: String| Error::Endpoint(ikigai_name::table::refusal(&namespace.prefix, table, &why));
    let iri = Iri::parse(table).map_err(|e| refused(format!("its IRI is not one: {e}")))?;
    let stored = kernel
        .issue(Request::new(Verb::Source, iri), capability)
        .await
        .map_err(|e| refused(format!("it cannot be read: {e}")))?;
    ikigai_name::table::check(namespace, &stored.bytes, registry.limits.max_table_bytes)
        .map_err(refused)?;
    Ok(())
}

/// Build a read-only kernel: no clock, timers, HTTP clients or write scopes.
async fn report_site(
    dir: &std::path::Path,
    registry: &str,
    tenant: Option<&str>,
    period: &str,
    wanted: &str,
) -> Result<Vec<u8>> {
    let names = EndpointSpace::new()
        .bind(
            Exact::new(REGISTRY_IRI),
            registry_alias(registry.to_string()),
        )
        .bind(
            UriTemplate::parse(SEEN_TEMPLATE).expect("valid template"),
            seen_files(),
        )
        .bind(
            UriTemplate::parse(ikigai_name::stat::MONTHLY_REPORT_TEMPLATE).expect("valid template"),
            ikigai_name::stat::monthly_report(),
        );
    let kernel = Kernel::new(Arc::new(ikigai_core::Fallback::new(vec![
        Arc::new(names),
        Arc::new(ikigai_fs::space(dir)),
    ])));
    let mut scopes = vec![format!("urn:cap:fs:read:{}", dir.display())];
    scopes.extend(tenant.and_then(tenant_scope));
    // Held capabilities are exact grants, not wildcard grants. Read the registry
    // through the kernel first, then grant precisely its owners for the local report.
    let loaded = kernel
        .issue(
            Request::new(Verb::Source, Iri::parse(REGISTRY_IRI).expect("valid IRI")),
            &Capability::scoped(scopes.clone()),
        )
        .await?;
    let registry = ikigai_name::registry::Registry::cached(&loaded.bytes)
        .map_err(|e| Error::Endpoint(format!("name: {e}")))?;
    scopes.extend(
        registry
            .namespaces
            .iter()
            .map(|namespace| namespace.owner.clone()),
    );
    // The action's family floor also needs a grant for an empty registry.
    scopes.push("urn:cap:name:admin:report".to_string());
    let target = Iri::parse(format!("urn:name:monthly-report:period:{period}"))
        .map_err(|e| Error::Endpoint(format!("name: invalid report month {period:?}: {e}")))?;
    let request = Request::new(Verb::Source, target)
        .with_arg("as", ArgRef::Inline(wanted.as_bytes().to_vec()));
    Ok(kernel
        .issue(request, &Capability::scoped(scopes))
        .await?
        .bytes
        .to_vec())
}

fn main() -> std::io::Result<()> {
    let options = options();
    // Before the runtime, while this process has one thread: see `history::fix_git`.
    #[cfg(feature = "history")]
    if options.history.is_some() {
        history::fix_git();
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(options))
}

async fn run(options: Options) -> std::io::Result<()> {
    // ★ Canonicalise ONCE and use the result for both the jail and the ACL.
    //
    // They are two independent bounds on the same directory, and they only
    // agree if they are derived from one value: on macOS `/tmp` is a symlink to
    // `/private/tmp`, so passing the raw path to the jail and the resolved path
    // to the ACL denies every read while looking perfectly correct in the log.
    let root = options.root.canonicalize().unwrap_or_else(|e| {
        eprintln!(
            "ikigai-name-server: cannot resolve --root {}: {e}",
            options.root.display()
        );
        std::process::exit(2)
    });

    let tenants = tenant_dirs(&root, &options.tenants);
    if let Some(period) = &options.report {
        let sites = if tenants.is_empty() {
            vec![(None, &root)]
        } else {
            tenants
                .iter()
                .map(|(host, dir)| (Some(host.as_str()), dir))
                .collect()
        };
        let mut report = Vec::new();
        for (tenant, dir) in sites {
            match report_site(dir, &options.registry, tenant, period, &options.report_as).await {
                Ok(bytes) => report.extend(bytes),
                Err(e) => {
                    eprintln!(
                        "ikigai-name-server: tenant {:?}: {e}",
                        tenant.unwrap_or("default")
                    );
                    std::process::exit(1)
                }
            }
        }
        use std::io::Write;
        std::io::stdout().lock().write_all(&report)?;
        return Ok(());
    }
    if options.check {
        let sites = if tenants.is_empty() {
            vec![(None, &root)]
        } else {
            tenants
                .iter()
                .map(|(host, dir)| (Some(host.as_str()), dir))
                .collect()
        };
        for (tenant, dir) in sites {
            if let Err(e) = check_site(dir, &options.registry, tenant).await {
                match tenant {
                    Some(host) => eprintln!("ikigai-name-server: tenant {host}: {e}"),
                    None => eprintln!("ikigai-name-server: {e}"),
                }
                std::process::exit(1)
            }
        }
        return Ok(());
    }

    let tenanted = !tenants.is_empty() || options.domains.is_some();
    let served: domains::Shared = Arc::new(std::sync::RwLock::new(Arc::new(domains::Served {
        hosts: tenants
            .iter()
            .map(|(host, dir)| {
                (
                    host.clone(),
                    domains::host(host, dir.clone(), options.cache_files, 0),
                )
            })
            .collect(),
        ..domains::Served::default()
    })));
    let domain_file = options.domains.as_ref().map(|name| {
        let refuse = |why: String| -> ! {
            eprintln!("ikigai-name-server: {why}");
            std::process::exit(2)
        };
        let wanted = root.join(name);
        let file = wanted.canonicalize().unwrap_or_else(|e| {
            refuse(format!(
                "cannot resolve --domains {}: {e}; write a domain set there, even an empty \
                 one: {{\"domains\": []}}",
                wanted.display()
            ))
        });
        if !file.starts_with(&root) {
            refuse(format!(
                "--domains {name} is outside --root {}",
                root.display()
            ));
        }
        if let Some((host, _)) = tenants.iter().find(|(_, dir)| file.starts_with(dir)) {
            refuse(format!(
                "--domains {name} is inside the directory of tenant {host}, which would let \
                 it read the domain set; keep it outside every tenant's directory"
            ));
        }
        // Read by its canonical name under the root, whatever was written: `./x`, an
        // absolute path or a symlink all name the same file.
        let under = file
            .strip_prefix(&root)
            .expect("checked above")
            .to_string_lossy()
            .into_owned();
        if under.is_empty()
            || !under
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
        {
            refuse(format!(
                "--domains {name} resolves to {}, whose name this server cannot read; write \
                 --domains as a file under --root named with letters, digits, dots, dashes, \
                 underscores and slashes, like domains.json",
                file.display()
            ));
        }
        (file, under)
    });

    let mut names = ikigai_name::space().bind(
        Exact::new(REGISTRY_IRI),
        registry_alias(options.registry.clone()),
    );
    if options.count_names {
        names = names.bind(
            UriTemplate::parse(SEEN_TEMPLATE).expect("SEEN_TEMPLATE is a valid template"),
            seen_files(),
        );
    }
    #[cfg(feature = "history")]
    if options.history.is_some() {
        let sites: Vec<(Option<String>, PathBuf)> = if tenants.is_empty() {
            vec![(None, root.clone())]
        } else {
            tenants
                .iter()
                .map(|(host, dir)| (Some(host.clone()), dir.clone()))
                .collect()
        };
        // Refused here rather than on every as-of read: see `server/history.rs`.
        let refusal = history::not_unix().or_else(|| {
            sites
                .iter()
                .find_map(|(_, dir)| history::not_a_repository(dir))
        });
        if let Some(refusal) = refusal {
            eprintln!("ikigai-name-server: {refusal}");
            std::process::exit(2)
        }
        names = names.bind(
            Exact::new(ikigai_name::HISTORY_IRI),
            history::History::git(&sites, &options.registry),
        );
    }
    let as_of = if options.history.is_some() {
        ", as-of from history in git".to_string()
    } else {
        String::new()
    };
    #[cfg(feature = "git")]
    let git_host = options
        .git
        .then(|| git_host(&options, &root, !tenants.is_empty()));
    #[cfg(feature = "git")]
    if let Some(host) = &git_host {
        names = names
            .bind(
                Exact::new(ikigai_name::git::READ_IRI),
                ikigai_name::git::forge_reader_for(host.forges.clone()),
            )
            .bind(
                UriTemplate::parse(ikigai_name::git::STORE_TEMPLATE)
                    .expect("STORE_TEMPLATE is a valid template"),
                git::store_files(),
            );
    }

    // Order is the resolution order: the resolver's own names, then the engine
    // it queries through, the shared UI artifacts the page loads (compiled in:
    // nothing is bound at `urn:iki:ui:dir:`), then the filesystem the resolver
    // and the engine read from.
    // Whatever `Accept` asks, a redirect namespace answers its redirect: see
    // `server/redirect_faces.rs` (ledger #3774).
    if let Some((_, name)) = &domain_file {
        names = names
            .bind(
                Exact::new(ikigai_name::domain::DOMAIN_SOURCE_IRI),
                domains::source(root.clone(), name.clone()),
            )
            .bind(
                Exact::new(ikigai_name::domain::DOMAINS_IRI),
                ikigai_name::domain::list(),
            )
            .bind(
                UriTemplate::parse(ikigai_name::domain::DOMAIN_TEMPLATE)
                    .expect("DOMAIN_TEMPLATE is a valid template"),
                ikigai_name::domain::record(),
            );
    }
    // A request's own host chooses the registry: see `server/redirect_faces.rs`.
    let registries: redirect_faces::Registries = if tenanted {
        let served = served.clone();
        let registry = options.registry.clone();
        Arc::new(move |host: Option<&str>| {
            let served = domains::snapshot(&served);
            ikigai_name::registry::Registry::reserve_for_tenants(served.hosts.len());
            served.hosts.get(host?).map(|held| held.dir.join(&registry))
        })
    } else {
        let only = root.join(&options.registry);
        Arc::new(move |_: Option<&str>| Some(only.clone()))
    };
    let mut spaces: Vec<Arc<dyn ikigai_core::Space>> = vec![
        Arc::new(redirect_faces::RedirectFaces::new(
            Arc::new(names),
            registries,
        )),
        Arc::new(ikigai_sparql::space()),
        Arc::new(ikigai_ui::space()),
    ];
    #[cfg(feature = "git")]
    if options.target_health_every.is_some() {
        spaces.push(Arc::new(ikigai_name::target_health::space()));
    }
    #[cfg(feature = "git")]
    if git_host.is_some() || options.target_health_every.is_some() {
        let transport = git::Transport::new().unwrap_or_else(|e| {
            eprintln!("ikigai-name-server: cannot make an HTTP client: {e}");
            std::process::exit(2)
        });
        spaces.push(Arc::new(ikigai_http::space(Arc::new(transport))));
    }
    #[cfg(feature = "git")]
    if let Some(host) = &git_host {
        spaces.push(Arc::new(ikigai_secret::space(host.secrets.clone())));
        spaces.push(Arc::new(ikigai_shacl::space()));
    }
    spaces.push(
        // ★ File reads are uncacheable by DEFAULT, and that default is right.
        //
        // A golden thread is cut by a write THROUGH the kernel; a `git pull` or
        // an editor changes the bytes without one, so a cached entry would go
        // stale and stay stale. `--cache-files` opts in for the one deployment
        // shape where that cannot bite: a checkout that only changes as part of
        // a deploy, which restarts the process anyway. Without it every
        // documentation view re-reads the file and re-runs its SPARQL query —
        // correct, and considerably slower.
        Arc::new(if tenanted {
            EndpointSpace::new().bind(
                UriTemplate::parse(ikigai_fs::FILE_TEMPLATE)
                    .expect("FILE_TEMPLATE is a valid template"),
                TenantFiles {
                    served: served.clone(),
                },
            )
        } else if options.cache_files {
            ikigai_fs::cacheable_space(&root)
        } else {
            ikigai_fs::space(&root)
        }),
    );
    let space = ikigai_core::Fallback::new(spaces);
    // Counting and host-run target checks use the injected kernel clock.
    let kernel = Kernel::new(Arc::new(space));
    let kernel = Arc::new(
        if options.count_names || options.target_health_every.is_some() {
            kernel.with_clock(Arc::new(SystemClock))
        } else {
            kernel
        },
    );

    let mut config = EdgeConfig {
        // A path not in the table 404s before it reaches a resource, so the
        // route file is the whole public surface rather than a convenience over
        // one.
        routes_only: true,
        routes: routes(options.git),
        ..EdgeConfig::default()
    };

    // ★ Read, and only read, and only inside the root.
    //
    // A request arrives public, but resolving a namespace has to reach a file,
    // and a capability attenuates DOWN a call chain rather than growing — so
    // the ceiling has to be granted here. Two independent bounds keep that
    // honest: ikigai-fs jails every path under `root` whatever the capability
    // says, and this ACL grants read beneath that same root and nothing else.
    //
    // There is deliberately no WRITE scope on any request. `urn:name:claim` and
    // `urn:name:admin` are Sinks, so this process physically cannot perform
    // them however it is addressed — administration belongs on a local or
    // authenticated transport, not on the open internet. The one write scope
    // this process can hold is `--count-names`' flush task's, on `seen/` alone.
    //
    // With tenants, the same two bounds hold per request: each is jailed to its
    // own directory, and its capability reads that directory alone.
    let jailed = if !tenanted {
        root.display().to_string()
    } else {
        let mut hosts = tenants.keys().cloned().collect::<Vec<_>>();
        if let Some(name) = &options.domains {
            hosts.push(format!("the live domains in {name}"));
        }
        format!("{}/ for tenants {}", root.display(), hosts.join(", "))
    };
    let cap_fn = if !tenanted {
        fixed_cap(vec![format!("urn:cap:fs:read:{}", root.display())])
    } else {
        config.admit_fn = Some(admit_tenants(served.clone()));
        config.around_fn = Some(Arc::new(|req: &HttpRequest, answer: Answering<'_>| {
            Answering::new(redirect_faces::HOST.scope(request_host(req), answer))
        }));
        tenant_caps(served.clone())
    };
    let mut domain_note = String::new();
    if let Some((file, _)) = domain_file {
        domains::spawn(domains::Poll {
            kernel: Arc::clone(&kernel),
            shared: served.clone(),
            root: root.clone(),
            file,
            registry: options.registry.clone(),
            cache_files: options.cache_files,
            fixed: tenants.keys().cloned().collect(),
            count_names: options.count_names,
        });
        domain_note = format!(
            ", reading the domain set every {}s",
            domains::POLL.as_secs()
        );
        if let Some(addr) = options.ask_listen {
            let listener = domains::bind_permission(addr).await.unwrap_or_else(|why| {
                eprintln!("ikigai-name-server: {why}");
                std::process::exit(2)
            });
            // The address bound, not the one asked for: `:0` names a port the system picks.
            let bound = listener.local_addr().unwrap_or(addr);
            tokio::spawn(domains::serve_permission(listener, served.clone()));
            domain_note.push_str(&format!(", certificate permission on {bound}/certificate"));
        }
    }

    #[cfg(feature = "git")]
    let (cap_fn, repositories) = match git_host {
        None => (cap_fn, String::new()),
        Some(host) => {
            let host = Arc::new(host);
            config.admit_fn = Some(admit_pushes(host.clone(), config.admit_fn.take()));
            let sites = if tenants.is_empty() {
                vec![git::Site {
                    dir: root.clone(),
                    tenant: None,
                }]
            } else {
                tenants
                    .iter()
                    .map(|(tenant, dir)| git::Site {
                        dir: dir.clone(),
                        tenant: Some(tenant.clone()),
                    })
                    .collect()
            };
            let every = options.git_every.unwrap_or(GIT_EVERY_SECONDS);
            git::spawn_refreshes(
                Arc::clone(&kernel),
                host.clone(),
                sites,
                Duration::from_secs(every),
            );
            let dirs = tenants.clone();
            let root = root.clone();
            let ordinary = cap_fn;
            let with_pushes: CapFn = Arc::new(move |req| {
                let dir = if host.tenanted {
                    request_host(req).and_then(|tenant| dirs.get(&tenant))
                } else {
                    Some(&root)
                };
                dir.and_then(|dir| host.push_capability(req, dir))
                    .unwrap_or_else(|| ordinary(req))
            });
            (
                with_pushes,
                format!(", reading repositories every {every}s"),
            )
        }
    };
    #[cfg(not(feature = "git"))]
    let repositories = String::new();

    let access = match (options.count_names, options.git) {
        (true, true) => "read-only but for seen/ and git/",
        (true, false) => "read-only but for seen/",
        (false, true) => "read-only but for git/",
        (false, false) => "read-only",
    };
    let counting = if options.count_names {
        let every = options.flush_every.unwrap_or(FLUSH_EVERY_SECONDS);
        let served = served.clone();
        let root = root.clone();
        let capabilities = move || {
            if !tenanted {
                return vec![flush_capability(&root, None)];
            }
            domains::snapshot(&served)
                .hosts
                .iter()
                .map(|(host, held)| flush_capability(&held.dir, Some(host)))
                .collect()
        };
        spawn_flushes(
            Arc::clone(&kernel),
            capabilities,
            Duration::from_secs(every),
        );
        format!(", counting names every {every}s")
    } else {
        String::new()
    };

    #[cfg(feature = "git")]
    let target_checks = if let Some(every) = options.target_health_every {
        let capabilities = if tenants.is_empty() {
            vec![target_health::capability(
                &root,
                None,
                &options.target_health_net,
            )]
        } else {
            tenants
                .iter()
                .map(|(host, dir)| {
                    target_health::capability(dir, Some(host), &options.target_health_net)
                })
                .collect()
        };
        target_health::spawn(
            Arc::clone(&kernel),
            capabilities,
            Duration::from_secs(every),
        );
        format!(", checking redirect targets every {every}s")
    } else {
        String::new()
    };
    #[cfg(not(feature = "git"))]
    let target_checks = String::new();

    // Bind before saying so, and say the address bound: this line means the server is
    // ready, and with `--listen 127.0.0.1:0` it names the port the system picked.
    let listener = tokio::net::TcpListener::bind(options.listen).await?;
    eprintln!(
        "ikigai-name-server: {} → {} ({access}, jailed to {}, file cache {}{counting}{repositories}{target_checks}{as_of}{domain_note})",
        listener.local_addr()?,
        REGISTRY_IRI,
        jailed,
        if options.cache_files { "on" } else { "off" }
    );
    ikigai_web::serve_with_listener(kernel, cap_fn, listener, config).await
}

#[cfg(test)]
#[path = "server/store_tests.rs"]
mod store_tests;

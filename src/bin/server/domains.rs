//! The hosts this server answers for, and how `--domains` changes them while it runs
//! (ledger #5413).
//!
//! Everything that asks "is this host served, and from where?" (admission, a request's
//! capability, the tenant file jails and the redirect-faces overlay) reads one
//! [`Served`] snapshot from a [`Shared`] cell. `--tenant` hosts are in every snapshot.
//! With `--domains FILE`, a task reads `urn:name:domain` through the kernel every
//! [`POLL`] and swaps in a new snapshot when the set of `live` domains it can serve
//! changes. A request holds the snapshot it was admitted under only as long as one
//! lookup takes, and a swap is one pointer write, so the other domains keep answering.
//!
//! The file is read uncached whatever `--cache-files` says (the domain source has its
//! own file endpoint, never cacheable), so a change is noticed within [`POLL`] either
//! way. A domain admitted again after a suspension carries a new admission number in
//! its capability, which every kernel cache key holds, so with `--cache-files` on it
//! starts from an empty cache rather than from what it served before.
//!
//! A `live` domain is admitted only when its directory `--root/HOST` exists, shares no
//! files with another served host, and its registry loads. A domain that fails any of
//! these is logged and not served (its host stays a 421, and the certificate route
//! answers no), and is tried again on the next read.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use ikigai_core::{
    AsyncFnEndpoint, Capability, Description, EndpointSpace, Error, Exact, Invocation,
    InvokeFuture, Iri, Kernel, Request, Verb,
};
use ikigai_fs::FileEndpoint;
use ikigai_name::domain::{Domains, State, DOMAINS_IRI};
use ikigai_name::tenant::{normalize_host, tenant_of, tenant_scope};
use ikigai_name::REGISTRY_IRI;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How often the domain set is read.
pub const POLL: Duration = Duration::from_secs(2);

/// One host this server answers for.
pub struct Host {
    pub dir: PathBuf,
    pub jail: Arc<FileEndpoint>,
    /// The capability a request for this host is issued under.
    pub scopes: Vec<String>,
}

/// The hosts served now, and the domain set they were read from.
#[derive(Default)]
pub struct Served {
    pub hosts: BTreeMap<String, Host>,
    /// The last domain set accepted; empty without `--domains`.
    pub set: Domains,
    /// Why a `live` domain is not served, by host.
    pub refused: BTreeMap<String, String>,
}

pub type Shared = Arc<RwLock<Arc<Served>>>;

pub fn snapshot(shared: &Shared) -> Arc<Served> {
    shared.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A host's entry: its jail, and its read scope on its own directory alone.
pub fn host(name: &str, dir: PathBuf, cache_files: bool, admission: u64) -> Host {
    let jail = FileEndpoint::new(&dir);
    let jail = if cache_files { jail.cacheable() } else { jail };
    let mut scopes = vec![
        tenant_scope(name).expect("a normalized host is a host name"),
        format!("urn:cap:fs:read:{}", dir.display()),
    ];
    if admission > 0 {
        // Grants nothing; it only makes this admission's cache keys its own.
        scopes.push(format!("urn:cap:name:admission:{admission}"));
    }
    Host {
        dir,
        jail: Arc::new(jail),
        scopes,
    }
}

/// `urn:name:domain-source`: the file `--domains` names, read under `root` through a
/// file endpoint of its own that never caches. A request on behalf of a tenant is
/// refused: no domain reads the set.
pub fn source(root: PathBuf, file: String) -> AsyncFnEndpoint {
    let files = Arc::new(Kernel::new(Arc::new(ikigai_fs::space(&root))));
    let read = Capability::scoped([format!("urn:cap:fs:read:{}", root.display())]);
    AsyncFnEndpoint::new(
        "domain-source",
        move |inv: &Invocation<'_>| -> InvokeFuture<'_> {
            let files = files.clone();
            let read = read.clone();
            let target = format!("urn:file:{file}");
            Box::pin(async move {
                if tenant_of(inv.capability).is_some() {
                    return Err(Error::Denied(
                        "name: the domain set is not read on behalf of a domain".into(),
                    ));
                }
                let iri = Iri::parse(&target).map_err(|e| Error::Endpoint(format!("name: {e}")))?;
                files.issue(Request::new(Verb::Source, iri), &read).await
            })
        },
    )
    .with_description(
        Description::new("domain-source")
            .title("The domain set file")
            .verb(Verb::Source)
            .output("application/json"),
    )
}

/// Whether `dir`'s registry loads, read as serving reads it.
async fn registry_loads(dir: &Path, registry: &str, host: &str) -> Result<(), String> {
    let names = EndpointSpace::new()
        .bind(
            Exact::new(REGISTRY_IRI),
            crate::registry_alias(registry.to_string()),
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
    scopes.extend(tenant_scope(host));
    let request = Request::new(
        Verb::Source,
        Iri::parse("urn:name:registry").expect("a valid IRI"),
    );
    kernel
        .issue(request, &Capability::scoped(scopes))
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// What the poll needs to build a snapshot.
pub struct Poll {
    pub kernel: Arc<Kernel>,
    pub shared: Shared,
    pub root: PathBuf,
    /// The `--domains` file, canonical, which no domain's directory may hold.
    pub file: PathBuf,
    pub registry: String,
    pub cache_files: bool,
    /// The `--tenant` hosts, which every snapshot holds as they are.
    pub fixed: Vec<String>,
    /// Whether names are counted: a domain that stops being served is flushed first.
    pub count_names: bool,
}

/// Read the set every [`POLL`], for as long as the server runs.
pub fn spawn(poll: Poll) {
    tokio::spawn(async move {
        let mut admissions = 0u64;
        let mut said: HashMap<String, String> = HashMap::new();
        let mut accepted = false;
        let mut ticks = tokio::time::interval(POLL);
        loop {
            ticks.tick().await;
            poll.once(&mut admissions, &mut said, &mut accepted).await;
        }
    });
}

impl Poll {
    /// Log `line` under `key` only when it differs from what was last said there.
    fn say(said: &mut HashMap<String, String>, key: &str, line: String) {
        if said.get(key) != Some(&line) {
            eprintln!("ikigai-name-server: {line}");
            said.insert(key.to_string(), line);
        }
    }

    async fn once(
        &self,
        admissions: &mut u64,
        said: &mut HashMap<String, String>,
        accepted: &mut bool,
    ) {
        let started = Instant::now();
        let request = Request::new(Verb::Source, Iri::parse(DOMAINS_IRI).expect("a valid IRI"));
        let set = match self
            .kernel
            .issue(request, &Capability::scoped(Vec::<String>::new()))
            .await
            .map_err(|e| e.to_string())
            .and_then(|answer| Domains::parse(&answer.bytes))
        {
            Ok(set) => {
                said.remove("set");
                *accepted = true;
                set
            }
            Err(e) => {
                let line = if *accepted {
                    format!("the domain set was refused, so the last one accepted stays: {e}")
                } else {
                    format!(
                        "the domain set was refused, and none was accepted since this server \
                         started, so no domain in it is served (each answers 421) until it is \
                         fixed: {e}"
                    )
                };
                Self::say(said, "set", line);
                return;
            }
        };
        let current = snapshot(&self.shared);
        let mut hosts = BTreeMap::new();
        let mut refused = BTreeMap::new();
        let keep = |held: &Host| Host {
            dir: held.dir.clone(),
            jail: held.jail.clone(),
            scopes: held.scopes.clone(),
        };
        // Everything already served that stays first, whatever its name sorts as, so a
        // new domain is compared with every one of them and the one served wins.
        for name in &self.fixed {
            hosts.insert(name.clone(), keep(&current.hosts[name]));
        }
        for name in set.live() {
            if hosts.contains_key(name) {
                Self::say(
                    said,
                    name,
                    format!(
                        "domain {name} is served by --tenant, so its entry in the domain set \
                         is not used; drop one of the two"
                    ),
                );
                continue;
            }
            let Some(held) = current.hosts.get(name) else {
                continue;
            };
            // Suspended and live again between two reads (a new `since`), or its
            // directory gone: admitted afresh, or refused, below.
            if set.since(name) == current.set.since(name) && held.dir.is_dir() {
                hosts.insert(name.to_string(), keep(held));
            }
        }
        // Then the new ones, earliest `since` first, so after a restart the domain that
        // went live first wins as far as the set says.
        let mut new: Vec<&str> = set.live().filter(|n| !hosts.contains_key(*n)).collect();
        new.sort_by_key(|n| (set.since(n).unwrap_or_default().to_string(), n.to_string()));
        for name in new {
            match self.admit(name, &hosts).await {
                Ok(dir) => {
                    *admissions += 1;
                    Self::say(
                        said,
                        name,
                        format!("domain {name} is live, served from {}", dir.display()),
                    );
                    hosts.insert(
                        name.to_string(),
                        host(name, dir, self.cache_files, *admissions),
                    );
                }
                Err(why) => {
                    Self::say(
                        said,
                        name,
                        format!("domain {name} is live but cannot be served: {why}"),
                    );
                    refused.insert(name.to_string(), why);
                }
            }
        }
        for (name, held) in current.hosts.iter() {
            let gone = hosts
                .get(name)
                .is_none_or(|now| !Arc::ptr_eq(&now.jail, &held.jail));
            if !gone {
                continue;
            }
            if self.count_names {
                // Its counts in memory go to its own directory before it stops being
                // served; names it resolves after this flush and before the swap are lost.
                crate::flush_now(
                    &self.kernel,
                    &crate::flush_capability(&held.dir, Some(name)),
                )
                .await;
            }
            if hosts.contains_key(name) {
                continue;
            }
            let state = set
                .state(name)
                .map_or("not in the domain set", State::as_str);
            Self::say(
                said,
                name,
                format!("domain {name} is {state}, and is no longer served"),
            );
        }
        let unchanged = hosts.len() == current.hosts.len()
            && hosts.iter().all(|(name, now)| {
                current
                    .hosts
                    .get(name)
                    .is_some_and(|held| Arc::ptr_eq(&now.jail, &held.jail))
            })
            && set == current.set
            && refused == current.refused;
        if !unchanged {
            *self.shared.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(Served {
                hosts,
                set,
                refused,
            });
        }
        let took = started.elapsed();
        if took > POLL {
            eprintln!(
                "ikigai-name-server: reading the domain set took {}ms, longer than the {}s between reads",
                took.as_millis(),
                POLL.as_secs()
            );
        }
    }

    /// The directory a newly live domain is served from, or why it cannot be.
    async fn admit(&self, name: &str, others: &BTreeMap<String, Host>) -> Result<PathBuf, String> {
        let wanted = self.root.join(name);
        let dir = wanted
            .canonicalize()
            .map_err(|e| format!("cannot resolve its directory {}: {e}", wanted.display()))?;
        if self.file.starts_with(&dir) {
            return Err(format!(
                "its directory holds the domain set {}, which no domain may read",
                self.file.display()
            ));
        }
        if !dir.starts_with(&self.root) {
            return Err(format!(
                "its directory {} is outside --root {}; keep each domain's directory under it",
                dir.display(),
                self.root.display()
            ));
        }
        if let Some((other, _)) = others
            .iter()
            .find(|(_, held)| dir.starts_with(&held.dir) || held.dir.starts_with(&dir))
        {
            return Err(format!(
                "it shares files with {other}, which is served already; give each its own \
                 directory"
            ));
        }
        registry_loads(&dir, &self.registry, name)
            .await
            .map_err(|e| format!("its registry is refused: {e}"))?;
        Ok(dir)
    }
}

/// Serve the certificate permission on `addr`, a loopback address: `GET
/// /certificate?domain=HOST` is `200` for a domain that is `live` and served, and
/// `404` for anything else. It reads the snapshot in memory and nothing more.
pub async fn serve_permission(listener: tokio::net::TcpListener, shared: Shared) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), answer(stream, shared)).await;
        });
    }
}

/// Bind the permission listener, refusing an address that is not loopback.
pub async fn bind_permission(addr: SocketAddr) -> Result<tokio::net::TcpListener, String> {
    if !addr.ip().is_loopback() {
        return Err(format!(
            "--ask-listen {addr} is not a loopback address; the certificate permission answers \
             only on one, like 127.0.0.1:9123"
        ));
    }
    tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot listen on --ask-listen {addr}: {e}"))
}

/// The status and body for one permission request's first line.
pub fn permission(line: &str, served: &Served) -> (u16, String) {
    let mut parts = line.split(' ');
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return (400, "name: this is not an HTTP request\n".into());
    };
    if method != "GET" {
        return (
            405,
            "name: the certificate permission answers GET only\n".into(),
        );
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/certificate" {
        return (
            404,
            "name: the certificate permission is at /certificate?domain=HOST\n".into(),
        );
    }
    let mut domains = query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("domain="));
    let (Some(raw), None) = (domains.next(), domains.next()) else {
        return (400, "name: name one domain, as ?domain=HOST\n".into());
    };
    let Some(host) = normalize_host(raw).filter(|h| h == raw) else {
        return (
            400,
            format!("name: {raw:?} is not a lowercase host name with no port\n"),
        );
    };
    match served.set.state(&host) {
        Some(State::Live) if served.hosts.get(&host).is_some_and(|h| h.dir.is_dir()) => {
            (200, format!("yes: {host} is live\n"))
        }
        Some(State::Live) if served.hosts.contains_key(&host) => (
            404,
            format!("no: {host} is live but its directory is gone\n"),
        ),
        Some(State::Live) => (
            404,
            format!(
                "no: {host} is live but not served: {}\n",
                served
                    .refused
                    .get(&host)
                    .map_or("not read yet", String::as_str)
            ),
        ),
        Some(state) => (404, format!("no: {host} is {}\n", state.as_str())),
        None => (404, format!("no: {host} is not in the domain set\n")),
    }
}

async fn answer(mut stream: tokio::net::TcpStream, shared: Shared) {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&head);
    let line = text.lines().next().unwrap_or("");
    let (status, body) = permission(line, &snapshot(&shared));
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Method Not Allowed",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

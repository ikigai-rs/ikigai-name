//! `--count-visits` (ledger #5421): a number of visits for each name, for each month, and
//! nothing about the visitor.
//!
//! ## Where a visit is counted
//!
//! The kernel answers a cached name without running the endpoint, so a count in the endpoint
//! would miss every cached visit. A visit is counted here, where the HTTP answer leaves. The
//! door (`ikigai-web`) has no hook that sees the status of its answer, so with this option the
//! door listens on a loopback port of its own and this front takes the public connections: it
//! reads each request with the door's own bounded reader, passes it on one request per
//! connection, reads the answer, notes the visit, and writes the answer back unchanged. Without
//! the option there is no front, and the server is exactly as it was.
//!
//! One visit is one `GET` answered 200, 304 or 3xx, for a path that is not the server's own
//! (`/-/…`), under a public namespace. Not a `HEAD`, not an error. A request whose `User-Agent`
//! is exactly [`PROBE_AGENT`] is our own daily check and is not counted; the header is compared
//! here and never kept.
//!
//! ## Under a name the registry holds
//!
//! A visit counts under the hosted document's name when the path is one of the entry's
//! `documents`, and otherwise under the entry's own prefix: `/id/ann/anything` counts for
//! `id/ann` when `id/ann` is the entry. Nothing a visitor typed is kept, and the store cannot
//! grow past the registry.
//!
//! ## What is stored
//!
//! One file per namespace per month, `seen/visits/{prefix}.{yyyy-mm}.json`, under `--root` or
//! the tenant's directory:
//!
//! ```json
//! {"month":"2026-12","since":"2026-12-29","visits":{"id/ann":5}}
//! ```
//!
//! The month, the date counting began in that file, and for each name its number. No address,
//! referrer, browser or time of day, and no daily numbers. A stored file with any other field
//! is refused, and the visits buffered for it stay in memory.
//!
//! ## What a crash can lose
//!
//! Visits are added to a buffer in memory and stored by a task on the `--flush-every` timer
//! (60 seconds by default), which reads the file, adds the buffer, and replaces the file only if
//! it still holds the bytes it read, by writing a new file and renaming it over the old one. A
//! crash loses the visits counted since the last flush that succeeded, and never leaves a file
//! half written. A count is a floor.

use ikigai_name::Registry;
use ikigai_web::{read_request, EdgeConfig, HttpRequest};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The `User-Agent` of our own daily check, which is never counted.
pub const PROBE_AGENT: &str = "ikigai-name-probe";

/// Where the files are, below a site's directory.
pub const VISITS_DIR: &str = "seen/visits";

/// The most visits buffered for distinct (site, name, month) keys. The keys are names the
/// registry holds, so this is only a guard against a very large registry.
const MAX_BUFFERED_KEYS: usize = 65_536;

/// One stored file: one namespace, one month.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MonthFile {
    pub month: String,
    pub since: String,
    pub visits: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    dir: PathBuf,
    prefix: String,
    month: String,
}

struct Site {
    stamp: Option<SystemTime>,
    registry: Arc<Registry>,
}

/// The sites, the registry each holds, and the visits not yet stored.
pub struct Visits {
    root: PathBuf,
    tenants: BTreeMap<String, PathBuf>,
    registry: String,
    sites: Mutex<HashMap<PathBuf, Site>>,
    buffer: Mutex<BTreeMap<Key, BTreeMap<String, u64>>>,
}

impl Visits {
    pub fn new(root: PathBuf, tenants: BTreeMap<String, PathBuf>, registry: String) -> Visits {
        Visits {
            root,
            tenants,
            registry,
            sites: Mutex::new(HashMap::new()),
            buffer: Mutex::new(BTreeMap::new()),
        }
    }

    fn dir_for(&self, req: &HttpRequest) -> Option<PathBuf> {
        if self.tenants.is_empty() {
            return Some(self.root.clone());
        }
        let host = super::request_host(req)?;
        self.tenants.get(&host).cloned()
    }

    /// The registry `dir` holds, read again only when its file changes.
    fn registry(&self, dir: &Path) -> Option<Arc<Registry>> {
        let file = dir.join(&self.registry);
        let stamp = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        let mut sites = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(site) = sites.get(dir) {
            if site.stamp == stamp && stamp.is_some() {
                return Some(site.registry.clone());
            }
        }
        let bytes = std::fs::read(&file).ok()?;
        let registry = Registry::cached(&bytes).ok()?;
        sites.insert(
            dir.to_path_buf(),
            Site {
                stamp,
                registry: registry.clone(),
            },
        );
        Some(registry)
    }

    /// Whether this answer is a visit, and if so count it.
    pub fn answered(&self, req: &HttpRequest, status: u16) {
        if req.method != "GET" || !(status == 200 || status == 304 || (300..400).contains(&status))
        {
            return;
        }
        if req.header("user-agent") == Some(PROBE_AGENT) {
            return;
        }
        let path = req.path.trim_start_matches('/');
        if path.is_empty() || path.starts_with('-') {
            return;
        }
        let Some(dir) = self.dir_for(req) else { return };
        let Some(registry) = self.registry(&dir) else {
            return;
        };
        let Some(namespace) = registry.lookup(path) else {
            return;
        };
        if !namespace.public {
            return;
        }
        let prefix = namespace.prefix.clone();
        let name = match &namespace.strategy {
            ikigai_name::Strategy::Hosted { documents, .. }
                if documents.iter().any(|d| d.trim_start_matches('/') == path) =>
            {
                path.to_string()
            }
            _ => prefix.clone(),
        };
        let key = Key {
            dir,
            prefix,
            month: month_of(SystemTime::now()),
        };
        let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        if !buffer.contains_key(&key) && buffer.len() >= MAX_BUFFERED_KEYS {
            return;
        }
        *buffer.entry(key).or_default().entry(name).or_default() += 1;
    }

    /// Store the buffer: each file read, added to and replaced only if unchanged. What fails
    /// stays buffered for the next flush, and is answered as the error.
    pub fn flush(&self) -> Result<(), String> {
        let taken = std::mem::take(&mut *self.buffer.lock().unwrap_or_else(|e| e.into_inner()));
        let mut errors = Vec::new();
        let today = day_of(SystemTime::now());
        for (key, counts) in taken {
            if let Err(e) = store(&key, &counts, &today) {
                errors.push(e);
                let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
                let held = buffer.entry(key).or_default();
                for (name, n) in counts {
                    *held.entry(name).or_default() += n;
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// The file for one namespace and month below `dir`.
pub fn file_for(dir: &Path, prefix: &str, month: &str) -> PathBuf {
    dir.join(VISITS_DIR)
        .join(format!("{}.{month}.json", super::file_part(prefix)))
}

/// Read a stored file, refusing any field but the three.
pub fn parse(bytes: &[u8]) -> Result<MonthFile, String> {
    serde_json::from_slice(bytes).map_err(|e| e.to_string())
}

fn store(key: &Key, counts: &BTreeMap<String, u64>, today: &str) -> Result<(), String> {
    let file = file_for(&key.dir, &key.prefix, &key.month);
    let shown = file.display();
    let before = match std::fs::read(&file) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {shown}: {e}")),
    };
    let mut stored = match &before {
        Some(bytes) => parse(bytes)
            .map_err(|e| format!("{shown} is not a file of visits, so it is left as it is: {e}"))?,
        None => MonthFile {
            month: key.month.clone(),
            since: today.to_string(),
            visits: BTreeMap::new(),
        },
    };
    if stored.month != key.month {
        return Err(format!(
            "{shown} holds the month {:?}, not {:?}, so it is left as it is",
            stored.month, key.month
        ));
    }
    for (name, n) in counts {
        let held = stored.visits.entry(name.clone()).or_default();
        *held = held.saturating_add(*n);
    }
    let bytes = serde_json::to_vec_pretty(&stored).map_err(|e| e.to_string())?;
    let parent = file.parent().expect("a file below seen/visits");
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("cannot make {}: {e}", parent.display()))?;
    let fresh = file.with_extension("json.new");
    std::fs::write(&fresh, &bytes).map_err(|e| format!("cannot write {}: {e}", fresh.display()))?;
    // The conditional half: replace only what was read.
    let now = std::fs::read(&file).ok();
    if now != before {
        let _ = std::fs::remove_file(&fresh);
        return Err(format!(
            "{shown} changed while it was being added to; trying again"
        ));
    }
    std::fs::rename(&fresh, &file).map_err(|e| format!("cannot replace {shown}: {e}"))
}

/// The flush task, on the timer.
pub fn spawn_flushes(visits: Arc<Visits>, every: Duration) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticks.tick().await;
        loop {
            ticks.tick().await;
            let visits = visits.clone();
            match tokio::task::spawn_blocking(move || visits.flush()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("ikigai-name-server: visits: {e}"),
                Err(e) => eprintln!("ikigai-name-server: visits: the flush failed: {e}"),
            }
        }
    });
}

/// Accept public connections and pass each request to the door at `inner`, one request per
/// connection, counting the answers that are visits.
pub async fn front(
    listener: TcpListener,
    inner: SocketAddr,
    config: EdgeConfig,
    visits: Arc<Visits>,
) -> std::io::Result<()> {
    let config = Arc::new(config);
    let permits = Arc::new(tokio::sync::Semaphore::new(
        config
            .max_connections
            .min(tokio::sync::Semaphore::MAX_PERMITS),
    ));
    loop {
        let (sock, peer) = ikigai_web::accept_next(&listener).await?;
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            drop(sock);
            continue;
        };
        let config = config.clone();
        let visits = visits.clone();
        tokio::spawn(async move {
            let _ = relay(sock, peer, inner, &config, &visits).await;
            drop(permit);
        });
    }
}

async fn relay(
    mut sock: TcpStream,
    peer: SocketAddr,
    inner: SocketAddr,
    config: &EdgeConfig,
    visits: &Visits,
) -> std::io::Result<()> {
    let Some(req) = read_request(&mut sock, Some(peer.ip()), config).await? else {
        return Ok(());
    };
    let mut head = format!("{} {} HTTP/1.1\r\n", req.method, req.raw_target);
    for (name, value) in &req.headers {
        if matches!(
            name.as_str(),
            "connection" | "keep-alive" | "content-length" | "transfer-encoding" | "te" | "upgrade"
        ) {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Connection: close\r\nContent-Length: {}\r\n\r\n",
        req.body.len()
    ));
    let mut door = TcpStream::connect(inner).await?;
    door.write_all(head.as_bytes()).await?;
    door.write_all(&req.body).await?;
    let mut answer = Vec::new();
    let deadline = config.header_timeout + config.body_timeout + config.write_timeout;
    tokio::time::timeout(deadline, door.read_to_end(&mut answer))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "the door took too long")
        })??;
    let status = answer
        .split(|b| *b == b' ')
        .nth(1)
        .and_then(|s| std::str::from_utf8(s).ok())
        .and_then(|s| s.parse::<u16>().ok());
    tokio::time::timeout(config.write_timeout, sock.write_all(&answer))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "writing took too long")
        })??;
    let _ = sock.shutdown().await;
    if let Some(status) = status {
        visits.answered(&req, status);
    }
    Ok(())
}

/// `yyyy-mm` in UTC.
fn month_of(t: SystemTime) -> String {
    let (y, m, _) = civil(t);
    format!("{y:04}-{m:02}")
}

/// `yyyy-mm-dd` in UTC.
fn day_of(t: SystemTime) -> String {
    let (y, m, d) = civil(t);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil(t: SystemTime) -> (i64, u32, u32) {
    let days = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(day_of(at(0)), "1970-01-01");
        assert_eq!(day_of(at(951_782_400)), "2000-02-29");
        assert_eq!(month_of(at(1_798_502_400)), "2026-12");
    }

    #[test]
    fn a_stored_file_with_another_field_is_refused() {
        assert!(parse(br#"{"month":"2026-12","since":"2026-12-29","visits":{"a":1}}"#).is_ok());
        let refused =
            parse(br#"{"month":"2026-12","since":"2026-12-29","visits":{},"address":"x"}"#);
        assert!(refused.unwrap_err().contains("address"));
    }
}

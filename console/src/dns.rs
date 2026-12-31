//! What DNS says about a domain, and the record that proves a person controls it.
//!
//! The questions go to the machine's own name servers, or to the ones the operator names with
//! `--dns`; never to one a caller names. Each has a deadline, and each caller and each domain may
//! ask only so many in a minute. An answer is data: its length is bounded here, it is escaped
//! where it is shown, and it reaches no shell and no file name.
//!
//! Nothing here records who asked about what: the limits count questions in memory, for a minute.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hickory_resolver::config::{
    ConnectionConfig, NameServerConfig, ResolveHosts, ResolverConfig, ResolverOpts,
};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::{RData, RecordType};
use hickory_resolver::TokioResolver;
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;

/// The name of the record that proves control, before the domain.
pub const PROOF_LABEL: &str = "_ikigai-name";
/// What a proof's value starts with.
pub const PROOF_PREFIX: &str = "ikigai-name-proof=";
/// How long one question may take.
pub const DEADLINE: Duration = Duration::from_secs(3);
/// The most records of one kind kept from an answer.
pub const MOST_RECORDS: usize = 16;
/// The most characters kept of one record; a longer one is cut and marked.
pub const LONGEST: usize = 300;
/// Setup checks one caller may ask for in a minute.
pub const PER_PERSON: usize = 30;
/// Setup checks of one domain, by anyone, in a minute.
pub const PER_DOMAIN: usize = 20;
/// How a [`Records::failed`] starts when there is no name server to ask.
pub const UNABLE: &str = "DNS cannot be asked";
const WINDOW: Duration = Duration::from_secs(60);
/// How long an answer is used again before DNS is asked again. A page is drawn from the same
/// resource more than once, and one look at it is one check.
pub const FRESH: Duration = Duration::from_secs(2);

/// What DNS answered for one name. `failed` says why there is no answer, when there is none.
#[derive(Clone, Debug, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct Records {
    /// The addresses, after any CNAME.
    pub addresses: Vec<IpAddr>,
    /// The CNAME at the name itself, without its final dot.
    pub cname: Vec<String>,
    /// Each TXT record, its strings joined.
    pub txt: Vec<String>,
    /// Whether the name holds an SOA record: the top of a zone, where a CNAME cannot be.
    /// `None` when that is not known: the SOA question failed, or had no answer in time.
    pub zone_top: Option<bool>,
    /// A question that had no answer in time, or failed, in words.
    pub failed: Vec<String>,
}

/// Which records to ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ask {
    /// Addresses, CNAME and SOA: where a host points.
    Points,
    /// TXT alone: the proof.
    Txt,
}

/// Asks DNS about a name. The program uses [`resolver`]; a test may give its own.
pub type Lookup = Arc<
    dyn Fn(String, Ask) -> std::pin::Pin<Box<dyn std::future::Future<Output = Records> + Send>>
        + Send
        + Sync,
>;

/// A lookup through the machine's own name servers, or `servers` when the operator names them.
pub fn resolver(servers: &[SocketAddr]) -> Result<Lookup, String> {
    let mut builder = if servers.is_empty() {
        TokioResolver::builder_tokio().map_err(|e| format!("the system's DNS settings: {e}"))?
    } else {
        let named = servers
            .iter()
            .map(|at| {
                let mut udp = ConnectionConfig::udp();
                udp.port = at.port();
                let mut tcp = ConnectionConfig::tcp();
                tcp.port = at.port();
                NameServerConfig::new(at.ip(), true, vec![udp, tcp])
            })
            .collect();
        TokioResolver::builder_with_config(
            ResolverConfig::from_name_servers(named),
            TokioRuntimeProvider::default(),
        )
    };
    *builder.options_mut() = options();
    let resolver = Arc::new(builder.build().map_err(|e| e.to_string())?);
    // The questions and their deadlines run on the runtime that made the resolver: a kernel may
    // poll an endpoint where tokio's timers do not, and a deadline that never fires is none.
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|_| "DNS needs a tokio runtime".to_string())?;
    Ok(Arc::new(move |name: String, ask: Ask| {
        let resolver = resolver.clone();
        let asked = runtime.spawn(async move { ask_all(&resolver, &name, ask).await });
        Box::pin(async move {
            asked.await.unwrap_or_else(|_| Records {
                failed: vec!["the question stopped".into()],
                ..Records::default()
            })
        })
    }))
}

/// The options every lookup is made with.
pub fn options() -> ResolverOpts {
    let mut opts = ResolverOpts::default();
    opts.timeout = DEADLINE;
    opts.attempts = 1;
    // The page is watched while a record is being made: every check asks again.
    opts.cache_size = 0;
    opts.ndots = 0;
    opts.edns0 = true;
    // The hosts file is not DNS: what it says about a name proves nothing about the domain.
    opts.use_hosts_file = ResolveHosts::Never;
    opts
}

/// A lookup that asks nothing and says why: the system has no DNS settings, and the operator
/// named no name server. The console still starts; setup says it cannot ask.
pub fn unable(why: String) -> Lookup {
    Arc::new(move |_name: String, _ask: Ask| {
        let why = why.clone();
        Box::pin(async move {
            Records {
                failed: vec![format!("{UNABLE}: {why}")],
                ..Records::default()
            }
        })
    })
}

async fn ask_all(resolver: &TokioResolver, name: &str, ask: Ask) -> Records {
    let fqdn = format!("{}.", name.trim_end_matches('.'));
    let kinds: &[RecordType] = match ask {
        Ask::Points => &[
            RecordType::CNAME,
            RecordType::SOA,
            RecordType::A,
            RecordType::AAAA,
        ],
        Ask::Txt => &[RecordType::TXT],
    };
    let asked = kinds.iter().map(|kind| {
        let fqdn = fqdn.clone();
        async move {
            let answer =
                tokio::time::timeout(DEADLINE, resolver.lookup(fqdn.as_str(), *kind)).await;
            (*kind, answer)
        }
    });
    let mut found = Records::default();
    let mut soa_answered = false;
    for (kind, answer) in futures::future::join_all(asked).await {
        let lookup = match answer {
            Err(_) => {
                found.failed.push(format!(
                    "no answer for {kind} in {} seconds",
                    DEADLINE.as_secs()
                ));
                continue;
            }
            Ok(Err(e)) => {
                if e.is_no_records_found() || e.is_nx_domain() {
                    soa_answered |= kind == RecordType::SOA;
                    continue;
                }
                let said = if e.to_string().contains("timed out") {
                    format!("no answer for {kind} in {} seconds", DEADLINE.as_secs())
                } else {
                    format!("no answer for {kind}")
                };
                found.failed.push(said);
                continue;
            }
            Ok(Ok(lookup)) => lookup,
        };
        soa_answered |= kind == RecordType::SOA;
        for record in lookup.answers() {
            let at_name = record
                .name
                .to_ascii()
                .trim_end_matches('.')
                .eq_ignore_ascii_case(name.trim_end_matches('.'));
            match &record.data {
                RData::A(a) if kind == RecordType::A => found.addresses.push(IpAddr::V4(a.0)),
                RData::AAAA(a) if kind == RecordType::AAAA => found.addresses.push(IpAddr::V6(a.0)),
                // Whichever question it answers: a name server may leave a CNAME out of the
                // answer to the CNAME question and still follow it for an address. Where a TXT
                // record was asked for, the TXT found is another name's.
                RData::CNAME(c) if at_name => {
                    let to = bounded(c.0.to_ascii().trim_end_matches('.'));
                    if !found.cname.iter().any(|c| c.eq_ignore_ascii_case(&to)) {
                        found.cname.push(to);
                    }
                }
                RData::SOA(_) if kind == RecordType::SOA && at_name => found.zone_top = Some(true),
                RData::TXT(t) if kind == RecordType::TXT && at_name => {
                    let joined: Vec<u8> =
                        t.txt_data.iter().flat_map(|s| s.iter().copied()).collect();
                    found.txt.push(bounded(&String::from_utf8_lossy(&joined)));
                }
                _ => {}
            }
        }
    }
    if kinds.contains(&RecordType::SOA) && found.zone_top.is_none() && soa_answered {
        found.zone_top = Some(false);
    }
    found.addresses.sort();
    found.addresses.dedup();
    // Every record is kept: one DNS message bounds how many there are. What is shown is cut
    // after it is compared, by [`shown`].
    found
}

/// At most [`MOST_RECORDS`] of `all`, and how many more there were.
pub fn shown<T: Clone>(all: &[T]) -> (Vec<T>, usize) {
    let kept = all.iter().take(MOST_RECORDS).cloned().collect();
    (kept, all.len().saturating_sub(MOST_RECORDS))
}

/// Whether `c` turns text around or hides in it: bidirectional controls and zero-width
/// characters, which could make a value read as another.
fn hidden(c: char) -> bool {
    matches!(c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// `text` held to [`LONGEST`] characters, control, bidirectional and zero-width characters
/// shown as `?`.
pub fn bounded(text: &str) -> String {
    let mut kept: String = text
        .chars()
        .take(LONGEST)
        .map(|c| if c.is_control() || hidden(c) { '?' } else { c })
        .collect();
    if text.chars().count() > LONGEST {
        kept.push('…');
    }
    kept
}

// ---- the proof ---------------------------------------------------------------------------

/// The secret every proof is made from: 32 random bytes in the console's own folder, made the
/// first time and read after, so a proof is the same after a restart.
pub struct Proofs {
    key: [u8; 32],
}

impl Proofs {
    /// The key in `dir`, made there when it is missing. Only the console's user may read it.
    /// A key of the wrong length, or one others may read, is refused with one sentence that
    /// names the file and what to do: it is said to the operator, never to a caller.
    pub fn open(dir: &Path) -> Result<Proofs, String> {
        let path = dir.join("proof-key");
        let mut key = [0u8; 32];
        match fs::File::open(&path) {
            Ok(mut file) => {
                let meta = file
                    .metadata()
                    .map_err(|e| format!("{} cannot be read ({e}).", path.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = meta.permissions().mode() & 0o777;
                    if mode & 0o077 != 0 {
                        return Err(format!(
                            "{} may be read by others (mode {mode:o}): run chmod 600 on it, \
                             and if anyone else read it, remove it so a new one is made.",
                            path.display()
                        ));
                    }
                }
                if meta.len() != key.len() as u64 {
                    return Err(format!(
                        "{} is {} bytes, not {}: restore it from a backup, or remove it so a \
                         new one is made and each person adds their TXT record again.",
                        path.display(),
                        meta.len(),
                        key.len()
                    ));
                }
                file.read_exact(&mut key)
                    .map_err(|e| format!("{} cannot be read ({e}).", path.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                getrandom::fill(&mut key).map_err(|e| format!("no randomness: {e}"))?;
                write_key(&path, &key)?;
            }
            Err(e) => return Err(format!("{} cannot be read ({e}).", path.display())),
        }
        Ok(Proofs { key })
    }

    /// The value that proves `person` controls `host`: 128 bits, made for the two of them.
    pub fn value(&self, host: &str, person: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("any key length");
        for part in [host.as_bytes(), person.as_bytes()] {
            mac.update(&(part.len() as u64).to_be_bytes());
            mac.update(part);
        }
        let sum = mac.finalize().into_bytes();
        let hex: String = sum[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!("{PROOF_PREFIX}{hex}")
    }
}

/// Writes `key` to `path` whole or not at all: to a new file only the console's user may read,
/// then renamed into place.
fn write_key(path: &Path, key: &[u8]) -> Result<(), String> {
    let said = |e: std::io::Error| format!("{} cannot be written ({e}).", path.display());
    let fresh = path.with_extension(format!("new-{}", std::process::id()));
    let _ = fs::remove_file(&fresh);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&fresh).and_then(|mut file| {
        file.write_all(key)?;
        file.sync_all()
    });
    if let Err(e) = written.and_then(|()| fs::rename(&fresh, path)) {
        let _ = fs::remove_file(&fresh);
        return Err(said(e));
    }
    if let Some(parent) = path.parent() {
        let _ = fs::File::open(parent).and_then(|d| d.sync_all());
    }
    Ok(())
}

// ---- how often --------------------------------------------------------------------------

/// How many setup checks each caller and each domain asked for in the last minute: counts and
/// times only, forgotten after a minute.
#[derive(Default)]
pub struct Limits {
    asked: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Limits {
    /// `Ok` and counted, or the seconds to wait before asking again.
    pub fn take(&self, person: &str, host: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        asked.retain(|_, times| {
            while times
                .front()
                .is_some_and(|t| now.duration_since(*t) >= WINDOW)
            {
                times.pop_front();
            }
            !times.is_empty()
        });
        let keys = [
            (format!("p\0{person}"), PER_PERSON),
            (format!("d\0{host}"), PER_DOMAIN),
        ];
        let mut wait = 0;
        for (key, most) in &keys {
            if let Some(times) = asked.get(key).filter(|t| t.len() >= *most) {
                let first = times.front().copied().unwrap_or(now);
                let left = WINDOW.saturating_sub(now.duration_since(first));
                wait = wait.max(left.as_secs() + 1);
            }
        }
        if wait > 0 {
            return Err(wait);
        }
        for (key, _) in keys {
            asked.entry(key).or_default().push_back(now);
        }
        Ok(())
    }
}

// ---- answers used again -----------------------------------------------------------------

/// The answers of the last few seconds, by name: no caller is kept with them.
#[derive(Default)]
pub struct Recent {
    kept: Mutex<HashMap<(String, Ask), (Instant, Records)>>,
}

impl Recent {
    /// The answer for `name` asked in the last [`FRESH`] seconds, if there is one.
    pub fn get(&self, name: &str, ask: Ask) -> Option<Records> {
        let now = Instant::now();
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|_, (at, _)| now.duration_since(*at) < FRESH);
        kept.get(&(name.to_string(), ask)).map(|(_, r)| r.clone())
    }

    /// Keep `found` for `name`.
    pub fn put(&self, name: &str, ask: Ask, found: &Records) {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        kept.insert((name.to_string(), ask), (Instant::now(), found.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hosts_file_is_not_dns() {
        assert_eq!(options().use_hosts_file, ResolveHosts::Never);
        assert_eq!(options().timeout, DEADLINE);
    }

    #[test]
    fn one_person_is_limited_across_domains() {
        let limits = Limits::default();
        for i in 0..PER_PERSON {
            assert!(limits.take("ann", &format!("d{i}.example")).is_ok(), "{i}");
        }
        let wait = limits.take("ann", "another.example").unwrap_err();
        assert!((1..=61).contains(&wait), "{wait}");
        assert!(
            limits.take("bob", "another.example").is_ok(),
            "another person may ask"
        );
    }

    #[test]
    fn one_domain_is_limited_across_people() {
        let limits = Limits::default();
        for i in 0..PER_DOMAIN {
            assert!(
                limits.take(&format!("p{i}"), "shared.example").is_ok(),
                "{i}"
            );
        }
        assert!(limits.take("someone", "shared.example").is_err());
    }

    #[test]
    fn hidden_characters_are_shown_as_marks() {
        let said = bounded("a\u{202E}b\u{200B}c\u{FEFF}d\u{2066}e");
        assert_eq!(said, "a?b?c?d?e");
        assert_eq!(bounded("a\u{1b}[31mb\nc\0d"), "a?[31mb?c?d");
        let (shown, more) = shown(&[0; MOST_RECORDS + 3]);
        assert_eq!((shown.len(), more), (MOST_RECORDS, 3));
    }

    #[cfg(unix)]
    #[test]
    fn the_key_is_made_whole_for_its_owner_alone_and_refused_when_others_may_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("name-key-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let first = Proofs::open(&dir).unwrap().value("a.example", "ann");
        let path = dir.join("proof-key");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::metadata(&path).unwrap().len(), 32);
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no file left behind"
        );
        assert_eq!(Proofs::open(&dir).unwrap().value("a.example", "ann"), first);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let said = Proofs::open(&dir).err().unwrap();
        assert!(
            said.contains("proof-key") && said.contains("chmod 600"),
            "{said}"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, b"short").unwrap();
        let said = Proofs::open(&dir).err().unwrap();
        assert!(said.contains("is 5 bytes, not 32"), "{said}");
        let _ = fs::remove_dir_all(&dir);
    }
}

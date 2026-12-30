//! The QUIC door: a caller on another machine, known by its client certificate, with grants per
//! domain.
//!
//! The caller speaks the ikigai wire protocol (`ikigai-quic`) to the same kernel the HTTP door
//! serves, so a change made here shows on every open page. Trust is pinning, with no authority
//! that issues certificates: the operator lists each caller's certificate in a file of clients,
//! with the domains it may read and the domains it may change.
//!
//! ```json
//! {"clients": [
//!   {"name": "ann", "certificate": "ann.pem",
//!    "read": ["id.example.org"], "write": ["id.example.org"]}
//! ]}
//! ```
//!
//! `certificate` is a PEM file, relative to the clients file's folder. The file is read at every
//! handshake and every new connection, so a caller added is let in and one removed is refused at
//! its next connection, and a connection lives at most [`MAX_AGE`]: a grant taken away holds no
//! longer than that. A file that cannot be read trusts nobody.
//!
//! ★ **The seam.** [`grants`] turns who is asking into what they may do. Signed HTTP requests and
//! sign-in with a passkey are other ways of knowing who is asking (items of their own); each
//! ends in the same [`Client`] and the same [`grants`], so a domain's rules are one rule.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ikigai_core::{Capability, Kernel};
use ikigai_quic::{Identity, Minter, PeerIdentity, Session, TrustList};
use serde::Deserialize;

use crate::data::{address_grants, CAP_READ, CAP_WRITE};

/// Who the history says made a change through this door, before the client's name.
pub const PRINCIPAL: &str = "urn:name:console:client:";

/// The name the local operator has in the history, which no client may take.
pub const OPERATOR: &str = "operator";

/// How long one connection may live before its caller's grants are read again.
pub const MAX_AGE: Duration = Duration::from_secs(300);

/// One caller the operator lists.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Client {
    /// Letters, digits and `- . _`: what the history says.
    pub name: String,
    /// Its certificate, a PEM file relative to the clients file.
    pub certificate: PathBuf,
    /// The domains it may read.
    #[serde(default)]
    pub read: BTreeSet<String>,
    /// The domains it may change. Changing a domain needs reading it, so these are read too.
    #[serde(default)]
    pub write: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clients {
    clients: Vec<Client>,
}

/// The callers a clients file lists, each with its certificate as PEM, or why it says nothing true.
pub fn read_clients(file: &Path) -> Result<Vec<(Client, String)>, String> {
    let text = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let listed: Clients =
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", file.display()))?;
    let folder = file.parent().unwrap_or(Path::new("."));
    let fine = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
    let mut out: Vec<(Client, String)> = Vec::new();
    // What each certificate is known by: its fingerprint, or its text when it does not parse.
    let mut known: Vec<(String, String)> = Vec::new();
    for client in listed.clients {
        if client.name.is_empty() || !client.name.chars().all(fine) {
            return Err(format!(
                "{}: the client name {:?} may hold letters, digits and - . _ only",
                file.display(),
                client.name
            ));
        }
        // The history page shows the last part of who made a change, and the local operator's is
        // `operator`: a caller of that name would read as the operator.
        if client.name.eq_ignore_ascii_case(OPERATOR) {
            return Err(format!(
                "{}: no client may be named {:?}: the history would show it as the operator",
                file.display(),
                client.name
            ));
        }
        if out.iter().any(|(c, _)| c.name == client.name) {
            return Err(format!(
                "{}: the client name {:?} is listed twice: the history could not tell them apart",
                file.display(),
                client.name
            ));
        }
        for host in client.read.iter().chain(&client.write) {
            if crate::store::host(host).ok().as_deref() != Some(host.as_str()) {
                return Err(format!(
                    "{}: {:?} gives {host:?}, which is not a domain in its xn-- form",
                    file.display(),
                    client.name
                ));
            }
        }
        let at = folder.join(&client.certificate);
        let pem = std::fs::read_to_string(&at).map_err(|e| format!("{}: {e}", at.display()))?;
        let key = ikigai_quic::fingerprint_of_pem(&pem).unwrap_or_else(|_| pem.trim().to_string());
        if let Some((first, _)) = known.iter().find(|(_, k)| *k == key) {
            return Err(format!(
                "{}: {:?} and {:?} have the same certificate, {}: a change by either would be \
                 blamed on the first",
                file.display(),
                first,
                client.name,
                client.certificate.display()
            ));
        }
        known.push((client.name.clone(), key));
        out.push((client, pem));
    }
    Ok(out)
}

/// What `client` may do: read and change its own domains, one by one, and ask DNS where those
/// domains and the resolver's host `resolver` point. Never add a domain, never say that the
/// resolver serves one, never any domain at once, and never ask DNS about another host.
pub fn grants(client: &Client, resolver: &str) -> Capability {
    let readable: BTreeSet<String> = client.read.union(&client.write).cloned().collect();
    let mut scopes = address_grants(&readable, resolver);
    for host in &readable {
        scopes.push(format!("{CAP_READ}{host}"));
    }
    for host in &client.write {
        scopes.push(format!("{CAP_WRITE}{host}"));
    }
    Capability::scoped(scopes)
}

/// The session of the listed caller whose certificate this is, or `None` to refuse it.
fn minter(file: PathBuf, resolver: String) -> Minter {
    Arc::new(move |peer: &PeerIdentity| {
        let listed = match read_clients(&file) {
            Ok(listed) => listed,
            Err(e) => {
                eprintln!("ikigai-name-console: a caller over QUIC is refused: {e}");
                return None;
            }
        };
        let found = listed.into_iter().find(|(_, pem)| {
            ikigai_quic::fingerprint_of_pem(pem).is_ok_and(|f| f == peer.fingerprint)
        });
        match found {
            Some((client, _)) => Some(Session {
                capability: grants(&client, &resolver),
                file_segment: String::new(),
                principal: Some(format!("{PRINCIPAL}{}", client.name)),
            }),
            None => {
                eprintln!(
                    "ikigai-name-console: a caller over QUIC is refused: the certificate {} is not in {}",
                    peer.fingerprint,
                    file.display()
                );
                None
            }
        }
    })
}

fn trust(file: PathBuf) -> TrustList {
    Arc::new(move || {
        read_clients(&file)
            .map(|listed| listed.into_iter().map(|(_, pem)| pem).collect())
            .map_err(|e| {
                eprintln!("ikigai-name-console: no caller over QUIC is let in: {e}");
                std::io::Error::other(e)
            })
    })
}

/// This door's own certificate and key, in `folder` as `cert.pem` and `key.pem`, made there the
/// first time. A caller pins the certificate.
pub fn identity(folder: &Path) -> Result<Identity, String> {
    let (cert, key) = (folder.join("cert.pem"), folder.join("key.pem"));
    let shown = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    if !cert.exists() && !key.exists() {
        let made = ikigai_quic::generate();
        std::fs::create_dir_all(folder).map_err(|e| shown(folder, e))?;
        write_private(&key, made.key_pem.as_bytes()).map_err(|e| shown(&key, e))?;
        std::fs::write(&cert, &made.cert_pem).map_err(|e| shown(&cert, e))?;
    }
    Ok(Identity {
        cert_pem: std::fs::read_to_string(&cert).map_err(|e| shown(&cert, e))?,
        key_pem: std::fs::read_to_string(&key).map_err(|e| shown(&key, e))?,
    })
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Bind the door at `at`, before serving, so the address it names is the one it holds.
pub fn bind(at: SocketAddr) -> Result<std::net::UdpSocket, String> {
    ikigai_quic::bind(at).map_err(|e| format!("{at}: {e}"))
}

/// Serve `kernel` on `socket` to the callers `clients` lists, until the endpoint fails. Blocks.
/// `resolver` is the resolver's host, as in [`grants`].
pub fn serve(
    kernel: Arc<Kernel>,
    socket: std::net::UdpSocket,
    identity: &Identity,
    clients: PathBuf,
    resolver: String,
) -> Result<(), String> {
    ikigai_quic::serve_trusting_on(
        kernel,
        socket,
        identity,
        trust(clients.clone()),
        minter(clients, resolver),
        ikigai_quic::DEFAULT_IDLE_TIMEOUT,
        Some(MAX_AGE),
    )
    .map_err(|e| e.to_string())
}

/// Now, as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn now() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let (days, second) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Civil from days (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second / 3600,
        second / 60 % 60,
        second % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_reads_as_rfc_3339() {
        let at = now();
        assert_eq!(at.len(), 20, "{at}");
        assert!(at.starts_with("20") && at.ends_with('Z'), "{at}");
    }

    /// A clients file in a folder of its own, with a certificate for each of `pems`.
    fn clients_file(tag: &str, pems: &[(&str, &str)], json: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ikigai-name-console-clients-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, pem) in pems {
            std::fs::write(dir.join(name), pem).unwrap();
        }
        let file = dir.join("clients.json");
        std::fs::write(&file, json).unwrap();
        file
    }

    #[test]
    fn two_clients_of_one_name_are_refused_by_name() {
        let (ann, bob) = (ikigai_quic::generate(), ikigai_quic::generate());
        let file = clients_file(
            "name",
            &[("a.pem", &ann.cert_pem), ("b.pem", &bob.cert_pem)],
            r#"{"clients": [
              {"name": "ann", "certificate": "a.pem", "read": ["a.example.org"]},
              {"name": "ann", "certificate": "b.pem", "read": ["b.example.org"]}]}"#,
        );
        let refused = read_clients(&file).unwrap_err();
        assert!(refused.contains("\"ann\" is listed twice"), "{refused}");
    }

    #[test]
    fn two_clients_of_one_certificate_are_refused_by_name() {
        let ann = ikigai_quic::generate();
        // The same certificate in two files: matched by what it is, not where it is.
        let file = clients_file(
            "certificate",
            &[("a.pem", &ann.cert_pem), ("copy.pem", &ann.cert_pem)],
            r#"{"clients": [
              {"name": "ann", "certificate": "a.pem", "read": ["a.example.org"]},
              {"name": "bob", "certificate": "copy.pem", "read": ["b.example.org"]}]}"#,
        );
        let refused = read_clients(&file).unwrap_err();
        assert!(
            refused.contains("\"ann\" and \"bob\" have the same certificate, copy.pem"),
            "{refused}"
        );
    }

    #[test]
    fn no_client_is_named_operator() {
        let ann = ikigai_quic::generate();
        for name in ["operator", "Operator"] {
            let file = clients_file(
                &format!("operator-{name}"),
                &[("a.pem", &ann.cert_pem)],
                &format!(r#"{{"clients": [{{"name": "{name}", "certificate": "a.pem"}}]}}"#),
            );
            let refused = read_clients(&file).unwrap_err();
            assert!(refused.contains("named"), "{name}: {refused}");
        }
        let file = clients_file(
            "operator-fine",
            &[("a.pem", &ann.cert_pem)],
            r#"{"clients": [{"name": "operators", "certificate": "a.pem"}]}"#,
        );
        assert_eq!(read_clients(&file).unwrap().len(), 1);
    }

    #[test]
    fn a_client_holds_its_own_domains_and_nothing_else() {
        let client = Client {
            name: "ann".into(),
            certificate: "ann.pem".into(),
            read: ["a.example.org".to_string()].into(),
            write: ["b.example.org".to_string()].into(),
        };
        let cap = grants(&client, "resolver.example");
        assert!(cap.satisfies(&format!("{CAP_READ}a.example.org")));
        assert!(!cap.satisfies(&format!("{CAP_WRITE}a.example.org")));
        assert!(cap.satisfies(&format!("{CAP_READ}b.example.org")));
        assert!(cap.satisfies(&format!("{CAP_WRITE}b.example.org")));
        assert!(!cap.satisfies(&format!("{CAP_READ}c.example.org")));
        assert!(!cap.satisfies(crate::data::CAP_ADD));
        assert!(!cap.satisfies(crate::data::CAP_OPERATE));
        let address = |host: &str| format!("{}{host}", crate::data::CAP_ADDRESS);
        for mine in ["a.example.org", "b.example.org", "resolver.example"] {
            assert!(cap.satisfies(&address(mine)), "{mine}");
        }
        assert!(!cap.satisfies(&address("c.example.org")));
        assert!(!cap.satisfies(&address("169.254.169.254")));
    }

    #[test]
    fn a_client_with_no_domains_asks_dns_about_nothing() {
        let client = Client {
            name: "idle".into(),
            certificate: "idle.pem".into(),
            read: BTreeSet::new(),
            write: BTreeSet::new(),
        };
        let cap = grants(&client, "resolver.example");
        assert_eq!(cap.scopes().map(|s| s.len()), Some(0), "{:?}", cap.scopes());
    }
}

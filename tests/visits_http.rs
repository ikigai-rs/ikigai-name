//! `--count-visits` (ledger #5421), through the real binary: a number of visits for each name,
//! for each month, counted where the HTTP answer leaves, so a cached answer counts too, and
//! nothing about the visitor is kept.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VOCAB: &str = "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
                     <https://iriref.org/resmud/core#Weapon> a rdfs:Class .\n";

const REGISTRY: &str = r#"{"namespaces":[
  {"prefix":"resmud","owner":"urn:cap:name:admin:resmud","strategy":"hosted","source":"urn:file:vocab/core.ttl"},
  {"prefix":"id/ann","owner":"urn:cap:name:admin:ann","strategy":"redirect","target":"https://ann.example/"},
  {"prefix":"exact","owner":"urn:cap:name:admin:exact","strategy":"hosted","source":"urn:file:vocab/core.ttl","names":"exact","documents":[]},
  {"prefix":"gone","owner":"urn:cap:name:admin:gone","strategy":"retired","reason":"ended"},
  {"prefix":"hidden","owner":"urn:cap:name:admin:hidden","strategy":"redirect","target":"https://hidden.example/","public":false}
]}"#;

/// What a visitor sends that must never reach the disk.
const ADDRESS_HINT: &str = "203.0.113.77";
const REFERRER: &str = "https://referrer.example/secret-page-5421";
const BROWSER: &str = "Mozilla/5.0 (VisitorBrowser 5421)";

fn scratch_root() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "ikigai-name-visits-{}-{nanos}-{n}",
        std::process::id()
    ))
}

fn fill(dir: &Path) {
    std::fs::create_dir_all(dir.join("vocab")).expect("scratch directory");
    std::fs::write(dir.join("vocab/core.ttl"), VOCAB).expect("vocabulary");
    std::fs::write(dir.join("registry.json"), REGISTRY).expect("registry");
}

fn month() -> String {
    let days = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
        / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}")
}

fn answers_http(addr: SocketAddr) -> bool {
    let Ok(mut stream) = TcpStream::connect(addr) else {
        return false;
    };
    let probe = "OPTIONS /-/style HTTP/1.1\r\nHost: probe.example\r\nConnection: close\r\n\r\n";
    let timeout = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut answer = [0u8; 9];
    timeout.is_ok()
        && stream.write_all(probe.as_bytes()).is_ok()
        && stream.read_exact(&mut answer).is_ok()
        && answer == *b"HTTP/1.1 "
}

struct Server {
    child: Child,
    addr: SocketAddr,
    log: PathBuf,
}

impl Server {
    fn start(root: &Path, args: &[&str]) -> Server {
        for _ in 0..5 {
            if let Some(server) = Server::try_start(root, args) {
                return server;
            }
        }
        panic!("ikigai-name-server never listened on any of five ports");
    }

    fn try_start(root: &Path, args: &[&str]) -> Option<Server> {
        let addr = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("an ephemeral port");
        let log = root.with_extension(format!("{}.log", addr.port()));
        let child = Command::new(env!("CARGO_BIN_EXE_ikigai-name-server"))
            .arg("--listen")
            .arg(addr.to_string())
            .arg("--root")
            .arg(root)
            .args(args)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).expect("a log file"))
            .spawn()
            .expect("spawn ikigai-name-server");
        let mut server = Server { child, addr, log };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !answers_http(server.addr) {
            if server.child.try_wait().expect("poll the server").is_some() {
                return None;
            }
            assert!(Instant::now() < deadline, "server never listened");
            std::thread::sleep(Duration::from_millis(25));
        }
        Some(server)
    }

    fn counting(root: &Path, more: &[&str]) -> Server {
        let mut args = vec!["--count-visits", "--flush-every", "1"];
        args.extend_from_slice(more);
        Server::start(root, &args)
    }

    /// One request; the status and the whole answer.
    fn send(&self, method: &str, target: &str, host: Option<&str>, extra: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        let host = host.map_or_else(|| self.addr.to_string(), str::to_string);
        let request = format!(
            "{method} {target} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).expect("send");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("receive");
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let status = raw
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .expect("a status line");
        (status, raw)
    }

    fn get(&self, target: &str) -> u16 {
        self.send("GET", target, None, "").0
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.log);
    }
}

fn visits_file(dir: &Path, file_part: &str) -> PathBuf {
    dir.join("seen/visits")
        .join(format!("{file_part}.{}.json", month()))
}

fn read_visits(dir: &Path, file_part: &str) -> Option<serde_json::Value> {
    let bytes = std::fs::read(visits_file(dir, file_part)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Wait for `name` to reach `want` visits in the file for `file_part`, and answer the file.
fn wait_for(dir: &Path, file_part: &str, name: &str, want: u64) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(file) = read_visits(dir, file_part) {
            if file["visits"][name].as_u64() == Some(want) {
                return file;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{name} never reached {want} visits: {:?}",
            read_visits(dir, file_part)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Give the flush task two of its one-second turns.
fn settle() {
    std::thread::sleep(Duration::from_millis(2_500));
}

fn five_visits_count_five(cache: bool) {
    let root = scratch_root();
    fill(&root);
    let server = Server::counting(&root, if cache { &["--cache-files"] } else { &[] });
    for _ in 0..5 {
        assert_eq!(server.get("/resmud/core"), 200, "{}", server.log());
    }
    let file = wait_for(&root, "resmud", "resmud", 5);
    assert_eq!(file["month"], month());
    assert!(
        file["since"].as_str().is_some_and(|s| s.len() == 10),
        "{file}"
    );
    assert_eq!(file.as_object().expect("an object").len(), 3, "{file}");
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn five_visits_to_one_name_count_five() {
    five_visits_count_five(false);
}

#[test]
fn five_visits_count_five_when_answers_are_cached() {
    five_visits_count_five(true);
}

#[test]
fn a_304_and_a_redirect_count_and_an_error_a_head_and_the_probe_do_not() {
    let root = scratch_root();
    fill(&root);
    let server = Server::counting(&root, &["--cache-files"]);
    let (status, raw) = server.send("GET", "/resmud/core", None, "");
    assert_eq!(status, 200);
    let etag = raw
        .lines()
        .find_map(|l| {
            l.split_once(':')
                .filter(|(n, _)| n.eq_ignore_ascii_case("etag"))
        })
        .map(|(_, v)| v.trim().to_string())
        .expect("an ETag on a hosted document");
    let (status, _) = server.send(
        "GET",
        "/resmud/core",
        None,
        &format!("If-None-Match: {etag}\r\n"),
    );
    assert_eq!(status, 304);
    // Not visits: a HEAD, our own check, an error under a counted namespace, a retired name,
    // a namespace that is not public, and the server's own pages.
    assert_eq!(server.send("HEAD", "/resmud/core", None, "").0, 200);
    let probe = "User-Agent: ikigai-name-probe\r\n";
    assert_eq!(server.send("GET", "/resmud/core", None, probe).0, 200);
    assert_eq!(server.get("/exact/other"), 404);
    assert_eq!(server.get("/gone"), 410);
    assert_eq!(server.get("/-/style"), 200);
    let hidden = server.get("/hidden/x");
    assert!(hidden >= 400, "{hidden}");
    // A redirect counts, under the entry, not under what was typed below it.
    let (status, _) = server.send("GET", "/id/ann/anything/at/all", None, "");
    assert!((300..400).contains(&status), "{status}");
    for _ in 0..2 {
        let status = server.get("/id/ann");
        assert!((300..400).contains(&status), "{status}");
    }
    let file = wait_for(&root, "resmud", "resmud", 2);
    assert_eq!(
        file["visits"].as_object().expect("visits").len(),
        1,
        "{file}"
    );
    let ann = wait_for(&root, "id~2Fann", "id/ann", 3);
    assert_eq!(ann["visits"].as_object().expect("visits").len(), 1, "{ann}");
    settle();
    assert_eq!(
        read_visits(&root, "resmud").expect("the file")["visits"]["resmud"],
        2
    );
    for none in ["exact", "gone", "hidden", "-"] {
        assert!(read_visits(&root, none).is_none(), "{none} was counted");
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn two_domains_stay_apart() {
    let root = scratch_root();
    for tenant in ["iriref.org", "urnid.org"] {
        fill(&root.join(tenant));
    }
    let server = Server::counting(&root, &["--tenant", "iriref.org", "--tenant", "urnid.org"]);
    for _ in 0..2 {
        server.send("GET", "/resmud/core", Some("iriref.org"), "");
    }
    server.send("GET", "/resmud/core", Some("urnid.org"), "");
    wait_for(&root.join("iriref.org"), "resmud", "resmud", 2);
    wait_for(&root.join("urnid.org"), "resmud", "resmud", 1);
    assert!(!root.join("seen").exists());
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_restart_keeps_the_numbers() {
    let root = scratch_root();
    fill(&root);
    let server = Server::counting(&root, &[]);
    for _ in 0..3 {
        server.get("/resmud");
    }
    let before = wait_for(&root, "resmud", "resmud", 3);
    drop(server);
    let server = Server::counting(&root, &[]);
    for _ in 0..2 {
        server.get("/resmud");
    }
    let after = wait_for(&root, "resmud", "resmud", 5);
    assert_eq!(before["since"], after["since"], "counting began once");
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_stored_file_with_an_extra_field_is_refused() {
    let root = scratch_root();
    fill(&root);
    let file = visits_file(&root, "resmud");
    std::fs::create_dir_all(file.parent().expect("a parent")).expect("seen/visits");
    let planted = format!(
        r#"{{"month":"{}","since":"2026-12-01","visits":{{"resmud":1}},"address":"{ADDRESS_HINT}"}}"#,
        month()
    );
    std::fs::write(&file, &planted).expect("a planted file");
    let server = Server::counting(&root, &[]);
    server.get("/resmud");
    settle();
    assert_eq!(std::fs::read_to_string(&file).expect("the file"), planted);
    let log = server.log();
    assert!(
        log.contains("is not a file of visits") && log.contains("address"),
        "{log}"
    );
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn nothing_about_the_visitor_reaches_the_disk() {
    let root = scratch_root();
    fill(&root);
    let server = Server::counting(&root, &["--cache-files"]);
    let visitor = format!(
        "User-Agent: {BROWSER}\r\nReferer: {REFERRER}\r\nX-Forwarded-For: {ADDRESS_HINT}\r\n"
    );
    for target in ["/resmud/core", "/id/ann/visitor-typed-5421", "/nosuch-5421"] {
        server.send("GET", target, None, &visitor);
    }
    wait_for(&root, "id~2Fann", "id/ann", 1);
    wait_for(&root, "resmud", "resmud", 1);
    settle();
    drop(server);
    let mut written = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("a directory") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                written.push(path);
            }
        }
    }
    assert!(written
        .iter()
        .any(|p| p.starts_with(root.join("seen/visits"))));
    let peer = "127.0.0.1";
    for path in written {
        let text = String::from_utf8_lossy(&std::fs::read(&path).expect("a file")).into_owned();
        for secret in [
            ADDRESS_HINT,
            REFERRER,
            BROWSER,
            "visitor-typed-5421",
            "nosuch-5421",
            peer,
        ] {
            assert!(!text.contains(secret), "{} holds {secret}", path.display());
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_server_not_asked_to_count_visits_writes_nothing() {
    let root = scratch_root();
    fill(&root);
    let server = Server::start(&root, &[]);
    for _ in 0..3 {
        server.get("/resmud");
    }
    std::thread::sleep(Duration::from_millis(1_200));
    assert!(!root.join("seen").exists());
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

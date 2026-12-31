//! A domain added, suspended and restored while the server runs, and the certificate
//! permission a TLS proxy asks, through the real binary (ledger #5413).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const OLD: &str = "iriref.org";
const NEW: &str = "urnid.org";

fn write_site(root: &Path, host: &str, term: &str) {
    let dir = root.join(host);
    std::fs::create_dir_all(dir.join("vocab")).expect("site directory");
    std::fs::write(
        dir.join("vocab/core.ttl"),
        format!(
            "@prefix v: <https://{host}/resmud/core#> .\n\
             @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             v:{term} a rdfs:Class ; rdfs:comment \"Minted under {host}.\" .\n"
        ),
    )
    .expect("vocabulary");
    std::fs::write(
        dir.join("registry.json"),
        r#"{"namespaces":[{"prefix":"resmud","owner":"urn:cap:name:admin:resmud","strategy":"hosted","source":"urn:file:vocab/core.ttl"}]}"#,
    )
    .expect("registry");
}

/// Replace the domain set, as an operator's tool would: whole, by rename.
fn set_domains(root: &Path, domains: &[(&str, &str)]) {
    let records: Vec<String> = domains
        .iter()
        .map(|(host, state)| {
            format!(r#"{{"host":"{host}","state":"{state}","since":"2026-12-29T20:00:00Z"}}"#)
        })
        .collect();
    let body = format!(r#"{{"domains":[{}]}}"#, records.join(","));
    let next = root.join("domains.json.next");
    std::fs::write(&next, body).expect("domain set");
    std::fs::rename(next, root.join("domains.json")).expect("domain set in place");
}

struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch_root() -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("ikigai-name-domains-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");
    Scratch(root)
}

/// A root with OLD live and NEW's files written but NEW not in the set.
fn one_live() -> Scratch {
    let root = scratch_root();
    write_site(&root, OLD, "Weapon");
    write_site(&root, NEW, "Armor");
    set_domains(&root, &[(OLD, "live")]);
    root
}

/// What a running server printed, read off its stderr by a thread of its own.
#[derive(Clone, Default)]
struct Printed(Arc<(Mutex<Printing>, Condvar)>);

#[derive(Default)]
struct Printing {
    text: String,
    ended: bool,
}

impl Printed {
    /// Collect everything `from` prints until it closes, so its pipe never fills.
    fn collect(from: impl Read + Send + 'static) -> Printed {
        let printed = Printed::default();
        let shared = printed.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(from).lines() {
                let Ok(line) = line else { break };
                let (lock, cvar) = &*shared.0;
                let mut printing = lock.lock().expect("the printed text");
                printing.text.push_str(&line);
                printing.text.push('\n');
                cvar.notify_all();
            }
            let (lock, cvar) = &*shared.0;
            lock.lock().expect("the printed text").ended = true;
            cvar.notify_all();
        });
        printed
    }

    fn text(&self) -> String {
        self.0 .0.lock().expect("the printed text").text.clone()
    }

    /// The first line holding `marker`, or `None` once the stream ends without one
    /// or `deadline` passes.
    fn line_with(&self, marker: &str, deadline: Instant) -> Option<String> {
        let (lock, cvar) = &*self.0;
        let mut printing = lock.lock().expect("the printed text");
        loop {
            if let Some(line) = printing.text.lines().find(|l| l.contains(marker)) {
                return Some(line.to_string());
            }
            let now = Instant::now();
            if printing.ended || now >= deadline {
                return None;
            }
            printing = cvar
                .wait_timeout(printing, deadline - now)
                .expect("the printed text")
                .0;
        }
    }
}

/// How long a server may take to start, or a refused one to exit, on a busy machine.
const START: Duration = Duration::from_secs(60);

fn spawn_server(root: &Path, args: &[&str]) -> (Child, Printed) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ikigai-name-server"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--root")
        .arg(root)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ikigai-name-server");
    let printed = Printed::collect(child.stderr.take().expect("the server's stderr"));
    (child, printed)
}

/// The address after `before` in `line`, up to `after`.
fn addr_in(line: &str, before: &str, after: &str) -> Option<SocketAddr> {
    let (_, rest) = line.split_once(before)?;
    let (addr, _) = rest.split_once(after)?;
    addr.parse().ok()
}

struct Server {
    child: Child,
    addr: SocketAddr,
    /// Where the certificate permission answers, if `--ask-listen` was given.
    ask: Option<SocketAddr>,
    printed: Printed,
}

impl Server {
    /// A server over `root` on a port the system picks: it binds `127.0.0.1:0`
    /// itself and names the port in the line it prints once it listens, so no
    /// other process can take the port between a test choosing it and the server
    /// binding it.
    fn start(root: &Path, args: &[&str]) -> Server {
        Server::start_or_exit(root, args).unwrap_or_else(|printed| {
            panic!("ikigai-name-server {args:?} never said it listened; it printed:\n{printed}")
        })
    }

    /// The server once it says it listens, or what it printed if it exited first.
    /// A server that does neither within [`START`] is stopped and fails the test.
    fn start_or_exit(root: &Path, args: &[&str]) -> Result<Server, String> {
        let (mut child, printed) = spawn_server(root, args);
        let ready = printed.line_with(" → ", Instant::now() + START);
        let Some(line) = ready else {
            // The stream ended (it exited) or the deadline passed (it hangs).
            let _ = child.kill();
            let status = child.wait().expect("the server's exit");
            return Err(format!("({status})\n{}", printed.text()));
        };
        let addr = addr_in(&line, "ikigai-name-server: ", " → ")
            .unwrap_or_else(|| panic!("no listening address in {line:?}"));
        let ask = addr_in(&line, "certificate permission on ", "/certificate");
        Ok(Server {
            child,
            addr,
            ask,
            printed,
        })
    }

    /// How many lines the server has printed that hold `text`.
    fn says(&self, text: &str) -> usize {
        self.printed
            .text()
            .lines()
            .filter(|line| line.contains(text))
            .count()
    }

    /// One request, written exactly as given.
    fn raw(&self, head: &str) -> Response {
        let mut stream = TcpStream::connect(self.addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        stream.write_all(head.as_bytes()).expect("send");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("receive");
        Response::parse(&raw)
    }

    fn get_with(&self, host: &str, target: &str, headers: &[(&str, &str)]) -> Response {
        let extra: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        self.raw(&format!(
            "GET {target} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n"
        ))
    }

    fn get(&self, host: &str, target: &str) -> Response {
        self.get_with(host, target, &[])
    }
}

/// Run a server that must refuse to start, and what it printed. A server that
/// starts, or takes longer than [`START`] to exit, fails the test with what it printed
/// rather than waiting on it.
fn refused(root: &Path, args: &[&str]) -> Output {
    let (mut child, printed) = spawn_server(root, args);
    let deadline = Instant::now() + START;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll the server") {
            break status;
        }
        if printed.line_with(" → ", Instant::now()).is_some() || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "ikigai-name-server {args:?} started, or did not exit, where a refusal was expected; it printed:\n{}",
                printed.text()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    // The stream ends once the process has exited; wait for the last of it.
    let _ = printed.line_with("\u{0}", Instant::now() + Duration::from_secs(5));
    Output {
        status,
        stdout: Vec::new(),
        stderr: printed.text().into_bytes(),
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Response {
    status: u16,
    body: String,
}

impl Response {
    fn parse(raw: &[u8]) -> Response {
        let text = String::from_utf8_lossy(raw);
        let (head, body) = text.split_once("\r\n\r\n").expect("a header block");
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .expect("a status line");
        Response {
            status,
            body: body.to_string(),
        }
    }
}

/// The server over `root` with `--domains`, and its permission listener's address.
fn with_domains(root: &Path, more: &[&str]) -> (Server, SocketAddr) {
    let mut args = vec!["--domains", "domains.json", "--ask-listen", "127.0.0.1:0"];
    args.extend_from_slice(more);
    let server = Server::start(root, &args);
    let ask = server
        .ask
        .expect("the permission's address in the ready line");
    // The first read of the set is immediate; wait for it to be served.
    wait_for(
        || server.get(OLD, "/resmud/core").status == 200,
        "the first live domain",
    );
    (server, ask)
}

fn wait_for(mut done: impl FnMut() -> bool, what: &str) {
    // The set is read every 2 seconds; allow several reads.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "never saw {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The certificate permission for `domain`, asked of `addr`.
fn ask(addr: SocketAddr, domain: &str) -> Response {
    let mut stream = TcpStream::connect(addr).expect("connect to the permission listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    write!(
        stream,
        "GET /certificate?domain={domain} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .expect("send");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("receive");
    Response::parse(&raw)
}

/// A thread that asks OLD for a name until stopped, and counts any answer but 200.
struct Steady {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<(u64, u64)>>,
}

impl Steady {
    fn start(addr: SocketAddr) -> Steady {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let (mut ok, mut bad) = (0, 0);
            while !flag.load(Ordering::Relaxed) {
                let server = Probe(addr);
                if server.status(OLD, "/resmud/core") == 200 {
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
            (ok, bad)
        });
        Steady {
            stop,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> (u64, u64) {
        self.stop.store(true, Ordering::Relaxed);
        self.handle
            .take()
            .expect("running")
            .join()
            .expect("the steady thread")
    }
}

struct Probe(SocketAddr);

impl Probe {
    fn status(&self, host: &str, target: &str) -> u16 {
        let mut stream = TcpStream::connect(self.0).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        write!(
            stream,
            "GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .expect("send");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("receive");
        Response::parse(&raw).status
    }
}

fn add_suspend_and_restore(cache: &[&str]) {
    let root = one_live();
    let (server, permission) = with_domains(&root, cache);
    let steady = Steady::start(server.addr);

    // Not in the set: an unknown host.
    assert_eq!(server.get(NEW, "/resmud/core").status, 421);
    // Waiting answers nothing publicly either.
    set_domains(&root, &[(OLD, "live"), (NEW, "waiting")]);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(server.get(NEW, "/resmud/core").status, 421);
    assert_eq!(ask(permission, NEW).status, 404);

    // Live: served from its own directory, with no restart.
    let added = Instant::now();
    set_domains(&root, &[(OLD, "live"), (NEW, "live")]);
    wait_for(
        || server.get(NEW, "/resmud/core").status == 200,
        "the new domain served",
    );
    assert!(
        added.elapsed() < Duration::from_secs(5),
        "{:?}",
        added.elapsed()
    );
    let page = server.get(NEW, "/resmud/core");
    assert!(page.body.contains("Armor"), "{}", page.body);
    assert!(
        !page.body.contains("Weapon"),
        "NEW served OLD's term: {}",
        page.body
    );
    let old = server.get(OLD, "/resmud/core");
    assert!(
        old.body.contains("Weapon") && !old.body.contains("Armor"),
        "{}",
        old.body
    );
    assert_eq!(ask(permission, NEW).status, 200);

    // Suspended: stops.
    set_domains(&root, &[(OLD, "live"), (NEW, "suspended")]);
    wait_for(
        || server.get(NEW, "/resmud/core").status == 421,
        "the domain suspended",
    );
    assert_eq!(ask(permission, NEW).status, 404);

    // Restored, after its vocabulary changed while suspended: the new term, even with
    // --cache-files, since a new admission keys its own cache entries.
    write_site(&root, NEW, "Shield");
    set_domains(&root, &[(OLD, "live"), (NEW, "live")]);
    wait_for(
        || server.get(NEW, "/resmud/core").status == 200,
        "the domain restored",
    );
    let page = server.get(NEW, "/resmud/core");
    assert!(page.body.contains("Shield"), "{}", page.body);

    let (ok, bad) = steady.finish();
    assert!(ok > 0, "the steady domain was never asked");
    assert_eq!(
        bad,
        0,
        "the steady domain failed {bad} of {} requests",
        ok + bad
    );
}

#[test]
fn a_domain_is_added_suspended_and_restored_while_another_answers() {
    add_suspend_and_restore(&[]);
}

#[test]
fn the_same_holds_with_file_caching_on() {
    add_suspend_and_restore(&["--cache-files"]);
}

#[test]
fn a_domain_with_a_refused_registry_is_not_served_and_the_rest_keep_answering() {
    let root = one_live();
    std::fs::write(root.join(NEW).join("registry.json"), "{not json").expect("bad registry");
    let (server, permission) = with_domains(&root, &[]);
    let steady = Steady::start(server.addr);
    set_domains(&root, &[(OLD, "live"), (NEW, "live")]);
    wait_for(
        || ask(permission, NEW).body.contains("registry is refused"),
        "the refusal",
    );
    assert_eq!(ask(permission, NEW).status, 404);
    assert_eq!(server.get(NEW, "/resmud/core").status, 421);
    // Fixed, it is served on the next read.
    write_site(&root, NEW, "Armor");
    wait_for(
        || server.get(NEW, "/resmud/core").status == 200,
        "the fixed domain",
    );
    let (ok, bad) = steady.finish();
    assert!(ok > 0);
    assert_eq!(bad, 0, "the steady domain failed {bad} times");
}

#[test]
fn a_refused_domain_set_keeps_the_last_one() {
    let root = one_live();
    let (server, _) = with_domains(&root, &[]);
    std::fs::write(root.join("domains.json"), "{\"domains\": [oops").expect("broken set");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(server.get(OLD, "/resmud/core").status, 200);
}

#[test]
fn the_permission_answers_for_each_state_and_an_unknown_host() {
    let root = one_live();
    write_site(&root, "idref.org", "Ring");
    write_site(&root, "gone.example", "Old");
    let (server, permission) = with_domains(&root, &[]);
    set_domains(
        &root,
        &[
            (OLD, "live"),
            (NEW, "waiting"),
            ("idref.org", "suspended"),
            ("gone.example", "left"),
        ],
    );
    wait_for(
        || ask(permission, NEW).body.contains("waiting"),
        "the new set",
    );
    let cases = [
        (OLD, 200, "live"),
        (NEW, 404, "waiting"),
        ("idref.org", 404, "suspended"),
        ("gone.example", 404, "left"),
        ("nobody.example", 404, "not in the domain set"),
        ("Bad.example", 400, "not a lowercase host"),
    ];
    for (host, status, says) in cases {
        let started = Instant::now();
        let answer = ask(permission, host);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{host}: {:?}",
            started.elapsed()
        );
        assert_eq!(answer.status, status, "{host}: {}", answer.body);
        assert!(answer.body.contains(says), "{host}: {}", answer.body);
    }
    drop(server);
}

#[test]
fn the_public_listener_never_answers_the_permission() {
    let root = one_live();
    let (server, _) = with_domains(&root, &[]);
    for host in [OLD, "localhost"] {
        let answer = server.get(host, &format!("/certificate?domain={OLD}"));
        assert_ne!(answer.status, 200, "{host}: {}", answer.body);
        assert!(!answer.body.contains("yes"), "{host}: {}", answer.body);
    }
}

#[test]
fn the_permission_listens_on_loopback_only_and_needs_a_domain_set() {
    let root = one_live();
    let run = |args: &[&str]| refused(&root, args);
    let cases: [(&[&str], &str); 4] = [
        (
            &["--domains", "domains.json", "--ask-listen", "0.0.0.0:0"],
            "not a loopback address",
        ),
        (
            &["--ask-listen", "127.0.0.1:0"],
            "--ask-listen needs --domains",
        ),
        (&["--domains", "missing.json"], "cannot resolve --domains"),
        (
            &["--domains", "domains.json", "--git"],
            "does not combine with --git",
        ),
    ];
    for (args, says) in cases {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(says), "{args:?}: {stderr}");
    }
}

#[test]
fn tenant_flags_keep_working_beside_a_domain_set() {
    let root = one_live();
    set_domains(&root, &[(NEW, "live")]);
    let server = Server::start(&root, &["--tenant", OLD, "--domains", "domains.json"]);
    wait_for(
        || server.get(NEW, "/resmud/core").status == 200,
        "the live domain",
    );
    assert_eq!(server.get(OLD, "/resmud/core").status, 200);
    set_domains(&root, &[]);
    wait_for(
        || server.get(NEW, "/resmud/core").status == 421,
        "the domain removed",
    );
    assert_eq!(
        server.get(OLD, "/resmud/core").status,
        200,
        "a --tenant host stays"
    );
}

/// Wait two reads of the set, then the permission's answer for `host`.
fn settled(permission: SocketAddr, host: &str) -> Response {
    std::thread::sleep(Duration::from_secs(5));
    ask(permission, host)
}

fn never_shares(new: &str, target: &str) {
    let root = one_live();
    // A nested directory with a registry of its own, so only the overlap refuses it.
    write_site(&root, &format!("{OLD}/sub"), "Hidden");
    std::os::unix::fs::symlink(root.join(target), root.join(new)).expect("symlink");
    let (server, permission) = with_domains(&root, &[]);
    set_domains(&root, &[(OLD, "live"), (new, "live")]);
    let answer = settled(permission, new);
    assert_eq!(answer.status, 404, "{new} -> {target}: {}", answer.body);
    assert!(answer.body.contains("shares files"), "{}", answer.body);
    assert_eq!(
        server.get(new, "/resmud/core").status,
        421,
        "{new} -> {target}"
    );
    assert_eq!(server.get(OLD, "/resmud/core").status, 200);
    assert_eq!(ask(permission, OLD).status, 200);
}

#[test]
fn a_new_domain_never_shares_a_directory_with_a_held_one_whatever_it_sorts_as() {
    // OLD is iriref.org: one name sorts before it and one after.
    for new in ["aaa.example", "zzz.example"] {
        never_shares(new, OLD);
        never_shares(new, &format!("{OLD}/sub"));
    }
}

#[test]
fn a_domain_whose_directory_holds_the_domain_set_is_refused() {
    let root = scratch_root();
    write_site(&root, "holder", "Secret");
    std::fs::create_dir_all(root.join("sets")).expect("sets");
    write_site(&root, OLD, "Weapon");
    std::os::unix::fs::symlink(root.join("sets"), root.join("aaa.example")).expect("symlink");
    // A registry in the set's directory, so only the set refuses it.
    std::fs::copy(
        root.join("holder/registry.json"),
        root.join("sets/registry.json"),
    )
    .expect("registry");
    let write = |domains: &str| {
        std::fs::write(root.join("sets/domains.json"), domains).expect("set");
    };
    write(r#"{"domains":[{"host":"iriref.org","state":"live","since":"2026-12-29"}]}"#);
    let server = Server::start(
        &root,
        &[
            "--domains",
            "sets/domains.json",
            "--ask-listen",
            "127.0.0.1:0",
        ],
    );
    let ask_at = server.ask.expect("the permission's address");
    wait_for(|| server.get(OLD, "/resmud/core").status == 200, "OLD");
    write(
        r#"{"domains":[{"host":"iriref.org","state":"live","since":"2026-12-29"},
        {"host":"aaa.example","state":"live","since":"2026-12-29"}]}"#,
    );
    let answer = settled(ask_at, "aaa.example");
    assert_eq!(answer.status, 404, "{}", answer.body);
    assert!(answer.body.contains("domain set"), "{}", answer.body);
    assert_eq!(server.get("aaa.example", "/domains.json").status, 421);
}

const REDIRECT: &str = r#"{"namespaces":[{"prefix":"resmud","owner":"urn:cap:name:admin:resmud","strategy":"redirect","target":"https://elsewhere.example/resmud/"}]}"#;

#[test]
fn one_domains_redirect_does_not_depend_on_another_domain() {
    let root = one_live();
    std::fs::write(root.join(OLD).join("registry.json"), REDIRECT).expect("redirect");
    let (server, _) = with_domains_waiting(&root, &[]);
    let png = |server: &Server| {
        server
            .get_with(OLD, "/resmud/x", &[("Accept", "image/png")])
            .status
    };
    assert_eq!(png(&server), 302, "alone");
    // NEW, live, hosts resmud.
    set_domains(&root, &[(OLD, "live"), (NEW, "live")]);
    wait_for(|| server.get(NEW, "/resmud/core").status == 200, "NEW");
    assert_eq!(png(&server), 302, "beside a hosted resmud");
    // NEW's registry breaks while it is held.
    std::fs::write(root.join(NEW).join("registry.json"), "{oops").expect("broken");
    assert_eq!(png(&server), 302, "beside a broken registry");
    // NEW's directory goes away.
    std::fs::remove_dir_all(root.join(NEW)).expect("gone");
    assert_eq!(png(&server), 302, "beside a domain whose directory is gone");
}

#[test]
fn a_redirect_does_not_depend_on_another_tenant() {
    let root = one_live();
    std::fs::write(root.join(OLD).join("registry.json"), REDIRECT).expect("redirect");
    let server = Server::start(&root, &["--tenant", OLD, "--tenant", NEW]);
    let answer = server.get_with(OLD, "/resmud/x", &[("Accept", "image/png")]);
    assert_eq!(answer.status, 302, "{}", answer.body);
    // The hosted one keeps its strict faces.
    let answer = server.get_with(NEW, "/resmud/core", &[("Accept", "image/png")]);
    assert_eq!(answer.status, 406, "{}", answer.body);
}

/// `with_domains`, waiting for OLD to answer anything but 421.
fn with_domains_waiting(root: &Path, more: &[&str]) -> (Server, SocketAddr) {
    let mut args = vec!["--domains", "domains.json", "--ask-listen", "127.0.0.1:0"];
    args.extend_from_slice(more);
    let server = Server::start(root, &args);
    let ask_at = server.ask.expect("the permission's address");
    wait_for(|| ask(ask_at, OLD).status == 200, "OLD live");
    (server, ask_at)
}

#[test]
fn a_domain_added_while_running_is_counted_under_its_own_directory() {
    let root = one_live();
    let (server, _) = with_domains(&root, &["--count-names", "--flush-every", "1"]);
    set_domains(&root, &[(OLD, "live"), (NEW, "live")]);
    wait_for(|| server.get(NEW, "/resmud/core").status == 200, "NEW");
    let seen = |dir: PathBuf| {
        std::fs::read_dir(dir)
            .map(|entries| entries.count())
            .unwrap_or(0)
    };
    wait_for(
        || seen(root.join(NEW).join("seen")) > 0,
        "NEW's count on disk",
    );
    assert_eq!(seen(root.join("seen")), 0, "counted under the root");
    // OLD's own files hold OLD's requests only: NEW's directory is NEW's alone.
    assert!(!root.join(OLD).join(NEW).exists());
}

#[test]
fn counts_of_a_suspended_domain_are_flushed() {
    let root = one_live();
    set_domains(&root, &[(OLD, "live"), (NEW, "live")]);
    let (server, _) = with_domains(&root, &["--count-names", "--flush-every", "3600"]);
    wait_for(|| server.get(NEW, "/resmud/core").status == 200, "NEW");
    set_domains(&root, &[(OLD, "live"), (NEW, "suspended")]);
    wait_for(
        || {
            std::fs::read_dir(root.join(NEW).join("seen"))
                .map(|e| e.count() > 0)
                .unwrap_or(false)
        },
        "NEW's count flushed on suspension",
    );
}

#[test]
fn a_domain_set_path_that_starts_is_read() {
    for name in ["./domains.json", "my domains.json", "link.json", "ABSOLUTE"] {
        let root = one_live();
        if name == "my domains.json" {
            std::fs::copy(root.join("domains.json"), root.join(name)).expect("copy");
        }
        if name == "link.json" {
            std::os::unix::fs::symlink(root.join("domains.json"), root.join(name))
                .expect("symlink");
        }
        let path = if name == "ABSOLUTE" {
            root.join("domains.json").display().to_string()
        } else {
            name.to_string()
        };
        // One run decides: a server that starts serves the set, one that exits says
        // how to name it.
        match Server::start_or_exit(&root, &["--domains", &path]) {
            Ok(server) => wait_for(
                || server.get(OLD, "/resmud/core").status == 200,
                &format!("OLD served with --domains {path:?}"),
            ),
            Err(printed) => assert!(printed.contains("write --domains"), "{path:?}: {printed}"),
        }
    }
}

#[test]
fn a_restart_with_a_broken_set_serves_the_tenants_and_says_so_once() {
    let root = one_live();
    std::fs::write(root.join("domains.json"), "{").expect("a broken set");
    let server = Server::start(&root, &["--tenant", NEW, "--domains", "domains.json"]);
    wait_for(
        || server.says("none was accepted since this server started") > 0,
        "the refusal",
    );
    assert_eq!(server.get(NEW, "/resmud/core").status, 200);
    assert_eq!(server.get(OLD, "/resmud/core").status, 421);
    // Two more reads of the same broken set add no line.
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        server.says("none was accepted since this server started"),
        1
    );
    set_domains(&root, &[(OLD, "live")]);
    wait_for(|| server.get(OLD, "/resmud/core").status == 200, "OLD");
}

#[test]
fn a_host_given_both_ways_is_served_by_the_tenant_flag_and_said_once() {
    let root = one_live();
    let server = Server::start(&root, &["--tenant", OLD, "--domains", "domains.json"]);
    let line = "domain iriref.org is served by --tenant";
    wait_for(|| server.says(line) > 0, "the line");
    // Leaving the set changes nothing for a --tenant host.
    set_domains(&root, &[(OLD, "suspended")]);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(server.get(OLD, "/resmud/core").status, 200);
    assert_eq!(server.says(line), 1);
}

#[test]
fn a_directory_outside_the_root_is_refused() {
    let root = one_live();
    let outside = scratch_root();
    write_site(&outside, "elsewhere", "Foreign");
    std::os::unix::fs::symlink(outside.join("elsewhere"), root.join("aaa.example"))
        .expect("symlink");
    let (server, permission) = with_domains(&root, &[]);
    set_domains(&root, &[(OLD, "live"), ("aaa.example", "live")]);
    let answer = settled(permission, "aaa.example");
    assert_eq!(answer.status, 404, "{}", answer.body);
    assert!(answer.body.contains("outside --root"), "{}", answer.body);
    assert_eq!(server.get("aaa.example", "/resmud/core").status, 421);
}

#[test]
fn a_live_domain_whose_directory_goes_gets_no_and_the_rest_answer() {
    let root = one_live();
    set_domains(&root, &[(OLD, "live"), (NEW, "live")]);
    let (server, permission) = with_domains(&root, &[]);
    wait_for(|| ask(permission, NEW).status == 200, "NEW");
    std::fs::rename(root.join(NEW), root.join("away")).expect("move it");
    assert_eq!(ask(permission, NEW).status, 404);
    wait_for(
        || server.get(NEW, "/resmud/core").status == 421,
        "NEW dropped",
    );
    assert_eq!(server.get(OLD, "/resmud/core").status, 200);
}

#[test]
fn a_new_since_starts_from_an_empty_cache() {
    let root = one_live();
    let (server, _) = with_domains(&root, &["--cache-files"]);
    let term = |term: &str| server.get(OLD, "/resmud/core").body.contains(term);
    assert!(term("Weapon"));
    write_site(&root, OLD, "Shield");
    // Suspended and live again between two reads leaves only a new `since`.
    let next = root.join("domains.json.next");
    std::fs::write(
        &next,
        r#"{"domains":[{"host":"iriref.org","state":"live","since":"2026-12-29T21:00:00Z"}]}"#,
    )
    .expect("set");
    std::fs::rename(next, root.join("domains.json")).expect("set in place");
    wait_for(|| term("Shield"), "the changed file");
}

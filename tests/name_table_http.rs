//! A redirect namespace's table of names, through the real `ikigai-name-server`
//! binary (ledger #5412): a row, a row with its own status, a retired row, a missing
//! name with and without `"names": "exact"`, a row over a rule, three segments, a
//! private namespace, a bad and a missing table, and what a stranger and the log read.
//! The measurement at the end is run by hand.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REGISTRY: &str = r#"{"namespaces":[
  {"prefix":"open","owner":"urn:cap:name:admin:open","strategy":"redirect",
   "target":"https://open.example/","table":"urn:file:open.names.json",
   "rules":[{"match":"a/{x}","target":"https://rule.example/{x}"}]},
  {"prefix":"exact","owner":"urn:cap:name:admin:exact","strategy":"redirect",
   "names":"exact","table":"urn:file:exact.names.json"},
  {"prefix":"hidden","owner":"urn:cap:name:admin:hidden","strategy":"redirect",
   "names":"exact","table":"urn:file:exact.names.json","public":false},
  {"prefix":"broken","owner":"urn:cap:name:admin:broken","strategy":"redirect",
   "names":"exact","table":"urn:file:broken.names.json"},
  {"prefix":"missing","owner":"urn:cap:name:admin:missing","strategy":"redirect",
   "names":"exact","table":"urn:file:no-such.names.json"},
  {"prefix":"plain","owner":"urn:cap:name:admin:plain","strategy":"redirect",
   "target":"https://plain.example/"}
]}"#;

const OPEN: &str = r#"{"rows":[
  {"name":"a/b","target":"https://row.example/ab"},
  {"name":"x/y/z","target":"https://row.example/xyz","status":308},
  {"name":"gone","retired":"withdrawn by its author"}
]}"#;

const EXACT: &str = r#"{"rows":[{"name":"held","target":"https://row.example/held"}]}"#;

const BROKEN: &str = r#"{"rows":[{"name":"held","target":"https://secret.example/"},{"name":"held","retired":"x"}]}"#;

fn server() -> Server {
    Server::start(
        &[
            ("registry.json", REGISTRY),
            ("open.names.json", OPEN),
            ("exact.names.json", EXACT),
            ("broken.names.json", BROKEN),
        ],
        &[],
    )
}

/// A scratch root no other server in this process shares.
fn scratch_root() -> PathBuf {
    // Nanos alone are not unique: the clock ticks coarser than its unit
    // (microseconds on macOS), so two tests starting together read the same
    // value. The counter is what disambiguates (ledger #163).
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "ikigai-name-http-{}-{nanos}-{n}",
        std::process::id()
    ))
}

/// Whether an HTTP server answers at `addr`. A connection alone proves nothing: the
/// port just released stays open in any child another test has forked but not yet
/// exec'd, which accepts the connection and then closes it, before this server listens.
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

/// A running server over a scratch root, killed and cleaned up on drop.
struct Server {
    child: Child,
    addr: SocketAddr,
    root: PathBuf,
}

impl Server {
    fn start(files: &[(&str, &str)], args: &[&str]) -> Server {
        let root = scratch_root();
        std::fs::create_dir_all(&root).expect("scratch root");
        for (name, text) in files {
            std::fs::write(root.join(name), text).expect("a file");
        }
        let log = std::fs::File::create(root.join("server.log")).expect("a log");

        // An ephemeral port, released for the server to take. Another process
        // could take it in between; the server would then fail to bind and
        // exit, which the check after the readiness wait reports.
        let addr = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("an ephemeral port");

        let child = Command::new(env!("CARGO_BIN_EXE_ikigai-name-server"))
            .arg("--listen")
            .arg(addr.to_string())
            .arg("--root")
            .arg(&root)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn ikigai-name-server");
        let mut server = Server { child, addr, root };

        let deadline = Instant::now() + Duration::from_secs(20);
        while !answers_http(server.addr) {
            if let Some(status) = server.child.try_wait().expect("poll the server") {
                panic!("ikigai-name-server exited before listening: {status}");
            }
            assert!(Instant::now() < deadline, "server never listened");
            std::thread::sleep(Duration::from_millis(25));
        }
        if let Some(status) = server.child.try_wait().expect("poll the server") {
            panic!(
                "ikigai-name-server exited (port {} taken?): {status}",
                server.addr
            );
        }
        server
    }

    /// One `GET`, `Connection: close`, read to EOF.
    fn get(&self, target: &str, accept: Option<&str>) -> Response {
        let mut stream = TcpStream::connect(self.addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        let mut request = format!("GET {target} HTTP/1.1\r\nHost: {}\r\n", self.addr);
        if let Some(accept) = accept {
            request.push_str(&format!("Accept: {accept}\r\n"));
        }
        request.push_str("Connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).expect("send");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("receive");
        Response::parse(&raw)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // `wait`, not `try_wait`: reap it, so no zombie outlives the test.
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Response {
    status: u16,
    location: Option<String>,
    body: String,
}

impl Response {
    fn parse(raw: &[u8]) -> Response {
        let text = String::from_utf8_lossy(raw);
        let (head, body) = text.split_once("\r\n\r\n").expect("a header block");
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .expect("a status line");
        let headers: Vec<(&str, &str)> = lines.filter_map(|l| l.split_once(':')).collect();
        let header = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_string())
        };
        Response {
            status,
            location: header("location"),
            body: body.to_string(),
        }
    }
}

/// Main routes a path of two segments, so a longer name is asked with `%2F`, which
/// decodes to the `/` it stands for (PR #74 adds the longer routes).
#[test]
fn rows_rules_and_the_target_answer_in_order() {
    let s = server();
    let r = s.get("/open/a%2Fb", None);
    assert_eq!(
        (r.status, r.location.as_deref()),
        (302, Some("https://row.example/ab")),
        "a row: {}",
        r.body
    );
    let r = s.get("/open/x%2Fy%2Fz", None);
    assert_eq!(
        (r.status, r.location.as_deref()),
        (308, Some("https://row.example/xyz")),
        "its own status, three segments"
    );
    let r = s.get("/open/a%2Fc", None);
    assert_eq!(
        (r.status, r.location.as_deref()),
        (302, Some("https://rule.example/c")),
        "the rule, under the row"
    );
    let r = s.get("/open/nothing", None);
    assert_eq!(
        (r.status, r.location.as_deref()),
        (302, Some("https://open.example/")),
        "no exact: the target"
    );
}

#[test]
fn a_retired_row_is_gone_and_an_unheld_name_under_exact_is_not_found() {
    let s = server();
    let r = s.get("/open/gone", None);
    assert_eq!(r.status, 410, "{}", r.body);
    assert!(r.body.contains("withdrawn by its author"), "{}", r.body);
    let r = s.get("/exact/held", None);
    assert_eq!(
        (r.status, r.location.as_deref()),
        (302, Some("https://row.example/held"))
    );
    let r = s.get("/exact/other", None);
    assert_eq!(r.status, 404, "{}", r.body);
    assert!(r.location.is_none());
}

#[test]
fn a_private_namespace_is_not_found_to_a_stranger() {
    let s = server();
    let r = s.get("/hidden/held", None);
    assert_eq!(r.status, 404, "{}", r.body);
    assert!(!r.body.contains("row.example"), "{}", r.body);
}

#[test]
fn a_bad_table_is_a_500_that_names_no_row_and_the_log_names_it() {
    let s = server();
    let r = s.get("/broken/held", None);
    assert_eq!(r.status, 500, "{}", r.body);
    assert!(
        r.body.contains("broken.names.json") && r.body.contains("is refused"),
        "{}",
        r.body
    );
    assert!(
        !r.body.contains("secret.example") && !r.body.contains("row 2"),
        "{}",
        r.body
    );
    let log = std::fs::read_to_string(s.root.join("server.log")).unwrap();
    assert!(log.contains("row 2 (\"held\") repeats"), "{log}");
    // Every other namespace is served meanwhile.
    assert_eq!(s.get("/open/a%2Fb", None).status, 302);
    assert_eq!(s.get("/plain/x", None).status, 302);
}

#[test]
fn a_missing_table_is_a_500_and_never_a_404() {
    let s = server();
    let r = s.get("/missing/anything", None);
    assert_eq!(r.status, 500, "{}", r.body);
    assert!(r.body.contains("no-such.names.json"), "{}", r.body);
    assert_eq!(s.get("/plain/x", None).status, 302);
    // The reason goes to the log once, when it is first found ...
    assert_eq!(s.get("/missing/other", None).status, 500);
    let refusals = || {
        std::fs::read_to_string(s.root.join("server.log"))
            .unwrap()
            .lines()
            .filter(|l| {
                l.contains("no-such.names.json")
                    && l.contains("\"missing\"")
                    && l.contains("cannot be read")
            })
            .count()
    };
    assert_eq!(refusals(), 1, "logged once");
    // ... and again only after the table has been read in between.
    std::fs::write(s.root.join("no-such.names.json"), EXACT).unwrap();
    assert_eq!(s.get("/missing/held", None).status, 302);
    std::fs::remove_file(s.root.join("no-such.names.json")).unwrap();
    assert_eq!(s.get("/missing/held", None).status, 500);
    assert_eq!(s.get("/missing/held", None).status, 500);
    assert_eq!(refusals(), 2, "logged again after a read in between");
}

#[test]
fn the_resolution_says_a_row_answered() {
    let s = server();
    let r = s.get("/-/resolution/iri/exact/held?as=application/json", None);
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        r.body.contains("\"row\": \"held\"") || r.body.contains("\"row\":\"held\""),
        "{}",
        r.body
    );
    let r = s.get("/-/resolution/iri/exact/held?as=text/plain", None);
    assert!(r.body.contains("\trow:held"), "{}", r.body);
}

/// The measurement in the pull request, through the server at 10,000 and 100,000 rows,
/// with and without `--cache-files`: `cargo test --release --all-features --test
/// name_table_http -- --ignored --nocapture measure`.
#[test]
#[ignore = "a measurement, run by hand"]
fn measure() {
    for rows in [10_000, 100_000] {
        let table = {
            let rows: Vec<String> = (0..rows)
                .map(|i| format!(r#"{{"name":"n/{i}","target":"https://row.example/{i}"}}"#))
                .collect();
            format!(r#"{{"rows":[{}]}}"#, rows.join(",\n"))
        };
        for args in [&[][..], &["--cache-files"][..]] {
            let s = Server::start(
                &[
                    ("registry.json", REGISTRY),
                    ("open.names.json", &table),
                    ("exact.names.json", EXACT),
                    ("broken.names.json", BROKEN),
                ],
                args,
            );
            let time = |label: &str, n: u32, path: &dyn Fn(u32) -> String, want: u16| {
                let start = Instant::now();
                for i in 0..n {
                    let r = s.get(&path(i), None);
                    assert_eq!(r.status, want, "{}", r.body);
                }
                println!(
                    "{rows} rows {args:?}: {label}: {:.3} ms per request over {n}",
                    start.elapsed().as_secs_f64() * 1000.0 / f64::from(n)
                );
            };
            time("first read (parses)", 1, &|_| "/open/n%2F1".into(), 302);
            time("no table (baseline)", 500, &|i| format!("/plain/x{i}"), 302);
            time(
                "row read",
                500,
                &|i| format!("/open/n%2F{}", i * 7 % rows),
                302,
            );
            // Change the table; with --cache-files nothing tells the server, so only
            // the uncached mode reads the change.
            std::fs::write(
                s.root.join("open.names.json"),
                table.replace("row.example", "row2.example"),
            )
            .unwrap();
            time(
                "first read after a change",
                1,
                &|_| "/open/n%2F2".into(),
                302,
            );
            time(
                "row read after",
                200,
                &|i| format!("/open/n%2F{}", i * 11 % rows),
                302,
            );
        }
    }
}

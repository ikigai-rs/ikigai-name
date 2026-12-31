//! A domain's setup reads DNS: the TXT record that proves control, its CNAME, and the top of a
//! zone. Through the real binary, against a DNS server this test runs itself: nothing here asks
//! the real DNS.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hickory_resolver::proto::op::{Message, MessageType, ResponseCode};
use hickory_resolver::proto::rr::rdata::{A, CNAME, SOA, TXT};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use ikigai_name_console::dns::{FRESH, LONGEST, PER_DOMAIN};
use ikigai_name_console::store::{State, Store};
use serde_json::Value;

const HOST: &str = "id.example.org";
const TOP: &str = "example.net";
const RESOLVER: &str = "resolver.example";
const AT: &str = "2026-12-30T10:00:00Z";

// ---- a DNS server of the test's own ------------------------------------------------------

#[derive(Default)]
struct Zone {
    records: HashMap<(String, RecordType), Vec<RData>>,
    /// Names asked about that get no answer at all.
    silent: Vec<String>,
}

struct Dns {
    at: SocketAddr,
    zone: Arc<Mutex<Zone>>,
    asked: Arc<AtomicUsize>,
}

impl Dns {
    fn start() -> Dns {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = socket.local_addr().unwrap();
        let zone = Arc::new(Mutex::new(Zone::default()));
        let asked = Arc::new(AtomicUsize::new(0));
        let (z, a) = (zone.clone(), asked.clone());
        z.lock().unwrap().records.insert(
            (RESOLVER.into(), RecordType::A),
            vec![RData::A(A::new(192, 0, 2, 7))],
        );
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    return;
                };
                let Ok(query) = Message::from_vec(&buf[..n]) else {
                    continue;
                };
                a.fetch_add(1, Ordering::SeqCst);
                let Some(q) = query.queries.first().cloned() else {
                    continue;
                };
                let name = q.name().to_ascii().trim_end_matches('.').to_lowercase();
                let zone = z.lock().unwrap();
                if zone.silent.contains(&name) {
                    continue;
                }
                let mut answer = Message::new(
                    query.metadata.id,
                    MessageType::Response,
                    query.metadata.op_code,
                );
                answer.metadata.recursion_desired = query.metadata.recursion_desired;
                answer.metadata.recursion_available = true;
                answer.metadata.authoritative = true;
                answer.add_query(q.clone());
                let mut found = zone
                    .records
                    .get(&(name.clone(), q.query_type()))
                    .cloned()
                    .unwrap_or_default();
                // A CNAME answers every question about its name.
                if found.is_empty() && q.query_type() != RecordType::CNAME {
                    found = zone
                        .records
                        .get(&(name.clone(), RecordType::CNAME))
                        .cloned()
                        .unwrap_or_default();
                }
                let known = zone.records.keys().any(|(n, _)| *n == name);
                if !known {
                    answer.metadata.response_code = ResponseCode::NXDomain;
                }
                let owner = Name::from_ascii(format!("{name}.")).unwrap();
                for data in found {
                    answer.add_answer(Record::from_rdata(owner.clone(), 1, data));
                }
                if let Ok(bytes) = answer.to_vec() {
                    let _ = socket.send_to(&bytes, from);
                }
            }
        });
        Dns { at, zone, asked }
    }

    /// Change a record, and wait until the console's last answers are stale.
    fn set(&self, name: &str, kind: RecordType, data: Vec<RData>) {
        std::thread::sleep(FRESH + Duration::from_millis(100));
        self.zone
            .lock()
            .unwrap()
            .records
            .insert((name.into(), kind), data);
    }
}

fn txt(strings: &[&str]) -> RData {
    RData::TXT(TXT::new(strings.iter().map(|s| s.to_string()).collect()))
}

fn cname(to: &str) -> RData {
    RData::CNAME(CNAME(Name::from_ascii(format!("{to}.")).unwrap()))
}

fn soa(at: &str) -> RData {
    let n = |s: &str| Name::from_ascii(format!("{s}.")).unwrap();
    RData::SOA(SOA::new(
        n(&format!("ns.{at}")),
        n(&format!("admin.{at}")),
        1,
        60,
        60,
        60,
        60,
    ))
}

// ---- the console --------------------------------------------------------------------------

struct Console {
    child: Child,
    http: SocketAddr,
}
impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn folder(tag: &str, live: bool) -> Folder {
    let dir = std::env::temp_dir().join(format!("name-dns-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir).unwrap();
    for host in [HOST, TOP] {
        let state = live.then_some(State::Live);
        store.put_domain(host, state, AT, "test").unwrap();
    }
    Folder(dir)
}

fn console(dir: &Folder, dns: &Dns, person: &str) -> Console {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ikigai-name-console"))
        .arg(&dir.0)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--resolver",
            RESOLVER,
            "--as",
            person,
        ])
        .args(["--dns", &dns.at.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let http = loop {
        let line = lines
            .next()
            .expect("the console says where it listens")
            .unwrap();
        if let Some(rest) = line.strip_prefix("ikigai-name-console: http://") {
            break rest.split(['/', ' ']).next().unwrap().parse().unwrap();
        }
    };
    std::thread::spawn(move || lines.for_each(drop));
    Console { child, http }
}

fn get(c: &Console, path: &str, accept: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(c.http).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {}\r\nAccept: {accept}\r\nConnection: close\r\n\r\n",
        c.http
    )
    .unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).unwrap();
    let answer = String::from_utf8_lossy(&answer).into_owned();
    (answer[9..12].parse().unwrap(), answer)
}

fn setup(c: &Console, host: &str) -> Value {
    let (code, answer) = get(c, &format!("/domain/name/{host}/setup"), "application/json");
    assert_eq!(code, 200, "{answer}");
    let body = &answer[answer.find("\r\n\r\n").unwrap() + 4..];
    let start = body.find('{').unwrap();
    let end = body.rfind('}').unwrap();
    serde_json::from_str(&body[start..=end]).unwrap()
}

fn page(c: &Console, host: &str) -> String {
    let (code, answer) = get(c, &format!("/domain/name/{host}/setup"), "text/html");
    assert_eq!(code, 200, "{answer}");
    answer
}

fn value(set: &Value) -> String {
    set["proof"]["record"]["value"]
        .as_str()
        .unwrap()
        .to_string()
}

// ---- the tests ----------------------------------------------------------------------------

#[test]
fn a_proof_is_made_for_each_domain_and_person_and_kept_across_a_restart() {
    let dns = Dns::start();
    let dir = folder("proof", false);
    let (mine, top) = {
        let c = console(&dir, &dns, "ann");
        let set = setup(&c, HOST);
        assert_eq!(set["proof"]["record"]["type"], "TXT");
        assert_eq!(
            set["proof"]["record"]["name"],
            format!("_ikigai-name.{HOST}.")
        );
        assert_eq!(set["proof"]["says"], "missing");
        assert_eq!(set["ok"], false);
        // The page shows the record as text to copy.
        assert!(page(&c, HOST).contains(&value(&set)));
        // The OpenAPI document says what setup answers now.
        let (code, described) = get(
            &c,
            &format!("/domain/name/{HOST}/setup?description"),
            "application/json",
        );
        assert_eq!(code, 200, "{described}");
        assert!(described.contains("_ikigai-name") && described.contains("retry_after"));
        (value(&set), value(&setup(&c, TOP)))
    };
    let hex = mine.strip_prefix("ikigai-name-proof=").unwrap();
    assert!(
        hex.len() >= 32 && hex.chars().all(|c| c.is_ascii_hexdigit()),
        "{mine}: 128 bits"
    );
    assert_ne!(mine, top, "each domain has its own");
    // In the console's own folder, and nowhere the resolver reads.
    assert!(dir.0.join("console/proof-key").is_file());
    let again = console(&dir, &dns, "ann");
    assert_eq!(
        value(&setup(&again, HOST)),
        mine,
        "the same after a restart"
    );
    drop(again);
    let someone = console(&dir, &dns, "bob");
    assert_ne!(
        value(&setup(&someone, HOST)),
        mine,
        "each person has their own"
    );
}

#[test]
fn a_domain_is_set_up_by_its_txt_record_and_a_cname_among_other_records() {
    let dns = Dns::start();
    let dir = folder("ok", true);
    let c = console(&dir, &dns, "ann");
    let proof = value(&setup(&c, HOST));
    let (head, tail) = proof.split_at(10);
    dns.set(HOST, RecordType::CNAME, vec![cname(RESOLVER)]);
    // More than one TXT record, ours split in two strings: ordinary.
    dns.set(
        &format!("_ikigai-name.{HOST}"),
        RecordType::TXT,
        vec![
            txt(&["v=spf1 -all"]),
            txt(&[head, tail]),
            txt(&["someone else's"]),
        ],
    );
    let set = setup(&c, HOST);
    assert_eq!(set["proof"]["says"], "ok", "{set}");
    assert_eq!(set["points"]["says"], "ok", "{set}");
    assert_eq!(set["points"]["cname"][0], RESOLVER);
    assert_eq!(set["ok"], true, "{set}");
    assert!(page(&c, HOST).contains(&format!("{HOST} is set up.")));
}

#[test]
fn the_top_of_a_zone_takes_an_address_record_and_says_a_cname_cannot_be_there() {
    let dns = Dns::start();
    let dir = folder("top", true);
    let c = console(&dir, &dns, "ann");
    dns.set(TOP, RecordType::SOA, vec![soa(TOP)]);
    dns.set(TOP, RecordType::A, vec![RData::A(A::new(198, 51, 100, 1))]);
    let set = setup(&c, TOP);
    assert_eq!(set["points"]["zone_top"], true, "{set}");
    assert_eq!(set["points"]["says"], "wrong");
    assert_eq!(set["record"]["type"], "A");
    assert_eq!(set["record"]["value"], "192.0.2.7");
    let shown = page(&c, TOP);
    assert!(
        shown.contains("where DNS allows no CNAME record"),
        "{shown}"
    );
    assert!(shown.contains("198.51.100.1"), "what was found is said");
    dns.set(TOP, RecordType::A, vec![RData::A(A::new(192, 0, 2, 7))]);
    let set = setup(&c, TOP);
    assert_eq!(set["points"]["ok"], true, "{set}");
}

#[test]
fn a_wrong_record_says_what_was_found_escaped_and_bounded() {
    let dns = Dns::start();
    let dir = folder("wrong", false);
    let c = console(&dir, &dns, "ann");
    dns.set(HOST, RecordType::CNAME, vec![cname("elsewhere.example")]);
    let long: Vec<String> = (0..4).map(|i| format!("{i:x}").repeat(200)).collect();
    let long: Vec<&str> = long.iter().map(String::as_str).collect();
    dns.set(
        &format!("_ikigai-name.{HOST}"),
        RecordType::TXT,
        vec![txt(&["<script>alert(1)</script>"]), txt(&long)],
    );
    let set = setup(&c, HOST);
    assert_eq!(set["proof"]["says"], "wrong", "{set}");
    assert_eq!(set["points"]["says"], "wrong");
    let found = set["proof"]["found"].as_array().unwrap();
    assert!(
        found.iter().any(|f| f == "<script>alert(1)</script>"),
        "an answer is data: {set}"
    );
    for f in found {
        assert!(
            f.as_str().unwrap().chars().count() <= LONGEST + 1,
            "bounded: {f}"
        );
    }
    let shown = page(&c, HOST);
    assert!(!shown.contains("<script>alert"), "escaped");
    assert!(
        shown.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{shown}"
    );
    assert!(
        shown.contains("is a CNAME for elsewhere.example"),
        "{shown}"
    );
    assert!(shown.len() < 64 * 1024, "the long answer was cut");
}

#[test]
fn an_answer_that_never_comes_is_said_in_time() {
    let dns = Dns::start();
    let dir = folder("silent", false);
    let c = console(&dir, &dns, "ann");
    {
        let mut zone = dns.zone.lock().unwrap();
        zone.silent.push(HOST.into());
        zone.silent.push(format!("_ikigai-name.{HOST}"));
    }
    std::thread::sleep(FRESH + Duration::from_millis(100));
    let began = Instant::now();
    let set = setup(&c, HOST);
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(set["proof"]["says"], "unknown", "{set}");
    assert_eq!(set["points"]["says"], "unknown", "{set}");
    assert!(
        set["failed"][0].as_str().unwrap().contains("no answer"),
        "{set}"
    );
    assert!(page(&c, HOST).contains("Not known yet"));
}

#[test]
fn too_many_checks_are_refused_with_when_to_ask_again() {
    let dns = Dns::start();
    let dir = folder("limit", false);
    let c = console(&dir, &dns, "ann");
    for _ in 0..PER_DOMAIN {
        assert_eq!(setup(&c, HOST)["asked"], true);
        // A look within a moment of the last uses its answers, and asks nothing.
        let before = dns.asked.load(Ordering::SeqCst);
        setup(&c, HOST);
        assert_eq!(dns.asked.load(Ordering::SeqCst), before);
        std::thread::sleep(FRESH + Duration::from_millis(100));
    }
    let before = dns.asked.load(Ordering::SeqCst);
    let set = setup(&c, HOST);
    assert_eq!(set["asked"], false, "{set}");
    let wait = set["retry_after"].as_u64().unwrap();
    assert!((1..=61).contains(&wait), "{wait}");
    assert_eq!(
        dns.asked.load(Ordering::SeqCst),
        before,
        "no question asked"
    );
    // The record is still there to copy.
    assert!(set["proof"]["record"]["value"].is_string());
    assert!(page(&c, HOST).contains("Check again in"));
}

#[test]
fn a_domain_nobody_added_is_not_found_and_asks_dns_nothing() {
    let dns = Dns::start();
    let dir = folder("absent", false);
    let c = console(&dir, &dns, "ann");
    let (code, _) = get(&c, "/domain/name/nobody.example/setup", "application/json");
    assert_eq!(code, 404);
    let (code, _) = get(&c, "/domain/name/nobody.example/setup", "text/html");
    assert_eq!(code, 404);
    assert_eq!(dns.asked.load(Ordering::SeqCst), 0);
}

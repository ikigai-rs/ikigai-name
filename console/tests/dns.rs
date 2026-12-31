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
use hickory_resolver::proto::rr::rdata::{A, AAAA, CNAME, SOA, TXT};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType};
use ikigai_name_console::dns::{DEADLINE, FRESH, LONGEST, PER_DOMAIN};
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
    /// Questions answered SERVFAIL.
    servfail: Vec<(String, RecordType)>,
    /// What a CNAME question about a name is answered, whatever the zone says to the others.
    cname_said: HashMap<String, Vec<RData>>,
    /// Names whose answer comes only after this long.
    slow: HashMap<String, Duration>,
}

/// The answer to `name` and `kind` in `zone`, following CNAMEs as a recursive server does:
/// the records, each under its own name, and whether the first name is known at all.
fn answer(zone: &Zone, name: &str, kind: RecordType) -> (Vec<Record>, bool) {
    let mut records = Vec::new();
    let mut at = name.to_string();
    if let (RecordType::CNAME, Some(said)) = (kind, zone.cname_said.get(name)) {
        let owner = Name::from_ascii(format!("{name}.")).unwrap();
        for d in said {
            records.push(Record::from_rdata(owner.clone(), 1, d.clone()));
        }
        return (records, true);
    }
    for _ in 0..8 {
        let owner = Name::from_ascii(format!("{at}.")).unwrap();
        let direct = zone
            .records
            .get(&(at.clone(), kind))
            .cloned()
            .unwrap_or_default();
        if !direct.is_empty() || kind == RecordType::CNAME {
            records.extend(
                direct
                    .into_iter()
                    .map(|d| Record::from_rdata(owner.clone(), 1, d)),
            );
            break;
        }
        // A CNAME answers every question about its name, and the answer goes on from its target.
        let Some(RData::CNAME(to)) = zone
            .records
            .get(&(at.clone(), RecordType::CNAME))
            .and_then(|c| c.first().cloned())
        else {
            break;
        };
        records.push(Record::from_rdata(owner, 1, RData::CNAME(to.clone())));
        at = to.0.to_ascii().trim_end_matches('.').to_lowercase();
    }
    (records, zone.records.keys().any(|(n, _)| n == name))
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
            vec![
                RData::A(A::new(192, 0, 2, 7)),
                RData::A(A::new(192, 0, 2, 8)),
            ],
        );
        z.lock().unwrap().records.insert(
            (RESOLVER.into(), RecordType::AAAA),
            vec![RData::AAAA(AAAA::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7))],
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
                let mut reply = Message::new(
                    query.metadata.id,
                    MessageType::Response,
                    query.metadata.op_code,
                );
                reply.metadata.recursion_desired = query.metadata.recursion_desired;
                reply.metadata.recursion_available = true;
                reply.metadata.authoritative = true;
                reply.add_query(q.clone());
                if zone.servfail.contains(&(name.clone(), q.query_type())) {
                    reply.metadata.response_code = ResponseCode::ServFail;
                } else {
                    let (records, known) = answer(&zone, &name, q.query_type());
                    if !known {
                        reply.metadata.response_code = ResponseCode::NXDomain;
                    }
                    for r in records {
                        reply.add_answer(r);
                    }
                }
                let wait = zone.slow.get(&name).copied();
                drop(zone);
                let Ok(bytes) = reply.to_vec() else { continue };
                let socket = socket.try_clone().unwrap();
                match wait {
                    Some(wait) => {
                        std::thread::spawn(move || {
                            std::thread::sleep(wait);
                            let _ = socket.send_to(&bytes, from);
                        });
                    }
                    None => {
                        let _ = socket.send_to(&bytes, from);
                    }
                }
            }
        });
        Dns { at, zone, asked }
    }

    /// Wait until the console's last answers are stale, then change the zone.
    fn with(&self, change: impl FnOnce(&mut Zone)) {
        std::thread::sleep(FRESH + Duration::from_millis(100));
        change(&mut self.zone.lock().unwrap());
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
    // In the console's own folder, and nowhere the resolver reads; its owner's alone.
    let key = dir.0.join("console/proof-key");
    assert!(key.is_file());
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
    }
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
    // One row for each of the resolver's addresses, A or AAAA by its kind.
    let rows: Vec<(String, String)> = set["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["type"].as_str().unwrap().into(),
                r["value"].as_str().unwrap().into(),
            )
        })
        .collect();
    let want = |t: &str, v: &str| (t.to_string(), v.to_string());
    assert_eq!(
        rows,
        vec![
            want("A", "192.0.2.7"),
            want("A", "192.0.2.8"),
            want("AAAA", "2001:db8::7")
        ],
        "{set}"
    );
    let shown = page(&c, TOP);
    assert!(
        shown.contains("where DNS allows no CNAME record"),
        "{shown}"
    );
    assert!(shown.contains("198.51.100.1"), "what was found is said");
    for v in ["192.0.2.7", "192.0.2.8", "2001:db8::7"] {
        assert!(
            shown.contains(&format!("<td><p>{v}</p></td>")),
            "a row for {v}: {shown}"
        );
    }
    dns.set(TOP, RecordType::A, vec![RData::A(A::new(192, 0, 2, 7))]);
    let set = setup(&c, TOP);
    assert_eq!(set["points"]["ok"], true, "{set}");
}

#[test]
fn a_failed_soa_question_leaves_the_top_not_known_and_shows_both_choices() {
    let dns = Dns::start();
    let dir = folder("soa", false);
    let c = console(&dir, &dns, "ann");
    dns.with(|z| z.servfail.push((HOST.into(), RecordType::SOA)));
    let set = setup(&c, HOST);
    assert!(set["points"]["zone_top"].is_null(), "{set}");
    let types: Vec<&str> = set["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["CNAME", "A", "A", "AAAA"], "{set}");
    let shown = page(&c, HOST);
    assert!(shown.contains("It is not known whether"), "{shown}");
    assert!(shown.contains("add the CNAME record alone"), "{shown}");
    assert!(shown.contains("Add it when"), "{shown}");
    // A name below the top, answered: not the top, and the CNAME alone.
    dns.with(|z| z.servfail.clear());
    let set = setup(&c, HOST);
    assert_eq!(set["points"]["zone_top"], false, "{set}");
    assert_eq!(set["records"].as_array().unwrap().len(), 1, "{set}");
    assert!(!page(&c, HOST).contains("Add it when"));
}

#[test]
fn a_cname_to_an_inside_name_never_shows_its_address() {
    let dns = Dns::start();
    let dir = folder("inside", false);
    let c = console(&dir, &dns, "ann");
    dns.set(
        "metadata.inside.example",
        RecordType::A,
        vec![RData::A(A::new(10, 9, 8, 7))],
    );
    dns.set(
        HOST,
        RecordType::CNAME,
        vec![cname("metadata.inside.example")],
    );
    let (_, answer) = get(
        &c,
        &format!("/domain/name/{HOST}/setup"),
        "application/json",
    );
    assert!(!answer.contains("10.9.8.7"), "{answer}");
    assert!(
        answer.contains("metadata.inside.example"),
        "the CNAME is said: {answer}"
    );
    let set = setup(&c, HOST);
    assert_eq!(set["points"]["says"], "wrong", "{set}");
    let shown = page(&c, HOST);
    assert!(!shown.contains("10.9.8.7"), "{shown}");
}

/// The owner of a domain runs its name server, which may answer the question about a CNAME one
/// way and the question about an address another.
#[test]
fn an_inside_address_is_not_shown_when_the_cname_question_hides_the_cname() {
    let dns = Dns::start();
    let dir = folder("hides", false);
    let c = console(&dir, &dns, "ann");
    let inside = "metadata.inside.example";
    dns.set(inside, RecordType::A, vec![RData::A(A::new(10, 9, 8, 7))]);
    dns.set(HOST, RecordType::CNAME, vec![cname(inside)]);
    let never_said = |case: &str| {
        let set = setup(&c, HOST);
        assert!(!set.to_string().contains("10.9.8.7"), "{case}: {set}");
        assert_eq!(set["points"]["ok"], false, "{case}: {set}");
        assert_eq!(set["points"]["cname"][0], inside, "{case}: {set}");
        let shown = page(&c, HOST);
        assert!(!shown.contains("10.9.8.7"), "{case}: {shown}");
    };
    dns.with(|z| z.servfail.push((HOST.into(), RecordType::CNAME)));
    never_said("the CNAME question fails");
    dns.with(|z| {
        z.servfail.clear();
        z.cname_said.insert(HOST.into(), Vec::new());
    });
    never_said("the CNAME question says there is none");
    dns.with(|z| {
        z.cname_said.insert(HOST.into(), vec![cname(RESOLVER)]);
    });
    let set = setup(&c, HOST);
    assert!(!set.to_string().contains("10.9.8.7"), "{set}");
    assert_eq!(set["points"]["ok"], false, "{set}");
}

#[test]
fn one_address_of_the_resolver_among_others_is_not_enough() {
    let dns = Dns::start();
    let dir = folder("some", false);
    let c = console(&dir, &dns, "ann");
    dns.set(TOP, RecordType::SOA, vec![soa(TOP)]);
    dns.set(
        TOP,
        RecordType::A,
        vec![
            RData::A(A::new(192, 0, 2, 7)),
            RData::A(A::new(198, 51, 100, 9)),
        ],
    );
    let set = setup(&c, TOP);
    assert_eq!(set["points"]["says"], "wrong", "{set}");
    assert_eq!(set["points"]["ok"], false, "{set}");
}

#[test]
fn a_cname_for_the_top_of_another_zone_is_not_a_top_itself() {
    let dns = Dns::start();
    let dir = folder("othertop", false);
    let c = console(&dir, &dns, "ann");
    dns.set("old.example", RecordType::SOA, vec![soa("old.example")]);
    dns.set(HOST, RecordType::CNAME, vec![cname("old.example")]);
    let set = setup(&c, HOST);
    assert_eq!(set["points"]["zone_top"], false, "{set}");
}

#[test]
fn whether_a_name_behind_a_cname_exists_is_not_said() {
    let dns = Dns::start();
    let dir = folder("exists", false);
    let c = console(&dir, &dns, "ann");
    dns.set(
        "here.inside.example",
        RecordType::A,
        vec![RData::A(A::new(10, 9, 8, 7))],
    );
    let mut said = Vec::new();
    for to in ["here.inside.example", "gone.inside.example"] {
        dns.set(HOST, RecordType::CNAME, vec![cname(to)]);
        let set = setup(&c, HOST);
        said.push(set.to_string().replace(to, "NAME"));
    }
    assert_eq!(said[0], said[1]);
}

#[test]
fn the_page_says_what_to_type_where_a_dns_service_adds_the_domain() {
    let dns = Dns::start();
    let dir = folder("short", false);
    let c = console(&dir, &dns, "ann");
    dns.set(TOP, RecordType::SOA, vec![soa(TOP)]);
    let shown = page(&c, HOST);
    assert!(
        shown.contains("if yours manages example.org, type _ikigai-name.id for the TXT record"),
        "{shown}"
    );
    let shown = page(&c, TOP);
    assert!(
        shown.contains("type _ikigai-name for the TXT record"),
        "{shown}"
    );
}

#[test]
fn a_chain_of_two_cnames_that_reaches_the_resolver_is_right() {
    let dns = Dns::start();
    let dir = folder("chain", false);
    let c = console(&dir, &dns, "ann");
    dns.set("mid.example", RecordType::CNAME, vec![cname(RESOLVER)]);
    dns.set(HOST, RecordType::CNAME, vec![cname("mid.example")]);
    let set = setup(&c, HOST);
    assert_eq!(set["points"]["ok"], true, "{set}");
    assert_eq!(set["points"]["says"], "ok", "{set}");
}

#[test]
fn a_slow_chain_of_cnames_is_cut_at_the_deadline() {
    let dns = Dns::start();
    let dir = folder("slow", false);
    let c = console(&dir, &dns, "ann");
    dns.set("b.slow.example", RecordType::CNAME, vec![cname(RESOLVER)]);
    dns.set(
        "a.slow.example",
        RecordType::CNAME,
        vec![cname("b.slow.example")],
    );
    dns.set(HOST, RecordType::CNAME, vec![cname("a.slow.example")]);
    dns.with(|z| {
        z.slow.insert(HOST.into(), Duration::from_secs(20));
    });
    let began = Instant::now();
    let set = setup(&c, HOST);
    assert!(
        began.elapsed() < DEADLINE + Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(set["points"]["says"], "unknown", "{set}");
}

#[test]
fn the_proof_is_compared_exactly_after_forty_other_records() {
    let dns = Dns::start();
    let dir = folder("many", false);
    let c = console(&dir, &dns, "ann");
    let proof = value(&setup(&c, HOST));
    let name = format!("_ikigai-name.{HOST}");
    let others: Vec<String> = (0..40).map(|i| format!("other-{i}")).collect();
    let mut records: Vec<RData> = others.iter().map(|o| txt(&[o])).collect();
    // Containing the value is not holding it.
    records.push(txt(&[&format!("{proof}x")]));
    records.push(txt(&[&format!("x{proof}")]));
    dns.set(&name, RecordType::TXT, records.clone());
    let set = setup(&c, HOST);
    assert_eq!(set["proof"]["says"], "wrong", "{set}");
    assert_eq!(set["proof"]["more"], 42 - 16, "{set}");
    assert!(page(&c, HOST).contains("and 26 more not shown"));
    records.push(txt(&[&proof]));
    dns.set(&name, RecordType::TXT, records);
    let set = setup(&c, HOST);
    assert_eq!(set["proof"]["says"], "ok", "{set}");
}

#[test]
fn a_txt_record_reached_through_a_cname_is_not_accepted() {
    let dns = Dns::start();
    let dir = folder("txtcname", false);
    let c = console(&dir, &dns, "ann");
    let proof = value(&setup(&c, HOST));
    dns.set(
        "proofs.elsewhere.example",
        RecordType::TXT,
        vec![txt(&[&proof])],
    );
    dns.set(
        &format!("_ikigai-name.{HOST}"),
        RecordType::CNAME,
        vec![cname("proofs.elsewhere.example")],
    );
    let set = setup(&c, HOST);
    assert_eq!(set["proof"]["ok"], false, "{set}");
    assert_eq!(set["proof"]["says"], "wrong", "{set}");
    assert_eq!(
        set["proof"]["cname"][0], "proofs.elsewhere.example",
        "{set}"
    );
    assert!(page(&c, HOST).contains("a TXT record reached through a CNAME is not accepted"));
}

#[test]
fn a_failed_question_is_not_known_never_missing() {
    let dns = Dns::start();
    let dir = folder("servfail", false);
    let c = console(&dir, &dns, "ann");
    dns.with(|z| {
        z.servfail
            .push((format!("_ikigai-name.{HOST}"), RecordType::TXT));
        z.servfail.push((HOST.into(), RecordType::CNAME));
        z.servfail.push((HOST.into(), RecordType::A));
        z.servfail.push((HOST.into(), RecordType::AAAA));
    });
    let set = setup(&c, HOST);
    assert_eq!(set["proof"]["says"], "unknown", "{set}");
    assert_eq!(set["points"]["says"], "unknown", "{set}");
    let shown = page(&c, HOST);
    assert!(!shown.contains("Missing."), "{shown}");
    assert!(
        shown.contains("Not known: DNS did not answer in time, or refused."),
        "{shown}"
    );
}

#[test]
fn a_name_too_long_for_its_proof_is_said_so_and_never_asked() {
    let dns = Dns::start();
    let dir = folder("long", false);
    let long = format!(
        "{}.{}.{}.{}.org",
        "a".repeat(60),
        "b".repeat(60),
        "c".repeat(60),
        "d".repeat(60)
    );
    Store::open(&dir.0)
        .unwrap()
        .put_domain(&long, None, AT, "test")
        .unwrap();
    let c = console(&dir, &dns, "ann");
    let set = setup(&c, &long);
    assert_eq!(set["proof"]["says"], "too_long", "{set}");
    let shown = page(&c, &long);
    assert!(
        shown.contains("longer than the 253 characters DNS allows"),
        "{shown}"
    );
    assert!(!shown.contains("Check again in a minute"), "{shown}");
}

#[test]
fn a_proof_key_others_may_read_stops_the_console_with_one_sentence() {
    use std::os::unix::fs::PermissionsExt;
    let dir = folder("key", false);
    let key = dir.0.join("console/proof-key");
    std::fs::create_dir_all(key.parent().unwrap()).unwrap();
    std::fs::write(&key, [7u8; 32]).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ikigai-name-console"))
        .arg(&dir.0)
        .args(["--listen", "127.0.0.1:0", "--dns", "127.0.0.1:9"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if began.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the console started with a proof key others may read");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success());
    let mut said = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    assert!(
        said.contains("proof-key") && said.contains("chmod 600"),
        "{said}"
    );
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
        shown.contains("is a CNAME for \u{201C}elsewhere.example\u{201D}"),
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
    assert!(
        set["points"]["zone_top"].is_null(),
        "silent: not known {set}"
    );
    assert!(page(&c, HOST).contains("Not known:"));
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
    // Nobody was asked: whether HOST is a zone's top is not known, and both choices are shown.
    assert!(set["points"]["zone_top"].is_null(), "{set}");
    assert_eq!(set["records"].as_array().unwrap().len(), 2, "{set}");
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

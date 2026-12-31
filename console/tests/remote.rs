//! A caller on another machine, over QUIC with a client certificate, through the real binary.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use ikigai_core::{ArgRef, Error, Iri, Request, Verb};
use ikigai_name_console::{data, store::Store};
use ikigai_resolve::Resolver;
use serde_json::{json, Value};

const HOST: &str = "id.example.org";
const OTHER: &str = "names.example.net";

struct Running {
    child: Child,
    dir: PathBuf,
    quic: std::net::SocketAddr,
    http: std::net::SocketAddr,
}
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write_pem(dir: &Path, name: &str, pem: &str) {
    std::fs::write(dir.join(format!("{name}.pem")), pem).unwrap();
}

/// The console over a folder with two domains, `ann` holding HOST and `bob` holding OTHER.
fn start(tag: &str) -> (Running, ikigai_quic::Identity, ikigai_quic::Identity) {
    let dir = std::env::temp_dir().join(format!("name-remote-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    {
        let store = Store::open(&dir).unwrap();
        for host in [HOST, OTHER] {
            store
                .put_domain(host, None, "2026-12-30T10:00:00Z", "test")
                .unwrap();
        }
    }
    let (ann, bob) = (ikigai_quic::generate(), ikigai_quic::generate());
    write_pem(&dir, "ann", &ann.cert_pem);
    write_pem(&dir, "bob", &bob.cert_pem);
    std::fs::write(
        dir.join("clients.json"),
        json!({"clients": [
            {"name": "ann", "certificate": "ann.pem", "read": [HOST], "write": [HOST]},
            {"name": "bob", "certificate": "bob.pem", "read": [OTHER], "write": [OTHER]},
        ]})
        .to_string(),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ikigai-name-console"))
        .arg(&dir)
        .args([
            "--listen",
            "127.0.0.1:0",
            // No test asks the real DNS: a port nothing answers on refuses at once.
            "--dns",
            "127.0.0.1:9",
            "--quic",
            "127.0.0.1:0",
            "--clients",
        ])
        .arg(dir.join("clients.json"))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let (mut quic, mut http) = (None, None);
    while http.is_none() {
        let line = lines
            .next()
            .expect("the console said where it listens")
            .unwrap();
        let at = |rest: &str| -> std::net::SocketAddr {
            rest.split(['/', ' ']).next().unwrap().parse().unwrap()
        };
        if let Some(rest) = line.strip_prefix("ikigai-name-console: quic://") {
            quic = Some(at(rest));
        } else if let Some(rest) = line.strip_prefix("ikigai-name-console: http://") {
            http = Some(at(rest));
        }
    }
    let (quic, http) = (quic.unwrap(), http.unwrap());
    std::thread::spawn(move || lines.for_each(drop));
    (
        Running {
            child,
            dir,
            quic,
            http,
        },
        ann,
        bob,
    )
}

fn connect(running: &Running, who: &ikigai_quic::Identity) -> ikigai_quic::QuicResolver {
    let server = std::fs::read_to_string(running.dir.join("quic/cert.pem")).unwrap();
    ikigai_quic::connect(running.quic, who, &server).unwrap()
}

fn ask(r: &impl Resolver, verb: Verb, iri: &str, args: &[(&str, &str)]) -> Result<Value, Error> {
    let mut request = Request::new(verb, Iri::parse(iri).unwrap());
    for (k, v) in args {
        request = request.with_arg(*k, ArgRef::Inline(v.as_bytes().to_vec()));
    }
    let (answer, _) = r.issue(request)?;
    Ok(serde_json::from_slice(&answer.bytes).unwrap_or(Value::Null))
}

fn domain(host: &str, tail: &str) -> String {
    format!("{}{host}{tail}", data::DOMAIN_NAME)
}

#[test]
fn a_caller_over_quic_changes_its_own_domain_and_no_other() {
    let (running, ann, bob) = start("own");
    let as_ann = connect(&running, &ann);
    let as_bob = connect(&running, &bob);
    let change = json!({"name": "id/ann", "target": "https://example.org/ann"}).to_string();
    // A time the caller states is not believed.
    let made = ask(
        &as_ann,
        Verb::Sink,
        &domain(HOST, ":change"),
        &[("content", &change), ("received", "1999-01-01T00:00:00Z")],
    )
    .unwrap();
    let text = made.to_string();
    assert!(text.contains("urn:name:console:client:ann"), "{text}");
    assert!(!text.contains("1999"), "{text}");
    // Ann reads her domain; Bob is told it does not exist, as for a domain nobody added.
    assert!(ask(&as_ann, Verb::Source, &domain(HOST, ":name"), &[]).is_ok());
    let unknown = ask(
        &as_bob,
        Verb::Source,
        &domain("nobody.example.org", ""),
        &[],
    )
    .unwrap_err();
    for (verb, tail, args) in [
        (Verb::Source, "", vec![]),
        (Verb::Source, ":name", vec![]),
        (Verb::Source, ":change", vec![]),
        (Verb::Sink, ":change", vec![("content", change.as_str())]),
        (
            Verb::Delete,
            ":namespace:prefix:id:name:ann",
            vec![("reason", "mine")],
        ),
    ] {
        let e = ask(&as_bob, verb, &domain(HOST, tail), &args).unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "{verb:?} {tail}: {e:?}");
        assert_eq!(
            e.to_string().replace(HOST, "X"),
            unknown.to_string().replace("nobody.example.org", "X")
        );
    }
    // The list of domains holds each caller's own.
    let listed = ask(&as_bob, Verb::Source, data::DOMAIN, &[])
        .unwrap()
        .to_string();
    assert!(listed.contains(OTHER) && !listed.contains(HOST), "{listed}");
    // Neither may add a domain.
    let e = ask(
        &as_ann,
        Verb::Sink,
        data::DOMAIN,
        &[("domain", "new.example.org")],
    )
    .unwrap_err();
    assert!(matches!(e, Error::Denied(_)), "{e:?}");
    drop(running);
}

#[test]
fn a_certificate_nobody_listed_is_refused() {
    let (running, _, _) = start("stranger");
    let stranger = ikigai_quic::generate();
    let server = std::fs::read_to_string(running.dir.join("quic/cert.pem")).unwrap();
    let refused = ikigai_quic::connect(running.quic, &stranger, &server).and_then(|r| {
        r.issue(Request::new(
            Verb::Source,
            Iri::parse(data::DOMAIN).unwrap(),
        ))
        .map_err(std::io::Error::other)
    });
    assert!(refused.is_err());
}

/// Both real programs: a change made through the console, over HTTP and over QUIC, is what the
/// resolver answers, with nothing between them but the folder.
#[cfg(feature = "resolver")]
#[test]
fn the_resolver_answers_a_change_made_through_the_console() {
    use std::io::{Read, Write};
    let (running, ann, _) = start("both");
    // Cargo builds the resolver into the same folder when the workspace is built with `server`.
    let resolver_bin = Path::new(env!("CARGO_BIN_EXE_ikigai-name-console")).with_file_name(
        format!("ikigai-name-server{}", std::env::consts::EXE_SUFFIX),
    );
    assert!(
        resolver_bin.exists(),
        "{} is missing: build it with cargo build --workspace --all-features",
        resolver_bin.display()
    );
    let free = || {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    };
    let raw = |at: std::net::SocketAddr, text: &str| -> Option<String> {
        let mut stream = std::net::TcpStream::connect(at).ok()?;
        stream.write_all(text.as_bytes()).ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).ok()?;
        Some(answer)
    };
    // A name only this test's folder holds, so the process that answers on the port is known to
    // be this test's resolver: a port picked and released may be taken by another program first.
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let marker = format!(r#"{{"target":"https://example.org/{nonce}"}}"#);
    let put = raw(
        running.http,
        &format!(
            "PUT /domain/name/{HOST}/namespace/prefix/id/name/here HTTP/1.1\r\nHost: {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{marker}",
            running.http,
            marker.len()
        ),
    )
    .unwrap();
    assert!(put.starts_with("HTTP/1.1 200"), "{put}");
    let ours = format!("location: https://example.org/{nonce}\r\n");
    let mut resolver = None;
    for _ in 0..8 {
        let at = free();
        let mut child = Command::new(&resolver_bin)
            .args(["--listen", &at.to_string(), "--root"])
            .arg(running.dir.join("domain"))
            .args(["--tenant", HOST])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let asked =
                format!("GET /id/here HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n");
            if let Some(answer) = raw(at, &asked) {
                if answer.to_ascii_lowercase().contains(&ours) {
                    resolver = Some((child, at));
                    break;
                }
                // Somebody else's program took the port: try another.
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            if child.try_wait().unwrap().is_some() || std::time::Instant::now() > deadline {
                let _ = child.kill();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        if resolver.is_some() {
            break;
        }
    }
    let (mut child, at) = resolver.expect("the resolver started");
    let resolve = |path: &str| -> String {
        raw(
            at,
            &format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n"),
        )
        .unwrap()
    };
    assert!(resolve("/id/ann").starts_with("HTTP/1.1 404"));
    // Over HTTP, as the operator at this machine.
    let body = r#"{"target":"https://example.org/ann"}"#;
    let put = raw(
        running.http,
        &format!(
            "PUT /domain/name/{HOST}/namespace/prefix/id/name/ann HTTP/1.1\r\nHost: {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            running.http,
            body.len()
        ),
    )
    .unwrap();
    assert!(put.starts_with("HTTP/1.1 200"), "{put}");
    let answer = resolve("/id/ann");
    assert!(answer.starts_with("HTTP/1.1 30"), "{answer}");
    assert!(
        answer
            .to_ascii_lowercase()
            .contains("location: https://example.org/ann\r\n"),
        "{answer}"
    );
    // Over QUIC, as the caller on another machine who holds the domain.
    let as_ann = connect(&running, &ann);
    let change = json!({"name": "id/ann", "target": "https://example.org/ann-2"}).to_string();
    ask(
        &as_ann,
        Verb::Sink,
        &domain(HOST, ":change"),
        &[("content", &change)],
    )
    .unwrap();
    let answer = resolve("/id/ann");
    assert!(
        answer
            .to_ascii_lowercase()
            .contains("location: https://example.org/ann-2\r\n"),
        "{answer}"
    );
    // Retired through the console: the resolver says it is gone.
    ask(
        &as_ann,
        Verb::Delete,
        &domain(HOST, ":namespace:prefix:id:name:ann"),
        &[("reason", "moved away")],
    )
    .unwrap();
    let answer = resolve("/id/ann");
    assert!(answer.starts_with("HTTP/1.1 410"), "{answer}");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn a_caller_over_quic_is_given_a_proof_of_its_own() {
    use std::io::{Read, Write};
    let (running, ann, bob) = start("proof");
    let as_ann = connect(&running, &ann);
    let set = ask(&as_ann, Verb::Source, &domain(HOST, ":setup"), &[]).unwrap();
    let anns = set["proof"]["record"]["value"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        set["proof"]["record"]["name"],
        format!("_ikigai-name.{HOST}.")
    );
    // The operator at this machine is another person, with another value.
    let mut stream = std::net::TcpStream::connect(running.http).unwrap();
    write!(
        stream,
        "GET /domain/name/{HOST}/setup HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        running.http
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains("ikigai-name-proof="), "{answer}");
    assert!(!answer.contains(&anns), "the operator's proof is not ann's");
    // Bob may not read the domain: not found, and no proof made for him.
    let as_bob = connect(&running, &bob);
    let refused = ask(&as_bob, Verb::Source, &domain(HOST, ":setup"), &[]);
    assert!(matches!(refused, Err(Error::NotFound(_))), "{refused:?}");
}

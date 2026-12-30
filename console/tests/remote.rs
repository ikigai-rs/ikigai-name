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
    let quic = loop {
        let line = lines
            .next()
            .expect("the console said where it listens")
            .unwrap();
        if let Some(rest) = line.strip_prefix("ikigai-name-console: quic://") {
            break rest.split_whitespace().next().unwrap().parse().unwrap();
        }
    };
    std::thread::spawn(move || lines.for_each(drop));
    (Running { child, dir, quic }, ann, bob)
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

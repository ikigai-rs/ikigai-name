//! The standalone server's HTTP face, through the real binary.
//!
//! The faces a client sees are decided as much by `ikigai-web` as by this
//! crate: content negotiation, `?as=`, `?description` and the status a refusal
//! maps to are all the transport's. So a bump of that dependency is a change to
//! this server's public behavior even when not a line here moves, and the
//! library's tests, which call the kernel, cannot see it. These tests spawn the
//! built `ikigai-name-server` against a scratch root and speak HTTP to it.
//!
//! What they pin (ledger #196, #248, #194, #2737):
//!
//! - **Turtle by default and HTML by `Accept`**, at the namespace's own IRI path.
//! - **A face this host cannot produce is a `406` that names the faces it can.**
//!   The server binds no transreptor, so its faces are exactly the two the
//!   document declares. Under `ikigai-web` 0.1.16 an `Accept` for JSON-LD reached
//!   the endpoint and came back a `500`; from 0.1.22 the transport negotiates
//!   against the declared faces first, which is the truthful answer here.
//! - **`?as=` is honored** (0.1.16 ignored it and answered Turtle).
//! - **A redirect namespace answers its redirect whatever `Accept` asks** (ledger #3774):
//!   it has no representation for the door to negotiate, so it is never a `406`.
//! - **`?description` describes the resource** rather than answering `404`,
//!   because the template entry declares `path` as its binding (`doc()`), so the
//!   manifold can drive it.
//! - **Every URL the documentation page names is served** (ledger #2737): its
//!   script, its stylesheet, each term's link and htmx fetch, and its theme form.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VOCAB: &str = "@prefix rm: <https://iriref.org/resmud/core#> .\n\
                     @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
                     rm:Weapon a rdfs:Class ; rdfs:label \"Weapon\" .\n";

const REGISTRY: &str = r#"{"namespaces":[
  {"prefix":"exact/","owner":"urn:cap:name:admin:exact","strategy":"hosted","source":"urn:file:vocab/core.ttl","names":"exact","documents":["exact/core"]},
  {"prefix":"terms/","owner":"urn:cap:name:admin:terms","strategy":"hosted","source":"urn:file:vocab/terms.ttl","names":"terms"},
  {"prefix":"resmud","owner":"urn:cap:name:admin:resmud","strategy":"hosted","source":"urn:file:vocab/core.ttl"},
  {"prefix":"urn:urnid:acme:","owner":"urn:cap:name:admin:acme","strategy":"hosted","source":"urn:file:vocab/core.ttl"},
  {"prefix":"urn:urnid:hidden:","owner":"urn:cap:name:admin:hidden","strategy":"hosted","source":"urn:file:vocab/core.ttl","public":false},
  {"prefix":"moved","owner":"urn:cap:name:admin:moved","strategy":"redirect","target":"https://moved.example/ns",
   "rules":[{"match":"{x}","target":"https://new.example/{x}","status":301}]},
  {"prefix":"catalog","owner":"urn:cap:name:admin:catalog","strategy":"redirect","target":"https://new.example/catalog",
   "rules":[{"match":"item/{year}/{id}","target":"https://new.example/items/{id}?year={year}"},
            {"match":"docs/{rest*}","target":"https://new.example/manual/{rest}","status":308}]},
  {"prefix":"seeother","owner":"urn:cap:name:admin:seeother","strategy":"redirect","target":"https://seeother.example/","status":303},
  {"prefix":"quietly","owner":"urn:cap:name:admin:quietly","strategy":"redirect","target":"https://quietly.example/","public":false},
  {"prefix":"gone","owner":"urn:cap:name:admin:gone","strategy":"retired","reason":"withdrawn in 2024"}
]}"#;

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
    fn start() -> Server {
        let root = scratch_root();
        std::fs::create_dir_all(root.join("vocab")).expect("scratch root");
        std::fs::write(root.join("vocab/core.ttl"), VOCAB).expect("vocabulary");
        std::fs::write(
            root.join("vocab/terms.ttl"),
            "<https://example.org/terms/Thing> <urn:p> <urn:o> .",
        )
        .expect("terms");
        std::fs::write(root.join("registry.json"), REGISTRY).expect("registry");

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
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
    content_type: String,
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
            content_type: header("content-type")
                .unwrap_or_default()
                .to_ascii_lowercase(),
            location: header("location"),
            body: body.to_string(),
        }
    }

    fn media(&self) -> &str {
        self.content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
    }
}

/// This server binds no history, so it cannot answer for a past date. Serving
/// today's document to a question about March would be a wrong answer that looks
/// right, so it refuses. The date is checked first, because a bad date is the
/// caller's to fix on any host.
#[test]
fn as_of_is_refused_here_rather_than_answered_with_today() {
    let server = Server::start();

    for target in ["/resmud/core?as-of=2001-01-01", "/resmud?as-of=2001-01-01"] {
        let refused = server.get(target, None);
        assert_eq!(refused.status, 501, "{target}: {}", refused.body);
        assert!(!refused.body.contains("rm:Weapon"), "{}", refused.body);
    }

    let page = server.get("/resmud/core?as-of=2001-01-01", Some("text/html"));
    assert_eq!(page.status, 501, "{}", page.body);

    let bad = server.get("/resmud/core?as-of=March", None);
    assert_eq!(bad.status, 400, "{}", bad.body);
}

#[test]
fn the_http_face_negotiates_over_the_declared_faces() {
    let server = Server::start();

    // No preference: the hub representation, as stored.
    let plain = server.get("/resmud/core", None);
    assert_eq!(plain.status, 200, "{}", plain.body);
    assert_eq!(plain.media(), "text/turtle");
    assert!(plain.body.contains("rm:Weapon"), "{}", plain.body);

    // A browser's wildcard tolerates the default rather than asking for HTML.
    let anything = server.get("/resmud/core", Some("*/*"));
    assert_eq!(anything.status, 200);
    assert_eq!(anything.media(), "text/turtle");

    // HTML by `Accept`, and by an explicit `?as=`, which 0.1.16 ignored.
    let page = server.get("/resmud/core", Some("text/html"));
    assert_eq!(page.status, 200, "{}", page.body);
    assert_eq!(page.media(), "text/html");
    assert!(page.body.contains("Weapon"), "{}", page.body);
    let asked = server.get("/resmud/core?as=text/html", None);
    assert_eq!(asked.status, 200, "{}", asked.body);
    assert_eq!(asked.media(), "text/html");

    // A face this host cannot produce: no transreptor is bound here, so JSON-LD
    // is refused as not acceptable, naming what is served (it was a 500 that
    // leaked the endpoint's error before ikigai-web 0.1.22).
    for (target, accept) in [
        ("/resmud/core", Some("application/ld+json")),
        ("/resmud/core?as=application/ld%2Bjson", None),
    ] {
        let refused = server.get(target, accept);
        assert_eq!(refused.status, 406, "{target} {accept:?}: {}", refused.body);
        assert!(
            refused.body.contains("text/turtle") && refused.body.contains("text/html"),
            "names the faces served: {}",
            refused.body
        );
    }

    // An unclaimed namespace is not found, not an error.
    assert_eq!(server.get("/nobody", None).status, 404);
}

/// Ledger #3045: a `redirect` namespace answers with its status and a `Location`, off-site,
/// carrying what its rule chose; a `retired` one is `410 Gone`, not the `404` of a name
/// nobody claims. Before core's typed redirect and `Error::Gone`, `GET /moved` was a `500`
/// with no `Location`, and a retired namespace answered `404`.
#[test]
fn a_redirect_answers_its_status_and_a_retired_namespace_is_gone() {
    let server = Server::start();
    for (target, status, location) in [
        // No rule matches: the namespace's target and its default status.
        ("/moved", 302, "https://moved.example/ns"),
        // The rule's own target, its capture filled, and its own status.
        ("/moved/thing", 301, "https://new.example/thing"),
        // A namespace's chosen status.
        ("/seeother/core", 303, "https://seeother.example/"),
    ] {
        for accept in [None, Some("text/html")] {
            let got = server.get(target, accept);
            assert_eq!(got.status, status, "{target} {accept:?}: {}", got.body);
            assert_eq!(
                got.location.as_deref(),
                Some(location),
                "{target} {accept:?}"
            );
        }
    }

    let gone = server.get("/gone/core", None);
    assert_eq!(gone.status, 410, "{}", gone.body);
    assert!(gone.body.contains("withdrawn in 2024"), "{}", gone.body);
    assert_eq!(gone.location, None);
    let page = server.get("/gone/core", Some("text/html"));
    assert_eq!(page.status, 410, "{}", page.body);
    // An unclaimed name stays a 404: retired is "was here", not "never was".
    assert_eq!(server.get("/nobody/core", None).status, 404);
}

/// Ledger #5411: a name of three segments or more is served as one of two is. The server had
/// no route for it, so it was a `404` even where its namespace had a rule for it.
#[test]
fn a_name_of_many_segments_is_served_at_its_depth() {
    let server = Server::start();
    let deepest = format!("/catalog/docs{}", "/x".repeat(14));
    let manual = format!("https://new.example/manual{}", "/x".repeat(14));
    for (target, status, location) in [
        (
            "/catalog/item/2019/42",
            302,
            "https://new.example/items/42?year=2019",
        ),
        (
            "/catalog/docs/setup/linux",
            308,
            "https://new.example/manual/setup/linux",
        ),
        ("/catalog/no/rule/here", 302, "https://new.example/catalog"),
        // 16 segments, the most this server routes.
        (deepest.as_str(), 308, manual.as_str()),
    ] {
        let got = server.get(target, None);
        assert_eq!(got.status, status, "{target}: {}", got.body);
        assert_eq!(got.location.as_deref(), Some(location), "{target}");
    }
    assert_eq!(server.get(&format!("{deepest}/x"), None).status, 404);

    // The other strategies answer at depth what they answer at two.
    let hosted = server.get("/resmud/core/a/b", None);
    assert_eq!(hosted.status, 200, "{}", hosted.body);
    assert_eq!(hosted.media(), "text/turtle");
    assert_eq!(server.get("/exact/core/a/b", None).status, 404);
    assert_eq!(server.get("/gone/a/b/c", None).status, 410);
    assert_eq!(server.get("/quietly/a/b/c", None).status, 404);
    assert_eq!(server.get("/nobody/a/b/c", None).status, 404);

    // A target's shape stays the rule's: neither an encoded separator nor a dot segment
    // reaches it as a path of its own.
    let encoded = server.get("/catalog/item/2019/a%2Fb", None);
    assert_ne!(
        encoded.location.as_deref(),
        Some("https://new.example/items/a/b?year=2019")
    );
    let dots = server.get("/catalog/docs/%2E%2E/%2E%2E/secret", None);
    assert!(
        !dots.location.unwrap_or_default().contains(".."),
        "no dot segment in a target"
    );
}

#[test]
fn a_same_size_edit_with_unchanged_mtime_reaches_negotiation_and_resolution() {
    let server = Server::start();
    let file = server.root.join("registry.json");
    let modified = file.metadata().unwrap().modified().unwrap();
    let accept = Some("application/rdf+xml");
    assert_eq!(server.get("/moved", accept).status, 302);

    // Swap the public redirect and a hosted prefix without changing file length.
    let edited = REGISTRY
        .replace(r#""prefix":"moved""#, r#""prefix":"other""#)
        .replace(r#""prefix":"terms/""#, r#""prefix":"moved/""#);
    assert_eq!(edited.len(), REGISTRY.len());
    std::fs::write(&file, edited).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(server.get("/moved", accept).status, 406);
    let redirect = server.get("/other", accept);
    assert_eq!(redirect.status, 302);
    assert_eq!(
        redirect.location.as_deref(),
        Some("https://moved.example/ns")
    );
}

/// Ledger #3774: a redirect carries no representation, so `Accept` has nothing to choose
/// between and a redirect namespace answers its redirect whatever is asked for. Before
/// this, the door negotiated against the two faces the document endpoint declares before
/// it ever reached the endpoint, so `Accept: application/rdf+xml` was a `406` naming
/// Turtle and HTML for a path whose only answer is a `Location`.
#[test]
fn a_redirect_ignores_accept() {
    let server = Server::start();
    for (target, status, location) in [
        ("/seeother/core", 303, "https://seeother.example/"),
        ("/moved", 302, "https://moved.example/ns"),
        ("/moved/thing", 301, "https://new.example/thing"),
    ] {
        for accept in [
            "application/rdf+xml",
            "application/ld+json",
            "image/png",
            "application/rdf+xml;q=0.9, text/turtle;q=0",
        ] {
            let got = server.get(target, Some(accept));
            assert_eq!(got.status, status, "{target} {accept:?}: {}", got.body);
            assert_eq!(
                got.location.as_deref(),
                Some(location),
                "{target} {accept:?}"
            );
        }
        let asked = server.get(&format!("{target}?as=application/rdf%2Bxml"), None);
        assert_eq!(asked.status, status, "{target} ?as=: {}", asked.body);
        assert_eq!(asked.location.as_deref(), Some(location), "{target} ?as=");
    }

    // A hosted namespace still negotiates at the door: no transreptor is bound here.
    let refused = server.get("/resmud/core", Some("application/rdf+xml"));
    assert_eq!(refused.status, 406, "{}", refused.body);

    // A redirect namespace that is not public answers this caller exactly as a name
    // nobody claims does, so the door's refusal cannot tell the two apart either.
    let hidden = server.get("/quietly/core", Some("application/rdf+xml"));
    let unknown = server.get("/nobody/core", Some("application/rdf+xml"));
    assert_eq!(hidden.location, None, "{}", hidden.body);
    assert_eq!(
        (hidden.status, hidden.body.replace("quietly", "NAME")),
        (unknown.status, unknown.body.replace("nobody", "NAME"))
    );
}

/// `/{iri}` resolves a URN or a tag IRI on the tenant, in either form, and
/// `/-/resolution/iri/{iri}` answers the resolution as data. A private name is answered
/// exactly as an unknown one.
#[test]
fn the_http_face_resolves_urns_and_tag_iris() {
    let server = Server::start();
    for target in [
        "/urn:urnid:acme:Weapon",
        "/tag:urnid.org,2026:ACME:Weapon",
        "/urn:urnid:acme:a/b",
    ] {
        let doc = server.get(target, None);
        assert_eq!(doc.status, 200, "{target}: {}", doc.body);
        assert_eq!(doc.media(), "text/turtle", "{target}");
        assert!(doc.body.contains("rm:Weapon"), "{target}: {}", doc.body);
    }

    let data = server.get("/-/resolution/iri/tag:urnid.org,2026:acme:Weapon", None);
    assert_eq!(data.status, 200, "{}", data.body);
    assert_eq!(data.media(), "application/json");
    for want in [
        r#""claim": "urn:urnid:acme:""#,
        r#""canonical": "urn:urnid:acme:Weapon""#,
        r#""strategy": "hosted""#,
        r#""target": "urn:file:vocab/core.ttl""#,
    ] {
        assert!(data.body.contains(want), "{want}: {}", data.body);
    }
    let line = server.get(
        "/-/resolution/iri/urn:urnid:acme:Weapon?as=text/plain",
        None,
    );
    assert_eq!(line.status, 200, "{}", line.body);
    assert_eq!(
        line.body,
        "urn:urnid:acme:\thosted\turn:file:vocab/core.ttl\n"
    );
    // The route partitions by a named key: the unnamed form is no route of its own.
    let unnamed = server.get("/-/resolution/urn:urnid:acme:Weapon", None);
    assert_eq!(unnamed.status, 404, "{}", unnamed.body);

    let hidden = server.get("/urn:urnid:hidden:x", None);
    let unknown = server.get("/urn:urnid:nobody:x", None);
    assert_eq!(hidden.status, 404, "{}", hidden.body);
    assert_eq!(
        (hidden.status, hidden.body.replace("hidden", "NAME")),
        (unknown.status, unknown.body.replace("nobody", "NAME"))
    );
}

/// Every value the page gives `attr` (`href`, `src`, `hx-get`), unescaped, in
/// document order.
fn attribute_values(html: &str, attr: &str) -> Vec<String> {
    let needle = format!(" {attr}=\"");
    html.match_indices(&needle)
        .map(|(at, _)| {
            let rest = &html[at + needle.len()..];
            let value = &rest[..rest.find('"').expect("a closed attribute")];
            value.replace("&amp;", "&")
        })
        .collect()
}

/// A URL the page names, resolved against the page's own path the way a
/// browser resolves it: a query-only reference keeps the path, an absolute
/// path stands, and the fragment never reaches the server.
fn resolve(page_path: &str, reference: &str) -> String {
    let reference = reference.split('#').next().unwrap_or_default();
    if reference.starts_with('?') {
        format!("{page_path}{reference}")
    } else if reference.starts_with('/') {
        reference.to_string()
    } else {
        panic!("the page names {reference:?}, which this test does not resolve")
    }
}

/// Ledger #2737: the documentation page named `/static/htmx.min.js` and
/// `/r/urn:name:docs?…` for its script, its term buttons and its theme chooser,
/// and this server routes neither, so on it a term's detail was unreachable.
/// Every URL the page names must answer here, as what the page uses it for.
#[test]
fn every_url_the_page_names_is_served() {
    let server = Server::start();
    let page_path = "/resmud/core";
    let page = server.get(page_path, Some("text/html"));
    assert_eq!(page.status, 200, "{}", page.body);
    assert_eq!(page.media(), "text/html");

    // The script and the stylesheet: served, and as the type the browser
    // needs (a script served `text/plain` is refused under `nosniff`).
    let scripts = attribute_values(&page.body, "src");
    assert_eq!(
        scripts,
        ["/-/htmx"],
        "the page loads shared htmx: {}",
        page.body
    );
    for src in &scripts {
        let got = server.get(&resolve(page_path, src), None);
        assert_eq!(got.status, 200, "script {src}: {}", got.body);
        assert_eq!(got.media(), "text/javascript", "script {src}");
    }
    let hrefs = attribute_values(&page.body, "href");
    let (sheets, links): (Vec<&String>, Vec<&String>) =
        hrefs.iter().partition(|h| h.starts_with("/-/style"));
    assert_eq!(sheets.len(), 1, "one stylesheet: {}", page.body);
    let sheet = server.get(&resolve(page_path, sheets[0]), None);
    assert_eq!(
        sheet.status, 200,
        "stylesheet {}: {}",
        sheets[0], sheet.body
    );
    assert_eq!(sheet.media(), "text/css");
    assert!(sheet.body.contains("--ground"), "{}", sheet.body);
    // The door's default CSP refuses inline style, so the palette must be the
    // linked file, never a `<style>` the browser drops.
    assert!(!page.body.contains("<style"), "{}", page.body);

    // A term, followed as a plain link (a browser navigating, no JavaScript):
    // the page, with the term's detail in the region.
    assert!(!links.is_empty(), "every term is a link: {}", page.body);
    for href in &links {
        let got = server.get(&resolve(page_path, href), Some("text/html"));
        assert_eq!(got.status, 200, "link {href}: {}", got.body);
        assert_eq!(got.media(), "text/html", "link {href}");
        assert!(
            got.body.contains("<h2>Weapon</h2>"),
            "link {href} shows the term: {}",
            got.body
        );
    }

    // The same term, fetched as htmx fetches it: no `Accept` for HTML, so the
    // URL itself has to ask for the HTML face.
    let fetches = attribute_values(&page.body, "hx-get");
    assert!(
        !fetches.is_empty(),
        "htmx enhances the links: {}",
        page.body
    );
    for url in &fetches {
        let got = server.get(&resolve(page_path, url), None);
        assert_eq!(got.status, 200, "hx-get {url}: {}", got.body);
        assert_eq!(got.media(), "text/html", "hx-get {url}");
        assert!(got.body.contains("<h2>Weapon</h2>"), "{}", got.body);
    }

    // The theme chooser: a GET form with no action submits to the page's own
    // path with its fields as the query.
    assert!(
        page.body
            .contains("<form class=\"chooser\" method=\"get\">"),
        "{}",
        page.body
    );
    let applied = server.get(
        &format!("{page_path}?as=text/html&prefix=resmud&theme=dark"),
        None,
    );
    assert_eq!(applied.status, 200, "{}", applied.body);
    assert!(
        applied.body.contains("href=\"/-/style?theme=dark\""),
        "the chosen theme reaches the stylesheet: {}",
        applied.body
    );
}

#[test]
fn the_template_entry_describes_itself() {
    let server = Server::start();
    let described = server.get("/resmud/core?description", None);
    assert_eq!(described.status, 200, "{}", described.body);
    assert!(
        described.media().contains("openapi"),
        "an API description: {}",
        described.content_type
    );
    assert!(
        described.body.contains("negotiate a namespace document"),
        "the document's Source action is offered: {}",
        described.body
    );
}

#[test]
fn two_servers_started_together_never_share_a_root() {
    // Each server's `Drop` removes its root, so two that shared one would
    // delete each other's registry mid-test. Two starts in one clock tick is
    // the case: this loop is the tight version of two tests starting at once.
    let roots: Vec<PathBuf> = (0..1000).map(|_| scratch_root()).collect();
    let distinct: std::collections::HashSet<&PathBuf> = roots.iter().collect();
    assert_eq!(distinct.len(), roots.len(), "scratch roots collided");
}

#[test]
fn restricted_names_return_404_for_every_document_face_and_resolution() {
    let server = Server::start();
    for path in ["/exact/made-up", "/terms/made-up"] {
        for accept in [None, Some("text/html")] {
            let response = server.get(path, accept);
            assert_eq!(response.status, 404, "{path}: {}", response.body);
        }
        let response = server.get(&format!("/-/resolution/iri/{}", &path[1..]), None);
        assert_eq!(response.status, 404, "{path}: {}", response.body);
    }
    for path in [
        "/exact/",
        "/exact/core",
        "/terms/",
        "/terms/Thing",
        "/resmud/made-up",
    ] {
        let response = server.get(path, None);
        assert_eq!(response.status, 200, "{path}: {}", response.body);
    }
}

/// A media type's type and subtype are case-insensitive (RFC 9110 §8.3.1), and the door
/// admits `?as=Text/Turtle` as the Turtle face it declares; the endpoint then compared it
/// byte for byte and answered `500`, blaming a missing transreptor.
#[test]
fn as_names_a_media_type_in_any_case() {
    let server = Server::start();

    let turtle = server.get("/resmud/core?as=Text/Turtle", None);
    assert_eq!(turtle.status, 200, "{}", turtle.body);
    assert_eq!(turtle.media(), "text/turtle");

    let page = server.get("/resmud/core?as=TEXT/HTML", None);
    assert_eq!(page.status, 200, "{}", page.body);
    assert_eq!(page.media(), "text/html");

    let json = server.get("/-/resolution/iri/moved/x?as=Application/JSON", None);
    assert_eq!(json.status, 200, "{}", json.body);
    assert!(json.body.contains("\"strategy\""), "{}", json.body);
}

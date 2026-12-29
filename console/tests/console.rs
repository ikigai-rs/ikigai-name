//! The console as its callers meet it: through the kernel, and over the door.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use ikigai_core::{ArgRef, Capability, Error, Iri, Kernel, ListenSpec, Request, Verb};
use ikigai_name::registry::Registry;
use ikigai_name_console::store::{Answer, Proposal, Store};
use ikigai_name_console::{data, door, kernel, look::Look};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HOST: &str = "id.example.org";
const OTHER: &str = "names.example.net";
const AT: &str = "2026-12-29T10:00:00Z";

/// A folder of its own per test, removed when the test ends.
struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn dir() -> Dir {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let at = std::env::temp_dir().join(format!("name-console-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&at).unwrap();
    Dir(at)
}

fn lookup() -> data::Lookup {
    Arc::new(|host| {
        Box::pin(async move {
            // The resolver and HOST share an address; nothing else has one.
            match host.as_str() {
                "resolver.example" | HOST => vec!["192.0.2.7".parse().unwrap()],
                _ => Vec::new(),
            }
        })
    })
}

fn over(dir: &Dir) -> (Arc<Store>, Arc<Kernel>) {
    let store = Arc::new(Store::open(&dir.0).unwrap());
    for host in [HOST, OTHER] {
        store.put_domain(host, None, AT, "test").unwrap();
    }
    let kernel = kernel(
        store.clone(),
        Look::default(),
        "resolver.example".into(),
        lookup(),
    );
    (store, Arc::new(kernel))
}

fn point(name: &str, target: &str) -> Proposal {
    Proposal {
        name: Some(name.into()),
        target: Some(target.into()),
        ..Proposal::default()
    }
}
fn retire(name: &str, reason: &str) -> Proposal {
    Proposal {
        name: Some(name.into()),
        reason: Some(reason.into()),
        ..Proposal::default()
    }
}
fn undo(id: u64) -> Proposal {
    Proposal {
        undo: Some(id),
        ..Proposal::default()
    }
}

fn owner(host: &str) -> Capability {
    Capability::scoped([
        format!("{}{host}", data::CAP_READ),
        format!("{}{host}", data::CAP_WRITE),
        data::CAP_ADDRESS.to_string(),
        "urn:cap:kernel:listen".to_string(),
    ])
}

async fn ask(
    kernel: &Kernel,
    cap: &Capability,
    verb: Verb,
    iri: &str,
    args: &[(&str, &str)],
) -> Result<Value, Error> {
    let mut request = Request::new(verb, Iri::parse(iri).unwrap());
    for (k, v) in args {
        request = request.with_arg(*k, ArgRef::Inline(v.as_bytes().to_vec()));
    }
    if verb.is_mutating() {
        request = request.with_arg("received", ArgRef::Inline(AT.into()));
    }
    let answer = kernel.issue(request, cap).await?;
    Ok(serde_json::from_slice(&answer.bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&answer.bytes).into_owned())))
}

fn domain(host: &str, tail: &str) -> String {
    format!("{}{host}{tail}", data::DOMAIN_NAME)
}

// ---- the store --------------------------------------------------------------------------

#[test]
fn the_resolver_reads_what_the_console_writes() {
    let dir = dir();
    let (store, _) = over(&dir);
    store
        .commit(
            HOST,
            &[
                point("id/brian", "https://example.org/brian"),
                point("id/a/b/c", "https://example.org/deep"),
            ],
            AT,
            "test",
        )
        .unwrap();
    store
        .commit(
            HOST,
            &[retire("id/a/b/c", "moved to the archive")],
            AT,
            "test",
        )
        .unwrap();
    let file = std::fs::read(dir.0.join("domain").join(HOST).join("registry.json")).unwrap();
    let registry = Registry::from_json(&file).unwrap();
    let live = registry.lookup("id/brian").unwrap();
    let to = live.redirection("id/brian").unwrap();
    assert_eq!(
        (to.target.as_str(), to.status.code()),
        ("https://example.org/brian", 303)
    );
    assert!(registry
        .lookup("id/a/b/c")
        .unwrap()
        .redirection("id/a/b/c")
        .is_none());
    assert!(registry.lookup("id/nobody").is_none());
}

#[test]
fn a_registry_set_up_by_hand_is_read_and_its_other_entries_are_kept() {
    let dir = dir();
    let at = dir.0.join("domain").join(HOST);
    std::fs::create_dir_all(&at).unwrap();
    let before = json!({
        "namespaces": [
            {"prefix": "id/brian", "owner": "urn:cap:name:admin:id/brian", "strategy": "redirect",
             "target": "https://example.org/old", "status": 302, "public": true},
            {"prefix": "vocab", "owner": "urn:cap:name:admin:vocab", "strategy": "hosted",
             "source": "urn:file:vocab.ttl"}
        ],
        "limits": {"max_document_bytes": 1024}
    });
    std::fs::write(at.join("registry.json"), before.to_string()).unwrap();
    let store = Store::open(&dir.0).unwrap();
    assert_eq!(store.rows(HOST).unwrap().len(), 2);
    // The status it had is kept when only the address changes.
    store
        .commit(
            HOST,
            &[point("id/brian", "https://example.org/new")],
            AT,
            "test",
        )
        .unwrap();
    let after = store.registry(HOST).unwrap();
    assert_eq!(after["limits"], before["limits"]);
    assert_eq!(after["namespaces"][1], before["namespaces"][1]);
    assert_eq!(after["namespaces"][0]["status"], 302);
    assert_eq!(after["namespaces"][0]["public"], true);
    // An entry this console does not understand is shown, and never rewritten.
    let refused = store.commit(HOST, &[point("vocab", "https://example.org/")], AT, "test");
    assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
}

#[test]
fn a_retired_name_is_never_used_again_and_undo_brings_back_its_own_answer() {
    let dir = dir();
    let (store, _) = over(&dir);
    let commit = |p| store.commit(HOST, &[p], AT, "test");
    commit(point("id/a", "https://example.org/1")).unwrap();
    commit(retire("id/a", "gone")).unwrap();
    assert!(matches!(
        commit(point("id/a", "https://example.org/2")),
        Err(Error::Conflict(_))
    ));
    commit(undo(2)).unwrap();
    assert!(
        matches!(store.row(HOST, "id/a").unwrap().answer, Answer::Live { target, .. } if target.ends_with("/1"))
    );
    // Undoing the change that added a name retires it: a name that was public is not freed.
    commit(point("id/b", "https://example.org/b")).unwrap();
    commit(undo(4)).unwrap();
    assert!(matches!(
        store.row(HOST, "id/b").unwrap().answer,
        Answer::Retired { .. }
    ));
    // An older change is not undone over a later one.
    assert!(matches!(commit(undo(1)), Err(Error::Conflict(_))));
}

#[test]
fn a_repeated_write_changes_nothing_and_a_list_is_made_whole_or_not_at_all() {
    let dir = dir();
    let (store, _) = over(&dir);
    let one = [point("id/a", "https://example.org/1")];
    assert_eq!(store.commit(HOST, &one, AT, "test").unwrap().len(), 1);
    assert_eq!(store.commit(HOST, &one, AT, "test").unwrap().len(), 0);
    let mixed = [
        point("id/b", "https://example.org/b"),
        point("id/c", "not an address"),
    ];
    let refused = store.commit(HOST, &mixed, AT, "test").unwrap_err();
    assert!(refused.to_string().contains("change 2 of 2"), "{refused}");
    assert_eq!(store.rows(HOST).unwrap().len(), 1);
    assert_eq!(store.changes(HOST).unwrap().len(), 1);
}

#[test]
fn names_that_would_answer_for_each_other_are_refused_in_words() {
    let dir = dir();
    let (store, _) = over(&dir);
    store
        .commit(HOST, &[point("id/a", "https://example.org/")], AT, "test")
        .unwrap();
    for name in [
        "id/a/b",
        "id",
        "../x",
        "id//b",
        "id/a b",
        "https://elsewhere.org/id/x",
        "",
    ] {
        let refused = store
            .trial(HOST, &point(name, "https://example.org/"))
            .unwrap();
        assert_eq!(refused.unwrap_err().part, "name", "{name}");
    }
    for target in [
        "",
        "example.org",
        "javascript:alert(1)",
        "https://u:p@example.org/",
        "https://",
        "https://a b/",
    ] {
        let refused = store.trial(HOST, &point("id/z", target)).unwrap();
        assert_eq!(refused.unwrap_err().part, "target", "{target}");
    }
    let own = store
        .trial(HOST, &point("id/z", &format!("https://{HOST}/id/z")))
        .unwrap();
    assert_eq!(own.unwrap_err().part, "target");
}

#[test]
fn a_crash_leaves_the_old_registry_or_the_new_one_with_its_record() {
    let dir = dir();
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    let (old, new, line);
    {
        let (store, _) = over(&dir);
        store
            .commit(HOST, &[point("id/a", "https://example.org/1")], AT, "test")
            .unwrap();
        old = std::fs::read(&registry).unwrap();
        store
            .commit(HOST, &[point("id/a", "https://example.org/2")], AT, "test")
            .unwrap();
        new = std::fs::read(&registry).unwrap();
        line = std::fs::read_to_string(&log).unwrap();
    }
    let first = line.lines().next().unwrap();
    let next = |id| registry.with_file_name(format!("registry.next.{id}"));
    // Recorded, and not yet renamed: finished at the next start.
    std::fs::write(&registry, &old).unwrap();
    std::fs::write(next(2), &new).unwrap();
    Store::open(&dir.0).unwrap();
    assert_eq!(std::fs::read(&registry).unwrap(), new);
    // Prepared, and cut short while recording: it never happened.
    std::fs::write(&registry, &old).unwrap();
    std::fs::write(next(2), &new).unwrap();
    std::fs::write(&log, format!("{first}\n{{\"id\":2,\"at")).unwrap();
    let store = Store::open(&dir.0).unwrap();
    assert_eq!(std::fs::read(&registry).unwrap(), old);
    assert!(!next(2).exists());
    assert_eq!(store.changes(HOST).unwrap().len(), 1);
    // And the history goes on from there.
    store
        .commit(HOST, &[point("id/a", "https://example.org/3")], AT, "test")
        .unwrap();
    assert_eq!(store.changes(HOST).unwrap().last().unwrap().id, 2);
}

#[test]
fn one_console_holds_a_folder_at_a_time() {
    let dir = dir();
    let held = Store::open(&dir.0).unwrap();
    assert!(matches!(Store::open(&dir.0), Err(Error::Conflict(_))));
    drop(held);
    Store::open(&dir.0).unwrap();
}

// ---- who may do what --------------------------------------------------------------------

#[tokio::test]
async fn an_owner_sees_and_changes_only_their_own_domain() {
    let dir = dir();
    let (store, kernel) = over(&dir);
    store
        .commit(
            OTHER,
            &[point("id/secret", "https://example.org/s")],
            AT,
            "test",
        )
        .unwrap();
    let me = owner(HOST);
    let mine = ask(&kernel, &me, Verb::Source, data::DOMAIN, &[])
        .await
        .unwrap();
    assert_eq!(mine["domain"].as_array().unwrap().len(), 1);
    let unknown = ask(
        &kernel,
        &me,
        Verb::Source,
        &domain("nobody.example.org", ""),
        &[],
    )
    .await;
    for tail in [
        "",
        ":name",
        ":change",
        ":change:id:1",
        ":trial",
        ":resolution",
        ":setup",
        ":export",
        ":namespace:prefix:id:name:secret",
    ] {
        for args in [&[][..], &[("as", "text/html")][..]] {
            let e = ask(&kernel, &me, Verb::Source, &domain(OTHER, tail), args)
                .await
                .unwrap_err();
            // Exactly what a domain nobody added answers, so asking finds nothing out.
            assert!(matches!(e, Error::NotFound(_)), "{tail} {args:?}: {e:?}");
            assert_eq!(
                e.to_string().replace(OTHER, "X"),
                unknown
                    .as_ref()
                    .unwrap_err()
                    .to_string()
                    .replace("nobody.example.org", "X"),
                "{tail} {args:?}"
            );
        }
    }
    let change = json!({"name": "id/x", "target": "https://example.org/x"}).to_string();
    for (verb, tail) in [
        (Verb::Sink, ":change"),
        (Verb::Sink, ":namespace:prefix:id:name:secret"),
        (Verb::Delete, ":namespace:prefix:id:name:secret"),
    ] {
        let sent = ask(
            &kernel,
            &me,
            verb,
            &domain(OTHER, tail),
            &[("content", &change)],
        )
        .await;
        assert!(
            matches!(sent, Err(Error::NotFound(_))),
            "{verb:?} {tail}: {sent:?}"
        );
    }
    assert_eq!(store.changes(OTHER).unwrap().len(), 1);
    // A reader may look, and is told what is missing when they write.
    let reader = Capability::scoped([format!("{}{HOST}", data::CAP_READ)]);
    let sent = ask(
        &kernel,
        &reader,
        Verb::Sink,
        &domain(HOST, ":change"),
        &[("content", &change)],
    )
    .await;
    assert!(matches!(sent, Err(Error::Denied(_))), "{sent:?}");
    // And adding or operating a domain is another authority altogether.
    let sent = ask(
        &kernel,
        &me,
        Verb::Sink,
        data::DOMAIN,
        &[("domain", "new.example.org")],
    )
    .await;
    assert!(matches!(sent, Err(Error::Denied(_))), "{sent:?}");
    let adder = Capability::scoped([data::CAP_ADD]);
    let live = [("domain", "new.example.org"), ("state", "live")];
    let sent = ask(&kernel, &adder, Verb::Sink, data::DOMAIN, &live).await;
    assert!(matches!(sent, Err(Error::Denied(_))), "{sent:?}");
}

#[tokio::test]
async fn a_write_is_heard_by_everything_that_shows_it() {
    // A kernel each: a cut names only the first 64 answers it ends.
    for view in [
        "domains-list",
        "names~id.example.org",
        "changes~id.example.org",
    ] {
        let dir = dir();
        let (_, kernel) = over(&dir);
        let me = owner(HOST);
        let part = format!("urn:name:console:part:{view}");
        let before = ask(&kernel, &me, Verb::Source, &part, &[]).await.unwrap();
        let hears = kernel.listen(ListenSpec::new().prefix(""), &me).unwrap();
        let change = json!({"name": "id/x", "target": "https://example.org/x"}).to_string();
        let to = domain(HOST, ":change");
        ask(&kernel, &me, Verb::Sink, &to, &[("content", &change)])
            .await
            .unwrap();
        let events = hears.drain().events;
        assert!(
            events.iter().any(|e| e.invalidated.contains(&part)),
            "{part}: {events:?}"
        );
        let after = ask(&kernel, &me, Verb::Source, &part, &[]).await.unwrap();
        assert_ne!(after, before, "{part}");
    }
}

#[tokio::test]
async fn setup_says_what_is_missing() {
    let dir = dir();
    let (store, kernel) = over(&dir);
    let set = ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain(HOST, ":setup"),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        (&set["address"]["ok"], &set["ok"]),
        (&json!(true), &json!(false))
    );
    store
        .put_domain(
            HOST,
            Some(ikigai_name_console::store::State::Live),
            AT,
            "test",
        )
        .unwrap();
    kernel.cut(data::DOMAIN);
    let set = ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain(HOST, ":setup"),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(set["ok"], true);
    let set = ask(
        &kernel,
        &owner(OTHER),
        Verb::Source,
        &domain(OTHER, ":setup"),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(set["address"]["ok"], false);
    assert_eq!(set["record"]["value"], "resolver.example.");
}

// ---- over the door ----------------------------------------------------------------------

async fn serve(dir: &Dir) -> std::net::SocketAddr {
    let (store, kernel) = over(dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let config = door::config(at, "names", "ann").unwrap();
    let cap = door::operator(store, "ann");
    tokio::spawn(
        async move { ikigai_web::serve_with_listener(kernel, cap, listener, config).await },
    );
    at
}

async fn send(at: std::net::SocketAddr, line: &str, headers: &[&str], body: &str) -> (u16, String) {
    let host = format!("Host: {at}");
    let named = headers.iter().any(|h| h.starts_with("Host:"));
    let mut text = format!(
        "{line} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for header in headers
        .iter()
        .copied()
        .chain((!named).then_some(host.as_str()))
    {
        text += &format!("{header}\r\n");
    }
    text += &format!("\r\n{body}");
    let mut stream = tokio::net::TcpStream::connect(at).await.unwrap();
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8_lossy(&answer).into_owned();
    (answer[9..12].parse().unwrap(), answer)
}

const JSON: &str = "Content-Type: application/json";
const FORM: &str = "Content-Type: application/x-www-form-urlencoded";
const PAGE: &str = "Accept: text/html,*/*;q=0.8";

#[tokio::test]
async fn a_program_adds_points_retires_and_undoes_a_name() {
    let dir = dir();
    let at = serve(&dir).await;
    let name = format!("/domain/name/{HOST}/namespace/prefix/id/name/a%2Fb");
    let (code, _) = send(at, &format!("GET {name}"), &[], "").await;
    assert_eq!(code, 404);
    let (code, answer) = send(
        at,
        &format!("PUT {name}"),
        &[JSON],
        r#"{"target":"https://example.org/1"}"#,
    )
    .await;
    assert_eq!(code, 200, "{answer}");
    assert!(answer.contains("\"name\": \"id/a/b\""), "{answer}");
    let (_, answer) = send(at, &format!("GET {name}"), &[], "").await;
    let etag = answer
        .lines()
        .find_map(|l| l.strip_prefix("Etag: "))
        .unwrap()
        .to_string();
    let two = r#"{"target":"https://example.org/2"}"#;
    let held = format!("If-Match: {etag}");
    let (code, _) = send(at, &format!("PUT {name}"), &[JSON, &held], two).await;
    assert_eq!(code, 200);
    let (code, _) = send(at, &format!("PUT {name}"), &[JSON, &held], two).await;
    assert_eq!(code, 412, "a write over a version that is gone");
    let stale = r#"{"target":"https://example.org/3","version":"1"}"#;
    let (code, answer) = send(at, &format!("PUT {name}"), &[JSON], stale).await;
    assert_eq!(code, 409, "{answer}");
    let (code, _) = send(at, &format!("DELETE {name}?reason=moved"), &[], "").await;
    assert_eq!(code, 200);
    let (code, _) = send(at, &format!("DELETE {name}"), &[], "").await;
    assert_eq!(code, 200, "retiring twice is harmless");
    let (code, _) = send(at, &format!("PUT {name}"), &[JSON], two).await;
    assert_eq!(code, 409, "a retired name is not used again");
    let (_, answer) = send(at, &format!("GET {name}"), &[], "").await;
    assert!(answer.contains("\"reason\": \"moved\""), "{answer}");
    let change = format!("POST /domain/name/{HOST}/change");
    let (code, answer) = send(at, &change, &[JSON], r#"{"undo":3}"#).await;
    assert_eq!(code, 200, "{answer}");
    assert!(answer.contains("urn:name:console:person:ann"), "{answer}");
    let (code, answer) = send(at, &change, &[JSON], r#"{"nmae":"id/x"}"#).await;
    assert_eq!(code, 400, "{answer}");
    assert!(answer.contains("nmae"), "{answer}");
}

#[tokio::test]
async fn a_page_and_a_program_get_the_same_resource() {
    let dir = dir();
    let at = serve(&dir).await;
    for path in [
        "/".to_string(),
        format!("/domain/name/{HOST}"),
        format!("/domain/name/{HOST}/change"),
        format!("/domain/name/{HOST}/setup"),
    ] {
        let (code, page) = send(at, &format!("GET {path}"), &[PAGE], "").await;
        assert_eq!(code, 200, "{path}");
        assert!(page.contains("<main id=\"main\""), "{path}");
        let (code, data) = send(at, &format!("GET {path}"), &[], "").await;
        assert_eq!(code, 200, "{path}");
        assert!(
            data.contains("Content-Type: application/json"),
            "{path}: {data}"
        );
    }
    let (code, api) = send(
        at,
        &format!("GET /domain/name/{HOST}/change?description"),
        &[],
        "",
    )
    .await;
    assert_eq!(code, 200);
    assert!(api.contains("\"openapi\""), "{api}");
    assert!(api.contains("version"), "{api}");
}

#[tokio::test]
async fn what_someone_types_is_text_on_every_page() {
    let dir = dir();
    let at = serve(&dir).await;
    let typed = "%3Cscript%3Ealert(1)%3C%2Fscript%3E";
    for path in [
        format!("/domain/name/{HOST}?q={typed}"),
        format!("/domain/name/{HOST}/resolution?name={typed}"),
        format!("/domain/name/{HOST}/trial?name={typed}&target={typed}"),
        format!("/domain/name/{HOST}/trial?name=id/x&reason={typed}"),
    ] {
        let (code, page) = send(at, &format!("GET {path}"), &[PAGE], "").await;
        assert_eq!(code, 200, "{path}: {page}");
        assert!(!page.contains("<script>alert"), "{path}");
    }
}

#[tokio::test]
async fn only_this_doors_own_pages_and_programs_may_write() {
    let dir = dir();
    let at = serve(&dir).await;
    let save = format!("POST /domain/name/{HOST}/save");
    let body = "name=id%2Fx&target=https%3A%2F%2Fexample.org%2F&version=new";
    let own = format!("Origin: http://{at}");
    let (code, _) = send(
        at,
        &save,
        &[FORM, "Origin: https://elsewhere.example"],
        body,
    )
    .await;
    assert_eq!(code, 403);
    let (code, _) = send(at, &save, &[FORM, "Origin: null"], body).await;
    assert_eq!(code, 403);
    let (code, _) = send(at, "GET /domain", &["Host: elsewhere.example"], "").await;
    assert_eq!(code, 421, "a name pointed at this machine reaches nothing");
    // Without script the browser goes to the history; htmx is told in place.
    let (code, answer) = send(at, &save, &[FORM, &own], body).await;
    assert_eq!(code, 303, "{answer}");
    assert!(
        answer.contains(&format!("Location: /domain/name/{HOST}/change\r\n")),
        "{answer}"
    );
    let (code, answer) = send(at, &save, &[FORM, &own, "HX-Request: true"], body).await;
    assert_eq!(
        code, 409,
        "the page was made for a new name, and it is not new: {answer}"
    );
    let again = "name=id%2Fx&target=https%3A%2F%2Fexample.org%2F2&version=1";
    let (code, answer) = send(at, &save, &[FORM, &own, "HX-Request: true"], again).await;
    assert_eq!(code, 200);
    assert!(answer.contains("Saved."), "{answer}");
}

#[tokio::test]
async fn an_open_page_is_told_of_a_change_someone_else_makes() {
    let dir = dir();
    let at = serve(&dir).await;
    let path = format!("/part/names~{HOST}");
    let (code, _) = send(at, &format!("GET {path}"), &[PAGE], "").await;
    assert_eq!(code, 200);
    let mut stream = tokio::net::TcpStream::connect(at).await.unwrap();
    let open = format!("GET /_ikigai/push?path={path} HTTP/1.1\r\nHost: {at}\r\n\r\n");
    stream.write_all(open.as_bytes()).await.unwrap();
    let mut heard = String::new();
    let mut wrote = false;
    let listening = async {
        let mut buffer = [0; 4096];
        while !heard.contains("event: cut") {
            let n = stream.read(&mut buffer).await.unwrap();
            assert!(n > 0, "the stream closed: {heard}");
            heard += &String::from_utf8_lossy(&buffer[..n]);
            if !wrote && heard.contains("event: ready") {
                wrote = true;
                let put = format!("PUT /domain/name/{HOST}/namespace/prefix/id/name/x");
                let to = r#"{"target":"https://example.org/x"}"#;
                assert_eq!(send(at, &put, &[JSON], to).await.0, 200);
            }
        }
    };
    let waited = std::time::Duration::from_secs(10);
    let told = tokio::time::timeout(waited, listening).await;
    assert!(told.is_ok(), "nothing was heard: {heard}");
    assert!(heard.contains(&path), "{heard}");
}

#[test]
fn the_door_opens_on_this_machine_only() {
    assert!(door::config("127.0.0.1:1072".parse().unwrap(), "n", "p").is_ok());
    assert!(door::config("[::1]:1072".parse().unwrap(), "n", "p").is_ok());
    for at in ["0.0.0.0:1072", "192.0.2.1:1072", "[::]:1072"] {
        assert!(door::config(at.parse().unwrap(), "n", "p").is_err(), "{at}");
    }
}

#[test]
fn a_look_is_checked_before_anything_is_served() {
    let dir = dir();
    std::fs::write(
        dir.0.join("look.json"),
        r#"{"name":"N","link":[{"label":"x","href":"javascript:1"}]}"#,
    )
    .unwrap();
    assert!(Look::read(&dir.0)
        .unwrap_err()
        .contains("not a web address"));
    std::fs::write(dir.0.join("look.json"), r#"{"name":"N"}"#).unwrap();
    assert_eq!(Look::read(&dir.0).unwrap().name, "N");
    let pale: String = ikigai_ui::palette::TOKENS
        .iter()
        .map(|t| format!("--{t}: #eeeeee;\n"))
        .collect();
    std::fs::write(dir.0.join("palette-light.css"), pale).unwrap();
    assert!(Look::read(&dir.0).unwrap_err().contains("floor"));
}

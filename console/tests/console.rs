//! The console as its callers meet it: through the kernel, and over the door.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use ikigai_core::{ArgRef, Capability, Error, Iri, Kernel, ListenSpec, Request, Verb};
use ikigai_name::registry::Registry;
use ikigai_name_console::dns::Records;
use ikigai_name_console::store::{Answer, Proposal, Resolved, Store};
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
    Arc::new(|host, _| {
        Box::pin(async move {
            // The resolver and HOST share an address; nothing else has one, and nothing holds
            // a TXT record.
            Records {
                addresses: match host.as_str() {
                    "resolver.example" | HOST => vec!["192.0.2.7".parse().unwrap()],
                    _ => Vec::new(),
                },
                ..Records::default()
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
        format!("{}{host}", data::CAP_ADDRESS),
        format!("{}resolver.example", data::CAP_ADDRESS),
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
                point("id/c", "https://example.org/c"),
            ],
            AT,
            "test",
        )
        .unwrap();
    store
        .commit(HOST, &[retire("id/c", "moved to the archive")], AT, "test")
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
        .lookup("id/c")
        .unwrap()
        .redirection("id/c")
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

/// A table retires names of its own. Neither writing over the entry that names it nor giving one
/// of its names an entry here may bring those back (ledger #5412).
#[test]
fn an_entry_with_a_table_of_names_is_left_alone() {
    let dir = dir();
    let at = dir.0.join("domain").join(HOST);
    std::fs::create_dir_all(&at).unwrap();
    let before = json!({"namespaces": [
        {"prefix": "id", "owner": "urn:cap:name:admin:id", "strategy": "redirect",
         "target": "https://example.org/", "table": "urn:file:names.json", "names": "exact"}
    ]})
    .to_string();
    std::fs::write(at.join("registry.json"), &before).unwrap();
    let store = Store::open(&dir.0).unwrap();
    for change in [
        point("id", "https://example.org/new"),
        retire("id", "gone"),
        point("id/old", "https://example.org/old"),
    ] {
        let refused = store.commit(HOST, &[change], AT, "test");
        assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
    }
    let now = std::fs::read_to_string(at.join("registry.json")).unwrap();
    assert_eq!(now, before);
    // What the table says is not guessed at.
    assert!(matches!(
        store.resolve(HOST, "id/old").unwrap(),
        Resolved::Elsewhere { by } if by == "id"
    ));
    // A name elsewhere is added, and the table stays.
    let other = [point("idea/x", "https://example.org/x")];
    store.commit(HOST, &other, AT, "test").unwrap();
    let kept = store.registry(HOST).unwrap();
    assert_eq!(kept["namespaces"][0]["table"], "urn:file:names.json");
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
fn a_name_may_have_as_many_parts_as_the_resolver_routes() {
    let dir = dir();
    let (store, _) = over(&dir);
    let most = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p";
    for name in ["report/2026/spring", most] {
        let to = "https://example.org/there";
        store.commit(HOST, &[point(name, to)], AT, "test").unwrap();
        assert!(
            matches!(
                store.resolve(HOST, name).unwrap(),
                Resolved::Answers { by, answer: Answer::Live { target, .. } }
                    if by == name && target == to
            ),
            "{name}"
        );
    }
    // The server has no route for one part more, whatever would answer for it.
    assert!(matches!(
        store.resolve(HOST, &format!("{most}/q")).unwrap(),
        Resolved::Nothing
    ));
    // A name answers for everything below it, so one inside another is refused.
    let refused = store
        .trial(HOST, &point("report/2026", "https://example.org/"))
        .unwrap()
        .unwrap_err();
    assert!(refused.sentence.contains("report/2026/spring"));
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
        "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q",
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
        // What the resolver refuses to answer with.
        "https://example.org/\"<b>",
        "https://example.org/%zz",
        "https://example.org/\u{202e}gpj.exe",
    ] {
        let refused = store.trial(HOST, &point("id/z", target)).unwrap();
        assert_eq!(refused.unwrap_err().part, "target", "{target}");
    }
    for own in ["id/z", "id/%7a", "id/z/", "id/z?x=1"] {
        let own = store
            .trial(HOST, &point("id/z", &format!("https://{HOST}/{own}")))
            .unwrap();
        assert_eq!(own.unwrap_err().part, "target");
    }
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
    let digest = {
        use ikigai_core::{ReprType, Representation};
        let bytes = Representation::new(ReprType::new("application/json"), old.clone());
        let id = bytes.content_id().to_string();
        id[id.len() - 12..].to_string()
    };
    let next = |id| registry.with_file_name(format!("registry.next.{id}.{digest}"));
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
fn a_request_of_several_changes_is_in_the_history_whole_or_not_at_all() {
    let dir = dir();
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    let (store, _) = over(&dir);
    store
        .commit(HOST, &[point("id/a", "https://example.org/a")], AT, "test")
        .unwrap();
    let old = (
        std::fs::read(&registry).unwrap(),
        std::fs::read_to_string(&log).unwrap(),
    );
    let three = ["id/b", "id/c", "id/d"].map(|n| point(n, "https://example.org/"));
    store.commit(HOST, &three, AT, "test").unwrap();
    let whole = std::fs::read_to_string(&log).unwrap();
    drop(store);
    // Cut short at every byte of the three: only the first change ever happened.
    for length in [1, 40, 90] {
        let line = whole.lines().map(|l| l.len() + 1).collect::<Vec<_>>();
        for lines in 1..=3 {
            let at = line[..lines].iter().sum::<usize>() + length;
            std::fs::write(&registry, &old.0).unwrap();
            std::fs::write(&log, &whole[..at.min(whole.len() - 1)]).unwrap();
            let store = Store::open(&dir.0).unwrap();
            assert_eq!(store.changes(HOST).unwrap().len(), 1);
            assert_eq!(std::fs::read_to_string(&log).unwrap(), old.1);
            let made = store.commit(HOST, &three, AT, "test").unwrap();
            assert_eq!(made.iter().map(|c| c.id).collect::<Vec<_>>(), [2, 3, 4]);
        }
    }
}

#[cfg(unix)]
#[test]
fn a_write_that_fails_leaves_nothing_behind() {
    use std::os::unix::fs::PermissionsExt;
    let dir = dir();
    let folder = dir.0.join("domain").join(HOST);
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    let (store, _) = over(&dir);
    store
        .commit(HOST, &[point("id/a", "https://example.org/a")], AT, "test")
        .unwrap();
    let before = std::fs::read(&log).unwrap();
    // The rest of a line, as a full disk leaves it: read past, and written over.
    std::fs::write(&log, [before.as_slice(), b"{\"id\":2,\"at"].concat()).unwrap();
    assert_eq!(store.changes(HOST).unwrap().len(), 1);
    assert_eq!(store.rows(HOST).unwrap().len(), 1);
    let kept = std::fs::Permissions::from_mode(0o500);
    std::fs::set_permissions(&folder, kept).unwrap();
    let refused = store.commit(HOST, &[point("id/b", "https://example.org/b")], AT, "test");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let said = refused.unwrap_err().to_string();
    assert!(!said.contains(dir.0.to_str().unwrap()), "{said}");
    assert_eq!(std::fs::read(&log).unwrap(), before);
    store
        .commit(HOST, &[point("id/b", "https://example.org/b")], AT, "test")
        .unwrap();
    assert_eq!(store.changes(HOST).unwrap().len(), 2);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn a_registry_keeps_its_permissions_and_the_link_that_leads_to_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = dir();
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let real = dir.0.join("elsewhere.json");
    let (store, _) = over(&dir);
    std::fs::rename(&registry, &real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real, &registry).unwrap();
    store
        .commit(HOST, &[point("id/a", "https://example.org/a")], AT, "test")
        .unwrap();
    assert!(std::fs::symlink_metadata(&registry).unwrap().is_symlink());
    let mode = std::fs::metadata(&real).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(std::fs::read_to_string(&real).unwrap().contains("id/a"));
}

#[test]
fn an_edit_made_by_hand_is_seen_and_never_written_over_unread() {
    let dir = dir();
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let (store, _) = over(&dir);
    let commit = |p| store.commit(HOST, &[p], AT, "test");
    commit(point("id/a", "https://example.org/1")).unwrap();
    let read = store.row(HOST, "id/a").unwrap().version;
    let text = std::fs::read_to_string(&registry).unwrap();
    std::fs::write(&registry, text.replace("org/1", "org/hand")).unwrap();
    let mine = Proposal {
        version: Some(read),
        ..point("id/a", "https://example.org/2")
    };
    assert!(matches!(commit(mine), Err(Error::Conflict(_))));
    let now = store.row(HOST, "id/a").unwrap();
    assert!(now.at.is_empty(), "the history does not say when: {now:?}");
    let mine = Proposal {
        version: Some(now.version),
        ..point("id/a", "https://example.org/2")
    };
    let made = commit(mine).unwrap();
    assert!(
        matches!(&made[0].before, Some(Answer::Live { target, .. }) if target.ends_with("/hand")),
        "what it replaced is in the history: {made:?}"
    );
    // A retired name whose entry is deleted is still a name that was given out.
    commit(retire("id/a", "gone")).unwrap();
    std::fs::write(&registry, "{\"namespaces\": []}").unwrap();
    assert!(matches!(
        commit(point("id/a", "https://example.org/3")),
        Err(Error::Conflict(_))
    ));
}

#[test]
fn what_an_entry_says_besides_is_kept() {
    let dir = dir();
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let (store, _) = over(&dir);
    let commit = |p| store.commit(HOST, &[p], AT, "test");
    commit(point("id/a", "https://example.org/1")).unwrap();
    let text = std::fs::read_to_string(&registry).unwrap();
    let noted = text.replace("\"prefix\"", "\"note\": \"mine\", \"prefix\"");
    std::fs::write(&registry, noted).unwrap();
    if store.rows(HOST).is_err() {
        return; // the resolver refuses a field it does not know, so there is none to keep
    }
    commit(point("id/a", "https://example.org/2")).unwrap();
    let after = std::fs::read_to_string(&registry).unwrap();
    assert!(after.contains("mine"), "{after}");
}

#[test]
fn asking_again_for_what_is_already_so_is_harmless() {
    let dir = dir();
    let (store, _) = over(&dir);
    let commit = |p| store.commit(HOST, &[p], AT, "test");
    let new = Proposal {
        version: Some("new".into()),
        ..point("id/a", "https://example.org/1")
    };
    assert_eq!(commit(new.clone()).unwrap().len(), 1);
    assert_eq!(commit(new).unwrap().len(), 0);
    commit(point("id/a", "https://example.org/2")).unwrap();
    let back = Proposal {
        version: Some("2".into()),
        ..undo(2)
    };
    assert_eq!(commit(back.clone()).unwrap().len(), 1);
    assert_eq!(commit(back).unwrap().len(), 0);
    // Nothing is retired that never was.
    assert!(matches!(
        commit(retire("id/never", "x")),
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn one_broken_domain_does_not_stop_the_others() {
    let dir = dir();
    {
        let (store, _) = over(&dir);
        store
            .commit(OTHER, &[point("id/a", "https://example.org/")], AT, "test")
            .unwrap();
    }
    std::fs::write(
        dir.0.join("console").join(OTHER).join("change.jsonl"),
        "not a change\n",
    )
    .unwrap();
    std::fs::write(dir.0.join("domain").join(OTHER).join("registry.json"), "{").unwrap();
    let (store, kernel) = over(&dir);
    assert!(store.rows(OTHER).is_err());
    let all = Capability::scoped([HOST, OTHER].map(|h| format!("{}{h}", data::CAP_READ)));
    let listed = ask(&kernel, &all, Verb::Source, data::DOMAIN, &[]);
    let listed = listed.await.unwrap();
    assert_eq!(listed["domain"][0]["names"], 0);
    let said = listed["domain"][1]["problem"].as_str().unwrap();
    assert!(!said.contains(dir.0.to_str().unwrap()), "{said}");
}

/// The console says what the resolver's own endpoint answers, for each sort of entry.
#[tokio::test]
async fn a_name_tried_here_is_answered_as_the_resolver_answers_it() {
    let dir = dir();
    let at = dir.0.join("domain").join(HOST);
    std::fs::create_dir_all(&at).unwrap();
    let owner = "urn:cap:name:admin:x";
    let registry = json!({"namespaces": [
        {"prefix": "id/a", "owner": owner, "strategy": "redirect", "target": "https://example.org/a"},
        {"prefix": "id/gone", "owner": owner, "strategy": "retired", "reason": "moved"},
        {"prefix": "id/own", "owner": owner, "strategy": "redirect", "target": "https://example.org/o", "public": false},
        {"prefix": "id/bad", "owner": owner, "strategy": "redirect", "target": "https://example.org/%zz"},
        {"prefix": "all", "owner": owner, "strategy": "redirect", "target": "https://example.org/all/"},
    ]})
    .to_string();
    std::fs::write(at.join("registry.json"), &registry).unwrap();
    let store = Store::open(&dir.0).unwrap();
    let source = ikigai_core::EndpointSpace::new().bind(
        ikigai_core::Exact::new("urn:name:registry-source"),
        ikigai_core::FnEndpoint::new("source", move |_: &ikigai_core::Invocation<'_>| {
            let json = ikigai_core::ReprType::new("application/json");
            Ok(ikigai_core::Representation::new(json, registry.clone()))
        }),
    );
    let resolver = Kernel::new(Arc::new(ikigai_core::Fallback::new(vec![
        Arc::new(ikigai_name::space()) as Arc<dyn ikigai_core::Space>,
        Arc::new(source),
    ])));
    for name in [
        "id/a", "id/gone", "id/own", "id/bad", "id/none", "all/x", "all",
    ] {
        let doc = Iri::parse(format!("urn:name:doc:{name}")).unwrap();
        let served = resolver
            .issue(
                Request::new(Verb::Source, doc),
                &Capability::scoped([""; 0]),
            )
            .await;
        let ours = store.resolve(HOST, name).unwrap();
        let agree = match (&ours, &served) {
            (
                Resolved::Answers {
                    answer: Answer::Live { target, status },
                    ..
                },
                Ok(r),
            ) => {
                let to = r.as_redirect().unwrap();
                (to.location.as_str(), to.status.code()) == (target.as_str(), *status)
            }
            (
                Resolved::Answers {
                    answer: Answer::Retired { .. },
                    ..
                },
                Err(e),
            ) => {
                matches!(e, Error::Gone(_))
            }
            (Resolved::Private { .. } | Resolved::Nothing, Err(e)) => {
                matches!(e, Error::NotFound(_))
            }
            (Resolved::Broken { .. }, Err(e)) => matches!(e, Error::Endpoint(_)),
            _ => false,
        };
        assert!(agree, "{name}: {ours:?}, and the resolver: {served:?}");
    }
}

#[test]
fn one_console_holds_a_folder_at_a_time() {
    let dir = dir();
    let held = Store::open(&dir.0).unwrap();
    let refused = Store::open(&dir.0).unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict(message) if message == &format!(
            "another console is already running on {}", dir.0.display()
        ))
    );
    drop(held);
    Store::open(&dir.0).unwrap();
}

#[test]
fn opening_waits_for_a_briefly_held_lock() {
    let dir = dir();
    let held = Store::open(&dir.0).unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(held);
    });
    let reopened = Store::open(&dir.0).unwrap();
    release.join().unwrap();
    drop(reopened);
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
async fn a_caller_asks_dns_about_its_own_domains_and_the_resolver_only() {
    let dir = dir();
    let (_, kernel) = over(&dir);
    let address = |host: &str| format!("{}{host}", data::ADDRESS);
    for mine in [HOST, "resolver.example"] {
        let found = ask(&kernel, &owner(HOST), Verb::Source, &address(mine), &[]).await;
        assert!(found.is_ok(), "{mine}: {found:?}");
    }
    for other in [OTHER, "metadata.internal.example"] {
        let refused = ask(&kernel, &owner(HOST), Verb::Source, &address(other), &[]).await;
        assert!(
            matches!(refused, Err(Error::Denied(_))),
            "{other}: {refused:?}"
        );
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
    // Pointed and live, and still not set up: nothing proves the domain is the caller's.
    assert_eq!(set["points"]["ok"], true);
    assert_eq!(set["proof"]["says"], "missing");
    assert_eq!(set["ok"], false);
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
    assert_eq!(set["records"][0]["value"], "resolver.example.");
}

#[tokio::test]
async fn a_domain_the_caller_may_not_read_asks_dns_nothing_and_is_not_found() {
    let dir = dir();
    let store = Arc::new(Store::open(&dir.0).unwrap());
    for host in [HOST, OTHER] {
        store.put_domain(host, None, AT, "test").unwrap();
    }
    let asked = Arc::new(AtomicU32::new(0));
    let counted = asked.clone();
    let lookup: data::Lookup = Arc::new(move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Records::default() })
    });
    let kernel = kernel(store, Look::default(), "resolver.example".into(), lookup);
    let theirs = ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain(OTHER, ":setup"),
        &[],
    )
    .await;
    let nobodys = ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain("nobody.example", ":setup"),
        &[],
    )
    .await;
    let said = |r: &Result<Value, Error>| match r {
        Err(Error::NotFound(m)) => m.replace(OTHER, "X").replace("nobody.example", "X"),
        other => panic!("{other:?}"),
    };
    assert_eq!(said(&theirs), said(&nobodys));
    assert_eq!(asked.load(Ordering::SeqCst), 0, "no DNS question was asked");
    ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain(HOST, ":setup"),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        asked.load(Ordering::SeqCst),
        3,
        "its own domain asks three names"
    );
}

// ---- over the door ----------------------------------------------------------------------

async fn serve(dir: &Dir) -> std::net::SocketAddr {
    let (store, kernel) = over(dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let config = door::config(at, "names", "ann").unwrap();
    let cap = door::operator(store, "ann", "resolver.example");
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
    let name = format!("/domain/name/{HOST}/namespace/prefix/id/name/ab");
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
    assert!(answer.contains("\"name\": \"id/ab\""), "{answer}");
    let two = r#"{"target":"https://example.org/2"}"#;
    // Refused in words, not checked in a way two writers could both pass.
    let (code, answer) = send(at, &format!("PUT {name}"), &[JSON, "If-Match: *"], two).await;
    assert!(code == 400 && answer.contains("`version`"), "{answer}");
    let one = r#"{"target":"https://example.org/2","version":"1"}"#;
    let (code, _) = send(at, &format!("PUT {name}"), &[JSON], one).await;
    assert_eq!(code, 200);
    let stale = r#"{"target":"https://example.org/3","version":"1"}"#;
    let (code, answer) = send(at, &format!("PUT {name}"), &[JSON], stale).await;
    assert_eq!(code, 409, "{answer}");
    let form = "target=https%3A%2F%2Fexample.org%2F4";
    let (code, answer) = send(at, &format!("PUT {name}"), &[FORM], form).await;
    assert!(code == 200 && answer.contains("org/4"), "{answer}");
    let (code, _) = send(at, &format!("PUT {name}%2F"), &[JSON], two).await;
    assert_eq!(code, 400, "an address that is not the name's own");
    let (_, answer) = send(at, &format!("GET {name}"), &[], "").await;
    assert!(answer.contains("org/4"), "{answer}");
    let why = r#"{"reason":"moved"}"#;
    let (code, _) = send(at, &format!("DELETE {name}"), &[JSON], why).await;
    assert_eq!(code, 400, "a reason nobody would read");
    let (code, _) = send(at, &format!("DELETE {name}?reason=moved"), &[], "").await;
    assert_eq!(code, 200);
    let (code, _) = send(at, &format!("DELETE {name}"), &[], "").await;
    assert_eq!(code, 200, "retiring twice is harmless");
    let (code, _) = send(at, &format!("PUT {name}"), &[JSON], two).await;
    assert_eq!(code, 409, "a retired name is not used again");
    let (_, answer) = send(at, &format!("GET {name}"), &[], "").await;
    assert!(answer.contains("\"reason\": \"moved\""), "{answer}");
    let change = format!("POST /domain/name/{HOST}/change");
    let (code, answer) = send(at, &change, &[JSON], r#"{"undo":4}"#).await;
    assert_eq!(code, 200, "{answer}");
    assert!(answer.contains("urn:name:console:person:ann"), "{answer}");
    let (code, answer) = send(at, &change, &[JSON], r#"{"nmae":"id/x"}"#).await;
    assert_eq!(code, 400, "{answer}");
    assert!(answer.contains("nmae"), "{answer}");
    let put = format!("PUT /domain/name/{HOST}");
    for wrong in [
        r#"{"stat":"live"}"#,
        r#"{"state":3}"#,
        r#""live""#,
        r#"{"state":"on"}"#,
    ] {
        let (code, answer) = send(at, &put, &[JSON], wrong).await;
        assert_eq!(code, 400, "{wrong}: {answer}");
    }
    let (code, answer) = send(at, &put, &[FORM], "state=live").await;
    assert!(code == 200 && answer.contains("live"), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_of_eight_writers_of_the_same_version_is_first() {
    let dir = dir();
    let at = serve(&dir).await;
    let put = format!("PUT /domain/name/{HOST}/namespace/prefix/id/name/x");
    let mut writers = Vec::new();
    for n in 0..8 {
        let put = put.clone();
        let body = format!(r#"{{"target":"https://example.org/{n}","version":"new"}}"#);
        writers.push(tokio::spawn(async move {
            send(at, &put, &[JSON], &body).await.0
        }));
    }
    let mut codes = Vec::new();
    for writer in writers {
        codes.push(writer.await.unwrap());
    }
    codes.sort();
    assert_eq!(codes, [200, 409, 409, 409, 409, 409, 409, 409]);
}

#[tokio::test]
async fn a_long_list_is_given_a_page_at_a_time() {
    let dir = dir();
    {
        let (store, _) = over(&dir);
        for part in 0..3 {
            let some: Vec<Proposal> = (0..900)
                .map(|n| point(&format!("id/n{part}{n:03}"), "https://example.org/"))
                .collect();
            store.commit(HOST, &some, AT, "test").unwrap();
        }
    }
    let at = serve(&dir).await;
    for tail in ["name", "change"] {
        let mut path = format!("/domain/name/{HOST}/{tail}?limit=1000");
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..5 {
            let (code, answer) = send(at, &format!("GET {path}"), &[], "").await;
            assert_eq!(code, 200, "{path}");
            let (_, body) = answer.split_once("\r\n\r\n").unwrap();
            let body: Value = serde_json::from_str(body).unwrap();
            for one in body[tail].as_array().unwrap() {
                assert!(seen.insert(one["name"].to_string()), "twice: {one}");
            }
            match body["next"].as_str() {
                Some(next) => path = next.to_string(),
                None => break,
            }
        }
        assert_eq!(seen.len(), 2700, "{tail}");
    }
    let mut path = format!("/domain/name/{HOST}");
    for link in ["More names", "Earlier changes"] {
        let (code, page) = send(at, &format!("GET {path}"), &[PAGE], "").await;
        assert_eq!(code, 200, "{path}");
        assert!(page.contains(link), "{path}");
        let to = page
            .split("href=\"")
            .filter_map(|p| p.split_once('"'))
            .find(|(_, rest)| rest.split_once('<').is_some_and(|(t, _)| t.ends_with(link)))
            .map(|(href, _)| href.replace("&amp;", "&"))
            .unwrap();
        let (code, second) = send(at, &format!("GET {to}"), &[PAGE], "").await;
        assert_eq!(code, 200, "{to}");
        assert_ne!(page, second);
        path = format!("/domain/name/{HOST}/change");
    }
}

#[tokio::test]
async fn an_error_page_says_what_is_wrong_and_not_how_it_is_coded() {
    let dir = dir();
    let at = serve(&dir).await;
    let own = format!("Origin: http://{at}");
    let to = "Sec-Fetch-Mode: navigate";
    let (code, page) = send(at, "POST /add", &[FORM, &own, PAGE, to], "domain=no").await;
    assert_eq!(code, 400);
    assert!(!page.contains("invalid argument"), "{page}");
    let gone = "GET /domain/name/nowhere.example.org";
    let (code, page) = send(at, gone, &[PAGE, to], "").await;
    assert_eq!(code, 404);
    assert_eq!(page.matches("There is no such page").count(), 1, "{page}");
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
    assert!(
        code == 200 && answer.contains("Nothing to change"),
        "{answer}"
    );
    let other = "name=id%2Fx&target=https%3A%2F%2Fexample.org%2F9&version=new";
    let (code, answer) = send(at, &save, &[FORM, &own, "HX-Request: true"], other).await;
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

// ---- names that are rows of a table (ledger #5414) --------------------------------------

/// A domain whose `id` names are rows of `id.names.json`, and `doc/a` an entry of its own.
fn tabled(dir: &Dir) -> (Arc<Store>, Arc<Kernel>, PathBuf) {
    let at = dir.0.join("domain").join(HOST);
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(
        at.join("registry.json"),
        json!({"namespaces": [
            {"prefix": "id", "owner": "urn:cap:name:admin:id", "strategy": "redirect",
             "names": "exact", "table": "urn:file:id.names.json"},
            {"prefix": "doc/a", "owner": "urn:cap:name:admin:doc/a", "strategy": "redirect",
             "target": "https://example.org/a", "status": 303}
        ]})
        .to_string(),
    )
    .unwrap();
    let table = at.join("id.names.json");
    std::fs::write(
        &table,
        json!({"rows": [
            {"name": "ann", "target": "https://example.org/ann"},
            {"name": "gone", "retired": "withdrawn"}
        ]})
        .to_string(),
    )
    .unwrap();
    let (store, kernel) = over(dir);
    (store, kernel, table)
}

fn table_rows(table: &std::path::Path) -> Vec<Value> {
    let value: Value = serde_json::from_slice(&std::fs::read(table).unwrap()).unwrap();
    // What the console writes, the resolver reads.
    ikigai_name::table::Table::parse("id", &std::fs::read(table).unwrap()).unwrap();
    value["rows"].as_array().unwrap().clone()
}

#[test]
fn a_row_of_a_table_is_changed_tried_and_undone_as_an_entry_is() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let before = std::fs::read(&registry).unwrap();
    // A caller sees a row as a name, with an answer and a version. A row that names no status
    // answers with the namespace's, 302 when it names none either, as the resolver does.
    let ann = store.row(HOST, "id/ann").unwrap();
    assert_eq!(
        ann.answer,
        Answer::Live {
            target: "https://example.org/ann".into(),
            status: 302
        }
    );
    let names: Vec<String> = store
        .rows(HOST)
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert!(
        names.contains(&"id/ann".into()) && names.contains(&"id/gone".into()),
        "{names:?}"
    );
    // A trial writes nothing.
    let plan = store
        .trial(HOST, &point("id/ann", "https://example.org/ann2"))
        .unwrap()
        .unwrap();
    assert_eq!(plan.version, ann.version);
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/ann");
    // A change, with the version read, rewrites the row and not the registry.
    let mine = Proposal {
        version: Some(ann.version.clone()),
        ..point("id/ann", "https://example.org/ann2")
    };
    let made = store
        .commit(HOST, std::slice::from_ref(&mine), AT, "ann")
        .unwrap();
    assert_eq!(made.len(), 1);
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/ann2");
    assert_eq!(std::fs::read(&registry).unwrap(), before);
    // The same write again is harmless; a stale one is refused.
    assert!(store.commit(HOST, &[mine], AT, "ann").unwrap().is_empty());
    let stale = Proposal {
        version: Some(ann.version),
        ..point("id/ann", "https://example.org/ann3")
    };
    assert!(matches!(
        store.commit(HOST, &[stale], AT, "ann"),
        Err(Error::Conflict(_))
    ));
    // A new name is a new row, after the others.
    let new = Proposal {
        version: Some("new".into()),
        ..point("id/bob", "https://example.org/bob")
    };
    store.commit(HOST, &[new], AT, "ann").unwrap();
    assert_eq!(table_rows(&table)[2]["name"], "bob");
    // A retired row is never used again, and retiring is kept as a row with its reason.
    let refused = store.commit(
        HOST,
        &[point("id/gone", "https://example.org/g")],
        AT,
        "ann",
    );
    assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
    store
        .commit(HOST, &[retire("id/bob", "a typo")], AT, "ann")
        .unwrap();
    assert_eq!(
        table_rows(&table)[2],
        json!({"name": "bob", "retired": "a typo"})
    );
    // A bad target is refused, and one bad row of a list makes none of it.
    let refused = store.commit(HOST, &[point("id/c", "ftp://example.org/c")], AT, "ann");
    assert!(
        matches!(refused, Err(Error::InvalidArgument { .. })),
        "{refused:?}"
    );
    let list = [
        point("id/d", "https://example.org/d"),
        point("doc/a", "https://example.org/a2"),
        point("id/gone", "https://example.org/again"),
    ];
    let rows = std::fs::read(&table).unwrap();
    assert!(store.commit(HOST, &list, AT, "ann").is_err());
    assert_eq!(std::fs::read(&table).unwrap(), rows);
    assert_eq!(std::fs::read(&registry).unwrap(), before);
    // A list may change rows and entries at once, in one history.
    let list = &list[..2];
    let made = store.commit(HOST, list, AT, "ann").unwrap();
    assert_eq!(made.len(), 2);
    assert!(made.iter().all(|c| c.through == Some(made[1].id)));
    assert_eq!(table_rows(&table)[3]["name"], "d");
    assert_ne!(std::fs::read(&registry).unwrap(), before);
    // Undo is a new change; undoing the change that added a row retires it.
    let added = made[0].id;
    let undone = store.commit(HOST, &[undo(added)], AT, "ann").unwrap();
    assert_eq!(undone[0].undoes, Some(added));
    assert!(table_rows(&table)[3].get("retired").is_some());
    let all = store.changes(HOST).unwrap();
    assert!(all.iter().any(|c| c.id == added), "an undo erases nothing");
    // The console answers for a row as the resolver does.
    assert!(matches!(
        store.resolve(HOST, "id/ann").unwrap(),
        Resolved::Answers { by, answer: Answer::Live { target, .. } } if by == "id" && target.ends_with("ann2")
    ));
}

#[test]
fn an_edit_of_a_table_by_hand_is_seen_and_never_written_over_unread() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let read = store.row(HOST, "id/ann").unwrap().version;
    let text = std::fs::read_to_string(&table).unwrap();
    std::fs::write(&table, text.replace("org/ann", "org/hand")).unwrap();
    let mine = Proposal {
        version: Some(read),
        ..point("id/ann", "https://example.org/2")
    };
    assert!(matches!(
        store.commit(HOST, &[mine], AT, "t"),
        Err(Error::Conflict(_))
    ));
    let now = store.row(HOST, "id/ann").unwrap();
    let mine = Proposal {
        version: Some(now.version),
        ..point("id/ann", "https://example.org/2")
    };
    let made = store.commit(HOST, &[mine], AT, "t").unwrap();
    assert!(
        matches!(&made[0].before, Some(Answer::Live { target, .. }) if target.ends_with("/hand"))
    );
}

#[test]
fn names_move_from_entries_to_a_table_with_every_answer_and_version_unchanged() {
    let dir = dir();
    let (store, _) = over(&dir);
    let names = [("id/ann", 303), ("id/bob", 307)];
    for (name, status) in names {
        let p = Proposal {
            status: Some(status),
            ..point(name, &format!("https://example.org/{name}"))
        };
        store.commit(HOST, &[p], AT, "t").unwrap();
    }
    store
        .commit(HOST, &[retire("id/bob", "left")], AT, "t")
        .unwrap();
    let before: Vec<_> = store.rows(HOST).unwrap();
    let resolved: Vec<_> = ["id/ann", "id/bob"]
        .iter()
        .map(|n| store.resolve(HOST, n).unwrap())
        .collect();
    // An address below a name: the entry answers for everything under it.
    let below = store.resolve(HOST, "id/ann/cv").unwrap();
    assert!(
        matches!(&below, Resolved::Answers { by, answer: Answer::Live { .. } } if by == "id/ann"),
        "{below:?}"
    );
    drop(store);
    // The move, by hand: one entry `id` with a table whose rows say what the entries said.
    let at = dir.0.join("domain").join(HOST);
    std::fs::write(
        at.join("id.names.json"),
        json!({"rows": [
            {"name": "ann", "target": "https://example.org/id/ann", "status": 303},
            {"name": "bob", "retired": "left"}
        ]})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        at.join("registry.json"),
        json!({"namespaces": [
            {"prefix": "id", "owner": "urn:cap:name:admin:id", "strategy": "redirect",
             "names": "exact", "table": "urn:file:id.names.json"}
        ]})
        .to_string(),
    )
    .unwrap();
    let store = Store::open(&dir.0).unwrap();
    let after: Vec<_> = store
        .rows(HOST)
        .unwrap()
        .into_iter()
        .filter(|r| r.name != "id")
        .collect();
    assert_eq!(after, before, "the same names, answers, versions and times");
    for (n, name) in ["id/ann", "id/bob"].iter().enumerate() {
        let now = store.resolve(HOST, name).unwrap();
        let was = match &resolved[n] {
            Resolved::Answers { answer, .. } => answer.clone(),
            other => panic!("{other:?}"),
        };
        assert!(matches!(now, Resolved::Answers { by, answer } if by == "id" && answer == was));
    }
    // A row answers only for itself: below it the console answers nothing of its own, and the
    // resolver answers 404 (303 before the move, and 410 to 404 below a retired name).
    let below = store.resolve(HOST, "id/ann/cv").unwrap();
    assert!(!matches!(below, Resolved::Answers { .. }), "{below:?}");
    // And the history goes on: undo of the retirement brings bob back, now as a row.
    let last = store.changes(HOST).unwrap().last().unwrap().id;
    store.commit(HOST, &[undo(last)], AT, "t").unwrap();
    let rows = table_rows(&at.join("id.names.json"));
    assert_eq!(rows[1]["target"], "https://example.org/id/bob");
    assert_eq!(rows[1]["status"], 307);
}

#[test]
fn a_crash_leaves_the_old_table_or_the_new_one_with_its_record() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    let old = std::fs::read(&table).unwrap();
    store
        .commit(HOST, &[point("id/ann", "https://example.org/2")], AT, "t")
        .unwrap();
    let new = std::fs::read(&table).unwrap();
    let line = std::fs::read_to_string(&log).unwrap();
    drop(store);
    let digest = {
        use ikigai_core::{ReprType, Representation};
        let id = Representation::new(ReprType::new("application/json"), old.clone())
            .content_id()
            .to_string();
        id[id.len() - 12..].to_string()
    };
    let next = table.with_file_name(format!("id.names.json.next.1.{digest}"));
    // Recorded, and not yet renamed: finished at the next start.
    std::fs::write(&table, &old).unwrap();
    std::fs::write(&next, &new).unwrap();
    drop(Store::open(&dir.0).unwrap());
    assert_eq!(std::fs::read(&table).unwrap(), new);
    assert!(!next.exists());
    // Recorded, and the table edited by hand before the next start: the edit stands, and the
    // request never happened.
    std::fs::write(&table, &old).unwrap();
    std::fs::write(&next, &new).unwrap();
    let hand = String::from_utf8(old.clone())
        .unwrap()
        .replace("org/ann", "org/hand");
    std::fs::write(&table, &hand).unwrap();
    let store = Store::open(&dir.0).unwrap();
    assert_eq!(std::fs::read_to_string(&table).unwrap(), hand);
    assert!(!next.exists());
    assert!(store.changes(HOST).unwrap().is_empty());
    drop(store);
    // Prepared, and cut short while recording: it never happened.
    std::fs::write(&table, &old).unwrap();
    std::fs::write(&next, &new).unwrap();
    std::fs::write(&log, &line[..line.len() / 2]).unwrap();
    let store = Store::open(&dir.0).unwrap();
    assert_eq!(std::fs::read(&table).unwrap(), old);
    assert!(!next.exists());
    assert!(store.changes(HOST).unwrap().is_empty());
}

#[tokio::test]
async fn a_row_is_the_same_resource_as_a_name_and_needs_the_owner() {
    let dir = dir();
    let (_, kernel, table) = tabled(&dir);
    let row = domain(HOST, ":namespace:prefix:id:name:ann");
    let read = ask(&kernel, &owner(HOST), Verb::Source, &row, &[])
        .await
        .unwrap();
    assert_eq!(read["target"], "https://example.org/ann", "{read}");
    // Not the owner: the same 404 as a domain nobody added, and nothing written.
    let e = ask(&kernel, &owner(OTHER), Verb::Source, &row, &[])
        .await
        .unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    let rows = std::fs::read(&table).unwrap();
    let body = json!({"target": "https://example.org/x"}).to_string();
    let e = ask(
        &kernel,
        &owner(OTHER),
        Verb::Sink,
        &row,
        &[("content", &body)],
    )
    .await;
    assert!(e.is_err(), "{e:?}");
    assert_eq!(std::fs::read(&table).unwrap(), rows);
}

#[tokio::test]
async fn a_trial_counts_the_names_people_already_asked_for_and_records_nothing() {
    let dir = dir();
    let (store, kernel, table) = tabled(&dir);
    store
        .commit(HOST, &[point("doc/b", "https://example.org/b")], AT, "t")
        .unwrap();
    let seen = dir.0.join("domain").join(HOST).join("seen");
    std::fs::create_dir_all(&seen).unwrap();
    let sets = [
        (
            "id.2026-11.json",
            json!({"period": "2026-11", "names": ["id/ann", "id/zed"], "dropped": 0}),
        ),
        (
            "doc~2Fb.2026-12.json",
            json!({"period": "2026-12", "names": ["doc/b", "doc/b/x"], "dropped": 0}),
        ),
        ("doc~2Fb.periods.json", json!({"periods": ["2026-12"]})),
    ];
    for (file, set) in &sets {
        std::fs::write(seen.join(file), set.to_string()).unwrap();
    }
    let files = |d: &std::path::Path| {
        let mut all: Vec<_> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        all.sort();
        all.into_iter()
            .map(|p| (p.clone(), std::fs::read(p).unwrap_or_default()))
            .collect::<Vec<_>>()
    };
    let before = (
        files(&seen),
        files(&dir.0.join("domain").join(HOST)),
        store.changes(HOST).unwrap(),
    );
    // A row answers for itself alone.
    let ann = store
        .trial(HOST, &point("id/ann", "https://example.org/2"))
        .unwrap()
        .unwrap();
    assert_eq!(ann.asked, ["id/ann"]);
    assert!(
        ann.warnings
            .iter()
            .any(|w| w.contains("People have asked for id/ann")),
        "{:?}",
        ann.warnings
    );
    // An entry answers for every name below it too.
    let doc = store
        .trial(HOST, &retire("doc/b", "gone"))
        .unwrap()
        .unwrap();
    assert_eq!(doc.asked, ["doc/b", "doc/b/x"]);
    // A name nobody asked for, and a change that changes nothing, count nothing.
    let new = store
        .trial(HOST, &point("id/new", "https://example.org/n"))
        .unwrap()
        .unwrap();
    assert!(new.asked.is_empty());
    let same = store
        .trial(HOST, &point("id/ann", "https://example.org/ann"))
        .unwrap()
        .unwrap();
    assert!(same.asked.is_empty());
    // Through the API, as JSON.
    let answer = ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain(HOST, ":trial"),
        &[("name", "doc/b"), ("reason", "gone")],
    )
    .await
    .unwrap();
    assert_eq!(answer["asked"], json!(["doc/b", "doc/b/x"]), "{answer}");
    // Nothing was written or recorded.
    let after = (
        files(&seen),
        files(&dir.0.join("domain").join(HOST)),
        store.changes(HOST).unwrap(),
    );
    assert_eq!(after, before);
    // And a real write later does what the trial said: the name asked for now answers the new way.
    store
        .commit(HOST, &[point("id/ann", "https://example.org/2")], AT, "t")
        .unwrap();
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/2");
    assert!(matches!(
        store.resolve(HOST, "id/ann").unwrap(),
        Resolved::Answers { answer, .. } if Some(answer.clone()) != ann.before && answer == ann.after
    ));
}

// ---- second round (ledger #5414) ----------------------------------------------------------

#[tokio::test]
async fn a_table_edited_by_hand_is_shown_by_the_door_and_a_trial_hears_new_counts() {
    let dir = dir();
    let (store, kernel, table) = tabled(&dir);
    tokio::spawn(door::watch(
        kernel.clone(),
        store.clone(),
        std::time::Duration::from_millis(20),
    ));
    // The watcher looks once before the edit.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let me = owner(HOST);
    let ann = domain(HOST, ":namespace:prefix:id:name:ann");
    let first = ask(&kernel, &me, Verb::Source, &ann, &[]).await.unwrap();
    assert!(first.to_string().contains("example.org/ann\""), "{first}");
    std::fs::write(
        &table,
        json!({"rows": [{"name": "ann", "target": "https://example.org/by-hand"}]}).to_string(),
    )
    .unwrap();
    let mut seen = String::new();
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        seen = ask(&kernel, &me, Verb::Source, &ann, &[])
            .await
            .unwrap()
            .to_string();
        if seen.contains("by-hand") {
            break;
        }
    }
    assert!(
        seen.contains("by-hand"),
        "the door still shows the old row: {seen}"
    );
    // A trial asked twice hears a name counted in between.
    let trial = domain(HOST, ":trial");
    let args = [("name", "id/ann"), ("target", "https://example.org/2")];
    let before = ask(&kernel, &me, Verb::Source, &trial, &args)
        .await
        .unwrap();
    assert!(
        !before.to_string().contains("People have asked"),
        "{before}"
    );
    let seen_dir = dir.0.join("domain").join(HOST).join("seen");
    std::fs::create_dir_all(&seen_dir).unwrap();
    std::fs::write(
        seen_dir.join("id.2026-12.json"),
        json!({"period": "2026-12", "names": ["id/ann"], "dropped": 0}).to_string(),
    )
    .unwrap();
    let after = ask(&kernel, &me, Verb::Source, &trial, &args)
        .await
        .unwrap();
    assert!(after.to_string().contains("People have asked"), "{after}");
}

#[test]
fn two_entries_that_name_one_table_share_one_file_and_say_so() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    value["namespaces"].as_array_mut().unwrap().push(json!({
        "prefix": "alt", "owner": "urn:cap:name:admin:alt", "strategy": "redirect",
        "names": "exact", "table": "urn:file:id.names.json"}));
    std::fs::write(&registry, value.to_string()).unwrap();
    let plan = store
        .trial(HOST, &point("id/ann", "https://example.org/t"))
        .unwrap()
        .unwrap();
    assert_eq!(plan.also, ["alt/ann"]);
    assert!(
        plan.warnings.iter().any(|w| w.contains("alt/ann")),
        "{:?}",
        plan.warnings
    );
    let made = store
        .commit(
            HOST,
            &[
                point("id/ann", "https://example.org/1"),
                point("alt/ann", "https://example.org/2"),
            ],
            AT,
            "t",
        )
        .unwrap();
    assert_eq!(made.len(), 2);
    assert_eq!(made[0].also, ["alt/ann"]);
    assert_eq!(made[1].also, ["id/ann"]);
    let rows = table_rows(&table);
    assert_eq!(rows[0]["target"], "https://example.org/2", "{rows:?}");
    assert_eq!(store.changes(HOST).unwrap(), made);
    let files: Vec<_> = std::fs::read_dir(dir.0.join("domain").join(HOST))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|f| f.contains(".next."))
        .collect();
    assert!(files.is_empty(), "{files:?}");
}

#[test]
fn a_table_is_held_to_the_size_the_resolver_reads_before_and_after_a_save() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let size = std::fs::read(&table).unwrap().len();
    let limited = |limit: usize| {
        let mut value: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
        value["limits"] = json!({"max_table_bytes": limit});
        std::fs::write(&registry, value.to_string()).unwrap();
    };
    // Room for the table as it is, and not for it written out again with one more row.
    limited(size + 10);
    assert!(store.row(HOST, "id/ann").is_ok());
    let before = std::fs::read(&table).unwrap();
    let refused = store
        .commit(HOST, &[point("id/new", "https://example.org/new")], AT, "t")
        .unwrap_err();
    assert!(matches!(refused, Error::Conflict(_)), "{refused:?}");
    assert!(refused.to_string().contains("max_table_bytes"), "{refused}");
    assert_eq!(std::fs::read(&table).unwrap(), before);
    assert!(store.changes(HOST).unwrap().is_empty());
    // A table the resolver would refuse to read is left alone.
    limited(size - 1);
    assert!(store.row(HOST, "id/ann").is_err());
    assert!(store
        .commit(HOST, &[point("id/ann", "https://example.org/x")], AT, "t")
        .is_err());
    assert_eq!(std::fs::read(&table).unwrap(), before);
}

#[tokio::test]
async fn one_table_that_cannot_be_read_is_left_alone_and_the_rest_answered() {
    let dir = dir();
    let (store, kernel, table) = tabled(&dir);
    std::fs::remove_file(&table).unwrap();
    std::fs::create_dir(&table).unwrap();
    // The rest of the domain answers: reads, a list and a write.
    assert!(store.row(HOST, "doc/a").is_ok());
    assert!(store.rows(HOST).is_ok());
    store
        .commit(HOST, &[point("doc/a", "https://example.org/a2")], AT, "t")
        .unwrap();
    // And the API and the page say which table was left alone and why.
    let me = owner(HOST);
    let d = ask(&kernel, &me, Verb::Source, &domain(HOST, ""), &[])
        .await
        .unwrap();
    assert_eq!(d["left"][0]["prefix"], "id", "{d}");
    assert!(
        d["left"][0]["why"]
            .as_str()
            .unwrap()
            .contains("could not be read"),
        "{d}"
    );
    let part = format!("urn:name:console:part:names~{HOST}");
    let body = ask(&kernel, &me, Verb::Source, &part, &[])
        .await
        .unwrap()
        .to_string();
    assert!(body.contains("The table of id is left alone"), "{body}");
}

fn digest12(bytes: &[u8]) -> String {
    use ikigai_core::{ReprType, Representation};
    let id = Representation::new(ReprType::new("application/json"), bytes.to_vec())
        .content_id()
        .to_string();
    id[id.len() - 12..].to_string()
}

fn left_behind(dir: &Dir) -> Vec<String> {
    let mut found = Vec::new();
    for folder in [
        dir.0.join("domain").join(HOST),
        dir.0.join("console").join(HOST),
    ] {
        let Ok(listed) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in listed {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name.contains(".next.") || name == "saving.json" {
                found.push(name);
            }
        }
    }
    found
}

#[test]
fn a_rename_that_fails_part_way_keeps_the_record_of_what_changed() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let old = std::fs::read(&registry).unwrap();
    // The table is renamed first, and then the registry's rename fails, as on a file made
    // immutable.
    ikigai_name_console::store::fail_rename_at(Some(1));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let err = store.commit(HOST, &both, AT, "t").unwrap_err().to_string();
    assert!(err.contains("only part of this request was saved"), "{err}");
    assert!(err.contains("doc/a"), "{err}");
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(std::fs::read(&registry).unwrap(), old);
    let changes = store.changes(HOST).unwrap();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].name, "id/ann");
    assert_eq!(changes[0].id, 1);
    assert_eq!(changes[0].through, None);
    assert_eq!(changes[0].unsaved, ["doc/a"]);
    // Nothing prepared is left behind, and the row has a version the history gave it.
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
    assert_eq!(store.row(HOST, "id/ann").unwrap().version, "1");
    // And the history goes on from there.
    let made = store
        .commit(HOST, &[point("doc/a", "https://example.org/b")], AT, "t")
        .unwrap();
    assert_eq!(made[0].id, 2);
}

#[test]
fn a_hand_edit_made_while_a_save_renames_its_files_is_never_overwritten() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let folder = table.parent().unwrap().to_path_buf();
    let registry = folder.join("registry.json");
    // A second table, so the request renames two tables and then the registry.
    let mut value: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    value["namespaces"].as_array_mut().unwrap().push(json!({
        "prefix": "two", "owner": "urn:cap:name:admin:two", "strategy": "redirect",
        "names": "exact", "table": "urn:file:two.names.json"}));
    std::fs::write(&registry, value.to_string()).unwrap();
    let second = folder.join("two.names.json");
    std::fs::write(
        &second,
        json!({"rows": [{"name": "x", "target": "https://example.org/x"}]}).to_string(),
    )
    .unwrap();
    let (store, _) = {
        drop(store);
        over(&dir)
    };
    // As soon as the first table is renamed, the registry is edited by hand.
    let hand = std::fs::read_to_string(&registry)
        .unwrap()
        .replace("https://example.org/a", "https://example.org/by-hand");
    let (path, edit) = (registry.clone(), hand.clone());
    ikigai_name_console::store::before_rename(2, move || std::fs::write(path, edit).unwrap());
    let all = [
        point("id/ann", "https://example.org/new"),
        point("two/x", "https://example.org/y"),
        point("doc/a", "https://example.org/b"),
    ];
    let err = store.commit(HOST, &all, AT, "t").unwrap_err().to_string();
    assert!(err.contains("only part of this request was saved"), "{err}");
    assert!(err.contains("edited"), "{err}");
    assert!(!err.contains(&*folder.to_string_lossy()), "{err}");
    // The edit stands, and the two tables that were renamed keep their record.
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), hand);
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(table_rows(&second)[0]["target"], "https://example.org/y");
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann", "two/x"], "{changes:?}");
    // Kept once, on the request's last change, and filled in when a change is read.
    assert!(changes[0].unsaved.is_empty(), "{changes:?}");
    assert_eq!(changes[1].unsaved, ["doc/a"]);
    assert_eq!(store.change(HOST, 1).unwrap().unwrap().unsaved, ["doc/a"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn a_history_rewritten_and_killed_half_way_keeps_every_line() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    store
        .commit(HOST, &[point("id/gone2", "https://example.org/g")], AT, "t")
        .unwrap();
    // The registry's rename fails, so the request's record is rewritten to say what was not
    // saved; and the rewrite is killed half way.
    ikigai_name_console::store::fail_rename_at(Some(1));
    ikigai_name_console::store::stop_record_half_way();
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    store.commit(HOST, &both, AT, "t").unwrap_err();
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    // The row that changed keeps its record, and so does the change before it.
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("id/gone2"), "{text}");
    assert!(text.contains("id/ann"), "{text}");
    assert!(text.ends_with('\n'), "{text}");
}

#[test]
fn a_crash_before_any_rename_and_an_entry_removed_by_hand_records_only_what_changed() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let manifest = dir.0.join("console").join(HOST).join("saving.json");
    let old_table = std::fs::read(&table).unwrap();
    // The console is killed just before its first rename: the request is recorded, its files
    // prepared, and `saving.json` written by the save itself.
    ikigai_name_console::store::before_rename(0, || panic!("killed"));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &both, AT, "t")
    }));
    assert!(killed.is_err());
    drop(store);
    let saving: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(saving["files"][0][0], "id.names.json", "{saving}");
    assert_eq!(saving["files"][1][0], "registry.json", "{saving}");
    assert_eq!(saving["digests"].as_array().unwrap().len(), 2, "{saving}");
    // By hand, the entry naming the table is removed: the registry no longer names it.
    let mut value: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    value["namespaces"].as_array_mut().unwrap().remove(0);
    let hand = value.to_string();
    std::fs::write(&registry, &hand).unwrap();
    let (store, _) = over(&dir);
    // The table still held what the request read, so its change is finished and recorded; the
    // registry's edit stands, and the record says doc/a was not saved.
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), hand);
    assert_ne!(std::fs::read(&table).unwrap(), old_table);
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann"], "{changes:?}");
    assert_eq!(changes[0].unsaved, ["doc/a"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn a_crash_after_the_first_rename_and_a_hand_edit_keep_the_record_of_what_changed() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    let (old_table, old_registry) = (
        std::fs::read(&table).unwrap(),
        std::fs::read(&registry).unwrap(),
    );
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    store.commit(HOST, &both, AT, "t").unwrap();
    let (new_table, new_registry) = (
        std::fs::read(&table).unwrap(),
        std::fs::read(&registry).unwrap(),
    );
    drop(store);
    assert_ne!(old_table, new_table);
    // The table was renamed, the console stopped, and the registry was edited by hand.
    let hand = String::from_utf8(old_registry.clone())
        .unwrap()
        .replace("example.org/a", "example.org/hand");
    std::fs::write(&registry, &hand).unwrap();
    let canonical = std::fs::canonicalize(&registry).unwrap();
    let next = canonical.with_file_name(format!("registry.next.2.{}", digest12(&old_registry)));
    std::fs::write(&next, &new_registry).unwrap();
    std::fs::write(
        dir.0.join("console").join(HOST).join("saving.json"),
        json!({"id": 2, "files": [[table, ["id/ann"]], [canonical, ["doc/a"]]]}).to_string(),
    )
    .unwrap();
    let store = Store::open(&dir.0).unwrap();
    // The hand edit stands, the table keeps its new row, and that row keeps its record.
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), hand);
    assert_eq!(std::fs::read(&table).unwrap(), new_table);
    let changes = store.changes(HOST).unwrap();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].name, "id/ann");
    assert_eq!(changes[0].unsaved, ["doc/a"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
    assert!(std::fs::read_to_string(&log).unwrap().lines().count() == 1);
}

#[test]
fn a_trial_counts_every_name_asked_for_and_lists_the_first_hundred() {
    let dir = dir();
    let (store, _) = over(&dir);
    store
        .commit(HOST, &[point("id/a", "https://example.org/a")], AT, "t")
        .unwrap();
    let seen = dir.0.join("domain").join(HOST).join("seen");
    std::fs::create_dir_all(&seen).unwrap();
    let names: Vec<String> = (0..250).map(|n| format!("/id/a/{n:03}")).collect();
    std::fs::write(
        seen.join("id.2026-12.json"),
        json!({ "names": names }).to_string(),
    )
    .unwrap();
    let plan = store
        .trial(HOST, &point("id/a", "https://example.org/b"))
        .unwrap()
        .unwrap();
    assert_eq!(plan.asked_count, 250);
    assert_eq!(plan.asked.len(), ikigai_name_console::store::MAX_ASKED);
    assert_eq!(plan.asked[0], "id/a/000");
    assert!(
        plan.warnings.iter().any(|w| w.contains("250 names")),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn a_table_the_resolver_refuses_to_spell_is_left_alone_and_never_written() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let folder = table.parent().unwrap().to_path_buf();
    let registry = folder.join("registry.json");
    std::fs::create_dir_all(folder.join("a")).unwrap();
    let rows = std::fs::read(&table).unwrap();
    let spell = |iri: &str, file: &std::path::Path| {
        let mut value: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
        value["namespaces"][0]["table"] = json!(iri);
        std::fs::write(&registry, value.to_string()).unwrap();
        std::fs::write(file, &rows).unwrap();
    };
    let mut cases = vec![
        (
            "urn:file:./id.names.json",
            folder.join("id.names.json"),
            "canonical",
        ),
        (
            "urn:file:a/./t.json",
            folder.join("a").join("t.json"),
            "canonical",
        ),
        (
            "urn:file:a//t.json",
            folder.join("a").join("t.json"),
            "canonical",
        ),
        (
            "urn:file:café.json",
            folder.join("café.json"),
            "urn:file:caf%C3%A9.json",
        ),
        (
            "urn:file:caf%c3%a9.json",
            folder.join("café.json"),
            "urn:file:caf%C3%A9.json",
        ),
    ];
    // A volume that folds case opens `N.json` for `n.json`, and the resolver refuses it.
    std::fs::write(folder.join("n.json"), b"{}").unwrap();
    if folder.join("N.json").exists() {
        cases.push(("urn:file:N.json", folder.join("n.json"), "spelling on disk"));
    }
    for (iri, file, why) in cases {
        spell(iri, &file);
        let before = std::fs::read(&file).unwrap();
        let left = store.left(HOST).unwrap();
        assert_eq!(left.len(), 1, "{iri}: {left:?}");
        assert_eq!(left[0].0, "id", "{iri}");
        assert!(left[0].1.contains(why), "{iri}: {left:?}");
        assert!(!left[0].1.contains(&*folder.to_string_lossy()), "{left:?}");
        store
            .commit(HOST, &[point("id/ann", "https://example.org/x")], AT, "t")
            .unwrap_err();
        assert_eq!(std::fs::read(&file).unwrap(), before, "{iri}");
    }
    // Spelled as the resolver spells it, the same file is changed.
    spell("urn:file:caf%C3%A9.json", &folder.join("café.json"));
    let left = store.left(HOST).unwrap();
    assert!(left.is_empty(), "{left:?}");
    store
        .commit(HOST, &[point("id/ann", "https://example.org/x")], AT, "t")
        .unwrap();
}

#[cfg(unix)]
#[test]
fn a_table_that_is_a_link_or_behind_a_linked_folder_is_left_alone() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let folder = table.parent().unwrap().to_path_buf();
    // The table is a link to a file beside it.
    std::fs::rename(&table, folder.join("real.json")).unwrap();
    std::os::unix::fs::symlink("real.json", &table).unwrap();
    let left = store.left(HOST).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].0, "id");
    assert!(left[0].1.contains("is a link"), "{left:?}");
    store
        .commit(HOST, &[point("id/ann", "https://example.org/x")], AT, "t")
        .unwrap_err();
    assert!(std::fs::symlink_metadata(&table)
        .unwrap()
        .file_type()
        .is_symlink());
    // A table reached through a linked folder.
    std::fs::remove_file(&table).unwrap();
    std::fs::create_dir(folder.join("real")).unwrap();
    std::fs::rename(
        folder.join("real.json"),
        folder.join("real").join("names.json"),
    )
    .unwrap();
    std::os::unix::fs::symlink("real", folder.join("t")).unwrap();
    let registry = folder.join("registry.json");
    let text = std::fs::read_to_string(&registry)
        .unwrap()
        .replace("urn:file:id.names.json", "urn:file:t/names.json");
    std::fs::write(&registry, text).unwrap();
    let left = store.left(HOST).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].1.starts_with("t is a link"), "{left:?}");
    store
        .commit(HOST, &[point("id/ann", "https://example.org/x")], AT, "t")
        .unwrap_err();
    assert!(left_behind(&dir).is_empty());
}

/// How long one question about a name outside the table takes beside a table of 20,000 rows.
/// `cargo test -p ikigai-name-console --release --test console -- --ignored --nocapture cost`
#[test]
#[ignore = "a measurement"]
fn cost_of_a_name_beside_a_table_of_twenty_thousand_rows() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let rows: Vec<Value> = (0..20_000)
        .map(|n| json!({"name": format!("n{n}"), "target": format!("https://example.org/{n}")}))
        .collect();
    std::fs::write(&table, json!({ "rows": rows }).to_string()).unwrap();
    store.row(HOST, "doc/a").unwrap();
    let at = std::time::Instant::now();
    for _ in 0..50 {
        store.row(HOST, "doc/a").unwrap();
    }
    println!("one name outside the table: {:?}", at.elapsed() / 50);
}

#[test]
fn a_trial_says_what_a_name_with_no_row_answers_today() {
    let dir = dir();
    let at = dir.0.join("domain").join(HOST);
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(
        at.join("registry.json"),
        json!({"namespaces": [
            {"prefix": "id", "owner": "urn:cap:name:admin:id", "strategy": "redirect",
             "target": "https://example.org/all/", "status": 302,
             "table": "urn:file:id.names.json",
             "rules": [{"match": "r/{x}", "target": "https://rule.example/{x}"}]}
        ]})
        .to_string(),
    )
    .unwrap();
    std::fs::write(at.join("id.names.json"), r#"{"rows":[]}"#).unwrap();
    let (store, _) = over(&dir);
    for (name, today) in [
        ("id/r/one", "https://rule.example/one"),
        ("id/other", "https://example.org/all/"),
    ] {
        let plan = store
            .trial(HOST, &point(name, "https://example.org/new"))
            .unwrap()
            .unwrap();
        match &plan.before {
            Some(Answer::Live { target, .. }) => assert_eq!(target, today),
            other => panic!("{name}: {other:?}"),
        }
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("undoing the row retires")),
            "{:?}",
            plan.warnings
        );
    }
}

#[test]
fn a_table_edited_after_it_was_read_is_compared_before_its_rename_and_nothing_is_left() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    let hand = String::from_utf8(std::fs::read(&table).unwrap())
        .unwrap()
        .replace("org/ann", "org/hand");
    let (path, edit) = (table.clone(), hand.clone());
    ikigai_name_console::store::before_compare(move || std::fs::write(path, edit).unwrap());
    let err = store
        .commit(HOST, &[point("id/ann", "https://example.org/new")], AT, "t")
        .unwrap_err()
        .to_string();
    assert!(err.contains("a table was edited"), "{err}");
    assert_eq!(std::fs::read_to_string(&table).unwrap(), hand);
    assert!(store.changes(HOST).unwrap().is_empty());
    assert_eq!(std::fs::read(&log).map(|b| b.len()).unwrap_or(0), 0);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn a_table_outside_the_folder_is_never_read_or_written() {
    let dir = dir();
    let at = dir.0.join("domain").join(HOST);
    std::fs::create_dir_all(&at).unwrap();
    let outside = dir.0.join("domain").join("out.json");
    let rows = r#"{"rows":[{"name":"ann","target":"https://example.org/ann"}]}"#;
    std::fs::write(&outside, rows).unwrap();
    std::fs::write(
        at.join("registry.json"),
        json!({"namespaces": [
            {"prefix": "id", "owner": "urn:cap:name:admin:id", "strategy": "redirect",
             "names": "exact", "table": "urn:file:../out.json"}
        ]})
        .to_string(),
    )
    .unwrap();
    let store = Store::open(&dir.0).unwrap();
    // Either the registry is refused whole or the table is left alone: no row of it is a name.
    if let Ok(rows) = store.rows(HOST) {
        assert!(rows.iter().all(|r| r.name != "id/ann"), "{rows:?}");
    }
    assert!(store
        .commit(HOST, &[point("id/ann", "https://example.org/x")], AT, "t")
        .is_err());
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), rows);
}

#[test]
fn a_save_that_fails_before_any_rename_corrects_the_history_before_it_deletes() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let old_table = std::fs::read(&table).unwrap();
    // The first rename fails, and the console is killed just after the prepared files are
    // deleted: the history must already be back where it was.
    ikigai_name_console::store::fail_rename_at(Some(0));
    ikigai_name_console::store::after_unprepare(|| panic!("killed"));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &both, AT, "t")
    }));
    assert!(killed.is_err());
    drop(store);
    let (store, _) = over(&dir);
    assert_eq!(std::fs::read(&table).unwrap(), old_table);
    let changes = store.changes(HOST).unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

/// A request that changes a row and an entry, killed just before its first rename: the request
/// is recorded, both files prepared, and `saving.json` written. Answers the table's path.
fn killed_before_the_first_rename(dir: &Dir) -> PathBuf {
    let (store, _, table) = tabled(dir);
    ikigai_name_console::store::before_rename(0, || panic!("killed"));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &both, AT, "t")
    }));
    assert!(killed.is_err());
    table
}

#[test]
fn the_number_of_saving_json_is_checked() {
    let dir = dir();
    let table = killed_before_the_first_rename(&dir);
    let manifest = dir.0.join("console").join(HOST).join("saving.json");
    let mut saving: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(saving["id"], 2, "{saving}");
    assert_eq!(saving["host"], HOST, "{saving}");
    // A list of another request, here one claiming that the table was renamed and the registry
    // edited: it is not believed, and nothing is said to be unsaved from it.
    saving["id"] = json!(1);
    std::fs::write(&manifest, saving.to_string()).unwrap();
    let (store, _) = over(&dir);
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann", "doc/a"], "{changes:?}");
    assert!(changes.iter().all(|c| c.unsaved.is_empty()), "{changes:?}");
    // Nothing was edited, so the request is finished.
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn a_damaged_saving_json_after_a_crash_and_a_hand_edit_says_what_is_not_known() {
    type Damage = fn(&std::path::Path, &[u8]);
    let cases: [(&str, Damage); 6] = [
        ("cut short", |p, b| {
            std::fs::write(p, &b[..b.len() / 2]).unwrap()
        }),
        ("empty", |p, _| std::fs::write(p, "").unwrap()),
        ("not JSON", |p, _| std::fs::write(p, "saving\n").unwrap()),
        ("another domain's", |p, b| {
            let mut v: Value = serde_json::from_slice(b).unwrap();
            v["host"] = json!(OTHER);
            std::fs::write(p, v.to_string()).unwrap();
        }),
        ("another number", |p, b| {
            let mut v: Value = serde_json::from_slice(b).unwrap();
            v["id"] = json!(7);
            std::fs::write(p, v.to_string()).unwrap();
        }),
        ("a folder", |p, _| {
            std::fs::remove_file(p).unwrap();
            std::fs::create_dir_all(p.join("inside")).unwrap();
        }),
    ];
    for (case, damage) in cases {
        let dir = dir();
        let table = killed_before_the_first_rename(&dir);
        let registry = dir.0.join("domain").join(HOST).join("registry.json");
        let manifest = dir.0.join("console").join(HOST).join("saving.json");
        let bytes = std::fs::read(&manifest).unwrap();
        damage(&manifest, &bytes);
        let hand = std::fs::read_to_string(&registry)
            .unwrap()
            .replace("example.org/a", "example.org/hand");
        std::fs::write(&registry, &hand).unwrap();
        let (store, _) = over(&dir);
        // The record is kept, never cut as if nothing had been renamed; the edit stands; the
        // table, which still held what the request read, is finished.
        let changes = store.changes(HOST).unwrap();
        assert_eq!(changes.len(), 2, "{case}: {changes:?}");
        assert_eq!(std::fs::read_to_string(&registry).unwrap(), hand, "{case}");
        assert_eq!(
            table_rows(&table)[0]["target"],
            "https://example.org/new",
            "{case}"
        );
        assert!(
            left_behind(&dir).is_empty(),
            "{case}: {:?}",
            left_behind(&dir)
        );
        // The damaged list is kept aside, and later writes are not refused for it.
        assert!(manifest.with_extension("json.damaged").exists(), "{case}");
        store
            .commit(
                HOST,
                &[point("id/ann", "https://example.org/later")],
                AT,
                "t",
            )
            .unwrap_or_else(|e| panic!("{case}: {e}"));
        assert!(
            left_behind(&dir).is_empty(),
            "{case}: {:?}",
            left_behind(&dir)
        );
    }
}

#[test]
fn recovery_a_typo_in_the_registry_corrected_later() {
    let dir = dir();
    let table = killed_before_the_first_rename(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let read = std::fs::read(&registry).unwrap();
    // A typo by hand while the console is stopped: the registry is not JSON at the start.
    std::fs::write(&registry, &read[..read.len() - 2]).unwrap();
    let (store, _) = over(&dir);
    // The table still held what the request read, so its change is finished and kept; the
    // registry keeps the typo, and the record says doc/a was not saved.
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(std::fs::read(&registry).unwrap(), &read[..read.len() - 2]);
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann"], "{changes:?}");
    assert_eq!(changes[0].unsaved, ["doc/a"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
    drop(store);
    // Corrected later: the next start has nothing to finish, and the record stands.
    std::fs::write(&registry, &read).unwrap();
    let (store, _) = over(&dir);
    assert_eq!(store.changes(HOST).unwrap(), changes);
    assert_eq!(store.row(HOST, "id/ann").unwrap().version, "1");
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn recovery_a_start_with_a_relative_folder_and_then_an_absolute_one() {
    let dir = dir();
    // The same folder, named from where the tests run.
    let here = std::env::current_dir().unwrap();
    let up = "../".repeat(here.components().count() - 1);
    let relative = PathBuf::from(format!(
        "{up}{}",
        dir.0.strip_prefix("/").unwrap().display()
    ));
    assert!(relative.is_relative());
    let at = dir.0.join("domain").join(HOST);
    let registry = at.join("registry.json");
    let table = at.join("id.names.json");
    drop(tabled(&dir));
    let old_registry = std::fs::read(&registry).unwrap();
    let store = Store::open(&relative).unwrap();
    ikigai_name_console::store::before_rename(0, || panic!("killed"));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &both, AT, "t")
    }));
    assert!(killed.is_err());
    drop(store);
    let saving: Value = serde_json::from_slice(
        &std::fs::read(dir.0.join("console").join(HOST).join("saving.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saving["files"][0][0], "id.names.json", "{saving}");
    // A hand edit, and a start from the absolute name of the same folder.
    let hand = String::from_utf8(old_registry)
        .unwrap()
        .replace("example.org/a", "example.org/hand");
    std::fs::write(&registry, &hand).unwrap();
    let store = Store::open(&dir.0).unwrap();
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), hand);
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann"], "{changes:?}");
    assert_eq!(changes[0].unsaved, ["doc/a"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn recovery_a_kill_after_an_edited_files_prepared_copy_is_deleted() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    // The table is renamed; the registry is edited by hand before its own rename, so its
    // prepared copy is deleted; and the console is killed just then, before the record is
    // corrected.
    let hand = std::fs::read_to_string(&registry)
        .unwrap()
        .replace("example.org/a", "example.org/hand");
    let (path, edit) = (registry.clone(), hand.clone());
    ikigai_name_console::store::before_rename(1, move || std::fs::write(path, edit).unwrap());
    ikigai_name_console::store::after_unprepare(|| panic!("killed"));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &both, AT, "t")
    }));
    assert!(killed.is_err());
    drop(store);
    let (store, _) = over(&dir);
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(std::fs::read_to_string(&registry).unwrap(), hand);
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann"], "{changes:?}");
    assert_eq!(changes[0].unsaved, ["doc/a"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn recovery_a_file_edited_by_hand_after_its_own_rename_keeps_its_record() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    // The table is renamed and the console is killed before the registry's rename; then the
    // table, which already answers with the new target, is edited by hand.
    ikigai_name_console::store::before_rename(1, || panic!("killed"));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &both, AT, "t")
    }));
    assert!(killed.is_err());
    drop(store);
    let mut value: Value = serde_json::from_slice(&std::fs::read(&table).unwrap()).unwrap();
    value["rows"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "hand", "target": "https://example.org/hand"}));
    let hand = value.to_string();
    std::fs::write(&table, &hand).unwrap();
    let (store, _) = over(&dir);
    // The edit stands, id/ann did change and keeps its record, and doc/a is finished.
    assert_eq!(std::fs::read_to_string(&table).unwrap(), hand);
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann", "doc/a"], "{changes:?}");
    assert!(changes.iter().all(|c| c.unsaved.is_empty()), "{changes:?}");
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn a_save_that_fails_part_way_corrects_the_history_before_it_deletes() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let old_registry = std::fs::read(&registry).unwrap();
    // The registry's rename fails after the table's, and the console is killed while the
    // registry's prepared copy is still there: the history must already be right.
    ikigai_name_console::store::fail_rename_at(Some(1));
    ikigai_name_console::store::before_unprepare(|| panic!("killed"));
    let both = [
        point("id/ann", "https://example.org/new"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &both, AT, "t")
    }));
    assert!(killed.is_err());
    drop(store);
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    assert!(!left_behind(&dir).is_empty());
    let (store, _) = over(&dir);
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(std::fs::read(&registry).unwrap(), old_registry);
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann"], "{changes:?}");
    assert_eq!(changes[0].unsaved, ["doc/a"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[test]
fn recovery_a_domain_folder_reached_through_a_link() {
    let dir = dir();
    // The domain's folder is a link to a folder elsewhere.
    let real = dir.0.join("elsewhere");
    std::fs::create_dir_all(dir.0.join("domain")).unwrap();
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, dir.0.join("domain").join(HOST)).unwrap();
    let table = killed_before_the_first_rename(&dir);
    assert!(real
        .join("id.names.json.next.2.".to_string() + &digest12(&std::fs::read(&table).unwrap()))
        .exists());
    let (store, _) = over(&dir);
    // Nothing was edited: the request is finished whole.
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(store.row(HOST, "doc/a").unwrap().version, "2");
    let changes = store.changes(HOST).unwrap();
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert!(changes.iter().all(|c| c.unsaved.is_empty()), "{changes:?}");
    let left: Vec<_> = std::fs::read_dir(&real)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".next."))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn recovery_a_table_folder_that_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let folder = table.parent().unwrap().to_path_buf();
    let registry = folder.join("registry.json");
    // A second table, in a folder of its own.
    let mut value: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    value["namespaces"].as_array_mut().unwrap().push(json!({
        "prefix": "two", "owner": "urn:cap:name:admin:two", "strategy": "redirect",
        "names": "exact", "table": "urn:file:sub/two.names.json"}));
    std::fs::write(&registry, value.to_string()).unwrap();
    let sub = folder.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(
        sub.join("two.names.json"),
        json!({"rows": [{"name": "x", "target": "https://example.org/x"}]}).to_string(),
    )
    .unwrap();
    drop(store);
    let (store, _) = over(&dir);
    ikigai_name_console::store::before_rename(0, || panic!("killed"));
    let all = [
        point("id/ann", "https://example.org/new"),
        point("two/x", "https://example.org/y"),
        point("doc/a", "https://example.org/b"),
    ];
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.commit(HOST, &all, AT, "t")
    }));
    assert!(killed.is_err());
    drop(store);
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
    let opened = Store::open(&dir.0);
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let store = opened.unwrap();
    // The other table and the registry are finished; the table that could not be read is not,
    // and the record says so.
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    let rows: Value =
        serde_json::from_slice(&std::fs::read(sub.join("two.names.json")).unwrap()).unwrap();
    assert_eq!(rows["rows"][0]["target"], "https://example.org/x");
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id/ann", "doc/a"], "{changes:?}");
    assert_eq!(store.change(HOST, 1).unwrap().unwrap().unsaved, ["two/x"]);
    assert_eq!(changes[1].unsaved, ["two/x"]);
    assert_eq!(
        store.row(HOST, "doc/a").unwrap().answer,
        Answer::Live {
            target: "https://example.org/b".into(),
            status: 303,
        }
    );
}

#[test]
fn recovery_leaves_alone_a_prepared_file_its_request_does_not_name() {
    let dir = dir();
    let table = killed_before_the_first_rename(&dir);
    // A file named as a prepared table of the same change, with another digest: the request
    // did not prepare it.
    let stranger = table.with_file_name("id.names.json.next.2.000000000000");
    std::fs::write(&stranger, r#"{"rows": []}"#).unwrap();
    let (store, _) = over(&dir);
    assert!(stranger.exists());
    assert_eq!(table_rows(&table)[0]["target"], "https://example.org/new");
    assert_eq!(store.changes(HOST).unwrap().len(), 2);
}

#[test]
fn recovery_a_rename_that_fails_is_settled_and_the_record_says_so() {
    let dir = dir();
    let table = killed_before_the_first_rename(&dir);
    let old_table = std::fs::read(&table).unwrap();
    // The table's rename fails during recovery, as on a file made immutable.
    ikigai_name_console::store::fail_rename_at(Some(usize::MAX));
    let (store, _) = over(&dir);
    assert_eq!(std::fs::read(&table).unwrap(), old_table);
    assert_eq!(
        store.row(HOST, "doc/a").unwrap().answer,
        Answer::Live {
            target: "https://example.org/b".into(),
            status: 303,
        }
    );
    let changes = store.changes(HOST).unwrap();
    let names: Vec<&str> = changes.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["doc/a"], "{changes:?}");
    assert_eq!(changes[0].unsaved, ["id/ann"]);
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

#[tokio::test]
async fn what_was_not_saved_is_kept_once_and_said_on_the_history_and_change_pages() {
    let dir = dir();
    {
        let (store, _, _) = tabled(&dir);
        // Three changes, and the registry's rename fails after the table's.
        ikigai_name_console::store::fail_rename_at(Some(1));
        let all = [
            point("id/ann", "https://example.org/new"),
            point("id/bea", "https://example.org/bea"),
            point("doc/a", "https://example.org/b"),
        ];
        store.commit(HOST, &all, AT, "t").unwrap_err();
    }
    // One copy of the list in the history, on the request's last change.
    let log = dir.0.join("console").join(HOST).join("change.jsonl");
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.matches("unsaved").count(), 1, "{text}");
    let at = serve(&dir).await;
    let (code, page) = send(at, &format!("GET /domain/name/{HOST}/change"), &[PAGE], "").await;
    assert_eq!(code, 200, "{page}");
    assert_eq!(page.matches("doc/a was not changed").count(), 2, "{page}");
    let (code, page) = send(
        at,
        &format!("GET /domain/name/{HOST}/change/id/1"),
        &[PAGE],
        "",
    )
    .await;
    assert_eq!(code, 200, "{page}");
    assert!(page.contains("Not saved"), "{page}");
    assert!(page.contains("doc/a was not changed"), "{page}");
    // And the API gives every change of the request its list.
    let (code, answer) = send(at, &format!("GET /domain/name/{HOST}/change/id/1"), &[], "").await;
    assert_eq!(code, 200, "{answer}");
    assert!(answer.contains("\"unsaved\""), "{answer}");
}

#[test]
fn a_table_under_a_delegation_head_is_left_alone_and_never_written() {
    let dir = dir();
    let (store, _, table) = tabled(&dir);
    let registry = dir.0.join("domain").join(HOST).join("registry.json");
    let pin = "ed25519:3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
    let mut value: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    value["namespaces"][0]["recovery"] = json!(pin);
    value["namespaces"][0]["head"] = json!({
        "seq": 2, "digest": format!("sha256:{}", "ab".repeat(32)),
        "resolver": "https://new.example/", "recovery": pin});
    std::fs::write(&registry, value.to_string()).unwrap();
    // The resolver answers from the head, so the table is said to be left alone.
    Registry::from_json(&std::fs::read(&registry).unwrap()).unwrap();
    let left = store.left(HOST).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].0, "id");
    assert!(left[0].1.contains("delegation head"), "{left:?}");
    let old = std::fs::read(&table).unwrap();
    store
        .commit(HOST, &[point("id/ann", "https://example.org/x")], AT, "t")
        .unwrap_err();
    assert_eq!(std::fs::read(&table).unwrap(), old);
    assert!(store.changes(HOST).unwrap().is_empty());
    assert!(left_behind(&dir).is_empty(), "{:?}", left_behind(&dir));
}

/// A domain nobody added.
const NOBODY: &str = "nobody.example.org";

/// An answer without what differs from one request to the next on its own: the date, the nonce
/// of a page's scripts, and the length and the `ETag`, which follow the host's own bytes.
fn same_words(answer: &str) -> String {
    answer
        .lines()
        .filter(|l| {
            let l = l.to_ascii_lowercase();
            !l.starts_with("date:") && !l.starts_with("content-length:") && !l.starts_with("etag:")
        })
        .map(|l| match l.find("nonce-") {
            Some(_) => "(a line with a nonce)",
            None => l,
        })
        .map(|l| {
            l.split("nonce=\"")
                .enumerate()
                .map(|(i, part)| match i {
                    0 => part.to_string(),
                    _ => part
                        .split_once('"')
                        .map_or(String::new(), |(_, r)| r.to_string()),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What OTHER holds on disk: its registry, and every byte of its history.
fn other_on_disk(dir: &Dir, store: &Store) -> (usize, Vec<u8>, Vec<u8>) {
    (
        store.changes(OTHER).unwrap().len(),
        std::fs::read(dir.0.join("domain").join(OTHER).join("registry.json")).unwrap(),
        std::fs::read(dir.0.join("console").join(OTHER).join("change.jsonl")).unwrap(),
    )
}

/// Every route the door has, read from the code, with every method, as the owner of HOST asking
/// about OTHER: each answers as it does for a domain nobody added, status and words alike with the
/// host each named, shows nothing of OTHER, and changes nothing of it: its registry and its
/// history are the same bytes. The screens behind `/part/{view}` are walked from their list too.
#[tokio::test]
async fn every_route_in_the_code_keeps_one_domains_caller_out_of_another() {
    let dir = dir();
    let (store, kernel) = over(&dir);
    store
        .commit(
            OTHER,
            &[point("id/secret", "https://example.org/hidden")],
            AT,
            "test",
        )
        .unwrap();
    let before = other_on_disk(&dir, &store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let config = door::config(at, "names", "ann").unwrap();
    // The grants a caller over QUIC holds for HOST, at the HTTP door.
    let mine = ikigai_name_console::remote::grants(
        &ikigai_name_console::remote::Client {
            name: "ann".into(),
            certificate: "ann.pem".into(),
            read: Default::default(),
            write: [HOST.to_string()].into(),
        },
        "resolver.example",
    );
    let mut scopes: Vec<String> = mine.scopes().unwrap().iter().cloned().collect();
    scopes.push("urn:cap:kernel:listen".into());
    let cap: ikigai_web::CapFn = Arc::new(move |_| Capability::scoped(scopes.clone()));
    tokio::spawn(
        async move { ikigai_web::serve_with_listener(kernel, cap, listener, config).await },
    );
    let hex = |s: &str| s.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    let change = r#"{"name":"id/secret","target":"https://example.org/mine"}"#;
    let mut walked = 0;
    for route in door::routes().routes {
        let pattern = route.pattern.as_str();
        // Routes that name no domain: the look's files and the shared scripts.
        if pattern.starts_with("/look/") || pattern.starts_with("/ui/") {
            continue;
        }
        let paths: Vec<(String, String)> = if pattern.contains("{view}") {
            ikigai_name_console::screen::SCREENS
                .iter()
                .flat_map(|kind| {
                    [
                        format!("{kind}~{{host}}"),
                        format!("{kind}~{{host}}~{}", hex("id/secret")),
                        format!("{kind}~{{host}}~{}", hex("1")),
                    ]
                })
                .map(|v| {
                    let p = pattern.replace("{view}", &v);
                    (p.replace("{host}", OTHER), p.replace("{host}", NOBODY))
                })
                .collect()
        } else {
            let p = pattern
                .replace("{prefix}", "id")
                .replace("{+name}", "secret")
                .replace("{id}", "1");
            vec![(p.replace("{host}", OTHER), p.replace("{host}", NOBODY))]
        };
        for (theirs, nobodys) in paths {
            for method in ["GET", "PUT", "POST", "DELETE"] {
                let (query, body, headers) = match method {
                    "DELETE" => ("?reason=mine", "", vec![]),
                    "GET" => ("?name=id/secret&q=id", "", vec![]),
                    _ => ("", change, vec![JSON]),
                };
                let (code, answer) =
                    send(at, &format!("{method} {theirs}{query}"), &headers, body).await;
                let (expected, nobody_answer) =
                    send(at, &format!("{method} {nobodys}{query}"), &headers, body).await;
                assert_eq!(code, expected, "{method} {theirs}: {answer}");
                // The same words too, with the host each named: a 404 that says "held by
                // somebody else" would pass on its status alone.
                assert_eq!(
                    same_words(&answer.replace(OTHER, NOBODY)),
                    same_words(&nobody_answer),
                    "{method} {theirs}"
                );
                assert!(
                    !answer.contains("hidden") && !answer.contains("id/secret\""),
                    "{method} {theirs}: {answer}"
                );
                if pattern == "/domain" || pattern == "/" {
                    let named = answer.contains(&format!("\"{OTHER}\""))
                        || answer.contains(&format!(">{OTHER}<"));
                    assert!(!named, "{method} {theirs}: {answer}");
                }
                walked += 1;
            }
        }
    }
    assert!(walked > 100, "{walked}");
    assert!(before == other_on_disk(&dir, &store), "OTHER changed");
}

/// Every name the kernel binds, read from the kernel, with every verb, as a caller over QUIC who
/// holds HOST asking about OTHER: the QUIC door answers any bound name, not only the HTTP routes.
/// Each answers as it does for a domain nobody added, with the host each named, shows nothing of
/// OTHER, and changes none of its bytes.
#[tokio::test(flavor = "multi_thread")]
async fn every_name_the_kernel_binds_keeps_one_domains_caller_out_of_another() {
    let dir = dir();
    let (store, kernel) = over(&dir);
    store
        .commit(
            OTHER,
            &[point("id/secret", "https://example.org/hidden")],
            AT,
            "test",
        )
        .unwrap();
    let before = other_on_disk(&dir, &store);
    // Exactly what the QUIC door gives a caller who may change HOST.
    let cap = ikigai_name_console::remote::grants(
        &ikigai_name_console::remote::Client {
            name: "ann".into(),
            certificate: "ann.pem".into(),
            read: Default::default(),
            write: [HOST.to_string()].into(),
        },
        "resolver.example",
    );
    let hex = |s: &str| s.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    // Every variable a pattern has, filled for a host: a view of each screen, and anything else
    // as the address of the host's secret name.
    let fill = |pattern: &str, host: &str| -> Vec<String> {
        let views: Vec<String> = if pattern.contains("{view}") {
            ikigai_name_console::screen::SCREENS
                .iter()
                .flat_map(|kind| {
                    [
                        format!("{kind}~{host}"),
                        format!("{kind}~{host}~{}", hex("id/secret")),
                        format!("{kind}~{host}~{}", hex("1")),
                    ]
                })
                .collect()
        } else {
            vec![String::new()]
        };
        let secret = format!(
            "{}{host}:namespace:prefix:id:name:secret",
            data::DOMAIN_NAME
        );
        views
            .iter()
            .map(|view| {
                let mut out = pattern
                    .replace("{view}", view)
                    .replace("{host}", host)
                    .replace("{id}", "1")
                    .replace("{prefix}", "id")
                    .replace("{name}", "secret");
                while let Some(start) = out.find('{') {
                    let end = out[start..].find('}').map_or(out.len(), |e| start + e + 1);
                    out.replace_range(start..end, &secret);
                }
                out
            })
            .collect()
    };
    let change = r#"{"name":"id/secret","target":"https://example.org/mine"}"#;
    let ask = |iri: String, verb: Verb, with_args: bool, host: &'static str| {
        let (kernel, cap) = (kernel.clone(), cap.clone());
        async move {
            let Ok(iri) = Iri::parse(&iri) else {
                return "(not an IRI)".to_string();
            };
            let mut request = Request::new(verb, iri);
            if with_args {
                for (k, v) in [
                    ("content", change),
                    ("content-type", "application/json"),
                    ("name", "id/secret"),
                    ("q", "id"),
                    ("reason", "mine"),
                    ("domain", host),
                    ("state", "live"),
                    ("received", AT),
                ] {
                    request = request.with_arg(k, ArgRef::Inline(v.as_bytes().to_vec()));
                }
            }
            let asked = kernel.issue(request, &cap);
            match tokio::time::timeout(std::time::Duration::from_secs(10), asked).await {
                Ok(Ok(answer)) => format!("ok: {}", String::from_utf8_lossy(&answer.bytes)),
                Ok(Err(e)) => format!("refused: {e}"),
                Err(_) => "(no answer in ten seconds)".to_string(),
            }
        }
    };
    let mut walked = 0;
    for entry in kernel.entries().unwrap() {
        let (theirs, nobodys) = (fill(&entry.pattern, OTHER), fill(&entry.pattern, NOBODY));
        for (theirs, nobodys) in theirs.into_iter().zip(nobodys) {
            for verb in [
                Verb::Source,
                Verb::Sink,
                Verb::Exists,
                Verb::Delete,
                Verb::Meta,
            ] {
                for with_args in [false, true] {
                    let answer = ask(theirs.clone(), verb, with_args, OTHER).await;
                    let expected = ask(nobodys.clone(), verb, with_args, NOBODY).await;
                    let said = format!("{verb:?} {theirs} (args: {with_args})");
                    assert_eq!(answer.replace(OTHER, NOBODY), expected, "{said}");
                    // Where OTHER's name points; the arguments name `id/secret` themselves.
                    assert!(!answer.contains("example.org/hidden"), "{said}: {answer}");
                    walked += 1;
                }
            }
        }
    }
    assert!(walked > 1000, "{walked}");
    assert!(before == other_on_disk(&dir, &store), "OTHER changed");
}

#[tokio::test]
async fn an_address_behind_a_cname_to_another_name_is_never_said() {
    let dir = dir();
    let store = Arc::new(Store::open(&dir.0).unwrap());
    store.put_domain(HOST, None, AT, "test").unwrap();
    // HOST is the caller's own, and a CNAME for a name inside the machine's network.
    let lookup: data::Lookup = Arc::new(|host, _| {
        Box::pin(async move {
            match host.as_str() {
                HOST => Records {
                    cname: vec!["metadata.internal.example".into()],
                    addresses: vec!["10.9.8.7".parse().unwrap()],
                    ..Records::default()
                },
                _ => Records {
                    addresses: vec!["192.0.2.7".parse().unwrap()],
                    ..Records::default()
                },
            }
        })
    });
    let kernel = kernel(store, Look::default(), "resolver.example".into(), lookup);
    let at = format!("{}{HOST}", data::ADDRESS);
    let found = ask(&kernel, &owner(HOST), Verb::Source, &at, &[])
        .await
        .unwrap();
    assert!(!found.to_string().contains("10.9.8.7"), "{found}");
    assert_eq!(found["cname"][0], "metadata.internal.example");
    let set = ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain(HOST, ":setup"),
        &[],
    )
    .await
    .unwrap();
    assert!(!set.to_string().contains("10.9.8.7"), "{set}");
    assert_eq!(set["points"]["ok"], false);
}

#[tokio::test]
async fn with_no_dns_settings_setup_says_it_cannot_ask_and_why() {
    let dir = dir();
    let store = Arc::new(Store::open(&dir.0).unwrap());
    store.put_domain(HOST, None, AT, "test").unwrap();
    // What `system_lookup` gives when the system has no DNS settings and no --dns is named.
    let lookup = ikigai_name_console::dns::unable("no /etc/resolv.conf".into());
    let kernel = kernel(store, Look::default(), "resolver.example".into(), lookup);
    let set = ask(
        &kernel,
        &owner(HOST),
        Verb::Source,
        &domain(HOST, ":setup"),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(set["proof"]["says"], "unknown", "{set}");
    assert_eq!(set["points"]["says"], "unknown", "{set}");
    assert!(
        set["failed"][0]
            .as_str()
            .unwrap()
            .contains("DNS cannot be asked: no /etc/resolv.conf"),
        "{set}"
    );
    // The page says why too, and who can mend it: waiting a minute does not.
    let view = format!("urn:iki:ui:screen:name:name-console~setup~{HOST}");
    let page = ask(&kernel, &owner(HOST), Verb::Source, &view, &[])
        .await
        .unwrap()
        .to_string();
    assert!(page.contains("no /etc/resolv.conf"), "{page}");
    assert!(page.contains("--dns"), "{page}");
    assert!(!page.contains("Check again in a minute"), "{page}");
}

#[tokio::test]
async fn the_default_export_is_a_domain_archive() {
    let dir = dir();
    let (_, kernel) = over(&dir);
    let request = Request::new(Verb::Source, Iri::parse(domain(HOST, ":export")).unwrap());
    let answer = kernel.issue(request, &owner(HOST)).await.unwrap();
    assert_eq!(answer.repr_type.media_type, "application/x-tar");
}

#[tokio::test]
async fn a_program_can_still_ask_for_the_json_export() {
    let dir = dir();
    let at = serve(&dir).await;
    let get = format!("GET /domain/name/{HOST}/export");
    for (line, accept) in [
        (get.clone(), "Accept: application/json"),
        (format!("{get}?as=application/json"), "Accept: */*"),
    ] {
        let (code, answer) = send(at, &line, &[accept], "").await;
        assert_eq!(code, 200, "{answer}");
        let (headers, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(headers
            .to_lowercase()
            .contains("content-type: application/json"));
        let old: Value = serde_json::from_str(body).unwrap();
        assert_eq!(old["domain"]["name"], HOST);
        assert_eq!(old["registry"], json!({"namespaces":[]}));
        assert_eq!(old["change"], json!([]));
    }
    for accept in [PAGE, "Accept: */*", "Accept: application/x-tar"] {
        let (code, answer) = send(at, &get, &[accept], "").await;
        assert_eq!(code, 200);
        assert!(answer
            .to_lowercase()
            .contains("content-type: application/x-tar"));
    }
}

async fn archive(kernel: &Kernel) -> Result<Vec<u8>, Error> {
    let request = Request::new(Verb::Source, Iri::parse(domain(HOST, ":export")).unwrap());
    let cap = Capability::scoped([format!("{}{HOST}", data::CAP_READ)]);
    Ok(kernel.issue(request, &cap).await?.bytes.to_vec())
}

fn with_documents(dir: &Dir) -> (Arc<Store>, Arc<Kernel>, PathBuf) {
    let (store, kernel, table) = tabled(dir);
    let site = table.parent().unwrap();
    let mut registry = store.registry(HOST).unwrap();
    let entries = registry["namespaces"].as_array_mut().unwrap();
    for (prefix, strategy, key) in [("vocab", "hosted", "source"), ("copy", "mirror", "origin")] {
        entries.push(
            json!({"prefix":prefix, "owner":format!("urn:cap:name:admin:{prefix}"),
            "strategy":strategy, (key):"urn:file:docs/caf%C3%A9.ttl"}),
        );
    }
    std::fs::write(site.join("registry.json"), registry.to_string()).unwrap();
    std::fs::create_dir(site.join("docs")).unwrap();
    std::fs::write(site.join("docs/café.ttl"), VOCAB).unwrap();
    (store, kernel, table)
}

const VOCAB: &str = "<https://id.example.org/vocab/a> <https://example.org/title> \"Café\" .\n";

#[cfg(feature = "resolver")]
#[path = "../../tests/support/ready.rs"]
mod ready;

#[cfg(feature = "resolver")]
#[tokio::test]
async fn a_second_server_answers_every_name_and_keeps_every_version() {
    use std::io::{Read, Write};
    use std::process::Command;

    struct Server(ready::Ready);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.child.kill();
            let _ = self.0.child.wait();
        }
    }
    fn start(root: &Dir) -> Server {
        let binary =
            std::path::Path::new(env!("CARGO_BIN_EXE_ikigai-name-console")).with_file_name(
                format!("ikigai-name-server{}", std::env::consts::EXE_SUFFIX),
            );
        let mut command = Command::new(binary);
        command
            .arg("--root")
            .arg(root.0.join("domain"))
            .args(["--tenant", HOST]);
        Server(ready::listening(&mut command, None))
    }
    fn get(server: &Server, name: &str) -> Vec<u8> {
        let mut stream = std::net::TcpStream::connect(server.0.addr).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        write!(
            stream,
            "GET /{name} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        raw
    }

    let original = dir();
    let (store, _, _) = with_documents(&original);
    let before = start(&original);
    for (batch, by, last, status_new) in [
        (
            vec![
                point("id/ann", "https://example.org/2"),
                point("doc/new", "https://example.org/new"),
            ],
            "ann",
            2,
            303,
        ),
        (vec![retire("doc/new", "superseded")], "ben", 3, 410),
        (vec![undo(3)], "ann", 4, 303),
    ] {
        store.commit(HOST, &batch, AT, by).unwrap();
        let first = kernel(
            store.clone(),
            Look::default(),
            "resolver.example".into(),
            lookup(),
        );
        let copy = dir();
        tar::Archive::new(archive(&first).await.unwrap().as_slice())
            .unpack(&copy.0)
            .unwrap();
        let after = start(&copy);
        for (path, status) in [
            ("id/ann", 302),
            ("id/gone", 410),
            ("id/missing", 404),
            ("doc/a", 303),
            ("doc/new", status_new),
            ("vocab", 200),
            ("vocab/a", 200),
            ("copy", 200),
        ] {
            let answer = get(&before, path);
            assert!(
                answer.starts_with(format!("HTTP/1.1 {status}").as_bytes()),
                "{path}: {answer:?}"
            );
            if status == 200 {
                assert!(answer.ends_with(VOCAB.as_bytes()));
            }
            assert_eq!(get(&after, path), answer, "{path}");
        }

        let restored = Arc::new(Store::open(&copy.0).unwrap());
        assert_eq!(restored.hosts().unwrap(), [HOST]);
        assert_eq!(restored.rows(HOST).unwrap(), store.rows(HOST).unwrap());
        let second = kernel(
            restored,
            Look::default(),
            "resolver.example".into(),
            lookup(),
        );
        let changes = store.changes(HOST).unwrap();
        assert_eq!(changes.len(), last);
        let mut resources = vec![":name".to_owned(), ":change".to_owned()];
        resources.extend(changes.iter().map(|c| format!(":change:id:{}", c.id)));
        for tail in resources {
            let request = Request::new(Verb::Source, Iri::parse(domain(HOST, &tail)).unwrap());
            let old = first.issue(request.clone(), &owner(HOST)).await.unwrap();
            let new = second.issue(request, &owner(HOST)).await.unwrap();
            assert_eq!(old.bytes, new.bytes, "{tail}");
        }
    }
}

#[tokio::test]
async fn an_unreadable_table_or_document_refuses_the_whole_export_by_name() {
    let dir = dir();
    let (_, kernel, table) = with_documents(&dir);
    let doc = table.parent().unwrap().join("docs/café.ttl");
    // A previous success must never hide an unreadable file.
    archive(&kernel).await.unwrap();
    for (file, kind, iri, prefix) in [
        (table, "table", "urn:file:id.names.json", "id"),
        (doc, "document", "urn:file:docs/caf%C3%A9.ttl", "vocab"),
    ] {
        let bytes = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        let Error::Endpoint(reason) = archive(&kernel).await.unwrap_err() else {
            panic!("expected an export refusal");
        };
        assert_eq!(reason, format!(
            "The {kind} {iri:?} for {prefix:?} could not be read. Check the file in {HOST} and try the export again."
        ));
        std::fs::write(&file, bytes).unwrap();
    }
}

#[tokio::test]
async fn only_the_owner_can_export_and_the_archive_omits_counts_and_visitors() {
    let dir = dir();
    let (store, kernel, table) = with_documents(&dir);
    let site = table.parent().unwrap();
    store
        .commit(
            OTHER,
            &[point("id/other", "https://example.org/private")],
            AT,
            "someone",
        )
        .unwrap();
    let request = Request::new(Verb::Source, Iri::parse(domain(HOST, ":export")).unwrap());
    assert!(matches!(
        kernel.issue(request, &owner(OTHER)).await,
        Err(Error::NotFound(_))
    ));
    let original = archive(&kernel).await.unwrap();
    std::fs::create_dir(site.join("seen")).unwrap();
    std::fs::write(site.join("seen/id.2026-12.json"), r#"["visitor"]"#).unwrap();
    std::fs::write(site.join("access.log"), "visitor").unwrap();
    assert_eq!(archive(&kernel).await.unwrap(), original);
    let mut registry = store.registry(HOST).unwrap();
    registry["namespaces"][2]["source"] = json!("urn:file:seen/id.2026-12.json");
    std::fs::write(site.join("registry.json"), registry.to_string()).unwrap();
    assert!(archive(&kernel)
        .await
        .unwrap_err()
        .to_string()
        .contains("seen/id.2026-12.json"));
}

#[tokio::test]
async fn an_export_is_repeatable_relative_and_has_each_regular_file_once() {
    let dir = dir();
    let (_, kernel, table) = with_documents(&dir);
    let first = archive(&kernel).await.unwrap();
    // Change only the file's metadata.
    std::fs::File::open(&table)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    assert_eq!(archive(&kernel).await.unwrap(), first);
    let mut tar = tar::Archive::new(first.as_slice());
    let paths: Vec<_> = tar
        .entries()
        .unwrap()
        .map(|item| {
            let entry = item.unwrap();
            assert!(entry.header().entry_type().is_file());
            assert!(entry.link_name().unwrap().is_none());
            assert_eq!(entry.header().mtime().unwrap(), 0);
            assert_eq!(entry.header().mode().unwrap(), 0o600);
            entry.path().unwrap().to_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        paths,
        [
            format!("console/{HOST}/change.jsonl"),
            format!("console/{HOST}/domain.json"),
            format!("domain/{HOST}/docs/café.ttl"),
            format!("domain/{HOST}/id.names.json"),
            format!("domain/{HOST}/registry.json"),
        ]
    );
    std::fs::write(table.parent().unwrap().join("docs/café.ttl"), "# edited").unwrap();
    assert_ne!(archive(&kernel).await.unwrap(), first);
}

#[tokio::test]
async fn an_export_refuses_links_and_unsafe_paths() {
    use std::os::unix::fs::symlink;
    let dir = dir();
    let (store, kernel, table) = with_documents(&dir);
    let site = table.parent().unwrap();
    let mut registry = store.registry(HOST).unwrap();
    let outside = dir.0.join("outside");
    std::fs::rename(site.join("docs"), &outside).unwrap();
    symlink(&outside, site.join("docs")).unwrap();
    assert!(archive(&kernel)
        .await
        .unwrap_err()
        .to_string()
        .contains("document"));
    std::fs::remove_file(site.join("docs")).unwrap();
    std::fs::rename(&outside, site.join("docs")).unwrap();
    std::fs::rename(&table, &outside).unwrap();
    for link in [symlink::<&PathBuf, &PathBuf>, std::fs::hard_link] {
        link(&outside, &table).unwrap();
        assert!(archive(&kernel)
            .await
            .unwrap_err()
            .to_string()
            .contains("table"));
        std::fs::remove_file(&table).unwrap();
    }
    for bad in [
        "urn:file:../../outside",
        "urn:file:/outside",
        "urn:file:a/%2E%2E/outside",
        "urn:file:a%5Cb",
    ] {
        registry["namespaces"][0]["table"] = json!(bad);
        std::fs::write(site.join("registry.json"), registry.to_string()).unwrap();
        assert!(archive(&kernel)
            .await
            .unwrap_err()
            .to_string()
            .contains(bad));
    }
}

#[tokio::test]
async fn an_export_carries_the_saved_repository_document_status_and_shape() {
    let original = dir();
    let (_, first) = over(&original);
    let site = original.0.join("domain").join(HOST);
    std::fs::write(
        site.join("registry.json"),
        json!({"namespaces":[{
            "prefix":"acme/core", "owner":"urn:cap:name:admin:acme/core",
            "strategy":"mirror", "origin":"urn:name:git:acme/core",
            "repository":{"url":"https://example.org/acme/vocab","branch":"main",
                "path":"vocab/core.ttl","shape":"urn:file:shapes.ttl","private":true}
        }]})
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir(site.join("git")).unwrap();
    let files = [
        ("git/document.acme~2Fcore.ttl", VOCAB),
        (
            "git/status.acme~2Fcore.json",
            r#"{"serving":{"version":"v1"}}"#,
        ),
        ("shapes.ttl", "# constraints"),
    ];
    for (name, text) in files {
        std::fs::write(site.join(name), text).unwrap();
    }
    let copy = dir();
    tar::Archive::new(archive(&first).await.unwrap().as_slice())
        .unpack(&copy.0)
        .unwrap();
    for (name, text) in files {
        assert_eq!(
            std::fs::read(copy.0.join("domain").join(HOST).join(name)).unwrap(),
            text.as_bytes()
        );
    }
}

/// Between fork and exec a child holds a copy of every descriptor, the folder's lock included.
/// Without the wait in `Store::open`, about 1 reopening in 90 was refused (ledger #5600).
#[test]
fn a_folder_reopens_while_programs_are_starting() {
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    const ROUNDS: usize = 5_000;
    let dir = dir();
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let thread = std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            Command::new("true").status().unwrap();
        }
    });
    let mut failures = 0;
    for _ in 0..ROUNDS {
        let store = Store::open(&dir.0).unwrap();
        drop(store);
        if Store::open(&dir.0).is_err() {
            failures += 1;
        }
    }
    done.store(true, Ordering::Relaxed);
    thread.join().unwrap();
    assert_eq!(failures, 0, "refused, of {ROUNDS} reopenings");
}

#[tokio::test]
async fn an_unreadable_dns_principal_is_refused() {
    let dir = dir();
    let (_, kernel) = over(&dir);
    let cap = owner(HOST);
    for target in [domain(HOST, ":setup"), format!("{}{HOST}", data::ADDRESS)] {
        for args in [&[][..], &[("principal", "operator")]] {
            ask(&kernel, &cap, Verb::Source, &target, args)
                .await
                .unwrap();
        }
        for value in [
            ArgRef::Inline(vec![0xff]),
            ArgRef::Reference(Iri::parse("urn:test:person").unwrap()),
            ArgRef::Content(ikigai_core::ContentId::of(b"person")),
        ] {
            let request = Request::new(Verb::Source, Iri::parse(&target).unwrap())
                .with_arg("principal", value);
            let result = kernel.issue(request, &cap).await;
            assert!(
                matches!(&result, Err(Error::InvalidArgument { name, .. }) if name == "principal"),
                "{target}: {result:?}"
            );
        }
    }
}

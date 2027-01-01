//! The file stores are private. Give each a test-only route to exercise the HTTP
//! precondition separately from the kernel argument the flush and refresh send.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn http(addr: SocketAddr, request: &[u8]) -> String {
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket.write_all(request).await.unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    String::from_utf8(response).unwrap()
}

async fn check_store(template: &str, store: AsyncFnEndpoint, key: &str) {
    let dir = std::env::temp_dir().join(format!(
        "name-store-{}-{}",
        std::process::id(),
        store.describe().id
    ));
    std::fs::create_dir(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let names = EndpointSpace::new().bind(UriTemplate::parse(template).unwrap(), store);
    let kernel = Arc::new(Kernel::new(Arc::new(ikigai_core::Fallback::new(vec![
        Arc::new(names),
        Arc::new(ikigai_fs::space(&dir)),
    ]))));
    let target = template.replace("{key}", key);
    let iri = Iri::parse(&target).unwrap();
    let sink = |value: &str| {
        Request::new(Verb::Sink, iri.clone())
            .with_arg("content", ArgRef::Inline(value.as_bytes().to_vec()))
    };
    let root = Capability::root();
    let read = || kernel.issue(Request::new(Verb::Source, iri.clone()), &root);
    let guarded = |value: ArgRef| sink("wrong").with_arg("if-match", value);
    let first = kernel
        .issue(guarded(ArgRef::Inline(vec![0xff])), &root)
        .await;
    assert!(
        matches!(&first, Err(Error::InvalidArgument { name, detail }) if name == "if-match" && detail.contains("UTF-8")),
        "{first:?}"
    );
    assert!(matches!(read().await, Err(Error::NotFound(_))));
    // An empty guard is present. It cannot match a missing file.
    assert!(matches!(
        kernel.issue(guarded(ArgRef::Inline(vec![])), &root).await,
        Err(Error::Conflict(_))
    ));
    kernel.issue(sink("first"), &root).await.unwrap();
    let current = read().await.unwrap().content_id();
    kernel
        .issue(
            sink("second").with_arg("if-match", ArgRef::Inline(current.to_string().into_bytes())),
            &root,
        )
        .await
        .unwrap();
    assert!(matches!(
        kernel.issue(sink("wrong"), &root).await,
        Err(Error::Conflict(_))
    ));
    for guard in [ArgRef::Inline(vec![0xff]), ArgRef::Content(current)] {
        let result = kernel.issue(guarded(guard), &root).await;
        assert!(
            matches!(&result, Err(Error::InvalidArgument { name, .. }) if name == "if-match"),
            "{result:?}"
        );
        assert_eq!(&read().await.unwrap().bytes[..], b"second");
    }

    let config = EdgeConfig {
        routes_only: true,
        routes: RouteTable::new(vec![Route {
            pattern: "/store".into(),
            iri_template: target,
            redirect: None,
            cap: None,
            cors: None,
            csp: None,
        }]),
        ..EdgeConfig::default()
    };
    let cap = fixed_cap(vec![
        format!("urn:cap:fs:read:{}", dir.display()),
        format!("urn:cap:fs:write:{}", dir.display()),
    ]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(ikigai_web::serve_with_listener(
        kernel.clone(),
        cap,
        listener,
        config,
    ));
    let refused = http(
        addr,
        b"PUT /store HTTP/1.1\r\nHost: localhost\r\nIf-Match: \xff\r\n\
          Content-Length: 5\r\nConnection: close\r\n\r\nwrong",
    )
    .await;
    let stored = http(
        addr,
        b"GET /store HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        stored.starts_with("HTTP/1.1 200") && stored.ends_with("second"),
        "{stored}"
    );
    assert!(
        refused.starts_with("HTTP/1.1 412") && refused.contains("if-match precondition failed"),
        "{refused}"
    );
}

#[tokio::test]
async fn seen_store_guards() {
    check_store(SEEN_TEMPLATE, seen_files(), "example").await;
}

#[cfg(feature = "git")]
#[tokio::test]
async fn git_store_guards() {
    check_store(
        ikigai_name::git::STORE_TEMPLATE,
        git::store_files(),
        "document:example",
    )
    .await;
}

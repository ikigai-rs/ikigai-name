//! The HTTP door. It listens on this machine only: there is no sign-in yet, so whoever reaches it
//! is taken for the operator, and it refuses to start on any other address.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use ikigai_core::{Capability, Kernel};
use ikigai_fn::html::{attr, html_text};
use ikigai_web::{
    AdmitFn, CapFn, EdgeConfig, ErrorPageFn, ErrorView, HttpRequest, OriginCheck, PushConfig,
    Refusal, Route, RouteTable,
};

use crate::data::{CAP_ADD, CAP_ADDRESS, CAP_OPERATE, CAP_READ, CAP_WRITE};
use crate::store::Store;

/// Who the history says made a change, before the name given with `--as`.
pub const PRINCIPAL: &str = "urn:name:console:person:";

fn route(pattern: &str, iri: &str) -> Route {
    Route {
        pattern: pattern.into(),
        iri_template: iri.into(),
        redirect: None,
        cap: None,
        cors: None,
        csp: None,
    }
}

/// Every address the console answers. The API's paths are the resources' own names, a part at a
/// time; nothing else resolves.
pub fn routes() -> RouteTable {
    let d = "urn:name:domain:name:{host}";
    let back = |r: Route, to: &str| Route {
        redirect: Some(to.into()),
        ..r
    };
    RouteTable::new(vec![
        // First, so a write that goes back to the domains goes to this address.
        route("/domain", "urn:name:domain"),
        route("/", "urn:name:domain"),
        route("/domain/name/{host}", d),
        route("/domain/name/{host}/name", &format!("{d}:name")),
        route(
            "/domain/name/{host}/namespace/prefix/{prefix}/name/{+name}",
            &format!("{d}:namespace:prefix:{{prefix}}:name:{{+name}}"),
        ),
        route("/domain/name/{host}/change", &format!("{d}:change")),
        route(
            "/domain/name/{host}/change/id/{id}",
            &format!("{d}:change:id:{{id}}"),
        ),
        route("/domain/name/{host}/trial", &format!("{d}:trial")),
        route("/domain/name/{host}/resolution", &format!("{d}:resolution")),
        route("/domain/name/{host}/setup", &format!("{d}:setup")),
        route("/domain/name/{host}/export", &format!("{d}:export")),
        back(
            route("/domain/name/{host}/save", "urn:name:console:save:{host}"),
            &format!("{d}:change"),
        ),
        back(route("/add", "urn:name:console:add"), "urn:name:domain"),
        route("/part/{view}", "urn:name:console:part:{view}"),
        route("/look/{file}", "urn:name:console:look:{file}"),
        route("/ui/{+rest}", "urn:iki:ui:{+rest}"),
    ])
}

/// The hosts this door answers to, on `port`.
fn hosts(port: u16) -> [String; 3] {
    [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ]
}

/// Admit a request that names this door and, when it writes, comes from one of its own pages or
/// from a program. A name another site points at 127.0.0.1 reaches nothing.
fn admit(port: u16) -> AdmitFn {
    let hosts = hosts(port);
    let origins = OriginCheck::new(hosts.iter().map(|h| format!("http://{h}")))
        .expect("loopback origins parse");
    Arc::new(move |req: &HttpRequest| {
        let mut named = req.headers.iter().filter(|(k, _)| k == "host");
        let host = match (named.next(), named.next()) {
            (Some((_, h)), None) => h.trim(),
            _ => "",
        };
        if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
            return Some(Refusal {
                status: 421,
                reason: "this console answers only at its own address on this machine".into(),
            });
        }
        origins.check(req)
    })
}

/// What the person at this machine may do: everything, one domain at a time, so a domain's grant
/// is always the exact one a signed-in owner would hold.
///
/// It names the person itself. `principal_fn` alone names them on a page's reads but not on its
/// update stream (ikigai-web 0.7.0 to 0.8.1), and a stream hears only what the same authority
/// read, so an open page would never hear a change.
pub fn operator(store: Arc<Store>, person: &str) -> CapFn {
    let person = format!("{PRINCIPAL}{person}");
    Arc::new(move |_: &HttpRequest| {
        let mut scopes: Vec<String> = [CAP_ADD, CAP_OPERATE, CAP_ADDRESS, "urn:cap:kernel:listen"]
            .map(String::from)
            .to_vec();
        for host in store.hosts().unwrap_or_default() {
            scopes.push(format!("{CAP_READ}{host}"));
            scopes.push(format!("{CAP_WRITE}{host}"));
        }
        let all = Capability::scoped(scopes);
        all.with_principal(&person).unwrap_or(all)
    })
}

fn error_page(name: String) -> ErrorPageFn {
    Arc::new(move |_: &HttpRequest, view: &ErrorView<'_>| {
        if !view.navigation {
            return None;
        }
        let (title, help) = match view.status {
            404 => (
                "Not here",
                "There is no such page, or it is not yours to see.",
            ),
            403 | 401 => ("Not allowed", "You may not do that."),
            409 | 412 => ("That changed", "Go back, look again, and try once more."),
            _ => ("That did not work", "Nothing was changed."),
        };
        let help = match help {
            "" => String::new(),
            help => format!("<p>{}</p>\n", html_text(help)),
        };
        let message = match view.status {
            404 => "There is no such page, or it is not yours to see.",
            _ => view.message.trim(),
        };
        Some(
            include_str!("../assets/error.html")
                .replace("{name}", &html_text(&name))
                .replace("{title}", &html_text(title))
                .replace("{status}", &attr(&view.status.to_string()))
                .replace("{message}", &html_text(message))
                .replace("{help}", &help),
        )
    })
}

/// The door's rules for `at`, or why it may not listen there.
pub fn config(at: SocketAddr, name: &str, person: &str) -> Result<EdgeConfig, String> {
    let local = match at.ip() {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_loopback(),
    };
    if !local {
        return Err(format!(
            "{at} can be reached from other machines, and the console has no sign-in yet; use 127.0.0.1"
        ));
    }
    let mut config = EdgeConfig::html_door(hosts(at.port()).map(|h| format!("http://{h}")))
        .map_err(|e| e.to_string())?;
    config.admit_fn = Some(admit(at.port()));
    if let Some(security) = config.security.as_mut() {
        // Under `no-referrer` a browser says `Origin: null` on its own form's post, which the
        // check above refuses; this names the origin to this door and to nobody else.
        security.referrer_policy = Some("same-origin".into());
    }
    let person = format!("{PRINCIPAL}{person}");
    config.principal_fn = Some(Arc::new(move |_: &HttpRequest| Some(person.clone())));
    config.routes = routes();
    config.routes_only = true;
    config.push = Some(PushConfig::default());
    config.private_no_store = true;
    config.error_page = Some(error_page(name.to_string()));
    Ok(config)
}

/// Watch the registries for an edit made by hand, and cut what shows them.
pub async fn watch(kernel: Arc<Kernel>, store: Arc<Store>, every: std::time::Duration) {
    let look = |store: &Store| -> Vec<(String, Option<std::time::SystemTime>)> {
        store
            .hosts()
            .unwrap_or_default()
            .into_iter()
            .map(|h| {
                let at = store.stamp(&h);
                (h, at)
            })
            .collect()
    };
    let mut seen = look(&store);
    loop {
        tokio::time::sleep(every).await;
        let now = look(&store);
        if now == seen {
            continue;
        }
        if now.len() != seen.len() {
            kernel.cut(crate::data::DOMAIN);
        }
        for (host, at) in &now {
            if !seen.contains(&(host.clone(), *at)) {
                kernel.cut(format!("{}{host}:change", crate::data::DOMAIN_NAME));
            }
        }
        seen = now;
    }
}

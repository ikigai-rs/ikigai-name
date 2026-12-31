//! `ikigai-name-console DIR [--listen 127.0.0.1:1072] [--look DIR] [--resolver HOST] [--as NAME]
//! [--dns ADDR]... [--quic ADDR --clients FILE [--quic-identity DIR]]`

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use ikigai_name_console::{door, kernel, look::Look, remote, store::Store, system_lookup};

const USAGE: &str = "\
usage: ikigai-name-console DIR [options]

  DIR               the folder of domains; DIR/domain/{host} is what the resolver serves with
                    --tenant {host}=DIR/domain/{host}
  --listen ADDR     where to listen, on this machine only (127.0.0.1:1072)
  --look DIR        a folder of colors, styles and pictures (a plain look)
  --resolver HOST   the host new domains point their DNS at (iriref.org)
  --as NAME         who the history says made each change (operator)
  --dns ADDR        a name server to ask about domains, as IP or IP:PORT; repeat for more
                    (the machine's own)
  --quic ADDR       also take callers on other machines over QUIC, at ADDR (UDP), each known
                    by its client certificate; needs --clients
  --clients FILE    the callers over QUIC, their certificates and their domains (see README)
  --quic-identity DIR
                    this door's certificate and key, made there the first time (DIR/quic)
";

struct Options {
    dir: PathBuf,
    listen: String,
    look: Option<PathBuf>,
    resolver: String,
    person: String,
    quic: Option<String>,
    clients: Option<PathBuf>,
    quic_identity: Option<PathBuf>,
    dns: Vec<std::net::SocketAddr>,
}

fn options(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut o = Options {
        dir: PathBuf::new(),
        listen: "127.0.0.1:1072".into(),
        look: None,
        resolver: "iriref.org".into(),
        person: "operator".into(),
        quic: None,
        clients: None,
        quic_identity: None,
        dns: Vec::new(),
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--listen" => o.listen = value()?,
            "--look" => o.look = Some(value()?.into()),
            "--resolver" => {
                let given = value()?;
                o.resolver = ikigai_name_console::store::host(&given)
                    .map_err(|_| format!("--resolver: {given} is not a host name"))?;
            }
            "--as" => {
                let given = value()?;
                let fine = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
                if given.is_empty() || !given.chars().all(fine) {
                    return Err("--as: letters, digits and - . _ only".into());
                }
                o.person = given;
            }
            "--dns" => {
                let given = value()?;
                let at = given
                    .parse::<std::net::SocketAddr>()
                    .or_else(|_| given.parse::<std::net::IpAddr>().map(|ip| (ip, 53).into()))
                    .map_err(|_| {
                        format!("--dns: {given} is not an address, or an address and port")
                    })?;
                o.dns.push(at);
            }
            "--quic" => o.quic = Some(value()?),
            "--clients" => o.clients = Some(value()?.into()),
            "--quic-identity" => o.quic_identity = Some(value()?.into()),
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ if o.dir.as_os_str().is_empty() => o.dir = arg.into(),
            _ => return Err(format!("one folder only, and {arg} is a second")),
        }
    }
    if o.dir.as_os_str().is_empty() {
        return Err("give the folder of domains".into());
    }
    if o.quic.is_some() != o.clients.is_some() {
        return Err(
            "--quic and --clients go together: the door lets in only the callers listed".into(),
        );
    }
    Ok(o)
}

async fn run(o: Options) -> Result<(), String> {
    let look = match &o.look {
        Some(dir) => Look::read(dir)?,
        None => Look::default(),
    };
    let store = Arc::new(Store::open(&o.dir).map_err(|e| e.to_string())?);
    // The key every proof is made from is read now: a broken one stops the console here.
    std::fs::create_dir_all(store.own_dir())
        .map_err(|e| format!("{}: {e}", store.own_dir().display()))?;
    ikigai_name_console::dns::Proofs::open(&store.own_dir())?;
    let listener = tokio::net::TcpListener::bind(&o.listen)
        .await
        .map_err(|e| format!("{}: {e}", o.listen))?;
    let at = listener.local_addr().map_err(|e| e.to_string())?;
    let config = door::config(at, &look.name, &o.person)?;
    let cap = door::operator(store.clone(), &o.person, &o.resolver);
    let kernel = Arc::new(kernel(
        store.clone(),
        look,
        o.resolver.clone(),
        system_lookup(&o.dns)?,
    ));
    tokio::spawn(door::watch(
        kernel.clone(),
        store,
        std::time::Duration::from_secs(2),
    ));
    if let (Some(quic), Some(clients)) = (&o.quic, &o.clients) {
        let addr: std::net::SocketAddr = quic
            .parse()
            .map_err(|_| format!("--quic: {quic} is not an address and port"))?;
        remote::read_clients(clients)?;
        let identity = remote::identity(&o.quic_identity.clone().unwrap_or(o.dir.join("quic")))?;
        let socket = remote::bind(addr)?;
        let bound = socket.local_addr().map_err(|e| e.to_string())?;
        let fingerprint =
            ikigai_quic::fingerprint_of_pem(&identity.cert_pem).map_err(|e| e.to_string())?;
        let (kernel, clients, resolver) = (kernel.clone(), clients.clone(), o.resolver.clone());
        std::thread::spawn(move || {
            if let Err(e) = remote::serve(kernel, socket, &identity, clients, resolver) {
                eprintln!("ikigai-name-console: the QUIC door stopped: {e}");
                std::process::exit(1);
            }
        });
        println!("ikigai-name-console: quic://{bound} (callers listed in --clients; this door's certificate is {fingerprint})");
    }
    println!("ikigai-name-console: http://{at}/ (this machine only; there is no sign-in yet)");
    ikigai_web::serve_with_listener(kernel, cap, listener, config)
        .await
        .map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let ran = match options(args.into_iter()) {
        Ok(o) => run(o).await,
        Err(e) => Err(format!("{e}\n\n{USAGE}")),
    };
    match ran {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ikigai-name-console: {e}");
            ExitCode::FAILURE
        }
    }
}

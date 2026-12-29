//! `ikigai-name-console DIR [--listen 127.0.0.1:1072] [--look DIR] [--resolver HOST] [--as NAME]`

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use ikigai_name_console::{door, kernel, look::Look, store::Store, system_lookup};

const USAGE: &str = "\
usage: ikigai-name-console DIR [options]

  DIR               the folder of domains; DIR/domain/{host} is what the resolver serves with
                    --tenant {host}=DIR/domain/{host}
  --listen ADDR     where to listen, on this machine only (127.0.0.1:1072)
  --look DIR        a folder of colors, styles and pictures (a plain look)
  --resolver HOST   the host new domains point their DNS at (iriref.org)
  --as NAME         who the history says made each change (operator)
";

struct Options {
    dir: PathBuf,
    listen: String,
    look: Option<PathBuf>,
    resolver: String,
    person: String,
}

fn options(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut o = Options {
        dir: PathBuf::new(),
        listen: "127.0.0.1:1072".into(),
        look: None,
        resolver: "iriref.org".into(),
        person: "operator".into(),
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
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ if o.dir.as_os_str().is_empty() => o.dir = arg.into(),
            _ => return Err(format!("one folder only, and {arg} is a second")),
        }
    }
    if o.dir.as_os_str().is_empty() {
        return Err("give the folder of domains".into());
    }
    Ok(o)
}

async fn run(o: Options) -> Result<(), String> {
    let look = match &o.look {
        Some(dir) => Look::read(dir)?,
        None => Look::default(),
    };
    let store = Arc::new(Store::open(&o.dir).map_err(|e| e.to_string())?);
    let listener = tokio::net::TcpListener::bind(&o.listen)
        .await
        .map_err(|e| format!("{}: {e}", o.listen))?;
    let at = listener.local_addr().map_err(|e| e.to_string())?;
    let config = door::config(at, &look.name, &o.person)?;
    let cap = door::operator(store.clone(), &o.person);
    let kernel = Arc::new(kernel(store.clone(), look, o.resolver, system_lookup()));
    tokio::spawn(door::watch(
        kernel.clone(),
        store,
        std::time::Duration::from_secs(2),
    ));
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

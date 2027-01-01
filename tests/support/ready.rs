//! A server that binds `127.0.0.1:0` itself and is read from the line it prints once it
//! listens (ledger #5524). A port a test picks, releases and passes on can be taken by
//! another test's child in between; a port the server picks cannot.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a server may take to start on a busy machine.
pub const START: Duration = Duration::from_secs(60);

/// What a running server printed, read off its stderr by a thread of its own.
#[derive(Clone, Default)]
pub struct Printed(Arc<(Mutex<Printing>, Condvar)>);

#[derive(Default)]
struct Printing {
    text: String,
    ended: bool,
}

impl Printed {
    /// Collect everything `from` prints until it closes, so its pipe never fills, and
    /// copy each line to `log` if one is named.
    fn collect(from: impl Read + Send + 'static, log: Option<&Path>) -> Printed {
        let printed = Printed::default();
        let shared = printed.clone();
        let mut log = log.map(|path| std::fs::File::create(path).expect("a log file"));
        std::thread::spawn(move || {
            for line in BufReader::new(from).lines() {
                let Ok(line) = line else { break };
                if let Some(log) = log.as_mut() {
                    let _ = writeln!(log, "{line}");
                }
                let (lock, cvar) = &*shared.0;
                let mut printing = lock.lock().expect("the printed text");
                printing.text.push_str(&line);
                printing.text.push('\n');
                cvar.notify_all();
            }
            let (lock, cvar) = &*shared.0;
            lock.lock().expect("the printed text").ended = true;
            cvar.notify_all();
        });
        printed
    }

    /// Everything printed so far.
    pub fn text(&self) -> String {
        self.0 .0.lock().expect("the printed text").text.clone()
    }

    /// Wait until the collected log satisfies `ready`, returning its complete snapshot.
    pub fn wait_for(&self, deadline: Instant, ready: impl Fn(&str) -> bool) -> String {
        let (lock, cvar) = &*self.0;
        let mut printing = lock.lock().expect("the printed text");
        loop {
            if ready(&printing.text) {
                return printing.text.clone();
            }
            let now = Instant::now();
            assert!(
                !printing.ended && now < deadline,
                "server log did not reach the expected state:\n{}",
                printing.text
            );
            printing = cvar
                .wait_timeout(printing, deadline - now)
                .expect("the printed text")
                .0;
        }
    }

    /// The first line holding `marker`, or `None` once the stream ends without one or
    /// `deadline` passes.
    pub fn line_with(&self, marker: &str, deadline: Instant) -> Option<String> {
        let (lock, cvar) = &*self.0;
        let mut printing = lock.lock().expect("the printed text");
        loop {
            if let Some(line) = printing.text.lines().find(|l| l.contains(marker)) {
                return Some(line.to_string());
            }
            let now = Instant::now();
            if printing.ended || now >= deadline {
                return None;
            }
            printing = cvar
                .wait_timeout(printing, deadline - now)
                .expect("the printed text")
                .0;
        }
    }

    /// Whether the stream has ended, waiting up to `deadline` for it to.
    pub fn ended(&self, deadline: Instant) -> bool {
        // No line holds a NUL, so this waits for the end or the deadline.
        let _ = self.line_with("\u{0}", deadline);
        self.0 .0.lock().expect("the printed text").ended
    }
}

/// A started server: its process, the address it bound, the certificate permission's
/// address if it printed one, and what it printed.
pub struct Ready {
    pub child: Child,
    pub addr: SocketAddr,
    pub ask: Option<SocketAddr>,
    pub printed: Printed,
}

/// The address after `before` in `line`, up to `after`.
fn addr_in(line: &str, before: &str, after: &str) -> Option<SocketAddr> {
    let (_, rest) = line.split_once(before)?;
    let (addr, _) = rest.split_once(after)?;
    addr.parse().ok()
}

/// Spawn `server` with `--listen 127.0.0.1:0` and its stderr read (and copied to `log`).
pub fn spawn(server: &mut Command, log: Option<&Path>) -> (Child, Printed) {
    let mut child = server
        .arg("--listen")
        .arg("127.0.0.1:0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ikigai-name-server");
    let printed = Printed::collect(child.stderr.take().expect("the server's stderr"), log);
    (child, printed)
}

/// `server` once it says it listens, or, if it exits first or says nothing within
/// [`START`], what it printed (the process stopped and reaped).
pub fn start(server: &mut Command, log: Option<&Path>) -> Result<Ready, String> {
    let (mut child, printed) = spawn(server, log);
    let Some(line) = printed.line_with(" → ", Instant::now() + START) else {
        let _ = child.kill();
        let status = child.wait().expect("the server's exit");
        return Err(format!("({status})\n{}", printed.text()));
    };
    let addr = addr_in(&line, "ikigai-name-server: ", " → ")
        .unwrap_or_else(|| panic!("no listening address in {line:?}"));
    let ask = addr_in(&line, "certificate permission on ", "/certificate");
    Ok(Ready {
        child,
        addr,
        ask,
        printed,
    })
}

/// [`start`], failing the test with what the server printed if it does not listen.
pub fn listening(server: &mut Command, log: Option<&Path>) -> Ready {
    start(server, log).unwrap_or_else(|printed| {
        panic!("ikigai-name-server never said it listened; it printed:\n{printed}")
    })
}

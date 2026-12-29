//! What the console keeps on disk, and the only code here that writes.
//!
//! ```text
//! {root}/domain/{host}/registry.json    the resolver's own file: point `--tenant` at this folder
//! {root}/console/{host}/domain.json     the domain's record: its state, since when, by whom
//! {root}/console/{host}/change.jsonl    every change, one line each, never rewritten
//! ```
//!
//! **One name is one registry entry** (`id/brian`), a `redirect` or a `retired` one, which is what
//! every released resolver already reads. A name no entry covers is a 404 there.
//!
//! A write is prepared beside the registry, recorded in the history, and then renamed into place,
//! so a crash leaves either the old registry and no record or, after [`Store::open`] has finished
//! the rename, the new registry and its record.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ikigai_core::Error;
use ikigai_name::admin::admin_scope;
use ikigai_name::registry::{overlaps, Registry};
use ikigai_name::rules::RedirectStatus;
use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The most segments a name has, which is the most the resolver routes.
pub const MAX_SEGMENTS: usize = 16;
/// The longest name, in characters.
pub const MAX_NAME: usize = 200;
/// The longest address a name points at.
pub const MAX_TARGET: usize = 2048;
/// The longest reason.
pub const MAX_REASON: usize = 300;
/// The most changes one request makes.
pub const MAX_BATCH: usize = 1000;
/// What a name answers with unless it says otherwise: 303, "see this other page about it".
pub const DEFAULT_STATUS: u16 = 303;
/// The statuses a name may answer with, and what each means to someone choosing.
pub const STATUSES: [(u16, &str); 5] = [
    (303, "303 See other: the page is about the thing named"),
    (302, "302 Found: it is here for now"),
    (307, "307 Temporary: as 302, and a form post stays a post"),
    (301, "301 Moved for good: browsers may remember it"),
    (308, "308 Moved for good, and a form post stays a post"),
];

/// What a name answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Answer {
    /// It points somewhere.
    Live {
        /// Where.
        target: String,
        /// The status it answers with.
        status: u16,
    },
    /// It answers 410 with this reason, and is never given out again.
    Retired {
        /// Why.
        reason: String,
    },
    /// It is set up in the registry in a way this console shows and does not change: a document
    /// served from here, a mirror, or rules.
    Managed {
        /// How, in a word: `hosted`, `mirror`, `rules`.
        how: String,
    },
}

/// One change, as recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// Its number in this domain, from 1.
    pub id: u64,
    /// When, RFC 3339.
    pub at: String,
    /// Who made it. Never who followed a name.
    pub by: String,
    /// The name.
    pub name: String,
    /// The change this one undoes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes: Option<u64>,
    /// What the name answered before; absent when it did not exist.
    pub before: Option<Answer>,
    /// What it answers now.
    pub after: Answer,
}

/// A domain's record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    /// The host names are served at.
    pub name: String,
    /// Where it is in its life.
    pub state: State,
    /// Since when; empty for a domain set up before the console.
    #[serde(default)]
    pub since: String,
    /// Who put it in this state.
    #[serde(default)]
    pub by: String,
}

/// Where a domain is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Added, and not served yet.
    Waiting,
    /// Served.
    Live,
    /// Kept, and not served.
    Suspended,
}

impl State {
    /// The word for it.
    pub fn word(self) -> &'static str {
        match self {
            State::Waiting => "Waiting for setup",
            State::Live => "Live",
            State::Suspended => "Suspended",
        }
    }

    /// The state a word names, in any case.
    pub fn parse(word: &str) -> Option<State> {
        [State::Waiting, State::Live, State::Suspended]
            .into_iter()
            .find(|s| s.word().eq_ignore_ascii_case(word.trim()))
    }
}

/// A name as it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The name: `id/brian`.
    pub name: String,
    /// What it answers.
    pub answer: Answer,
    /// Its version, which a later write may state: the number of the last change to it, `0` for
    /// a name set up before the console.
    pub version: String,
    /// When it last changed here; empty for version 0.
    pub at: String,
}

/// The version of a name that does not exist.
pub const NEW: &str = "new";

/// A change someone asks for: point a name, retire it, or undo a change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    /// The name. Not with `undo`.
    #[serde(default)]
    pub name: Option<String>,
    /// Where it should point.
    #[serde(default)]
    pub target: Option<String>,
    /// The status it should answer with; the one it has, or 303 for a new name.
    #[serde(default)]
    pub status: Option<u16>,
    /// Why it is retired. A name with a reason and no target is retired.
    #[serde(default)]
    pub reason: Option<String>,
    /// The change to undo.
    #[serde(default)]
    pub undo: Option<u64>,
    /// The version the caller read; a name that has changed since is refused.
    #[serde(default)]
    pub version: Option<String>,
}

/// A checked change: what would happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The name.
    pub name: String,
    /// What it answers now.
    pub before: Option<Answer>,
    /// What it would answer.
    pub after: Answer,
    /// Its version now, for the write to state.
    pub version: String,
    /// The change this undoes.
    pub undoes: Option<u64>,
    /// What the person should know before saying yes.
    pub warnings: Vec<String>,
}

/// Why a change is refused: which part of it, and a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The part: `name`, `target`, `status`, `reason`, `undo` or `version`.
    pub part: &'static str,
    /// What is wrong and what to do.
    pub sentence: String,
    /// Whether the state refuses it (409) rather than the request being wrong (400).
    pub conflict: bool,
}

impl Problem {
    fn wrong(part: &'static str, sentence: impl Into<String>) -> Problem {
        Problem {
            part,
            sentence: sentence.into(),
            conflict: false,
        }
    }
    fn conflict(part: &'static str, sentence: impl Into<String>) -> Problem {
        Problem {
            conflict: true,
            ..Problem::wrong(part, sentence)
        }
    }
}

impl From<Problem> for Error {
    fn from(p: Problem) -> Error {
        if p.conflict {
            Error::Conflict(p.sentence)
        } else {
            Error::InvalidArgument {
                name: p.part.into(),
                detail: p.sentence,
            }
        }
    }
}

fn io(what: &Path, e: impl std::fmt::Display) -> Error {
    Error::Endpoint(format!("{}: {e}", what.display()))
}

/// The host a person typed, as names are served at it: lower case, no scheme, no path.
pub fn host(raw: &str) -> Result<String, Problem> {
    let bare = raw
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let ok = ikigai_name::tenant::normalize_host(bare).filter(|h| {
        // Two labels or more, and not an address: 127.0.0.1 is no domain.
        h.rsplit_once('.')
            .is_some_and(|(_, last)| !last.bytes().all(|b| b.is_ascii_digit()))
    });
    ok.ok_or_else(|| {
        Problem::wrong(
            "domain",
            "give a domain name you control, such as id.example.org",
        )
    })
}

/// The name a person typed or pasted, as the registry holds it: `id/brian`.
pub fn name(raw: &str, host: &str) -> Result<String, Problem> {
    let raw = raw.trim();
    let bare = ["https://", "http://"]
        .iter()
        .find_map(|scheme| raw.strip_prefix(scheme)?.strip_prefix(host))
        .unwrap_or(raw)
        .trim_matches('/');
    if bare.is_empty() {
        return Err(Problem::wrong("name", "give the name, such as id/brian"));
    }
    if bare.contains("://") {
        return Err(Problem::wrong(
            "name",
            format!("that address is not on {host}"),
        ));
    }
    if bare.chars().count() > MAX_NAME {
        return Err(Problem::wrong(
            "name",
            format!("a name is at most {MAX_NAME} characters"),
        ));
    }
    let parts: Vec<&str> = bare.split('/').collect();
    if parts.len() < 2 {
        return Err(Problem::wrong(
            "name",
            format!("a name has two parts or more, such as id/brian, and {bare} has one"),
        ));
    }
    if parts.len() > MAX_SEGMENTS {
        return Err(Problem::wrong(
            "name",
            format!("a name has at most {MAX_SEGMENTS} parts"),
        ));
    }
    let fine = |part: &&str| {
        !part.is_empty()
            && !part.bytes().all(|b| b == b'.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    };
    if !parts.iter().all(fine) || bare.starts_with('-') {
        return Err(Problem::wrong(
            "name",
            "a name's parts are letters, digits and - . _ ~, with one / between parts",
        ));
    }
    Ok(bare.to_string())
}

/// The address a name should point at.
fn target(raw: &str) -> Result<String, Problem> {
    let raw = raw.trim();
    let wrong = || {
        Problem::wrong(
            "target",
            "give a web address, such as https://example.org/people/brian",
        )
    };
    let rest = ["https://", "http://"]
        .iter()
        .find_map(|s| raw.strip_prefix(s))
        .ok_or_else(wrong)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || ikigai_fn::html::safe_href(raw).is_none()
    {
        return Err(wrong());
    }
    if raw.len() > MAX_TARGET {
        return Err(Problem::wrong(
            "target",
            format!("an address is at most {MAX_TARGET} characters"),
        ));
    }
    Ok(raw.to_string())
}

fn status(code: u16) -> Result<u16, Problem> {
    RedirectStatus::new(code)
        .map(|s| s.code())
        .ok_or_else(|| Problem::wrong("status", "the status is one of 301, 302, 303, 307 and 308"))
}

fn answer_of(entry: &Value) -> Answer {
    let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default();
    match text("strategy") {
        "retired" => Answer::Retired {
            reason: text("reason").to_string(),
        },
        "redirect" => {
            let ruled = entry
                .get("rules")
                .and_then(Value::as_array)
                .is_some_and(|r| !r.is_empty());
            if ruled || entry.get("head").is_some() || entry.get("recovery").is_some() {
                return Answer::Managed {
                    how: "rules".into(),
                };
            }
            Answer::Live {
                target: text("target").to_string(),
                status: entry
                    .get("status")
                    .and_then(Value::as_u64)
                    .and_then(|s| u16::try_from(s).ok())
                    .unwrap_or_else(|| RedirectStatus::default().code()),
            }
        }
        other => Answer::Managed {
            how: other.to_string(),
        },
    }
}

/// One domain's registry and history, read once for one request.
#[derive(Debug, Clone)]
struct Book {
    host: String,
    registry: Value,
    changes: Vec<Change>,
}

impl Book {
    fn entries(&self) -> &[Value] {
        self.registry
            .get("namespaces")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn entry(&self, name: &str) -> Option<&Value> {
        self.entries()
            .iter()
            .find(|e| e.get("prefix").and_then(Value::as_str) == Some(name))
    }

    fn rows(&self) -> Vec<Row> {
        let mut last: BTreeMap<&str, &Change> = BTreeMap::new();
        for change in &self.changes {
            last.insert(&change.name, change);
        }
        let mut rows: Vec<Row> = self
            .entries()
            .iter()
            .filter_map(|e| {
                let name = e.get("prefix")?.as_str()?;
                let change = last.get(name);
                Some(Row {
                    name: name.to_string(),
                    answer: answer_of(e),
                    version: change.map_or("0".into(), |c| c.id.to_string()),
                    at: change.map_or(String::new(), |c| c.at.clone()),
                })
            })
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    fn row(&self, name: &str) -> Option<Row> {
        let entry = self.entry(name)?;
        let change = self.changes.iter().rev().find(|c| c.name == name);
        Some(Row {
            name: name.to_string(),
            answer: answer_of(entry),
            version: change.map_or("0".into(), |c| c.id.to_string()),
            at: change.map_or(String::new(), |c| c.at.clone()),
        })
    }

    fn plan(&self, p: &Proposal) -> Result<Plan, Problem> {
        let (name, wanted, undoes) = match p.undo {
            Some(id) => {
                if p.name.is_some() || p.target.is_some() || p.reason.is_some() {
                    return Err(Problem::wrong(
                        "undo",
                        "undo a change, or describe a new one, not both",
                    ));
                }
                let change =
                    self.changes.iter().find(|c| c.id == id).ok_or_else(|| {
                        Problem::wrong("undo", format!("there is no change {id}"))
                    })?;
                let now = self.row(&change.name);
                let last = self.changes.iter().rev().find(|c| c.name == change.name);
                // The registry may also have been edited by hand since, which no change records.
                if last.map(|c| c.id) != Some(id)
                    || now.as_ref().map(|r| &r.answer) != Some(&change.after)
                {
                    return Err(Problem::conflict(
                        "undo",
                        format!(
                            "{} has changed since change {id}, so undoing it would lose the later \
                             change",
                            change.name
                        ),
                    ));
                }
                let back = change.before.clone().unwrap_or_else(|| Answer::Retired {
                    reason: format!("change {id}, which added it, was undone"),
                });
                (change.name.clone(), back, Some(id))
            }
            None => {
                let given = p.name.as_deref().unwrap_or_default();
                // A name already in the registry is itself, whatever this console would accept
                // for a new one.
                let name = match self.entry(given.trim()) {
                    Some(_) => given.trim().to_string(),
                    None => name(given, &self.host)?,
                };
                let now = self.row(&name).map(|r| r.answer);
                if let Some(Answer::Managed { how }) = &now {
                    return Err(Problem::conflict(
                        "name",
                        format!(
                            "{name} is set up in the registry file ({how}), and this console does \
                             not change it"
                        ),
                    ));
                }
                let filled = |s: &Option<String>| {
                    s.as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };
                let wanted = match (filled(&p.target), filled(&p.reason)) {
                    (Some(_), Some(_)) => {
                        return Err(Problem::wrong(
                            "reason",
                            "a reason retires a name, and an address points it: give one",
                        ))
                    }
                    (Some(to), None) => {
                        if let Some(Answer::Retired { .. }) = &now {
                            return Err(Problem::conflict(
                                "name",
                                format!(
                                    "{name} is retired, and a retired name is not used again. If \
                                     retiring it was a mistake, undo that change"
                                ),
                            ));
                        }
                        let had = match &now {
                            Some(Answer::Live { status, .. }) => *status,
                            _ => DEFAULT_STATUS,
                        };
                        Answer::Live {
                            target: target(&to)?,
                            status: status(p.status.unwrap_or(had))?,
                        }
                    }
                    (None, Some(reason)) => match &now {
                        None => {
                            return Err(Problem::wrong("name", format!("there is no name {name}")))
                        }
                        // Repeating a retirement keeps the first reason: a DELETE sent twice.
                        Some(Answer::Retired { reason }) => Answer::Retired {
                            reason: reason.clone(),
                        },
                        _ => {
                            if reason.chars().count() > MAX_REASON {
                                return Err(Problem::wrong(
                                    "reason",
                                    format!("a reason is at most {MAX_REASON} characters"),
                                ));
                            }
                            if reason.chars().any(char::is_control) {
                                return Err(Problem::wrong("reason", "a reason is one line"));
                            }
                            Answer::Retired { reason }
                        }
                    },
                    (None, None) => {
                        return Err(Problem::wrong("target", "say where the name should point"))
                    }
                };
                (name, wanted, None)
            }
        };
        let now = self.row(&name);
        let version = now.as_ref().map_or(NEW.to_string(), |r| r.version.clone());
        if let Some(read) = p
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            if read != version {
                return Err(Problem::conflict(
                    "version",
                    format!("{name} was changed by someone else since you opened it. Look again"),
                ));
            }
        }
        if let Some(other) = self.entries().iter().find_map(|e| {
            let prefix = e.get("prefix")?.as_str()?;
            (prefix != name && overlaps(prefix, &name)).then_some(prefix)
        }) {
            let sentence = if name.len() > other.len() {
                format!("{other} already answers for every name below it, {name} included")
            } else {
                format!("{name} would also answer for {other}, which is a name already")
            };
            return Err(Problem::conflict("name", sentence));
        }
        let warnings = self.warnings(&name, &wanted)?;
        Ok(Plan {
            before: now.map(|r| r.answer),
            after: wanted,
            name,
            version,
            undoes,
            warnings,
        })
    }

    fn warnings(&self, name: &str, wanted: &Answer) -> Result<Vec<String>, Problem> {
        let mut said = Vec::new();
        match wanted {
            Answer::Live { target, status } => {
                let own = ikigai_name::tenant::iri_host(target).as_deref() == Some(&self.host);
                if own {
                    let path = target.split_once("://").map_or("", |(_, r)| r);
                    let path = path.split_once('/').map_or("", |(_, p)| p);
                    let path = path.split(['?', '#']).next().unwrap_or_default();
                    if path.trim_end_matches('/') == name {
                        return Err(Problem::wrong("target", "that is the name's own address"));
                    }
                    said.push(format!(
                        "It points at another name on {}. That works, but make sure the two do \
                         not point at each other.",
                        self.host
                    ));
                }
                if target.starts_with("http://") {
                    said.push(
                        "The address starts with http://, so the last step is not encrypted."
                            .into(),
                    );
                }
                if matches!(status, 301 | 308) {
                    said.push(format!(
                        "{status} tells browsers to remember the address, so people who followed \
                         the name may not see a later change."
                    ));
                }
            }
            Answer::Retired { .. } => said.push(
                "The name will answer 410 Gone with your reason. It is kept, and never given to \
                 anyone else."
                    .into(),
            ),
            Answer::Managed { .. } => {}
        }
        Ok(said)
    }

    /// Put `plan` in the registry held here.
    fn apply(&mut self, plan: &Plan) {
        let was = self.entry(&plan.name).cloned();
        let mut entry = json!({
            "prefix": plan.name,
            "owner": was
                .as_ref()
                .and_then(|e| e.get("owner").cloned())
                .unwrap_or_else(|| admin_scope(&plan.name).into()),
        });
        if let Some(public) = was.as_ref().and_then(|e| e.get("public")) {
            entry["public"] = public.clone();
        }
        match &plan.after {
            Answer::Live { target, status } => {
                entry["strategy"] = "redirect".into();
                entry["target"] = target.clone().into();
                entry["status"] = (*status).into();
            }
            Answer::Retired { reason } => {
                entry["strategy"] = "retired".into();
                entry["reason"] = reason.clone().into();
            }
            // `plan` refuses to change one, so there is nothing to write.
            Answer::Managed { .. } => return,
        }
        if !self.registry.is_object() {
            self.registry = json!({});
        }
        if !self.registry["namespaces"].is_array() {
            self.registry["namespaces"] = json!([]);
        }
        let list = self.registry["namespaces"]
            .as_array_mut()
            .expect("just set");
        match list
            .iter_mut()
            .find(|e| e.get("prefix").and_then(Value::as_str) == Some(plan.name.as_str()))
        {
            Some(slot) => *slot = entry,
            None => list.push(entry),
        }
    }
}

/// The console's folder, held by one writer.
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    // Every write, one at a time: read, check, record, rename.
    writing: Mutex<()>,
    // The lock file, held while this store lives.
    _held: File,
}

const PENDING: &str = "registry.next.";

impl Store {
    /// Open `root`, creating it when it is not there, and finish a write a crash interrupted.
    /// Refused when another console holds it.
    pub fn open(root: impl Into<PathBuf>) -> Result<Store, Error> {
        let root = root.into();
        for part in ["domain", "console"] {
            let dir = root.join(part);
            fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
        }
        let lock = root.join("console").join("lock");
        let held = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .map_err(|e| io(&lock, e))?;
        flock(&held, FlockOperation::NonBlockingLockExclusive).map_err(|_| {
            Error::Conflict(format!(
                "another console is already running on {}",
                root.display()
            ))
        })?;
        let store = Store {
            root,
            writing: Mutex::new(()),
            _held: held,
        };
        for host in store.hosts()? {
            store.recover(&host)?;
        }
        Ok(store)
    }

    fn registry_path(&self, host: &str) -> PathBuf {
        self.root.join("domain").join(host).join("registry.json")
    }
    fn state_path(&self, host: &str, file: &str) -> PathBuf {
        self.root.join("console").join(host).join(file)
    }

    /// Every domain, sorted. A folder with a registry and no record is one set up by hand.
    pub fn hosts(&self) -> Result<Vec<String>, Error> {
        let dir = self.root.join("domain");
        let mut hosts = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|e| io(&dir, e))? {
            let entry = entry.map_err(|e| io(&dir, e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if host(&name).as_deref() == Ok(&name) && self.registry_path(&name).is_file() {
                hosts.push(name);
            }
        }
        hosts.sort();
        Ok(hosts)
    }

    /// When a domain's registry was last written, for noticing an edit made by hand.
    pub fn stamp(&self, host: &str) -> Option<std::time::SystemTime> {
        fs::metadata(self.registry_path(host)).ok()?.modified().ok()
    }

    fn recover(&self, host: &str) -> Result<(), Error> {
        let log = self.state_path(host, "change.jsonl");
        if let Ok(text) = fs::read(&log) {
            // A line a crash cut short was never answered as saved.
            let whole = text
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(0, |at| at + 1);
            if whole < text.len() {
                let file = OpenOptions::new()
                    .write(true)
                    .open(&log)
                    .map_err(|e| io(&log, e))?;
                file.set_len(whole as u64).map_err(|e| io(&log, e))?;
                file.sync_all().map_err(|e| io(&log, e))?;
            }
        }
        let last = self.changes(host)?.last().map_or(0, |c| c.id);
        let dir = self.root.join("domain").join(host);
        for entry in fs::read_dir(&dir).map_err(|e| io(&dir, e))? {
            let entry = entry.map_err(|e| io(&dir, e))?;
            let file = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = file.strip_prefix(PENDING) else {
                continue;
            };
            if id.parse() == Ok(last) && last > 0 {
                fs::rename(entry.path(), self.registry_path(host))
                    .map_err(|e| io(&entry.path(), e))?;
            } else {
                fs::remove_file(entry.path()).map_err(|e| io(&entry.path(), e))?;
            }
        }
        Ok(())
    }

    /// A domain's history, oldest first.
    pub fn changes(&self, host: &str) -> Result<Vec<Change>, Error> {
        let path = self.state_path(host, "change.jsonl");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(&path, e)),
        };
        text.lines()
            .enumerate()
            .map(|(n, line)| {
                serde_json::from_str(line).map_err(|e| io(&path, format!("line {}: {e}", n + 1)))
            })
            .collect()
    }

    fn book(&self, host: &str) -> Result<Book, Error> {
        let path = self.registry_path(host);
        let bytes = fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NotFound(format!("no domain {host}")),
            _ => io(&path, e),
        })?;
        Registry::from_json(&bytes).map_err(|e| io(&path, e))?;
        Ok(Book {
            host: host.to_string(),
            registry: serde_json::from_slice(&bytes).map_err(|e| io(&path, e))?,
            changes: self.changes(host)?,
        })
    }

    /// A domain's record.
    pub fn domain(&self, host: &str) -> Result<Domain, Error> {
        if !self.registry_path(host).is_file() {
            return Err(Error::NotFound(format!("no domain {host}")));
        }
        let path = self.state_path(host, "domain.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io(&path, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Domain {
                name: host.to_string(),
                state: State::Live,
                since: String::new(),
                by: String::new(),
            }),
            Err(e) => Err(io(&path, e)),
        }
    }

    /// Add a domain, waiting and with no names, or put an existing one in `state`. Repeating it
    /// changes nothing.
    pub fn put_domain(
        &self,
        host: &str,
        state: Option<State>,
        at: &str,
        by: &str,
    ) -> Result<Domain, Error> {
        let _one = self.writing.lock().map_err(|_| poisoned())?;
        let known = self.registry_path(host).is_file();
        let was = if known {
            Some(self.domain(host)?)
        } else {
            None
        };
        let wanted = state.unwrap_or(was.as_ref().map_or(State::Waiting, |d| d.state));
        if let Some(was) = was.filter(|d| d.state == wanted) {
            return Ok(was);
        }
        let domain = Domain {
            name: host.to_string(),
            state: wanted,
            since: at.to_string(),
            by: by.to_string(),
        };
        let record =
            serde_json::to_vec_pretty(&domain).map_err(|e| Error::Endpoint(e.to_string()))?;
        // The record first: a folder with a registry and no record reads as set up by hand.
        replace(&self.state_path(host, "domain.json"), &record)?;
        if !known {
            replace(&self.registry_path(host), b"{\n  \"namespaces\": []\n}\n")?;
        }
        Ok(domain)
    }

    /// Every name of a domain, sorted.
    pub fn rows(&self, host: &str) -> Result<Vec<Row>, Error> {
        Ok(self.book(host)?.rows())
    }

    /// One name.
    pub fn row(&self, host: &str, name: &str) -> Result<Row, Error> {
        self.book(host)?
            .row(name)
            .ok_or_else(|| Error::NotFound(format!("no name {name} on {host}")))
    }

    /// The registry, exactly as the resolver reads it.
    pub fn registry(&self, host: &str) -> Result<Value, Error> {
        Ok(self.book(host)?.registry)
    }

    /// What the resolver answers for `path`: the name that answers, and its answer.
    pub fn resolve(&self, host: &str, path: &str) -> Result<Option<(String, Answer)>, Error> {
        let book = self.book(host)?;
        let bytes =
            serde_json::to_vec(&book.registry).map_err(|e| Error::Endpoint(e.to_string()))?;
        let registry = Registry::from_json(&bytes).map_err(|e| Error::Endpoint(e.to_string()))?;
        let Some(found) = registry.lookup(path) else {
            return Ok(None);
        };
        let answer = match found.redirection(path) {
            Some(to) => Answer::Live {
                target: to.target,
                status: to.status.code(),
            },
            None => book.entry(&found.prefix).map(answer_of).ok_or_else(|| {
                Error::Endpoint(format!("{} is in no entry of its registry", found.prefix))
            })?,
        };
        Ok(Some((found.prefix.clone(), answer)))
    }

    /// What `proposal` would do. Writes nothing.
    pub fn trial(&self, host: &str, proposal: &Proposal) -> Result<Result<Plan, Problem>, Error> {
        Ok(self.book(host)?.plan(proposal))
    }

    /// Make every change of `proposals`, or none of them. One that changes nothing is not
    /// recorded, so repeating a request is harmless.
    pub fn commit(
        &self,
        host: &str,
        proposals: &[Proposal],
        at: &str,
        by: &str,
    ) -> Result<Vec<Change>, Error> {
        if proposals.len() > MAX_BATCH {
            return Err(Problem::wrong(
                "content",
                format!("one request makes at most {MAX_BATCH} changes"),
            )
            .into());
        }
        let _one = self.writing.lock().map_err(|_| poisoned())?;
        let mut book = self.book(host)?;
        let mut made = Vec::new();
        for (n, proposal) in proposals.iter().enumerate() {
            let plan = book.plan(proposal).map_err(|mut p| {
                if proposals.len() > 1 {
                    p.sentence = format!("change {} of {}: {}", n + 1, proposals.len(), p.sentence);
                }
                Error::from(p)
            })?;
            if plan.before.as_ref() == Some(&plan.after) {
                continue;
            }
            book.apply(&plan);
            let change = Change {
                id: book.changes.last().map_or(0, |c| c.id) + 1,
                at: at.to_string(),
                by: by.to_string(),
                name: plan.name,
                undoes: plan.undoes,
                before: plan.before,
                after: plan.after,
            };
            book.changes.push(change.clone());
            made.push(change);
        }
        let Some(last) = made.last() else {
            return Ok(made);
        };
        let mut bytes = serde_json::to_vec_pretty(&book.registry)
            .map_err(|e| Error::Endpoint(e.to_string()))?;
        bytes.push(b'\n');
        // The resolver refuses a whole registry for one bad entry, so it is checked as a whole.
        Registry::from_json(&bytes)
            .map_err(|e| Error::Conflict(format!("the registry would be refused: {e}")))?;
        let path = self.registry_path(host);
        let next = path.with_file_name(format!("{PENDING}{}", last.id));
        write_synced(&next, &bytes)?;
        if let Err(e) = self.record(host, &made) {
            let _ = fs::remove_file(&next);
            return Err(e);
        }
        fs::rename(&next, &path).map_err(|e| io(&path, e))?;
        Ok(made)
    }

    fn record(&self, host: &str, made: &[Change]) -> Result<(), Error> {
        let path = self.state_path(host, "change.jsonl");
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
        }
        let mut lines = Vec::new();
        for change in made {
            serde_json::to_writer(&mut lines, change)
                .map_err(|e| Error::Endpoint(e.to_string()))?;
            lines.push(b'\n');
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| io(&path, e))?;
        file.write_all(&lines)
            .and_then(|()| file.sync_all())
            .map_err(|e| io(&path, e))
    }
}

fn poisoned() -> Error {
    Error::Endpoint("an earlier write failed part way; restart the console".into())
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
    }
    let mut file = File::create(path).map_err(|e| io(path, e))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| io(path, e))
}

fn replace(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let next = path.with_extension("tmp");
    write_synced(&next, bytes)?;
    fs::rename(&next, path).map_err(|e| io(path, e))
}

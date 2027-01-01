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
//! A write is prepared beside the registry, recorded in the history, and then renamed into place.
//! The changes of one request are recorded together, each naming the last of them, and a request
//! whose last change is not on disk never happened: it is not read, and the next write or start
//! removes it. So a crash or a full disk leaves either the old registry and no record or, after
//! [`Store::open`] has finished the rename, the new registry and its record.
//!
//! **A name may also be a row of a table** (`src/table.rs` of the resolver): an entry `id` that
//! names `"table": "urn:file:id.names.json"` gives each name below it, `id/brian`, the answer of
//! its row in `{root}/domain/{host}/id.names.json`. A caller does not see which of the two a name
//! is: it reads, changes, tries, undoes and exports both the same way, and the history is one.
//! A table is a second file of the same folder, kept by the same promises: a changed table is
//! prepared beside itself (`id.names.json.next.{id}.{digest}`), recorded in the history with the
//! rest of its request (whose files are listed in `{root}/console/{host}/saving.json` until renamed),
//! and renamed into place before the registry is. Whatever happens, a row that changed has its
//! record: [`Store::open`] finishes each rename of a request whose record is whole and whose file
//! still holds what the request read; a file edited by hand keeps the edit, and the record of what
//! was renamed stays and says in `unsaved` what was not. A request that renamed nothing is removed
//! with every file it prepared. A rename that fails part way while running is settled the same way.
//!
//! **An edit made to a registry by hand is seen, and never overwritten unread.** A name whose
//! answer is not the one the history left has a version of its own, so a write that states the
//! version read before the edit is refused, and so is one computed while the edit was saved.

mod archive;

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ikigai_core::{Error, Redirect, ReprType, Representation};
use ikigai_name::admin::admin_scope;
use ikigai_name::registry::{overlaps, Registry};
use ikigai_name::rules::RedirectStatus;
use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The most parts a name has, which is what the resolver's server routes: a longer name would
/// be saved and answer 404.
pub const MAX_SEGMENTS: usize = 16;
/// The longest name, in characters.
pub const MAX_NAME: usize = 200;
/// The longest address a name points at.
pub const MAX_TARGET: usize = 2048;
/// The longest reason.
pub const MAX_REASON: usize = 300;
/// The most changes one request makes.
pub const MAX_BATCH: usize = 1000;
/// The most names a trial lists of those people already asked for; it counts them all.
pub const MAX_ASKED: usize = 100;
/// What a name answers with unless it says otherwise: 303, "see this other page about it".
pub const DEFAULT_STATUS: u16 = 303;
/// The statuses a name may answer with, and what each means to someone choosing.
pub const STATUSES: [(u16, &str); 5] = [
    (303, "Usual: the page is about the thing named (303)"),
    (302, "It is here for now (302)"),
    (
        307,
        "It is here for now, and a form post stays a post (307)",
    ),
    (301, "It moved for good, and browsers may remember it (301)"),
    (308, "It moved for good, and a form post stays a post (308)"),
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
        /// How, in a word: `hosted`, `mirror`, `rules`, `table`.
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
    /// The last change of the request that made this one, when it made several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<u64>,
    /// What the name answered before; absent when it did not exist.
    pub before: Option<Answer>,
    /// What it answers now.
    pub after: Answer,
    /// The other names the same row answers for, under another entry that names the same table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<String>,
    /// The names of the same request that were not saved, because a rename failed part way or
    /// their file was edited by hand before the request finished. This change was saved. The
    /// history keeps it once, on the request's last change; a change read one at a time or in a
    /// list has it filled in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsaved: Vec<String>,
}

/// What one request prepared, kept beside its history until every file is renamed, so a rename
/// that fails part way, or a crash and a hand edit after it, leaves a record of what changed.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saving {
    /// The last change of the request.
    id: u64,
    /// The domain. Empty in the older form.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    host: String,
    /// Each file it writes, relative to the domain's folder (`registry.json` for the registry,
    /// wherever it leads), and the names whose change is in it. An older console wrote full
    /// paths, which are read as they are.
    files: Vec<(PathBuf, Vec<String>)>,
    /// For each file, the digest of what it held before the request and of what it holds after:
    /// recovery decides from these alone. Empty in the older form.
    #[serde(default)]
    digests: Vec<(String, String)>,
}

type Hook = Box<dyn FnOnce()>;

thread_local! {
    static STOP_RECORD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_RENAME: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static BEFORE_COMPARE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_RENAME: std::cell::RefCell<Option<(usize, Hook)>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_UNPREPARE: std::cell::RefCell<Option<Hook>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_UNPREPARE: std::cell::RefCell<Option<Hook>> =
        const { std::cell::RefCell::new(None) };
}

type HookCell = std::thread::LocalKey<std::cell::RefCell<Option<Hook>>>;

fn run_hook(cell: &'static HookCell) {
    if let Some(then) = cell.with(|b| b.borrow_mut().take()) {
        then();
    }
}

/// For tests: `then` runs once in the next save on this thread that fails, just after the
/// prepared files it did not rename are deleted, as a kill then.
#[doc(hidden)]
pub fn after_unprepare(then: impl FnOnce() + 'static) {
    AFTER_UNPREPARE.with(|b| *b.borrow_mut() = Some(Box::new(then)));
}

/// For tests: `then` runs once in the next save on this thread that fails part way, once the
/// history is corrected and before the prepared files it did not rename are deleted.
#[doc(hidden)]
pub fn before_unprepare(then: impl FnOnce() + 'static) {
    BEFORE_UNPREPARE.with(|b| *b.borrow_mut() = Some(Box::new(then)));
}

/// For tests: `then` runs once in the next save on this thread, just before the `n`th file is
/// compared again and renamed, as an edit by hand made while the save renames its files.
#[doc(hidden)]
pub fn before_rename(n: usize, then: impl FnOnce() + 'static) {
    BEFORE_RENAME.with(|b| *b.borrow_mut() = Some((n, Box::new(then))));
}

fn run_before_rename(n: usize) {
    let then = BEFORE_RENAME.with(|b| {
        let mut b = b.borrow_mut();
        match b.take() {
            Some((at, then)) if at == n => Some(then),
            other => {
                *b = other;
                None
            }
        }
    });
    if let Some(then) = then {
        then();
    }
}

/// For tests: `then` runs once in the next save on this thread, after the request is recorded
/// and before its files are compared with what was read, as an edit by hand made just then.
#[doc(hidden)]
pub fn before_compare(then: impl FnOnce() + 'static) {
    BEFORE_COMPARE.with(|b| *b.borrow_mut() = Some(Box::new(then)));
}

/// For tests: the next rewrite of a history on this thread stops half way, as a kill does: the
/// new history is written beside the old one, and not yet renamed over it.
#[doc(hidden)]
pub fn stop_record_half_way() {
    STOP_RECORD.with(|f| f.set(true));
}

/// For tests: the rename of the `n`th file of the next save on this thread fails, as it does on
/// a file made immutable.
#[doc(hidden)]
pub fn fail_rename_at(n: Option<usize>) {
    FAIL_RENAME.with(|f| f.set(n));
}

fn rename_file(from: &Path, to: &Path, _n: usize) -> std::io::Result<()> {
    if FAIL_RENAME.with(|f| f.get()) == Some(_n) {
        FAIL_RENAME.with(|f| f.set(None));
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    fs::rename(from, to)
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

impl Domain {
    /// A domain set up by hand has a registry and no console record.
    fn manual(host: &str) -> Self {
        Self {
            name: host.to_string(),
            state: State::Live,
            since: String::new(),
            by: String::new(),
        }
    }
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
    /// Its version, which a later write may state: the number of the last change to it, `0` when
    /// there is none, and a digest after that when the file says something else than the history.
    pub version: String,
    /// When it last changed here; empty when it never did, or was edited by hand since.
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
    /// The names people already asked for (the resolver's `seen/` sets, `--count-names`) that
    /// would answer differently, sorted, the first [`MAX_ASKED`] of them; filled by a trial only.
    pub asked: Vec<String>,
    /// How many names people already asked for would answer differently, all of them.
    pub asked_count: usize,
    /// The other names this change changes too: the same row under another entry that names the
    /// same table.
    pub also: Vec<String>,
}

/// Why a change is refused: which part of it, and a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The part: `name`, `target`, `status`, `reason`, `undo` or `version`.
    pub part: &'static str,
    /// What is wrong and what to do.
    pub sentence: String,
    /// What sort of refusal it is.
    pub kind: Kind,
}

/// Why something is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The request is wrong (400).
    Wrong,
    /// The state refuses it (409).
    Conflict,
    /// What it is about is not there (404).
    Missing,
}

impl Problem {
    /// The request is wrong in `part`.
    pub fn wrong(part: &'static str, sentence: impl Into<String>) -> Problem {
        Problem {
            part,
            sentence: sentence.into(),
            kind: Kind::Wrong,
        }
    }
    fn conflict(part: &'static str, sentence: impl Into<String>) -> Problem {
        Problem {
            kind: Kind::Conflict,
            ..Problem::wrong(part, sentence)
        }
    }
}

impl From<Problem> for Error {
    fn from(p: Problem) -> Error {
        match p.kind {
            Kind::Conflict => Error::Conflict(p.sentence),
            Kind::Missing => Error::NotFound(p.sentence),
            Kind::Wrong => Error::InvalidArgument {
                name: p.part.into(),
                detail: p.sentence,
            },
        }
    }
}

/// A failure on disk: the whole path to the log, and to the caller only which file it is.
fn io(what: &Path, e: impl std::fmt::Display) -> Error {
    eprintln!("ikigai-name-console: {}: {e}", what.display());
    let part = |p: Option<&std::ffi::OsStr>| {
        p.map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    Error::Endpoint(format!(
        "the file {} of {} could not be read or written: {e}",
        part(what.file_name()),
        part(what.parent().and_then(Path::file_name)),
    ))
}

/// Characters that change how the text around them reads and show nothing themselves.
fn invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// The host a person typed, as names are served at it: lower case, no scheme, no path.
pub fn host(raw: &str) -> Result<String, Problem> {
    let raw = raw.trim();
    let bare = ["https://", "http://"]
        .iter()
        .find_map(|s| raw.strip_prefix(s))
        .unwrap_or(raw)
        .trim_end_matches('/');
    if !bare.is_ascii() {
        return Err(Problem::wrong(
            "domain",
            "write the domain in its xn-- form, which your DNS service shows",
        ));
    }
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
            format!("a name has at most {MAX_SEGMENTS} parts, and {bare} has more"),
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
            "a name's parts are letters, digits and - . _ ~, with one / between them",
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
        || raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || invisible(c))
        || ikigai_fn::html::safe_href(raw).is_none()
        // What the resolver itself asks of an address before it answers with it.
        || Redirect::new(ikigai_core::RedirectStatus::SeeOther, raw).is_err()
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

/// A short name for exactly what an entry says.
fn digest(entry: &Value) -> String {
    digest_of(&serde_json::to_vec(entry).unwrap_or_default())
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
            // A table gives each name under this one an answer of its own, retired ones too, so
            // to write over it here would bring those back (ledger #5412).
            if entry.get("table").is_some() || entry.get("names").is_some() {
                return Answer::Managed {
                    how: "table".into(),
                };
            }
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

/// A domain's history as it stands on disk.
#[derive(Debug, Default)]
struct Past {
    /// Every change of a request that was recorded whole, oldest first.
    changes: Vec<Change>,
    /// Where in `changes` each name's last change is.
    latest: HashMap<String, usize>,
    /// The bytes that hold them; what follows never happened.
    good: u64,
    /// The bytes before the last request.
    before: u64,
}

impl Past {
    fn read(bytes: &[u8]) -> Result<Past, String> {
        let mut past = Past::default();
        let (mut at, mut kept, mut line) = (0, 0, 0);
        for text in bytes.split_inclusive(|b| *b == b'\n') {
            line += 1;
            at += text.len() as u64;
            if !text.ends_with(b"\n") {
                break; // cut short
            }
            let change: Change =
                serde_json::from_slice(text).map_err(|e| format!("line {line}: {e}"))?;
            let last = change.through.unwrap_or(change.id) == change.id;
            past.changes.push(change);
            if last {
                past.before = past.good;
                (past.good, kept) = (at, past.changes.len());
            }
        }
        past.changes.truncate(kept);
        for (n, change) in past.changes.iter().enumerate() {
            past.latest.insert(change.name.clone(), n);
        }
        Ok(past)
    }

    fn last_id(&self) -> u64 {
        self.changes.last().map_or(0, |c| c.id)
    }

    /// A change as it is read: with the names of its request that were not saved, which the
    /// history keeps once, on the request's last change.
    fn read_out(&self, change: &Change) -> Change {
        let mut change = change.clone();
        if let Some(last) = change.through.filter(|t| *t != change.id) {
            if let Ok(n) = self.changes.binary_search_by_key(&last, |c| c.id) {
                change.unsaved.clone_from(&self.changes[n].unsaved);
            }
        }
        change
    }
}

/// A registry's bytes, what they say, and what the resolver makes of them. Checking one compares
/// every name with every other, so it is done once for each content and not for each question.
#[derive(Debug, Clone)]
struct Checked {
    bytes: Arc<Vec<u8>>,
    value: Arc<Value>,
    registry: Arc<Registry>,
}

/// A table of names the console can change: one `urn:file:` table of a redirect entry, which
/// the resolver would serve. Two entries may name the same file; each is a sheet, and both
/// share one [`Leaf`], so a request prepares and writes each file once.
#[derive(Debug, Clone)]
struct Sheet {
    /// The entry's prefix: `id`.
    prefix: String,
    /// The status a row with none answers with: the entry's.
    status: u16,
    /// Its file, in [`Book::leaves`].
    leaf: usize,
}

/// One table file, read once for one request.
#[derive(Debug, Clone)]
struct Leaf {
    /// The file, in the domain's folder.
    path: PathBuf,
    /// The bytes as read, to see an edit made meanwhile.
    read: Arc<Vec<u8>>,
    /// What they say, and what this request has made of it: shared with the next request until
    /// this one changes it.
    value: Arc<Value>,
    /// Whether this request changed it.
    changed: bool,
}

impl Leaf {
    fn rows(&self) -> &[Value] {
        self.value
            .get("rows")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The row of `below`, the name under the prefix.
    fn row(&self, below: &str) -> Option<&Value> {
        self.rows()
            .iter()
            .find(|r| r.get("name").and_then(Value::as_str) == Some(below))
    }
}

impl Sheet {
    fn answer(&self, row: &Value) -> Answer {
        let text = |key: &str| row.get(key).and_then(Value::as_str);
        match (text("retired"), text("target")) {
            (Some(reason), _) => Answer::Retired {
                reason: reason.to_string(),
            },
            (None, target) => Answer::Live {
                target: target.unwrap_or_default().to_string(),
                status: row
                    .get("status")
                    .and_then(Value::as_u64)
                    .and_then(|s| u16::try_from(s).ok())
                    .unwrap_or(self.status),
            },
        }
    }
}

impl Leaf {
    /// Put `answer` in the row of `below`, in its place, or after the others for a new name.
    fn set(&mut self, below: &str, answer: &Answer) {
        let row = match answer {
            Answer::Live { target, status } => {
                json!({"name": below, "target": target, "status": status})
            }
            Answer::Retired { reason } => json!({"name": below, "retired": reason}),
            Answer::Managed { .. } => return,
        };
        let value = Arc::make_mut(&mut self.value);
        if !value.is_object() {
            *value = json!({});
        }
        if !value["rows"].is_array() {
            value["rows"] = json!([]);
        }
        let rows = value["rows"].as_array_mut().expect("just set");
        match rows
            .iter_mut()
            .find(|r| r.get("name").and_then(Value::as_str) == Some(below))
        {
            Some(slot) => *slot = row,
            None => rows.push(row),
        }
        self.changed = true;
    }
}

/// The file a table IRI names in a domain's folder, when it is one this console may write: a
/// `urn:file:` path that stays inside the folder.
fn table_file(iri: &str) -> Option<PathBuf> {
    table_spelling(iri).ok().flatten()
}

/// The file a table IRI names, by the rules the resolver's file endpoint keeps: `Ok(None)` for
/// an IRI that is no `urn:file:` path, and the reason when the resolver would refuse the
/// spelling (a `.` or empty part, `..`, an absolute path, or a name not percent-encoded as the
/// endpoint spells it: `café.json` is `caf%C3%A9.json`). The console never writes a table the
/// resolver refuses to read.
fn table_spelling(iri: &str) -> Result<Option<PathBuf>, String> {
    let Some(rest) = iri.strip_prefix("urn:file:") else {
        return Ok(None);
    };
    let refuse = |why: &str| {
        Err(format!(
            "its table `{iri}` {why}, so the resolver refuses it"
        ))
    };
    if rest.is_empty() || rest.starts_with('/') {
        return refuse("is not a path relative to the domain's folder");
    }
    let Some(decoded) = decode_path(rest) else {
        return refuse("has a percent escape that is not UTF-8");
    };
    if decoded.split('/').any(|part| {
        part.is_empty() || part == "." || part == ".." || part.contains(['\\', '\0', ':'])
    }) {
        return refuse("is not a canonical spelling (no `.`, `..` or empty part)");
    }
    if encode_path(&decoded) != rest {
        return refuse(&format!(
            "is not spelled as the resolver spells it: `urn:file:{}`",
            encode_path(&decoded)
        ));
    }
    Ok(Some(PathBuf::from(decoded)))
}

/// A path as the file endpoint spells it: unreserved ASCII and `/` literal, every other byte an
/// uppercase percent escape (`ikigai_fs::encode_file_path`).
fn encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decode_path(path: &str) -> Option<String> {
    let mut out = Vec::new();
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = bytes.next().and_then(|b| char::from(b).to_digit(16))?;
            let lo = bytes.next().and_then(|b| char::from(b).to_digit(16))?;
            out.push((hi * 16 + lo) as u8);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

/// The first part of `file`, below `dir`, whose name on disk is spelled otherwise: a volume
/// that folds case or normalization opens `N.json` for `n.json`, and the resolver refuses it.
fn misspelled(dir: &Path, file: &Path) -> Option<PathBuf> {
    let mut at = dir.to_path_buf();
    let mut shown = PathBuf::new();
    for part in file.components() {
        let name = part.as_os_str();
        shown.push(name);
        let Ok(listed) = fs::read_dir(&at) else {
            return None;
        };
        let exact = listed.flatten().any(|e| e.file_name() == name);
        if !exact && at.join(name).exists() {
            return Some(shown);
        }
        at.push(name);
    }
    None
}

/// The first part of `file`, below `dir`, that is a link, if one is.
fn linked(dir: &Path, file: &Path) -> Option<PathBuf> {
    let mut at = PathBuf::new();
    for part in file.components() {
        at.push(part);
        let link = fs::symlink_metadata(dir.join(&at)).is_ok_and(|m| m.file_type().is_symlink());
        if link {
            return Some(at);
        }
    }
    None
}

/// A file a write prepared: its new bytes, where it goes, the prepared file, the bytes it
/// replaces, and what it is, in words.
type Prepared<'a> = (&'a [u8], &'a Path, &'a Path, &'a [u8], &'static str);

/// What a table's pending file is called, beside it.
fn pending_of(path: &Path, id: u64, over: &str) -> PathBuf {
    let file = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{file}{TABLE_PENDING}{id}.{over}"))
}

/// One domain's registry and history, read once for one request.
#[derive(Debug, Clone)]
struct Book {
    host: String,
    // As read, to see an edit made meanwhile.
    read: Checked,
    registry: Arc<Value>,
    past: Arc<Past>,
    // The tables of names this console may change, and their files.
    sheets: Vec<Sheet>,
    leaves: Vec<Leaf>,
    // The tables left alone, by prefix, and why.
    left: Vec<(String, String)>,
    // What this request has changed so far.
    made: Vec<Change>,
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

    /// The last change to a name.
    fn last(&self, name: &str) -> Option<&Change> {
        self.made
            .iter()
            .rev()
            .find(|c| c.name == name)
            .or_else(|| Some(&self.past.changes[*self.past.latest.get(name)?]))
    }

    fn change(&self, id: u64) -> Option<&Change> {
        self.past
            .changes
            .iter()
            .chain(&self.made)
            .find(|c| c.id == id)
    }

    fn row_of(&self, name: &str, entry: &Value) -> Row {
        let answer = answer_of(entry);
        let change = self.last(name);
        let (version, at) = match change {
            Some(c) if c.after == answer => (c.id.to_string(), c.at.clone()),
            _ => {
                let id = change.map_or(0, |c| c.id);
                (format!("{id}.{}", digest(entry)), String::new())
            }
        };
        Row {
            name: name.to_string(),
            answer,
            version,
            at,
        }
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = self
            .entries()
            .iter()
            .filter_map(|e| Some(self.row_of(e.get("prefix")?.as_str()?, e)))
            .collect();
        for sheet in &self.sheets {
            rows.extend(self.leaves[sheet.leaf].rows().iter().filter_map(|row| {
                let below = row.get("name")?.as_str()?;
                Some(self.row_in(&format!("{}/{below}", sheet.prefix), sheet, row))
            }));
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    fn row(&self, name: &str) -> Option<Row> {
        if let Some((n, below)) = self.sheet_of(name) {
            let sheet = &self.sheets[n];
            return Some(self.row_in(name, sheet, self.leaves[sheet.leaf].row(below)?));
        }
        Some(self.row_of(name, self.entry(name)?))
    }

    /// The table `name` is a row of, and the part of it below the table's prefix.
    fn sheet_of<'n>(&self, name: &'n str) -> Option<(usize, &'n str)> {
        self.sheets.iter().enumerate().find_map(|(n, sheet)| {
            let below = name.strip_prefix(&sheet.prefix)?.strip_prefix('/')?;
            (!below.is_empty()).then_some((n, below))
        })
    }

    /// The other names the row of `name` answers for: the same row under another entry that
    /// names the same file.
    fn also(&self, name: &str) -> Vec<String> {
        let Some((n, below)) = self.sheet_of(name) else {
            return Vec::new();
        };
        let leaf = self.sheets[n].leaf;
        self.sheets
            .iter()
            .enumerate()
            .filter(|(m, s)| *m != n && s.leaf == leaf)
            .map(|(_, s)| format!("{}/{below}", s.prefix))
            .collect()
    }

    /// A row of a table, as a name: versioned as an entry is, by its history and its row.
    fn row_in(&self, name: &str, sheet: &Sheet, row: &Value) -> Row {
        let answer = sheet.answer(row);
        let change = self.last(name);
        let (version, at) = match change {
            Some(c) if c.after == answer => (c.id.to_string(), c.at.clone()),
            _ => {
                let id = change.map_or(0, |c| c.id);
                (format!("{id}.{}", digest(row)), String::new())
            }
        };
        Row {
            name: name.to_string(),
            answer,
            version,
            at,
        }
    }

    fn plan(&self, p: &Proposal) -> Result<Plan, Problem> {
        let (name, wanted, undoes) = match p.undo {
            Some(id) => {
                if p.name.is_some()
                    || p.target.is_some()
                    || p.reason.is_some()
                    || p.status.is_some()
                {
                    return Err(Problem::wrong(
                        "undo",
                        "undo a change, or describe a new one, not both",
                    ));
                }
                let change = self
                    .change(id)
                    .ok_or_else(|| Problem::wrong("undo", format!("there is no change {id}")))?;
                let now = self.row(&change.name);
                let last = self.last(&change.name);
                let stands = |c: &Change| now.as_ref().map(|r| &r.answer) == Some(&c.after);
                // Asked for twice: it is already undone, and nothing has changed since.
                if let Some(done) = last.filter(|c| c.undoes == Some(id) && stands(c)) {
                    return Ok(Plan {
                        name: done.name.clone(),
                        before: Some(done.after.clone()),
                        after: done.after.clone(),
                        version: done.id.to_string(),
                        undoes: Some(id),
                        warnings: Vec::new(),
                        asked: Vec::new(),
                        asked_count: 0,
                        also: Vec::new(),
                    });
                }
                // The registry may also have been edited by hand since, which no change records.
                if last.map(|c| c.id) != Some(id) || !stands(change) {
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
                let name = match (name(given, &self.host), self.entry(given.trim())) {
                    (Ok(name), _) => name,
                    // In the registry, and not a name this console could have made.
                    (Err(_), Some(_)) => {
                        return Err(Problem::conflict(
                            "name",
                            format!(
                                "{} is set up in the registry file, and this console does not \
                                 change it",
                                given.trim()
                            ),
                        ))
                    }
                    (Err(p), None) => return Err(p),
                };
                let now = match self.row(&name) {
                    Some(row) => Some(row.answer),
                    // Its entry was deleted by hand. The name was still given out once.
                    None => self
                        .last(&name)
                        .map(|c| c.after.clone())
                        .filter(|a| matches!(a, Answer::Retired { .. })),
                };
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
                            return Err(Problem {
                                kind: Kind::Missing,
                                ..Problem::wrong("name", format!("there is no name {name}"))
                            })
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
                            if reason.chars().any(|c| c.is_control() || invisible(c)) {
                                return Err(Problem::wrong(
                                    "reason",
                                    "a reason is one line of plain text",
                                ));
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
            // Asking for what is already so is harmless, whoever did it.
            if read != version && now.as_ref().map(|r| &r.answer) != Some(&wanted) {
                return Err(Problem::conflict(
                    "version",
                    format!("{name} has changed since you opened it. Look again"),
                ));
            }
        }
        // A row of a table is under its entry by design, and a table holds no two rows by name.
        let in_table = self.sheet_of(&name).is_some();
        if let Some(other) = self.entries().iter().find_map(|e| {
            let prefix = e.get("prefix")?.as_str()?;
            (!in_table && prefix != name && overlaps(prefix, &name)).then_some(prefix)
        }) {
            let sentence = if name.len() > other.len() {
                format!("{other} already answers for every name below it, {name} included")
            } else {
                format!("{name} would also answer for {other}, which is a name already")
            };
            return Err(Problem::conflict("name", sentence));
        }
        let mut warnings = self.warnings(&name, &wanted)?;
        let also = self.also(&name);
        if !also.is_empty() {
            warnings.push(format!(
                "The same row of the same table also answers for {}, which changes too.",
                also.join(", ")
            ));
        }
        Ok(Plan {
            before: now.map(|r| r.answer),
            after: wanted,
            name,
            version,
            undoes,
            warnings,
            asked: Vec::new(),
            asked_count: 0,
            also,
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
                    let path = ikigai_fn::html::percent_decode(path, false)
                        .unwrap_or_else(|_| path.to_string());
                    if path.trim_matches('/') == name {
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
                    said.push(
                        "This kind of answer tells browsers to remember the address, so people \
                         who followed the name may not see a later change."
                            .into(),
                    );
                }
            }
            Answer::Retired { .. } => said.push(
                "People who follow the name are told that it is gone, and your reason. The name is \
                 kept, and never used for anything else."
                    .into(),
            ),
            Answer::Managed { .. } => {}
        }
        Ok(said)
    }

    /// Put `plan` in the registry held here, or in its table.
    fn apply(&mut self, plan: &Plan) {
        if let Some((n, below)) = self.sheet_of(&plan.name) {
            let below = below.to_string();
            let leaf = self.sheets[n].leaf;
            self.leaves[leaf].set(&below, &plan.after);
            return;
        }
        // What else the entry says (`public`, or a field this console does not know) is kept.
        let mut entry = self
            .entry(&plan.name)
            .cloned()
            .unwrap_or_else(|| json!({"prefix": plan.name, "owner": admin_scope(&plan.name)}));
        if let Some(entry) = entry.as_object_mut() {
            for old in ["target", "status", "reason", "rules"] {
                entry.remove(old);
            }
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
        let registry = Arc::make_mut(&mut self.registry);
        if !registry.is_object() {
            *registry = json!({});
        }
        if !registry["namespaces"].is_array() {
            registry["namespaces"] = json!([]);
        }
        let list = registry["namespaces"].as_array_mut().expect("just set");
        match list
            .iter_mut()
            .find(|e| e.get("prefix").and_then(Value::as_str) == Some(plan.name.as_str()))
        {
            Some(slot) => *slot = entry,
            None => list.push(entry),
        }
    }
}

/// What the resolver does with a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// It answers, because of the registry entry `by`.
    Answers {
        /// The entry.
        by: String,
        /// The answer.
        answer: Answer,
    },
    /// The entry is private, so the public is told there is nothing.
    Private {
        /// The entry.
        by: String,
    },
    /// The entry is set up in a way the console does not follow: ask the server.
    Elsewhere {
        /// The entry.
        by: String,
    },
    /// The entry's address is one the server cannot answer with.
    Broken {
        /// The entry.
        by: String,
    },
    /// Nothing: a 404.
    Nothing,
}

/// A history file's length and time, and what it said then.
type LastRead = (u64, SystemTime, Arc<Past>);

/// The console's folder, held by one writer.
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    // Every write, one at a time: read, check, record, rename.
    writing: Mutex<()>,
    // Each history as last read, with the file's length and time then. Only this process writes
    // one, and a history is long: reading it again for every part of a page is what costs.
    past: Mutex<HashMap<String, LastRead>>,
    // Each registry as last checked, used again only while the file holds the same bytes.
    checked: Mutex<HashMap<String, Checked>>,
    // Each table as last checked, by its file and the entry that names it, used again only
    // while the registry and the file hold the same bytes: a table is long, and checking and
    // reading it for every question is what costs.
    tables: Mutex<HashMap<(PathBuf, String), Table>>,
    // The lock file, held while this store lives.
    _held: File,
}

/// A table as last checked: the registry it was checked under, its bytes, and what they say or
/// why the resolver refuses them.
type Table = (Arc<Vec<u8>>, Arc<Vec<u8>>, Result<Arc<Value>, String>);

const PENDING: &str = "registry.next.";
const TABLE_PENDING: &str = ".next.";
const SAVING: &str = "saving.json";
const REGISTRY: &str = "registry.json";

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
        // A child between fork and exec can briefly retain the previous store's lock even
        // after its owner closes it. Allow that child to exec before refusing a restart.
        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            match flock(&held, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(rustix::io::Errno::WOULDBLOCK) if Instant::now() < deadline => {
                    std::thread::sleep(
                        Duration::from_millis(5)
                            .min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(_) => {
                    return Err(Error::Conflict(format!(
                        "another console is already running on {}",
                        root.display()
                    )));
                }
            }
        }
        let store = Store {
            root,
            writing: Mutex::new(()),
            past: Mutex::default(),
            checked: Mutex::default(),
            tables: Mutex::default(),
            _held: held,
        };
        for host in store.hosts()? {
            // One domain that cannot be read stops that domain: `io` has said why.
            let _ = store.recover(&host);
        }
        Ok(store)
    }

    /// The console's own folder, which the resolver never reads.
    pub fn own_dir(&self) -> PathBuf {
        self.root.join("console")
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

    /// The registry file itself, wherever a link leads.
    /// Where a file `saving.json` lists is: the registry wherever its name leads, a table in the
    /// domain's folder, and a full path, as an older console wrote it, as it is.
    fn located(&self, host: &str, rel: &Path) -> PathBuf {
        if rel == Path::new(REGISTRY) {
            return self
                .registry_file(host)
                .unwrap_or_else(|_| self.registry_path(host));
        }
        let folder = self.registry_path(host);
        folder.parent().unwrap_or(Path::new(".")).join(rel)
    }

    fn registry_file(&self, host: &str) -> Result<PathBuf, Error> {
        let path = self.registry_path(host);
        fs::canonicalize(&path).map_err(|e| io(&path, e))
    }

    /// When a domain's registry and each of its tables were last written, and how long each is,
    /// for noticing an edit made by hand to any of them.
    pub fn stamp(&self, host: &str) -> Vec<(PathBuf, Option<(SystemTime, u64)>)> {
        let look = |path: PathBuf| {
            let at = fs::metadata(&path)
                .ok()
                .and_then(|m| Some((m.modified().ok()?, m.len())));
            (path, at)
        };
        let registry = self.registry_path(host);
        let dir = registry.parent().unwrap_or(Path::new(".")).to_path_buf();
        let value: Value = fs::read(&registry)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut all = vec![look(registry)];
        for entry in value["namespaces"].as_array().into_iter().flatten() {
            if let Some(file) = entry["table"].as_str().and_then(table_file) {
                all.push(look(dir.join(file)));
            }
        }
        all
    }

    fn recover(&self, host: &str) -> Result<(), Error> {
        let past = self.past(host)?;
        self.cut(host, past.good)?;
        let registry = self.registry_file(host)?;
        // Every file a request prepared: (the file, where it goes, its request, what it replaces).
        let mut found: Vec<(PathBuf, PathBuf, String, String)> = Vec::new();
        let mut look = |dir: &Path, start: &str, into: &Path| -> Result<(), Error> {
            let listed = match fs::read_dir(dir) {
                Ok(listed) => listed,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                // One folder that cannot be read is skipped, and said so; the rest recovered.
                Err(e) => {
                    eprintln!("ikigai-name-console: {host}: a folder of tables cannot be read ({}), so it is not recovered", e.kind());
                    return Ok(());
                }
            };
            for entry in listed {
                let entry = entry.map_err(|e| io(dir, e))?;
                let file = entry.file_name().to_string_lossy().into_owned();
                if let Some((id, over)) = file.strip_prefix(start).and_then(|f| f.split_once('.')) {
                    found.push((entry.path(), into.to_path_buf(), id.into(), over.into()));
                }
            }
            Ok(())
        };
        let beside = registry.parent().unwrap_or(Path::new(".")).to_path_buf();
        look(&beside, PENDING, &registry)?;
        // Tables are where the resolver reads them and a write prepares them: beside the
        // registry's own name, which may be a link, and not beside where the link leads.
        let link = self.registry_path(host);
        let dir = link.parent().unwrap_or(Path::new(".")).to_path_buf();
        let value: Value = fs::read(&registry)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for entry in value["namespaces"].as_array().into_iter().flatten() {
            let Some(file) = entry["table"].as_str().and_then(table_file) else {
                continue;
            };
            // As reading does, recovery follows no link to a table.
            if linked(&dir, &file).is_some() {
                continue;
            }
            let path = dir.join(file);
            let name = path.file_name().map(|f| f.to_string_lossy().into_owned());
            if let (Some(name), Some(parent)) = (name, path.parent()) {
                look(parent, &format!("{name}{TABLE_PENDING}"), &path)?;
            }
        }
        let last = past.last_id();
        let (ours, stale): (Vec<_>, Vec<_>) = found
            .into_iter()
            .partition(|(_, _, id, _)| last > 0 && id.parse() == Ok(last));
        let manifest = self.state_path(host, SAVING);
        // A list that is not whole, not this domain's or not of the last request in the history
        // says nothing about which files were renamed: that is not known, and is said so.
        let saving = match fs::symlink_metadata(&manifest) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return self.unknown(
                    host,
                    &manifest,
                    &format!("cannot be read ({})", e.kind()),
                    ours,
                    stale,
                )
            }
            Ok(m) if !m.is_file() => {
                return self.unknown(host, &manifest, "is not a file", ours, stale)
            }
            Ok(_) => match fs::read(&manifest).map(|b| serde_json::from_slice::<Saving>(&b)) {
                Err(e) => {
                    return self.unknown(
                        host,
                        &manifest,
                        &format!("cannot be read ({})", e.kind()),
                        ours,
                        stale,
                    )
                }
                Ok(Err(_)) => {
                    return self.unknown(
                        host,
                        &manifest,
                        "is not a whole list of files this console wrote",
                        ours,
                        stale,
                    )
                }
                Ok(Ok(s)) if !s.host.is_empty() && s.host != host => {
                    return self.unknown(
                        host,
                        &manifest,
                        &format!("is the list of {}", s.host),
                        ours,
                        stale,
                    )
                }
                Ok(Ok(s)) if !s.digests.is_empty() && s.digests.len() != s.files.len() => {
                    return self.unknown(
                        host,
                        &manifest,
                        "is not a whole list of files this console wrote",
                        ours,
                        stale,
                    )
                }
                // Written for a request whose record was never finished, or was taken back:
                // nothing of it was renamed.
                Ok(Ok(s)) if s.id > last && ours.is_empty() => None,
                Ok(Ok(s)) if s.id != last => {
                    let why = format!("is of change {}, and the history's last is {last}", s.id);
                    return self.unknown(host, &manifest, &why, ours, stale);
                }
                Ok(Ok(s)) => Some(s),
            },
        };
        let now = |path: &Path| fs::read(path).map(|b| digest_of(&b)).unwrap_or_default();
        let request = || -> Vec<Change> {
            past.changes
                .iter()
                .filter(|c| c.through.unwrap_or(c.id) == last)
                .cloned()
                .collect()
        };
        // Written with each file's digests: each listed file is decided from them and from whether
        // its prepared copy is still there, never from what the registry names today, and the
        // history is corrected before any prepared file is deleted.
        if let Some(saving) = saving.as_ref().filter(|s| !s.digests.is_empty()) {
            let mut done: Vec<PathBuf> = Vec::new();
            // The prepared files this request names; any other is left alone.
            let mut named: Vec<PathBuf> = Vec::new();
            for ((rel, _), (before, after)) in saving.files.iter().zip(&saving.digests) {
                let into = self.located(host, rel);
                if rel != Path::new(REGISTRY) && linked(&dir, rel).is_some() {
                    continue;
                }
                let next = if rel == Path::new(REGISTRY) {
                    into.with_file_name(format!("{PENDING}{last}.{before}"))
                } else {
                    pending_of(&into, last, before)
                };
                named.push(next.clone());
                let held = now(&into);
                if held == *after {
                    done.push(into);
                } else if held == *before {
                    // Renamed only when this request prepared it; a failed rename is settled.
                    if next.exists() && rename_file(&next, &into, usize::MAX).is_ok() {
                        let _ = sync_dir(into.parent().unwrap_or(Path::new(".")));
                        done.push(into);
                    }
                } else if !held.is_empty() && matches!(next.try_exists(), Ok(false)) {
                    // Neither: edited by hand. Its prepared copy is gone, and a copy is deleted
                    // only once the history is right, so the save had renamed it and the edit
                    // came after: the change happened, and keeps its record. Known only where
                    // both can be looked at: a folder that cannot be read says nothing.
                    done.push(into);
                }
            }
            if done.len() < saving.files.len() {
                self.settle(host, past.before, &request(), saving, &done)?;
            }
            for next in named.iter().chain(stale.iter().map(|(next, ..)| next)) {
                let _ = fs::remove_file(next);
            }
            return match fs::remove_file(&manifest) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(&manifest, e)),
                _ => Ok(()),
            };
        }
        // Tables first, then the registry, as the write does.
        let mut ours = ours;
        ours.sort_by_key(|(_, into, _, _)| *into == registry);
        let edited = ours.iter().any(|(_, into, _, over)| now(into) != *over);
        match saving {
            _ if !edited => {
                for (next, into, _, _) in &ours {
                    fs::rename(next, into).map_err(|e| io(next, e))?;
                    sync_dir(into.parent().unwrap_or(Path::new(".")))?;
                }
            }
            // A file was edited by hand after the crash, and the edit stands. Every file the
            // request had already renamed keeps its record; the rest is finished where its file
            // still holds what the request read, and what is not is said in the record.
            Some(saving) => {
                let mut done: Vec<PathBuf> = saving
                    .files
                    .iter()
                    .map(|(p, _)| p.clone())
                    .filter(|p| !ours.iter().any(|(_, into, ..)| into == p))
                    .collect();
                for (next, into, _, over) in &ours {
                    if now(into) == *over {
                        fs::rename(next, into).map_err(|e| io(next, e))?;
                        sync_dir(into.parent().unwrap_or(Path::new(".")))?;
                        done.push(into.clone());
                    } else {
                        fs::remove_file(next).map_err(|e| io(next, e))?;
                    }
                }
                let request: Vec<Change> = past
                    .changes
                    .iter()
                    .filter(|c| c.through.unwrap_or(c.id) == last)
                    .cloned()
                    .collect();
                self.settle(host, past.before, &request, &saving, &done)?;
            }
            // Written by a console that kept no list: nothing was renamed, and nobody was told
            // that the interrupted request was saved, so it never happened.
            None => {
                self.cut(host, past.before)?;
                for (next, ..) in &ours {
                    fs::remove_file(next).map_err(|e| io(next, e))?;
                }
            }
        }
        for (next, ..) in &stale {
            fs::remove_file(next).map_err(|e| io(next, e))?;
        }
        match fs::remove_file(&manifest) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(&manifest, e)),
            _ => Ok(()),
        }
    }

    /// After a crash, with a `saving.json` that says nothing true: the record of the last request
    /// is kept as it is, each of its files that still holds what the request read is finished, a
    /// file edited by hand keeps the edit, and what is not known is said. The list is kept aside
    /// as `saving.json.damaged`, out of the way of the next write.
    fn unknown(
        &self,
        host: &str,
        manifest: &Path,
        why: &str,
        ours: Vec<(PathBuf, PathBuf, String, String)>,
        stale: Vec<(PathBuf, PathBuf, String, String)>,
    ) -> Result<(), Error> {
        let mut ours = ours;
        let registry = self.registry_file(host)?;
        ours.sort_by_key(|(_, into, _, _)| *into == registry);
        let mut kept = Vec::new();
        for (next, into, _, over) in &ours {
            let held = fs::read(into).map(|b| digest_of(&b)).unwrap_or_default();
            if held == *over && rename_file(next, into, usize::MAX).is_ok() {
                let _ = sync_dir(into.parent().unwrap_or(Path::new(".")));
            } else {
                kept.push(
                    into.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                );
                let _ = fs::remove_file(next);
            }
        }
        for (next, ..) in &stale {
            let _ = fs::remove_file(next);
        }
        let aside = manifest.with_extension("json.damaged");
        if fs::rename(manifest, &aside).is_err() {
            let _ = fs::remove_dir(manifest);
        }
        let last = self.past(host)?.last_id();
        let edited = if kept.is_empty() {
            String::new()
        } else {
            format!(
                ", and {} kept an edit made by hand, so what the request wrote there is not saved",
                kept.join(", ")
            )
        };
        eprintln!(
            "ikigai-name-console: {host}: {SAVING} {why}, so which files of change {last} were \
             renamed before the console stopped is not known. Its record is kept as it was{edited}. \
             Look at the names of change {last}; the list is kept as {SAVING}.damaged"
        );
        Ok(())
    }

    /// Keep the record of the changes of a request whose file was renamed, numbered on from
    /// where the request started, and say in each which names of the request were not saved.
    fn settle(
        &self,
        host: &str,
        before: u64,
        request: &[Change],
        saving: &Saving,
        done: &[PathBuf],
    ) -> Result<(), Error> {
        let saved: Vec<&String> = saving
            .files
            .iter()
            .filter(|(p, _)| done.contains(&self.located(host, p)))
            .flat_map(|(_, names)| names)
            .collect();
        let (kept, lost): (Vec<&Change>, Vec<&Change>) =
            request.iter().partition(|c| saved.contains(&&c.name));
        let unsaved: Vec<String> = lost.iter().map(|c| c.name.clone()).collect();
        let first = request.first().map_or(1, |c| c.id);
        let last = first + kept.len() as u64 - 1;
        let several = kept.len() > 1;
        let made: Vec<Change> = kept
            .into_iter()
            .enumerate()
            .map(|(n, c)| Change {
                id: first + n as u64,
                through: several.then_some(last),
                // Kept once, on the request's last change; reading a change fills it in.
                unsaved: if first + n as u64 == last {
                    unsaved.clone()
                } else {
                    Vec::new()
                },
                ..c.clone()
            })
            .collect();
        self.record(host, before, &made)
    }

    /// End a history at `length` bytes.
    fn cut(&self, host: &str, length: u64) -> Result<(), Error> {
        let path = self.state_path(host, "change.jsonl");
        match fs::metadata(&path) {
            Ok(found) if found.len() > length => {}
            _ => return Ok(()),
        }
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| io(&path, e))?;
        file.set_len(length)
            .and_then(|()| file.sync_all())
            .map_err(|e| io(&path, e))
    }

    fn past(&self, host: &str) -> Result<Arc<Past>, Error> {
        let path = self.state_path(host, "change.jsonl");
        let found = match fs::metadata(&path) {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::default()),
            Err(e) => return Err(io(&path, e)),
        };
        let key = (found.len(), found.modified().map_err(|e| io(&path, e))?);
        let mut kept = self.past.lock().map_err(|_| poisoned())?;
        if let Some((length, at, past)) = kept.get(host) {
            if (*length, *at) == key {
                return Ok(past.clone());
            }
        }
        let bytes = fs::read(&path).map_err(|e| io(&path, e))?;
        let past = Arc::new(Past::read(&bytes).map_err(|e| io(&path, e))?);
        // Written to since it was measured: read it again next time.
        if bytes.len() as u64 == key.0 {
            kept.insert(host.to_string(), (key.0, key.1, past.clone()));
        }
        Ok(past)
    }

    /// A domain's history, oldest first.
    pub fn changes(&self, host: &str) -> Result<Vec<Change>, Error> {
        Ok(self.past(host)?.changes.clone())
    }

    /// One change.
    pub fn change(&self, host: &str, id: u64) -> Result<Option<Change>, Error> {
        let past = self.past(host)?;
        Ok(past
            .changes
            .binary_search_by_key(&id, |c| c.id)
            .ok()
            .map(|n| past.read_out(&past.changes[n])))
    }

    /// The `limit` newest changes before number `before`, newest first, of `name` when one is
    /// given, and whether older ones are left.
    pub fn newest(
        &self,
        host: &str,
        name: Option<&str>,
        before: Option<u64>,
        limit: usize,
    ) -> Result<(Vec<Change>, bool), Error> {
        let past = self.past(host)?;
        let mut found = past
            .changes
            .iter()
            .rev()
            .filter(|c| before.is_none_or(|b| c.id < b) && name.is_none_or(|n| c.name == n));
        let list = found
            .by_ref()
            .take(limit)
            .map(|c| past.read_out(c))
            .collect();
        Ok((list, found.next().is_some()))
    }

    fn keep(&self, host: &str, checked: Checked) -> Result<(), Error> {
        let mut all = self.checked.lock().map_err(|_| poisoned())?;
        all.insert(host.to_string(), checked);
        Ok(())
    }

    fn book(&self, host: &str) -> Result<Book, Error> {
        let path = self.registry_path(host);
        let bytes = fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NotFound(format!("no domain {host}")),
            _ => io(&path, e),
        })?;
        let kept = self
            .checked
            .lock()
            .map_err(|_| poisoned())?
            .get(host)
            .cloned();
        let read = match kept.filter(|k| *k.bytes == bytes) {
            Some(kept) => kept,
            None => {
                let checked = Checked {
                    registry: Arc::new(Registry::from_json(&bytes).map_err(|e| io(&path, e))?),
                    value: Arc::new(serde_json::from_slice(&bytes).map_err(|e| io(&path, e))?),
                    bytes: Arc::new(bytes),
                };
                self.keep(host, checked.clone())?;
                checked
            }
        };
        let (sheets, leaves, left) = self.sheets(host, &read);
        Ok(Book {
            host: host.to_string(),
            registry: read.value.clone(),
            read,
            past: self.past(host)?,
            sheets,
            leaves,
            left,
            made: Vec::new(),
        })
    }

    /// The tables of a registry that this console may change: a redirect entry's `urn:file:`
    /// table that is there and that the resolver would serve. Any other table is left alone, and
    /// its names are refused as before.
    fn sheets(&self, host: &str, read: &Checked) -> (Vec<Sheet>, Vec<Leaf>, Vec<(String, String)>) {
        let mut sheets = Vec::new();
        let mut left = Vec::new();
        let mut leaves: Vec<Leaf> = Vec::new();
        let ceiling = read.registry.limits.max_table_bytes;
        let dir = self.registry_path(host);
        let dir = dir.parent().unwrap_or(Path::new("."));
        let entries = read.value["namespaces"].as_array().into_iter().flatten();
        for entry in entries {
            let Some(prefix) = entry["prefix"].as_str() else {
                continue;
            };
            let file = match entry["table"].as_str().map(table_spelling) {
                Some(Ok(Some(file))) => file,
                Some(Err(why))
                    if entry["strategy"] == "redirect"
                        && read.registry.lookup(prefix).is_some() =>
                {
                    left.push((prefix.to_string(), why));
                    continue;
                }
                _ => continue,
            };
            let Some(namespace) = read.registry.lookup(prefix).filter(|n| n.prefix == prefix)
            else {
                continue;
            };
            // A path, as the console's names are; a table under an IRI joins its rows with `:`.
            if entry["strategy"] != "redirect" || prefix.contains(':') {
                continue;
            }
            // The resolver follows no link, and neither does the console: a table that is one,
            // or that is reached through a linked folder, is left alone.
            if let Some(link) = linked(dir, &file) {
                left.push((
                    prefix.to_string(),
                    format!(
                        "{} is a link, and the resolver follows no link, so this table is not \
                         changed here",
                        link.display()
                    ),
                ));
                continue;
            }
            if let Some(part) = misspelled(dir, &file) {
                left.push((
                    prefix.to_string(),
                    format!(
                        "{} is not the name's spelling on disk (the volume folds case or \
                         normalization), and the resolver refuses it, so this table is not \
                         changed here",
                        part.display()
                    ),
                ));
                continue;
            }
            // With a delegation head the resolver answers from the head, and no row is read.
            if namespace.head.is_some() {
                left.push((
                    prefix.to_string(),
                    "its entry has a delegation head, so the resolver answers from the head and \
                     not from this table"
                        .to_string(),
                ));
                continue;
            }
            let path = dir.join(file);
            let status = entry["status"]
                .as_u64()
                .and_then(|s| u16::try_from(s).ok())
                .unwrap_or_else(|| RedirectStatus::default().code());
            // A file another entry names already: one leaf, so it is prepared and written once.
            if let Some(leaf) = leaves.iter().position(|l| l.path == path) {
                match ikigai_name::table::check(namespace, &leaves[leaf].read, ceiling) {
                    Ok(_) => sheets.push(Sheet {
                        prefix: prefix.to_string(),
                        status,
                        leaf,
                    }),
                    Err(why) => left.push((prefix.to_string(), why)),
                }
                continue;
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                // One table that cannot be read is left alone, and the rest answered.
                Err(e) => {
                    eprintln!("ikigai-name-console: {}: {e}", path.display());
                    left.push((
                        prefix.to_string(),
                        format!("the table could not be read: {e}"),
                    ));
                    continue;
                }
            };
            // What the resolver asks of a table, its size included: a table it refuses is left
            // alone here too, and never written. Checked once for each content, as the registry.
            let key = (path.clone(), prefix.to_string());
            let kept = self
                .tables
                .lock()
                .ok()
                .and_then(|t| t.get(&key).cloned())
                .filter(|(under, b, _)| Arc::ptr_eq(under, &read.bytes) && **b == bytes);
            let (bytes, said) = match kept {
                Some((_, bytes, said)) => (bytes, said),
                None => {
                    let said = ikigai_name::table::check(namespace, &bytes, ceiling)
                        .and_then(|_| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
                        .map(Arc::new);
                    let bytes = Arc::new(bytes);
                    if let Ok(mut tables) = self.tables.lock() {
                        tables.insert(key, (read.bytes.clone(), bytes.clone(), said.clone()));
                    }
                    (bytes, said)
                }
            };
            let value = match said {
                Ok(value) => value,
                Err(why) => {
                    left.push((prefix.to_string(), why));
                    continue;
                }
            };
            sheets.push(Sheet {
                prefix: prefix.to_string(),
                status,
                leaf: leaves.len(),
            });
            leaves.push(Leaf {
                path,
                read: bytes,
                value,
                changed: false,
            });
        }
        (sheets, leaves, left)
    }

    /// A domain's record.
    pub fn domain(&self, host: &str) -> Result<Domain, Error> {
        if !self.registry_path(host).is_file() {
            return Err(Error::NotFound(format!("no domain {host}")));
        }
        let path = self.state_path(host, "domain.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io(&path, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Domain::manual(host)),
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

    /// The tables this console leaves alone, by the prefix of their entry, and why: one that
    /// cannot be read, or that the resolver would refuse. Their names are not changed here.
    pub fn left(&self, host: &str) -> Result<Vec<(String, String)>, Error> {
        Ok(self.book(host)?.left)
    }

    /// The registry, exactly as the resolver reads it.
    pub fn registry(&self, host: &str) -> Result<Value, Error> {
        Ok((*self.book(host)?.registry).clone())
    }

    /// What the resolver answers for `path`, by the rules its server answers with.
    pub fn resolve(&self, host: &str, path: &str) -> Result<Resolved, Error> {
        let book = self.book(host)?;
        let registry = &book.read.registry;
        // The server routes this many parts and no more, whatever the registry holds.
        let routed = path.split('/').count() <= MAX_SEGMENTS;
        let Some(found) = registry.lookup(path).filter(|_| routed) else {
            return Ok(Resolved::Nothing);
        };
        let by = found.prefix.clone();
        if !found.public {
            return Ok(Resolved::Private { by });
        }
        let entry = book.entry(&by).map(answer_of);
        // Its table decides first: a row is answered here, and anything else by the server.
        if matches!(&entry, Some(Answer::Managed { how }) if how == "table") {
            if let Some(row) = book.row(path).filter(|_| book.sheet_of(path).is_some()) {
                return Ok(Resolved::Answers {
                    by,
                    answer: row.answer,
                });
            }
            return Ok(Resolved::Elsewhere { by });
        }
        let answer = match found.redirection(path) {
            Some(to) => {
                let status = to.status.code();
                match Redirect::new(ikigai_core::RedirectStatus::SeeOther, to.target.as_str()) {
                    Ok(_) => Answer::Live {
                        target: to.target,
                        status,
                    },
                    Err(_) => return Ok(Resolved::Broken { by }),
                }
            }
            None => match entry {
                Some(Answer::Retired { reason }) => Answer::Retired { reason },
                // A document, a mirror or another resolver: only the server knows whether it
                // has this name.
                _ => return Ok(Resolved::Elsewhere { by }),
            },
        };
        Ok(Resolved::Answers { by, answer })
    }

    /// What `proposal` would do, and which names people already asked for would answer
    /// differently. Writes nothing, and records nothing.
    pub fn trial(&self, host: &str, proposal: &Proposal) -> Result<Result<Plan, Problem>, Error> {
        let book = self.book(host)?;
        let mut plan = match book.plan(proposal) {
            Ok(plan) => plan,
            Err(problem) => return Ok(Err(problem)),
        };
        if plan.before.as_ref() == Some(&plan.after) {
            return Ok(Ok(plan));
        }
        // A name with no row may answer today all the same, by its entry's rule or address: the
        // resolver's own answer is what it answered before.
        let row = book.sheet_of(&plan.name).is_some();
        if row && plan.before.is_none() && plan.undoes.is_none() {
            let namespace = book.read.registry.lookup(&plan.name);
            let today = namespace.and_then(|n| n.redirected(&plan.name, None));
            if let Some(ikigai_name::registry::Redirected::To(to)) = today {
                plan.warnings.push(format!(
                    "{} answers today by its entry's {} ({}). A row takes the place of that \
                     answer, and undoing the row retires the name, because a name is never freed.",
                    plan.name,
                    if to.rule.is_some() {
                        "rule"
                    } else {
                        "own address"
                    },
                    to.target
                ));
                plan.before = Some(Answer::Live {
                    target: to.target,
                    status: to.status.code(),
                });
            }
        }
        // A row answers for its own name; an entry for every name below it too.
        let below = format!("{}/", plan.name);
        let mut count = 0;
        for name in self.asked(host)? {
            if name == plan.name || (!row && name.starts_with(&below)) {
                count += 1;
                if plan.asked.len() < MAX_ASKED {
                    plan.asked.push(name);
                }
            }
        }
        plan.asked_count = count;
        if let Some(first) = plan.asked.first() {
            plan.warnings.push(if count == 1 {
                format!("People have asked for {first}, and it would answer differently.")
            } else {
                format!(
                    "People have asked for {count} names that would answer differently, {first} \
                     among them."
                )
            });
        }
        Ok(Ok(plan))
    }

    /// Every name the resolver has counted for a domain, in any month: the sets `--count-names`
    /// keeps in `seen/` beside the registry, read as they are. Only names and months are there.
    fn asked(&self, host: &str) -> Result<Vec<String>, Error> {
        let registry = self.registry_path(host);
        let dir = registry.parent().unwrap_or(Path::new(".")).join("seen");
        let listed = match fs::read_dir(&dir) {
            Ok(listed) => listed,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(&dir, e)),
        };
        let mut names = std::collections::BTreeSet::new();
        for entry in listed {
            let path = entry.map_err(|e| io(&dir, e))?.path();
            let file = path.file_name().map(|f| f.to_string_lossy().into_owned());
            // `{prefix}.{yyyy-mm}.json`, and not the list of months or the partitions.
            let wanted =
                file.is_some_and(|f| f.ends_with(".json") && !f.ends_with(".periods.json"));
            if !wanted || !path.is_file() {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else { continue };
            let Ok(set) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let found = set["names"].as_array().into_iter().flatten();
            names.extend(
                found
                    .filter_map(Value::as_str)
                    .map(|n| n.trim_matches('/').to_string()),
            );
        }
        Ok(names.into_iter().collect())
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
            let id = book.made.last().map_or(book.past.last_id(), |c| c.id) + 1;
            book.made.push(Change {
                id,
                at: at.to_string(),
                by: by.to_string(),
                name: plan.name,
                undoes: plan.undoes,
                through: None,
                before: plan.before,
                after: plan.after,
                also: plan.also,
                unsaved: Vec::new(),
            });
        }
        let mut made = std::mem::take(&mut book.made);
        let Some(last) = made.last().map(|c| c.id) else {
            return Ok(made);
        };
        if made.len() > 1 {
            for change in &mut made {
                change.through = Some(last);
            }
        }
        let mut bytes = serde_json::to_vec_pretty(&*book.registry)
            .map_err(|e| Error::Endpoint(e.to_string()))?;
        bytes.push(b'\n');
        // The resolver refuses a whole registry for one bad entry, so it is checked as a whole.
        let registry = Registry::from_json(&bytes)
            .map_err(|e| Error::Conflict(format!("the registry would be refused: {e}")))?;
        // And a whole table for one bad row.
        let mut tables = Vec::new();
        for (n, leaf) in book.leaves.iter().enumerate().filter(|(_, l)| l.changed) {
            let mut table = serde_json::to_vec_pretty(&*leaf.value)
                .map_err(|e| Error::Endpoint(e.to_string()))?;
            table.push(b'\n');
            for sheet in book.sheets.iter().filter(|s| s.leaf == n) {
                if let Some(namespace) = registry.lookup(&sheet.prefix) {
                    let ceiling = registry.limits.max_table_bytes;
                    ikigai_name::table::check(namespace, &table, ceiling).map_err(|e| {
                        Error::Conflict(format!(
                            "the table of {} would be refused: {e}",
                            sheet.prefix
                        ))
                    })?;
                }
            }
            let next = pending_of(&leaf.path, last, &digest_of(&leaf.read));
            tables.push((leaf, table, next));
        }
        let path = self.registry_file(host)?;
        let next = path.with_file_name(format!("{PENDING}{last}.{}", digest_of(&book.read.bytes)));
        // A change only to rows leaves the registry as it is.
        let registry_too = *book.registry != *book.read.value;
        // Which file holds each change, for a rename that fails part way.
        let mut saving = Saving {
            id: last,
            host: host.to_string(),
            files: Vec::new(),
            digests: Vec::new(),
        };
        let folder = self.registry_path(host);
        let folder = folder.parent().unwrap_or(Path::new("."));
        for change in &made {
            let (file, digests) = match book.sheet_of(&change.name) {
                Some((n, _)) => {
                    let leaf = &book.leaves[book.sheets[n].leaf];
                    let table = tables.iter().find(|(l, ..)| l.path == leaf.path);
                    let after =
                        table.map_or_else(|| digest_of(&leaf.read), |(_, b, _)| digest_of(b));
                    let rel = leaf.path.strip_prefix(folder).unwrap_or(&leaf.path);
                    (rel.to_path_buf(), (digest_of(&leaf.read), after))
                }
                None => (
                    PathBuf::from(REGISTRY),
                    (digest_of(&book.read.bytes), digest_of(&bytes)),
                ),
            };
            match saving.files.iter_mut().find(|(p, _)| *p == file) {
                Some((_, names)) => names.push(change.name.clone()),
                None => {
                    saving.files.push((file, vec![change.name.clone()]));
                    saving.digests.push(digests);
                }
            }
        }
        let saved = self.save(
            host,
            &book,
            &made,
            &saving,
            &tables,
            registry_too.then_some((&bytes[..], &path, &next)),
        );
        let saved = match saved {
            // Part of it was renamed, and its record kept: nothing is undone.
            Err((e, true)) => return Err(e),
            Err((e, false)) => Err(e),
            Ok(()) => Ok(()),
        };
        if saved.is_err() {
            // Back to where it was: the history first, so a kill at any point leaves no record
            // of a change that never happened. While the history still holds the request,
            // `saving.json` stays, and the next start settles it from the files themselves.
            let cut = self.cut(host, book.past.good);
            let _ = fs::remove_file(&next);
            for (_, _, next) in &tables {
                let _ = fs::remove_file(next);
            }
            run_hook(&AFTER_UNPREPARE);
            if cut.is_ok() {
                let _ = fs::remove_file(self.state_path(host, SAVING));
            }
        }
        saved?;
        // It has happened: at worst the next read checks the registry again.
        let _ = self.keep(
            host,
            Checked {
                bytes: Arc::new(bytes),
                value: book.registry,
                registry: Arc::new(registry),
            },
        );
        Ok(made)
    }

    /// Prepare every file, record the request, see that nothing was edited meanwhile, and rename
    /// the tables and then the registry into place.
    fn save(
        &self,
        host: &str,
        book: &Book,
        made: &[Change],
        saving: &Saving,
        tables: &[(&Leaf, Vec<u8>, PathBuf)],
        registry: Option<(&[u8], &Path, &Path)>,
    ) -> Result<(), (Error, bool)> {
        fn whole<T>(r: Result<T, Error>) -> Result<T, (Error, bool)> {
            r.map_err(|e| (e, false))
        }
        let mut files: Vec<Prepared<'_>> = tables
            .iter()
            .map(|(leaf, bytes, next)| {
                (
                    &bytes[..],
                    leaf.path.as_path(),
                    next.as_path(),
                    &leaf.read[..],
                    "a table",
                )
            })
            .collect();
        if let Some((bytes, path, next)) = registry {
            files.push((bytes, path, next, &book.read.bytes[..], "the registry file"));
        }
        for (bytes, path, next, ..) in &files {
            whole(write_synced(next, bytes))?;
            // A file kept from other users of the machine stays kept from them.
            let kept = fs::metadata(path)
                .map_err(|e| (io(path, e), false))?
                .permissions();
            fs::set_permissions(next, kept).map_err(|e| (io(next, e), false))?;
        }
        let manifest = self.state_path(host, SAVING);
        let list =
            serde_json::to_vec(saving).map_err(|e| (Error::Endpoint(e.to_string()), false))?;
        whole(write_synced(&manifest, &list))?;
        whole(self.record(host, book.past.good, made))?;
        if let Some(then) = BEFORE_COMPARE.with(|b| b.borrow_mut().take()) {
            then();
        }
        // The registry is read again even when only a table changes: its table could be another.
        let unchanged =
            |path: &Path, read: &[u8]| fs::read(path).map_err(|e| io(path, e)).map(|b| b == read);
        let registry_path = whole(self.registry_file(host))?;
        if !whole(unchanged(&registry_path, &book.read.bytes))? {
            return Err((edited("the registry file"), false));
        }
        for (_, path, _, read, what) in &files {
            if !whole(unchanged(path, read))? {
                return Err((edited(what), false));
            }
        }
        let mut done: Vec<PathBuf> = Vec::new();
        for (n, (_, path, next, read, what)) in files.iter().enumerate() {
            run_before_rename(n);
            // Compared again just before its own rename: an edit by hand made while the save
            // renames its other files is a rename that failed, and is never overwritten. A
            // window of microseconds, between this read and the rename, stays.
            let failed = match fs::read(path) {
                Ok(now) if now == *read => rename_file(next, path, n).err().map(|e| {
                    let shown = format!("{what} could not be replaced ({e})");
                    (io(path, e), shown)
                }),
                Ok(_) => Some((edited(what), format!("{what} was edited meanwhile"))),
                Err(e) => {
                    let shown = format!("{what} could not be read ({e})");
                    Some((io(path, e), shown))
                }
            };
            if let Some((e, shown)) = failed {
                if done.is_empty() {
                    return Err((e, false));
                }
                // Part way: what was renamed has happened and keeps its record, and the rest
                // did not, which the record says. The history first: a prepared copy that is
                // gone is how recovery knows its file was renamed. If the history cannot be
                // corrected, all of it stays for the next start.
                let settled = self.settle(host, book.past.good, made, saving, &done);
                run_hook(&BEFORE_UNPREPARE);
                if settled.is_ok() {
                    for (_, _, next, ..) in &files[n..] {
                        let _ = fs::remove_file(next);
                    }
                    run_hook(&AFTER_UNPREPARE);
                    let _ = fs::remove_file(&manifest);
                }
                let lost: Vec<&str> = saving
                    .files
                    .iter()
                    .filter(|(p, _)| !done.contains(&self.located(host, p)))
                    .flat_map(|(_, names)| names.iter().map(String::as_str))
                    .collect();
                settled.map_err(|e| (e, true))?;
                return Err((
                    Error::Endpoint(format!(
                        "only part of this request was saved: {shown}, so {} did not change. The \
                         history says which did",
                        lost.join(", ")
                    )),
                    true,
                ));
            }
            done.push(path.to_path_buf());
            // Renamed: from here it has happened, and a folder that cannot be synced is only
            // slower to reach the disk.
            let _ = sync_dir(path.parent().unwrap_or(Path::new(".")));
        }
        let _ = fs::remove_file(&manifest);
        Ok(())
    }

    /// Write `made` after the `good` bytes of the history, over anything a failed write left.
    fn record(&self, host: &str, good: u64, made: &[Change]) -> Result<(), Error> {
        let path = self.state_path(host, "change.jsonl");
        let new = !path.exists();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
        }
        let mut lines = Vec::new();
        for change in made {
            serde_json::to_writer(&mut lines, change)
                .map_err(|e| Error::Endpoint(e.to_string()))?;
            lines.push(b'\n');
        }
        let length = fs::metadata(&path).map_or(0, |m| m.len());
        if length > good {
            // Rewritten beside itself, synced and renamed: a kill at any point leaves the old
            // history or the new one whole, and never a history cut short of its kept lines.
            let mut bytes = fs::read(&path).map_err(|e| io(&path, e))?;
            bytes.truncate(usize::try_from(good).unwrap_or(usize::MAX));
            bytes.extend_from_slice(&lines);
            let next = path.with_extension("jsonl.tmp");
            write_synced(&next, &bytes)?;
            if STOP_RECORD.with(|f| f.replace(false)) {
                return Err(Error::Endpoint(
                    "stopped before the history's rename".into(),
                ));
            }
            fs::rename(&next, &path).map_err(|e| io(&path, e))?;
            return sync_dir(path.parent().unwrap_or(Path::new(".")));
        }
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| io(&path, e))?;
        file.set_len(good)
            .and_then(|()| file.seek(SeekFrom::Start(good)))
            .and_then(|_| file.write_all(&lines))
            .and_then(|()| file.sync_all())
            .map_err(|e| io(&path, e))?;
        match path.parent() {
            Some(dir) if new => sync_dir(dir),
            _ => Ok(()),
        }
    }
}

fn edited(what: &str) -> Error {
    Error::Conflict(format!(
        "{what} was edited while this was being saved, so nothing was changed. Look again"
    ))
}

fn digest_of(bytes: &[u8]) -> String {
    let id = Representation::new(ReprType::new("application/json"), bytes).content_id();
    let text = id.to_string();
    text[text.len() - 12..].to_string()
}

fn sync_dir(dir: &Path) -> Result<(), Error> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| io(dir, e))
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
    fs::rename(&next, path).map_err(|e| io(path, e))?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}

//! Copy the files the registry names, never the contents of a directory.
use std::collections::{btree_map::Entry, BTreeMap};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use ikigai_core::Error;
use ikigai_name::git::store_file;
use ikigai_name::registry::{Limits, Namespace, Registry, Strategy};
use rustix::fs::{openat, Mode, OFlags};

use super::{misspelled, poisoned, table_file, Domain, Past, Store, REGISTRY};

/// Open each component relative to the directory already opened. A link swapped
/// in during the walk cannot redirect a read outside this domain.
fn read(root: &Path, relative: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut file = File::open(root)?;
    let mut parts = relative.iter().peekable();
    while let Some(part) = parts.next() {
        let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        if parts.peek().is_some() {
            flags |= OFlags::DIRECTORY;
        }
        file = openat(&file, part, flags, Mode::empty())?.into();
    }
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || misspelled(root, relative).is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

/// Read a shared file once, but enforce each referencing namespace's limits
/// and table rules, including any recovery key restrictions.
fn include_namespace(
    root: &Path,
    host: &str,
    ns: &Namespace,
    limits: &Limits,
    files: &mut BTreeMap<PathBuf, Vec<u8>>,
) -> Result<(), Error> {
    let site = Path::new("domain").join(host);
    let mut include = |iri: &str, kind: &str, limit: usize, optional: bool| {
        let refused = || {
            Error::Endpoint(format!(
                "The {kind} {iri:?} for {:?} could not be read. \
                 Check the file in {host} and try the export again.",
                ns.prefix
            ))
        };
        let path = table_file(iri)
            .filter(|p| !p.starts_with("seen"))
            .ok_or_else(refused)?;
        let bytes = match files.entry(site.join(path)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => match read(root, entry.key(), limit) {
                Ok(bytes) => entry.insert(bytes),
                Err(e) if optional && e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(_) => return Err(refused()),
            },
        };
        if bytes.len() > limit {
            return Err(refused());
        }
        if matches!(ns.strategy, Strategy::Redirect { .. }) {
            ikigai_name::table::check(ns, bytes, limit).map_err(|_| refused())?;
        }
        Ok(())
    };
    let ceiling = limits.max_document_bytes;
    if let Some(repo) = &ns.repository {
        // The standalone server reads the last accepted copy. Its status
        // can withdraw a hosted copy even when the document remains.
        let file = |kind| store_file(&format!("{kind}:{}", ns.prefix)).expect("a checked prefix");
        include(&file("document"), "document", ceiling, false)?;
        include(&file("status"), "status file", usize::MAX, true)?;
        include(&repo.shape, "shape", usize::MAX, false)?;
    } else {
        match &ns.strategy {
            Strategy::Redirect {
                table: Some(iri), ..
            } => include(iri, "table", limits.max_table_bytes, false)?,
            Strategy::Hosted { source: iri, .. } | Strategy::Mirror { origin: iri } => {
                include(iri, "document", ceiling, false)?
            }
            _ => {}
        }
    }

    Ok(())
}

fn pack(files: BTreeMap<PathBuf, Vec<u8>>) -> io::Result<Vec<u8>> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o600);
        header.set_mtime(0);
        header.set_size(bytes.len() as u64);
        tar.append_data(&mut header, path, bytes.as_slice())?;
    }
    tar.into_inner()
}

impl Store {
    /// The caller has checked the canonical host and its read grant. Hold the
    /// writer lock through the snapshot so a batch cannot straddle the export.
    pub(crate) fn archive(&self, host: &str) -> Result<Vec<u8>, Error> {
        let guard = self.writing.lock().map_err(|_| poisoned())?;
        let site = Path::new("domain").join(host);
        let state = Path::new("console").join(host);
        let registry_path = site.join(REGISTRY);
        let bytes = read(&self.root, &registry_path, usize::MAX).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => Error::NotFound(format!("no domain {host}")),
            _ => super::io(&registry_path, e),
        })?;
        let registry = Registry::from_json(&bytes).map_err(|e| super::io(&registry_path, e))?;
        let mut files = BTreeMap::from([(registry_path, bytes)]);
        for ns in &registry.namespaces {
            include_namespace(&self.root, host, ns, &registry.limits, &mut files)?;
        }
        // A domain set up by hand may have neither file yet. Use the same
        // no-follow reads here so a link cannot import another owner's history.
        let optional = |path: &Path| match read(&self.root, path, usize::MAX) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(super::io(path, e)),
        };
        let record = state.join("domain.json");
        let domain = match optional(&record)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| super::io(&record, e))?,
            None => Domain::manual(host),
        };
        let bytes = serde_json::to_vec_pretty(&domain).map_err(|e| super::io(&record, e))?;
        files.insert(record, bytes);
        // Only complete requests, just as on the history page.
        let log = state.join("change.jsonl");
        let past =
            Past::read(&optional(&log)?.unwrap_or_default()).map_err(|e| super::io(&log, e))?;
        let mut history = Vec::new();
        for change in past.changes {
            serde_json::to_writer(&mut history, &change).map_err(|e| super::io(&log, e))?;
            history.push(b'\n');
        }
        files.insert(log, history);
        drop(guard);
        pack(files).map_err(|e| super::io(&site, e))
    }
}

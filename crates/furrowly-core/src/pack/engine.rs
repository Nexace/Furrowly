//! Pack export, inspection and import on the engine.
//!
//! Export pages through the store and streams into a `PackWriter`. Import trusts nothing in the
//! file: it verifies the whole pack before the first write and never overwrites a document the
//! user fetched themselves.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::Connection;
use serde::Serialize;

use super::read::{read_documents, read_manifest};
use super::write::{PackMeta, PackWriter, WriteReport};
use super::{
    IMPORT_BATCH, PackDocument, PackError, PackManifest, PackPackage, ValidDocument,
    estimated_db_bytes,
};
use crate::chunk::chunk;
use crate::docs::{DocsError, PackageRef, PackageSpec};
use crate::engine::{Engine, EngineError, enforce_configured};
use crate::evict::EvictPolicy;
use crate::store::{DocSource, ExportFilter, NewDocument, PackRecord, Store};

/// Documents read per store lock while exporting.
const EXPORT_PAGE: usize = 500;
/// The manifest's limit on a package's `source`.
const MAX_SOURCE_CHARS: usize = 120;
/// Every package an import registers has a source starting with this.
const PACK_SOURCE_PREFIX: &str = "pack ";
/// Import writes a batch once its documents hold this many bytes of text, so a few huge
/// documents cannot pile up in memory (chunking copies each text again).
const IMPORT_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// What to export: the union of the packages, the URL prefixes and (with `all`) everything.
/// A package spec without a version selects every indexed version.
#[derive(Debug, Clone, Default)]
pub struct PackSelection {
    pub packages: Vec<PackageSpec>,
    pub url_prefixes: Vec<String>,
    pub all: bool,
}

/// A verified pack, as `inspect_pack` reports it.
#[derive(Debug, Clone, Serialize)]
pub struct PackInfo {
    pub manifest: PackManifest,
    pub pack_id: String,
    pub file_bytes: u64,
    pub estimated_db_bytes: u64,
}

/// What `import_pack` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    pub pack_id: String,
    pub name: String,
    pub pack_version: String,
    /// Documents written (new ones and replaced pack-sourced ones).
    pub imported: u64,
    /// Documents left alone: the index already holds a copy the user fetched, or they belong
    /// to a package the user indexed themselves.
    pub skipped_existing: u64,
    /// Packages registered or refreshed.
    pub packages: u64,
    /// The index is still over its storage budget after eviction.
    pub over_budget: bool,
}

impl Engine {
    /// Writes the selected documents to a new pack at `out`, which must not exist.
    pub async fn export_pack(
        &self,
        out: &Path,
        meta: PackMeta,
        sel: PackSelection,
    ) -> Result<WriteReport, EngineError> {
        if sel.packages.is_empty() && sel.url_prefixes.is_empty() && !sel.all {
            return Err(DocsError::InvalidSpec(
                "nothing selected: name a package, a URL prefix or all documents".into(),
            )
            .into());
        }
        let (store, out) = (Arc::clone(&self.store), out.to_owned());
        blocking(move || export(&store, &out, &meta, &sel)).await
    }

    /// Reads the whole pack and verifies it, changing nothing.
    pub async fn inspect_pack(&self, path: &Path) -> Result<PackInfo, EngineError> {
        let (path, now) = (path.to_owned(), self.clock.now());
        blocking(move || inspect(&path, now)).await
    }

    /// Imports a pack. The pack is verified end to end before anything is written, and a
    /// document the index already holds from another source is never overwritten.
    pub async fn import_pack(&self, path: &Path) -> Result<ImportReport, EngineError> {
        let (store, path) = (Arc::clone(&self.store), path.to_owned());
        let (budget, now) = (self.storage_budget(), self.clock.now());
        let policy = self.evict_policy();
        blocking(move || import(&store, &path, budget, policy, now)).await
    }
}

/// Runs blocking store and file work off the async threads.
async fn blocking<T, E>(f: impl FnOnce() -> Result<T, E> + Send + 'static) -> Result<T, EngineError>
where
    T: Send + 'static,
    E: Into<EngineError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| EngineError::Join(e.to_string()))?
        .map_err(Into::into)
}

fn lock(store: &Mutex<Store>) -> Result<MutexGuard<'_, Store>, PackError> {
    store
        .lock()
        .map_err(|_| PackError::Io("store lock poisoned".into()))
}

fn io_error(e: std::io::Error) -> PackError {
    PackError::Io(e.to_string())
}

fn export(
    store: &Mutex<Store>,
    out: &Path,
    meta: &PackMeta,
    sel: &PackSelection,
) -> Result<WriteReport, EngineError> {
    let filter = {
        let guard = lock(store)?;
        resolve(&guard, sel)?
    };
    let mut writer = PackWriter::create(out)?;
    let mut packages = Vec::new();
    let mut seen = HashSet::new();
    let mut after = 0;
    loop {
        // The lock is held for one page only, so searches keep running during a big export.
        let page = lock(store)?.export_page(&filter, after, EXPORT_PAGE)?;
        let Some(last) = page.last() else { break };
        after = last.id;
        for doc in page {
            let package = doc.package.as_ref();
            // A URL the pack would refuse aborts the export; `push` reports why.
            writer.push(&PackDocument {
                url: doc.url.to_string(),
                title: doc.title,
                markdown: doc.markdown,
                text: doc.text,
                fetched_at: doc.fetched_at,
                package: package.map(|row| row.package.clone()),
            })?;
            if let Some(row) = package
                && seen.insert(row.package.clone())
            {
                packages.push(PackPackage {
                    ecosystem: row.package.ecosystem,
                    name: row.package.name.clone(),
                    version: row.package.version.clone(),
                    // An imported package's source ("pack x@1: ...") can outgrow the limit.
                    source: row.source.chars().take(MAX_SOURCE_CHARS).collect(),
                });
            }
        }
    }
    Ok(writer.finish(meta, packages)?)
}

/// The store-side filter for a selection; a package that is not indexed is an error.
fn resolve(store: &Store, sel: &PackSelection) -> Result<ExportFilter, EngineError> {
    let mut package_ids = Vec::new();
    for spec in &sel.packages {
        let rows = match &spec.version {
            None => store.packages_named(spec.ecosystem, &spec.name)?,
            Some(version) => store
                .package_row(&PackageRef {
                    ecosystem: spec.ecosystem,
                    name: spec.name.clone(),
                    version: version.clone(),
                })?
                .into_iter()
                .collect(),
        };
        if rows.is_empty() {
            let at = spec
                .version
                .as_ref()
                .map_or(String::new(), |v| format!("@{v}"));
            return Err(DocsError::VersionNotFound(format!(
                "{}:{}{at} is not indexed",
                spec.ecosystem, spec.name
            ))
            .into());
        }
        package_ids.extend(rows.iter().map(|row| row.id));
    }
    package_ids.sort_unstable();
    package_ids.dedup();
    Ok(ExportFilter {
        package_ids,
        url_prefixes: sel.url_prefixes.clone(),
        all: sel.all,
    })
}

fn inspect(path: &Path, now: i64) -> Result<PackInfo, PackError> {
    let (manifest, pack_id) = read_manifest(path)?;
    read_documents(path, &manifest, now, &mut |_| Ok(()))?;
    Ok(PackInfo {
        estimated_db_bytes: estimated_db_bytes(&manifest),
        file_bytes: fs::metadata(path).map_err(io_error)?.len(),
        manifest,
        pack_id,
    })
}

#[derive(Default)]
struct Tally {
    imported: u64,
    skipped: u64,
    /// Stored ids of the imported documents, per package.
    ids: HashMap<PackageRef, Vec<i64>>,
    /// Manifest packages the user already indexed themselves; a pack never touches these.
    protected: HashSet<PackageRef>,
}

fn package_key(p: &PackPackage) -> PackageRef {
    PackageRef {
        ecosystem: p.ecosystem,
        name: p.name.clone(),
        version: p.version.clone(),
    }
}

/// The package has documents indexed by something other than a pack (docs.rs, npm, a crawl).
/// A pack may not rewrite its source or add documents to it.
fn locally_indexed(conn: &Connection, key: &PackageRef) -> Result<bool, PackError> {
    Ok(Store::package_row_in(conn, key)?
        .is_some_and(|row| !row.source.starts_with(PACK_SOURCE_PREFIX)))
}

fn batch_full(documents: usize, bytes: usize) -> bool {
    documents >= IMPORT_BATCH || bytes >= IMPORT_BATCH_BYTES
}

fn import(
    store: &Mutex<Store>,
    path: &Path,
    budget: u64,
    policy: EvictPolicy,
    now: i64,
) -> Result<ImportReport, PackError> {
    let (manifest, pack_id) = read_manifest(path)?;

    let needed = estimated_db_bytes(&manifest);
    let db_bytes = lock(store)?.status(budget)?.index_bytes();
    if db_bytes.saturating_add(needed) > budget {
        return Err(PackError::OverBudget {
            needed,
            available: budget.saturating_sub(db_bytes),
            budget,
        });
    }

    // Pass 1: `read_documents` checks the count, size and hash only after the last line, so
    // the whole pack must verify before pass 2 writes anything.
    read_documents(path, &manifest, now, &mut |_| Ok(()))?;

    // Pass 2 validates every line again as it writes. If the file was swapped between the
    // passes, the final checks fail the import with `Integrity` and the transaction rolls back.
    // Documents, package links and the pack record commit together or not at all, so an I/O
    // error or a full disk in a later batch cannot leave partial pack documents searchable.
    let mut store = lock(store)?;
    let (imported, skipped_existing, packages) =
        store.write_transaction::<_, PackError>(|conn| {
            let mut tally = Tally::default();
            for p in &manifest.packages {
                let key = package_key(p);
                if locally_indexed(conn, &key)? {
                    tally.protected.insert(key);
                }
            }
            let mut batch = Vec::with_capacity(IMPORT_BATCH);
            let mut batch_bytes = 0;
            read_documents(path, &manifest, now, &mut |doc| {
                batch_bytes += doc.markdown.len() + doc.text.len();
                batch.push(doc);
                if batch_full(batch.len(), batch_bytes) {
                    write_batch(conn, &mut batch, &mut tally)?;
                    batch_bytes = 0;
                }
                Ok(())
            })?;
            write_batch(conn, &mut batch, &mut tally)?;

            let mut packages = 0;
            for p in &manifest.packages {
                let key = package_key(p);
                // A package with nothing imported (every document was the user's own) stays
                // as it is.
                let Some(ids) = tally.ids.get(&key) else {
                    continue;
                };
                // Checked again: the user may have indexed the package while the pack was read.
                if locally_indexed(conn, &key)? {
                    continue;
                }
                let source = format!(
                    "{PACK_SOURCE_PREFIX}{}@{}: {}",
                    manifest.name, manifest.pack_version, p.source
                );
                let id = Store::upsert_package_in(conn, &key, &source, "")?;
                Store::link_docs_in(conn, id, ids)?;
                packages += 1;
            }
            Store::record_pack_in(
                conn,
                &PackRecord {
                    name: manifest.name.clone(),
                    pack_version: manifest.pack_version.clone(),
                    pack_id: pack_id.clone(),
                    title: manifest.title.clone(),
                    author: manifest.author.clone(),
                    license: manifest.license.clone(),
                    created_at: manifest.created_at,
                    documents: tally.imported,
                },
            )?;
            Ok((tally.imported, tally.skipped, packages))
        })?;
    let over_budget = enforce_configured(&mut store, budget, policy, now)?.over_budget;
    Ok(ImportReport {
        pack_id,
        name: manifest.name,
        pack_version: manifest.pack_version,
        imported,
        skipped_existing,
        packages,
        over_budget,
    })
}

/// Stores one batch inside the import transaction. A document the index holds from any
/// source other than a pack is skipped untouched: `upsert_batch_in` would replace its content.
fn write_batch(
    conn: &Connection,
    batch: &mut Vec<ValidDocument>,
    tally: &mut Tally,
) -> Result<(), PackError> {
    if batch.is_empty() {
        return Ok(());
    }
    let mut prepared: Vec<(NewDocument, Option<PackageRef>)> = Vec::with_capacity(batch.len());
    for doc in batch.drain(..) {
        // The user's own package: none of the pack's documents for it are stored.
        if doc
            .package
            .as_ref()
            .is_some_and(|p| tally.protected.contains(p))
        {
            tally.skipped += 1;
            continue;
        }
        let new = NewDocument {
            passages: chunk(&doc.text),
            url: doc.url,
            title: doc.title,
            markdown: doc.markdown,
            text: doc.text,
            fetched_at: doc.fetched_at,
            source: DocSource::Pack,
        };
        prepared.push((new, doc.package));
    }
    let (mut docs, mut packages) = (Vec::new(), Vec::new());
    for (doc, package) in prepared {
        match Store::source_of_in(conn, &doc.url)? {
            Some(source) if source != DocSource::Pack => tally.skipped += 1,
            _ => {
                docs.push(doc);
                packages.push(package);
            }
        }
    }
    let ids = Store::upsert_batch_in(conn, &docs)?;
    tally.imported += ids.len() as u64;
    for (package, id) in packages.into_iter().zip(ids) {
        if let Some(package) = package {
            tally.ids.entry(package).or_default().push(id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_flush_on_count_or_bytes() {
        assert!(!batch_full(0, 0));
        assert!(!batch_full(IMPORT_BATCH - 1, IMPORT_BATCH_BYTES - 1));
        assert!(batch_full(IMPORT_BATCH, 0));
        assert!(batch_full(1, IMPORT_BATCH_BYTES));
        assert!(batch_full(1, usize::MAX));
    }
}

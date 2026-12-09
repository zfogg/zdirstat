use crate::{
    index::{IndexedEntry, Read, Revision},
    query::{self, Source},
    snapshot::{EntryId, EntryKind, Snapshot},
};
use serde::{Deserialize, Serialize};
use std::{
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopedSearchRequest {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub browse_id: EntryId,
    pub watermark: Revision,
    pub query: query::Query,
    pub cursor: Option<String>,
    pub limit: u32,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ScopedSearchHit {
    pub hit: query::Hit,
    /// The hit followed by its parents up to and including the browse directory.
    pub ancestry: Vec<IndexedEntry>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ScopedSearchPage {
    pub revision: Revision,
    #[serde(with = "super::codec::time")]
    pub reference_at: SystemTime,
    pub hits: Vec<ScopedSearchHit>,
    pub next: Option<String>,
}
struct ScopedSource<'a> {
    read: &'a Read,
    root: &'a Path,
}
impl Source for ScopedSource<'_> {
    fn revision(&self) -> Revision {
        self.read.watermark()
    }
    fn roots(&self) -> Result<Vec<PathBuf>, query::Error> {
        Ok(vec![self.root.to_path_buf()])
    }
    fn reference(&self, root: &Path) -> Result<SystemTime, query::Error> {
        Source::reference(self.read, root)
    }
    fn entries(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, query::Error> {
        Source::entries(self.read, root, after, limit)
    }
    fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, query::Error> {
        Source::snapshot(self.read, root)
    }
    fn orders_by_native_path(&self) -> bool {
        true
    }
    fn visit(
        &self,
        root: &Path,
        scope: Option<&Path>,
        start: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, query::Error>,
    ) -> Result<bool, query::Error> {
        Source::visit(self.read, root, scope, start, cancel, visit)
    }
}
pub(crate) fn search(
    read: &Read,
    mut request: ScopedSearchRequest,
    cancel: &dyn Fn() -> bool,
) -> Result<Option<ScopedSearchPage>, query::Error> {
    let Some(directory) = read
        .entry(&request.root, request.browse_id)?
        .filter(|row| row.entry.kind == EntryKind::Directory)
    else {
        return Ok(None);
    };
    if request.query.filters.category.is_some() {
        return Err(query::Error::Invalid(
            "candidate categories are unavailable for scoped search",
        ));
    }
    // The browse ID is authoritative; do not accept a caller-provided scope override.
    if request.query.scope.is_some() {
        return Err(query::Error::Invalid("scope is determined by browse_id"));
    }
    request.query.scope = Some(directory.entry.path);
    let page = query::page(
        &ScopedSource {
            read,
            root: &request.root,
        },
        &request.query,
        request.limit,
        request.cursor.as_deref(),
        cancel,
    )?;
    let mut hits = Vec::with_capacity(page.hits.len());
    for hit in page.hits {
        if cancel() {
            return Err(query::Error::Cancelled);
        }
        let mut ancestry = read.ancestry(&request.root, hit.indexed.entry.id)?;
        let end = ancestry
            .iter()
            .position(|entry| entry.entry.id == request.browse_id)
            .ok_or(query::Error::MissingEntry)?;
        ancestry.truncate(end + 1);
        hits.push(ScopedSearchHit { hit, ancestry });
    }
    Ok(Some(ScopedSearchPage {
        revision: page.revision,
        reference_at: page.reference_at,
        hits,
        next: page.next,
    }))
}

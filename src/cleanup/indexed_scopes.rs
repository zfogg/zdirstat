//! Normalize overlapping staged source roots without collecting their marks.

use std::{io, path::Path};

use crate::{
    api::{Client, Query, QueryRequest},
    index::Revision,
    snapshot::{Entry, EntryKind},
};

use super::{IndexedEvidenceError, IndexedMarkWithReasons, IndexedMarks};

/// A frozen mark store with the exact indexed source identity it came from.
pub struct IndexedScopeMarks {
    pub root: Entry,
    pub marks: IndexedMarks,
}

fn same_root(left: &Entry, right: &Entry, allow_stale: bool) -> bool {
    left.id == right.id
        && left.path == right.path
        && left.parent.is_none()
        && right.parent.is_none()
        && left.kind == EntryKind::Directory
        && right.kind == EntryKind::Directory
        && left.object.is_some()
        && left.object == right.object
        && left.created_at == right.created_at
        && (allow_stale || (!left.stale && !right.stale))
}

async fn by_path(
    client: &Client,
    root: &Path,
    path: &Path,
    revision: Revision,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Entry, IndexedEvidenceError> {
    if *cancel.borrow() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cleanup review cancelled").into());
    }
    let request = QueryRequest {
        root: root.to_owned(),
        watermark: Some(revision),
        query: Query::ByPath {
            path: path.to_owned(),
        },
    };
    let query = client.query(&request);
    let result = tokio::select! {
        biased;
        _ = cancel.changed() => return Err(io::Error::new(io::ErrorKind::Interrupted, "cleanup review cancelled").into()),
        result = query => result?,
    };
    if result.watermark != revision || result.next.is_some() || result.entries.len() != 1 {
        return Err(io::Error::other("indexed scope changed or is incomplete").into());
    }
    Ok(result.entries.into_iter().next().expect("one entry").entry)
}

/// Rebind marks from nested configured roots to the outer selected source root.
/// All reads are revision-pinned and each native identity is checked again;
/// stores and page sizes stay bounded independently of the number of marks.
pub async fn normalize_indexed_scopes(
    directory: &Path,
    client: &Client,
    scopes: Vec<IndexedScopeMarks>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Vec<IndexedScopeMarks>, IndexedEvidenceError> {
    normalize_indexed_scopes_inner(directory, client, scopes, cancel, false).await
}

/// Summary-only normalization retains stale indexed observations as partial.
pub(crate) async fn normalize_indexed_scopes_for_summary(
    directory: &Path,
    client: &Client,
    scopes: Vec<IndexedScopeMarks>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Vec<IndexedScopeMarks>, IndexedEvidenceError> {
    normalize_indexed_scopes_inner(directory, client, scopes, cancel, true).await
}

async fn normalize_indexed_scopes_inner(
    directory: &Path,
    client: &Client,
    scopes: Vec<IndexedScopeMarks>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    allow_stale: bool,
) -> Result<Vec<IndexedScopeMarks>, IndexedEvidenceError> {
    let revision = scopes
        .first()
        .ok_or_else(|| io::Error::other("no indexed scopes"))?
        .marks
        .watermark();
    for scope in &scopes {
        if scope.marks.watermark() != revision
            || scope.marks.root() != scope.root.path
            || scope.marks.is_empty()
        {
            return Err(io::Error::other("indexed scope is incomplete").into());
        }
        let current = by_path(client, &scope.root.path, &scope.root.path, revision, cancel).await?;
        if !same_root(&scope.root, &current, allow_stale) {
            return Err(io::Error::other("indexed source root changed").into());
        }
    }
    let mut outer: Vec<Entry> = Vec::new();
    for scope in &scopes {
        if scopes.iter().any(|other| {
            other.root.path != scope.root.path && scope.root.path.starts_with(&other.root.path)
        }) {
            continue;
        }
        if !outer.iter().any(|root| root.path == scope.root.path) {
            outer.push(scope.root.clone());
        }
    }
    outer.sort_by(|left, right| left.path.cmp(&right.path));
    let mut normalized = outer
        .into_iter()
        .map(|root| {
            Ok(IndexedScopeMarks {
                marks: IndexedMarks::new(directory, &root.path, revision)?,
                root,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    for scope in scopes {
        let target = normalized
            .iter_mut()
            .find(|outer| scope.root.path.starts_with(&outer.root.path))
            .ok_or_else(|| io::Error::other("indexed source root is unavailable"))?;
        let mut offset = 0;
        loop {
            if *cancel.borrow() {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "cleanup review cancelled").into(),
                );
            }
            let page = scope.marks.page(offset, 128)?;
            if page.is_empty() {
                break;
            }
            let mut batch = Vec::with_capacity(page.len());
            for mark in &page {
                let entry =
                    by_path(client, &target.root.path, &mark.path, revision, cancel).await?;
                if entry.path != mark.path
                    || entry.object.is_none()
                    || entry.object != mark.object
                    || entry.kind != mark.kind
                    || entry.created_at != mark.created
                    || (entry.stale && !allow_stale)
                {
                    return Err(io::Error::other("indexed mark identity changed").into());
                }
                batch.push(IndexedMarkWithReasons {
                    mark: mark.clone(),
                    reasons: scope.marks.reasons(&mark.path)?,
                });
            }
            target
                .marks
                .append_with_reasons(&target.root.path, revision, &batch)?;
            for mark in &page {
                if let Some(order) = scope.marks.review_order(&mark.path)? {
                    target.marks.set_review_order(&mark.path, order)?;
                }
            }
            offset += page.len() as u64;
        }
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{Api, ListenerConfig, Refresh, RefreshReply},
        index::{Index, selection::SelectionMark},
    };
    use std::{fs, ops::ControlFlow, path::PathBuf, sync::Arc};

    struct FixtureRefresh(Vec<PathBuf>);
    impl Refresh for FixtureRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            self.0.clone()
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    #[tokio::test]
    async fn overlapping_sources_share_one_bounded_union_and_reasons() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        let inner = outer.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("file"), b"disposable").unwrap();
        let outer = fs::canonicalize(outer).unwrap();
        let inner = fs::canonicalize(inner).unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = [&outer, &inner]
            .into_iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let mut scopes = Vec::new();
        for (root, reason) in [(&outer, "outer reason"), (&inner, "inner reason")] {
            let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
            let entry = read
                .by_path(root, &inner.join("file"))
                .unwrap()
                .unwrap()
                .entry;
            let mut marks = IndexedMarks::new(temp.path(), root, revision).unwrap();
            marks
                .append_with_reasons(
                    root,
                    revision,
                    &[IndexedMarkWithReasons {
                        mark: SelectionMark {
                            path: entry.path,
                            object: entry.object,
                            kind: entry.kind,
                            created: entry.created_at,
                        },
                        reasons: vec![reason.into()],
                    }],
                )
                .unwrap();
            marks
                .set_review_order(
                    &inner.join("file"),
                    if reason == "outer reason" { 11 } else { 3 },
                )
                .unwrap();
            scopes.push(IndexedScopeMarks {
                root: root_entry,
                marks,
            });
        }
        drop(read);
        let api = Api::new(
            index,
            Arc::new(FixtureRefresh(vec![outer.clone(), inner.clone()])),
        )
        .unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let (_send, mut cancel) = tokio::sync::watch::channel(false);
        let normalized = normalize_indexed_scopes(temp.path(), &client, scopes, &mut cancel)
            .await
            .unwrap();
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0].root.path, outer);
        assert_eq!(normalized[0].marks.len(), 1);
        assert_eq!(
            normalized[0]
                .marks
                .review_order(&inner.join("file"))
                .unwrap(),
            Some(3)
        );
        assert_eq!(
            normalized[0].marks.reasons(&inner.join("file")).unwrap(),
            vec!["inner reason", "outer reason"]
        );
        assert!(inner.join("file").exists());
        server.abort();
    }
}

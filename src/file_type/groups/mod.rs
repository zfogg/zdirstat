use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    path::PathBuf,
    time::SystemTime,
};

mod ranked;
mod remote;
pub(crate) use ranked::capture_proven_type_scope;
pub use ranked::{
    CapturedIndexedMarks, IndexedCaptureRequest, IndexedCaptureScope, RankedTypeEvent,
    RankedTypeMarks, RankedTypeOutcome, RankedTypeRequest, RankedTypeSession, RankedTypeWindow,
    RankedTypeWorker, ResolvedIndexedRankedReview, ResolvedRankedReview,
};
pub use remote::{RemoteTypeError, RemoteTypeReview};

use super::{
    SuffixRules, TypeKey,
    metrics::{Dimensions, Source},
};
use crate::{
    accounting,
    index::Revision,
    map::{Glyphs, escape_label},
    snapshot::{
        ByteMetric, ByteSizes, Bytes, Coverage, Entry, EntryId, EntryKind, ObjectId, Snapshot,
    },
    telemetry::Outcome,
};

impl TypeKey {
    pub fn extension(&self) -> Option<&OsStr> {
        match self {
            Self::Extension(extension) => Some(extension),
            Self::NoExtension => None,
        }
    }

    pub fn label(&self, glyphs: Glyphs) -> Cow<'static, str> {
        match self.extension() {
            None => Cow::Borrowed("No extension"),
            Some(ext) => Cow::Owned(format!(".{}", escape_label(ext, glyphs))),
        }
    }

    /// An unambiguous extension hint from the pinned database. Compound
    /// extensions without an exact database mapping have no hint.
    pub fn mime_hint(&self) -> Option<&'static str> {
        let extension = self.extension()?.to_str()?;
        let guess = mime_guess2::from_ext(extension);
        let mut hints = guess.iter_raw();
        let hint = hints.next()?;
        hints.all(|other| other == hint).then_some(hint)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileIcon {
    File,
    Code,
    Text,
    Archive,
    Image,
    Audio,
    Video,
}

impl FileIcon {
    pub fn for_key(key: &TypeKey, mime: Option<&str>) -> Self {
        match key.extension().and_then(OsStr::to_str) {
            Some("c" | "c.j2" | "css" | "d.ts" | "js" | "j2" | "py" | "rs" | "ts") => Self::Code,
            Some("gz" | "tar" | "tar.gz" | "tar.bz2" | "tar.xz" | "tar.zst" | "zip" | "7z") => {
                Self::Archive
            }
            _ => match mime
                .and_then(|hint| hint.split_once('/'))
                .map(|(family, _)| family)
            {
                Some("image") => Self::Image,
                Some("audio") => Self::Audio,
                Some("video") => Self::Video,
                Some("text") => Self::Text,
                _ => Self::File,
            },
        }
    }

    pub fn glyph(self, nerd_font: bool) -> &'static str {
        match (self, nerd_font) {
            (Self::File, false) => "[F]",
            (Self::Code, false) => "[C]",
            (Self::Text, false) => "[T]",
            (Self::Archive, false) => "[Z]",
            (Self::Image, false) => "[I]",
            (Self::Audio, false) => "[A]",
            (Self::Video, false) => "[V]",
            (Self::File, true) => "\u{f15b}",
            (Self::Code, true) => "\u{f121}",
            (Self::Text, true) => "\u{f0f6}",
            (Self::Archive, true) => "\u{f1c6}",
            (Self::Image, true) => "\u{f03e}",
            (Self::Audio, true) => "\u{f001}",
            (Self::Video, true) => "\u{f03d}",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TypeSort {
    Type,
    Count,
    #[default]
    Size,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeScope {
    pub source: PathBuf,
    pub source_object: Option<ObjectId>,
    pub browse_path: PathBuf,
    pub browse_object: Option<ObjectId>,
    pub root: EntryId,
    pub revision: Option<Revision>,
    /// Local snapshots have no committed revision.
    pub reference_at: SystemTime,
    pub read_only: bool,
}

#[derive(Debug)]
pub struct FileTypeRow {
    pub key: TypeKey,
    pub files: usize,
    pub sizes: ByteSizes,
    pub mime_hint: Option<&'static str>,
    pub icon: FileIcon,
    members: Vec<EntryId>,
    directories: HashSet<EntryId>,
}

/// A breakdown over regular paths in one browse subtree at a fixed revision.
/// Leaf contributions use the same attribution as the map, including aliases
/// whose charge belongs to a different type or lies outside the browse root.
#[derive(Debug)]
pub struct FileTypeIndex {
    scope: TypeScope,
    coverage: Coverage,
    pub(crate) telemetry: Dimensions,
    groups: BTreeMap<TypeKey, FileTypeRow>,
    ranked_order: Option<Vec<TypeKey>>,
    entries: HashMap<EntryId, TypeKey>,
}

impl FileTypeIndex {
    pub fn new(snapshot: &Snapshot, root: EntryId, rules: SuffixRules) -> Option<Self> {
        Self::from_snapshot(snapshot, root, None, rules)
    }

    /// Use the committed revision supplied by the snapshot's original reader.
    pub fn from_snapshot(
        snapshot: &Snapshot,
        root: EntryId,
        revision: Option<Revision>,
        rules: SuffixRules,
    ) -> Option<Self> {
        let source = if snapshot.archive().is_some() {
            Source::Archive
        } else if revision.is_some() {
            Source::CommittedSnapshot
        } else {
            Source::Local
        };
        Self::build(snapshot, root, revision, source, |entry| {
            Some(rules.classify(&entry.path))
        })
    }

    pub(crate) fn build(
        snapshot: &Snapshot,
        root: EntryId,
        revision: Option<Revision>,
        source: Source,
        classify: impl FnMut(&Entry) -> Option<TypeKey>,
    ) -> Option<Self> {
        let telemetry = Dimensions {
            source,
            subtree: root != snapshot.root().id,
        };
        let operation = telemetry.operation("file_types.build");
        let index = Self::group(snapshot, root, revision, telemetry, classify);
        if let Some(operation) = operation {
            let outcome = if let Some(index) = &index {
                telemetry.built(index.groups.len(), index.entries.len());
                Outcome::Success
            } else {
                Outcome::Error
            };
            operation.finish(outcome);
        }
        index
    }

    fn group(
        snapshot: &Snapshot,
        root: EntryId,
        revision: Option<Revision>,
        telemetry: Dimensions,
        mut classify: impl FnMut(&Entry) -> Option<TypeKey>,
    ) -> Option<Self> {
        let directory = snapshot
            .entry(root)
            .filter(|entry| entry.kind == EntryKind::Directory)?;
        let mut index = Self {
            scope: TypeScope {
                source: snapshot.archive().map_or_else(
                    || snapshot.root().path.clone(),
                    |archive| archive.container().to_path_buf(),
                ),
                source_object: snapshot.root().object,
                browse_path: directory.path.clone(),
                browse_object: directory.object,
                root,
                revision,
                reference_at: snapshot.times().reference_at,
                read_only: snapshot.archive().is_some(),
            },
            coverage: directory.coverage,
            telemetry,
            groups: BTreeMap::new(),
            ranked_order: None,
            entries: HashMap::new(),
        };
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            for entry in snapshot.children(id) {
                match entry.kind {
                    EntryKind::Directory => pending.push(entry.id),
                    EntryKind::File => {
                        let key = classify(entry)?;
                        let row = index.groups.entry(key.clone()).or_insert_with(|| {
                            let mime_hint = key.mime_hint();
                            FileTypeRow {
                                icon: FileIcon::for_key(&key, mime_hint),
                                mime_hint,
                                key: key.clone(),
                                files: 0,
                                sizes: entry.subtree_bytes,
                                members: Vec::new(),
                                directories: HashSet::new(),
                            }
                        });
                        if row.files != 0 {
                            row.sizes = ByteSizes {
                                apparent: accounting::sum(
                                    row.sizes.apparent,
                                    entry.subtree_bytes.apparent,
                                ),
                                allocated: accounting::sum(
                                    row.sizes.allocated,
                                    entry.subtree_bytes.allocated,
                                ),
                            };
                        }
                        row.files += 1;
                        row.members.push(entry.id);
                        index.entries.insert(entry.id, key);
                        let mut parent = Some(id);
                        while let Some(ancestor) = parent {
                            if !row.directories.insert(ancestor) || ancestor == root {
                                break;
                            }
                            parent = snapshot.entry(ancestor).and_then(|entry| entry.parent);
                        }
                    }
                    _ => {}
                }
            }
        }
        for row in index.groups.values_mut() {
            row.members.sort_unstable();
            if index.coverage != Coverage::Complete {
                row.sizes = accounting::incomplete(row.sizes);
            }
        }
        Some(index)
    }

    pub fn scope(&self) -> &TypeScope {
        &self.scope
    }

    pub(crate) fn set_revision(&mut self, revision: Option<Revision>) {
        if !self.is_remote() {
            self.scope.revision = revision;
        }
    }

    pub fn coverage(&self) -> Coverage {
        self.coverage
    }

    pub fn key_for(&self, id: EntryId) -> Option<&TypeKey> {
        self.entries.get(&id)
    }

    pub fn row(&self, key: &TypeKey) -> Option<&FileTypeRow> {
        self.groups.get(key)
    }

    pub fn rows(&self, metric: ByteMetric, sort: TypeSort) -> Vec<&FileTypeRow> {
        if let Some(order) = &self.ranked_order {
            return order.iter().map(|key| &self.groups[key]).collect();
        }
        let mut rows: Vec<_> = self.groups.values().collect();
        match sort {
            TypeSort::Type => {}
            TypeSort::Count => rows.sort_by_key(|row| std::cmp::Reverse(row.files)),
            TypeSort::Size => {
                rows.sort_by_key(|row| std::cmp::Reverse(size_order(row.sizes.get(metric))))
            }
        }
        rows
    }

    pub fn members(&self, key: &TypeKey) -> &[EntryId] {
        self.row(key).map_or(&[], |row| row.members.as_slice())
    }

    /// Match a regular file or a directory tile that contains a member.
    pub fn contains(&self, key: &TypeKey, entry: EntryId) -> bool {
        self.key_for(entry) == Some(key)
            || self
                .row(key)
                .is_some_and(|row| row.directories.contains(&entry))
    }
}

fn size_order(bytes: Bytes) -> Option<(u64, bool)> {
    match bytes {
        Bytes::Known(value) => Some((value, true)),
        Bytes::Partial(value) => Some((value, false)),
        Bytes::Unknown => None,
    }
}

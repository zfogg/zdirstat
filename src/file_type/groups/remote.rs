use crate::{
    api::{self, Client, TypeMember, TypeMembers, TypeMembersRequest, TypeSummaryRequest},
    cleanup::{IndexedMarks, MAX_REASON_BYTES},
    index::{Revision, native_path_key},
    snapshot::Entry,
    telemetry::Outcome,
};

use super::*;

const PAGE_SIZE: u32 = 256;
const REMOTE_COHORT_LIMIT: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum RemoteTypeError {
    #[error("the indexed view changed while reading file types")]
    Changed,
    #[error("file types unavailable for this browse scope: more than {limit} file type groups")]
    CohortLimit { limit: usize },
    #[error("the indexed browse scope is incomplete or its identity is unavailable")]
    IncompleteScope,
    #[error("ranked type marks require a lookup at the displayed revision")]
    RankedLookupRequired,
    #[error("the ranked file type session expired or was closed")]
    SessionUnavailable,
    #[error("the file type rank request was superseded")]
    RankUnavailable,
    #[error("the remote file type response was incomplete or inconsistent")]
    Inconsistent,
    #[error("the indexed file type evidence could not be staged for review")]
    ReviewStorage(#[source] std::io::Error),
    #[error(transparent)]
    Api(api::Error),
}

impl From<api::Error> for RemoteTypeError {
    fn from(error: api::Error) -> Self {
        match &error {
            api::Error::Response {
                status: 409, code, ..
            } if code == "watermark_changed" => Self::Changed,
            api::Error::Response {
                status: 404, code, ..
            } if code == "missing_type_session" => Self::SessionUnavailable,
            api::Error::Response {
                status: 404, code, ..
            } if code == "missing_type_rank" => Self::RankUnavailable,
            _ => Self::Api(error),
        }
    }
}

/// Cohorts captured from the displayed remote summary at review open.
#[derive(Debug)]
pub struct RemoteTypeReview {
    pub(super) scope: TypeScope,
    pub(super) watermark: Revision,
    pub(super) counts: BTreeMap<TypeKey, usize>,
    pub(super) telemetry: Dimensions,
}

impl FileTypeIndex {
    /// Read all summary pages at a single watermark. These rows describe the
    /// whole scope, independently of the visible directory page. A scope over
    /// the cohort budget returns an error without creating a partial index.
    pub async fn fetch_remote(
        client: &Client,
        source: &Entry,
        browse: &Entry,
        watermark: Revision,
    ) -> Result<Self, RemoteTypeError> {
        let telemetry = Dimensions {
            source: Source::Remote,
            subtree: source.id != browse.id,
        };
        let operation = telemetry.operation("file_types.build");
        let result = Self::fetch_summary(client, source, browse, watermark, telemetry).await;
        if let Some(operation) = operation {
            if let Ok(index) = &result {
                telemetry.built(
                    index.groups.len(),
                    index
                        .groups
                        .values()
                        .fold(0usize, |total, row| total.saturating_add(row.files)),
                );
            }
            operation.finish(outcome(&result));
        }
        result
    }

    async fn fetch_summary(
        client: &Client,
        source: &Entry,
        browse: &Entry,
        watermark: Revision,
        telemetry: Dimensions,
    ) -> Result<Self, RemoteTypeError> {
        if source.kind != EntryKind::Directory
            || browse.kind != EntryKind::Directory
            || !browse.path.starts_with(&source.path)
            || (source.id == browse.id) != (source.path == browse.path)
            || (source.id == browse.id && source != browse)
        {
            return Err(RemoteTypeError::Inconsistent);
        }
        let mut request = TypeSummaryRequest {
            root: source.path.clone(),
            browse_id: browse.id,
            watermark,
            after: None,
            limit: PAGE_SIZE.min(REMOTE_COHORT_LIMIT as u32),
        };
        let mut groups = BTreeMap::new();
        let mut reference = None;
        let mut files = 0u64;
        let reference_at = loop {
            let page = client.type_summary(&request).await?;
            check_watermark(page.watermark, watermark)?;
            if &page.directory.entry != browse {
                return Err(RemoteTypeError::Inconsistent);
            }
            if reference.get_or_insert(page.reference_at) != &page.reference_at
                || page.cohorts.len() > request.limit as usize
                || page.next.as_ref().is_some_and(|cursor| {
                    page.cohorts.len() != request.limit as usize
                        || page.cohorts.last().is_none_or(|row| &row.key != cursor)
                })
            {
                return Err(RemoteTypeError::Inconsistent);
            }
            if page.next.is_some() && groups.len() + page.cohorts.len() == REMOTE_COHORT_LIMIT {
                return Err(RemoteTypeError::CohortLimit {
                    limit: REMOTE_COHORT_LIMIT,
                });
            }
            let mut previous = request.after;
            for cohort in page.cohorts {
                if previous.as_ref().is_some_and(|key| key >= &cohort.key) || cohort.files == 0 {
                    return Err(RemoteTypeError::Inconsistent);
                }
                previous = Some(cohort.key.clone());
                files = files
                    .checked_add(cohort.files)
                    .ok_or(RemoteTypeError::Inconsistent)?;
                let key = match cohort.key {
                    api::TypeKey::NoExtension => TypeKey::NoExtension,
                    api::TypeKey::Extension(suffix) => TypeKey::Extension(suffix),
                };
                let mime_hint = key.mime_hint();
                let row = FileTypeRow {
                    icon: FileIcon::for_key(&key, mime_hint),
                    mime_hint,
                    key: key.clone(),
                    files: usize::try_from(cohort.files)
                        .map_err(|_| RemoteTypeError::Inconsistent)?,
                    sizes: if cohort.coverage == Coverage::Complete {
                        cohort.bytes
                    } else {
                        accounting::incomplete(cohort.bytes)
                    },
                    members: Vec::new(),
                    directories: HashSet::new(),
                };
                groups.insert(key, row);
            }
            let Some(next) = page.next else {
                break page.reference_at;
            };
            request.after = Some(next);
            request.limit = (REMOTE_COHORT_LIMIT - groups.len()).min(PAGE_SIZE as usize) as u32;
        };
        if files != browse.descendants.files {
            return Err(RemoteTypeError::Inconsistent);
        }
        Ok(Self {
            scope: TypeScope {
                source: source.path.clone(),
                source_object: source.object,
                browse_path: browse.path.clone(),
                browse_object: browse.object,
                root: browse.id,
                revision: Some(watermark),
                reference_at,
                read_only: false,
            },
            coverage: if browse.stale && browse.coverage == Coverage::Complete {
                Coverage::Partial
            } else {
                browse.coverage
            },
            telemetry,
            groups,
            ranked_order: None,
            entries: HashMap::new(),
        })
    }

    /// Remote rows have full aggregate evidence; exact members are fetched on review.
    pub fn is_remote(&self) -> bool {
        matches!(self.telemetry.source, Source::Remote)
    }

    pub(crate) fn freeze_remote_review<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a TypeKey>,
    ) -> Result<Option<RemoteTypeReview>, RemoteTypeError> {
        if !self.is_remote() {
            return Ok(None);
        }
        if self.is_ranked() {
            return Err(RemoteTypeError::RankedLookupRequired);
        }
        let mut counts = BTreeMap::new();
        for key in keys {
            let Some(row) = self.row(key) else {
                return Err(RemoteTypeError::IncompleteScope);
            };
            counts.insert(key.clone(), row.files);
        }
        if counts.is_empty() {
            return Ok(None);
        }
        let scope = self.scope();
        if self.coverage != Coverage::Complete
            || scope.source_object.is_none()
            || scope.browse_object.is_none()
        {
            return Err(RemoteTypeError::IncompleteScope);
        }
        Ok(Some(RemoteTypeReview {
            watermark: scope.revision.ok_or(RemoteTypeError::IncompleteScope)?,
            scope: scope.clone(),
            counts,
            telemetry: self.telemetry,
        }))
    }
}

impl RemoteTypeReview {
    pub fn scope(&self) -> &TypeScope {
        &self.scope
    }

    /// Resolve every captured key at the displayed watermark. The result is
    /// returned only after all pages and the expected member counts validate.
    pub async fn resolve(&self, client: &Client) -> Result<Vec<TypeMember>, RemoteTypeError> {
        let mut entries = Vec::new();
        let mut ids = HashSet::new();
        self.resolve_pages(client, |page| {
            for member in page.entries {
                if !ids.insert(member.indexed.entry.id) {
                    return Err(RemoteTypeError::Inconsistent);
                }
                entries.push(member);
            }
            Ok(())
        })
        .await?;
        entries.sort_unstable_by_key(|member| member.indexed.entry.id);
        Ok(entries)
    }

    /// Transfer the private union into the resolver. The caller receives it
    /// only after every frozen key's complete membership has been verified.
    pub async fn resolve_into_indexed_marks(
        &self,
        client: &Client,
        mut marks: IndexedMarks,
    ) -> Result<IndexedMarks, RemoteTypeError> {
        marks
            .append(&self.scope.source, self.watermark, &[])
            .map_err(RemoteTypeError::ReviewStorage)?;
        self.resolve_pages(client, |page| {
            let reasons: Vec<_> = page
                .entries
                .iter()
                .map(|member| {
                    vec![type_reason(
                        &SuffixRules.classify(&member.indexed.entry.path),
                    )]
                })
                .collect();
            marks
                .append_type_members_with_reasons(&self.scope.source, &page, &reasons)
                .map_err(RemoteTypeError::ReviewStorage)
        })
        .await?;
        Ok(marks)
    }

    /// A sink may consume validated pages as they arrive. Its output must
    /// remain private until the final member count for every key is verified.
    async fn resolve_pages(
        &self,
        client: &Client,
        mut append: impl FnMut(TypeMembers) -> Result<(), RemoteTypeError>,
    ) -> Result<(), RemoteTypeError> {
        let operation = self.telemetry.operation("file_types.review");
        let result = self.fetch_members(client, &mut append).await;
        if let Some(operation) = operation {
            if let Ok(count) = &result {
                self.telemetry.review_targets(&operation, *count);
            }
            operation.finish(outcome(&result));
        }
        result.map(|_| ())
    }

    async fn fetch_members(
        &self,
        client: &Client,
        append: &mut impl FnMut(TypeMembers) -> Result<(), RemoteTypeError>,
    ) -> Result<usize, RemoteTypeError> {
        let keys: Vec<_> = self.counts.iter().collect();
        let mut total = 0usize;
        for batch in keys.chunks(api::MAX_QUERY_PAGE as usize) {
            let mut remaining: BTreeMap<_, _> =
                batch.iter().map(|&(key, count)| (key, *count)).collect();
            let mut request = TypeMembersRequest {
                root: self.scope.source.clone(),
                browse_id: self.scope.root,
                watermark: self.watermark,
                keys: batch.iter().map(|&(key, _)| wire_key(key)).collect(),
                after: None,
                limit: PAGE_SIZE,
            };
            loop {
                let page = client.type_members(&request).await?;
                check_watermark(page.watermark, self.watermark)?;
                if page.entries.len() > PAGE_SIZE as usize
                    || page.next.as_ref().is_some_and(|cursor| {
                        page.entries.len() != PAGE_SIZE as usize
                            || page
                                .entries
                                .last()
                                .is_none_or(|member| &member.indexed.entry.path != cursor)
                    })
                {
                    return Err(RemoteTypeError::Inconsistent);
                }
                // Keys are disjoint across batches, so a path cannot occur
                // in another batch after its native suffix is validated.
                let mut previous = request.after.as_deref().map(native_path_key);
                for member in &page.entries {
                    self.validate_member(member)?;
                    let entry = &member.indexed.entry;
                    let path_key = native_path_key(&entry.path);
                    if previous.as_ref().is_some_and(|cursor| *cursor >= path_key) {
                        return Err(RemoteTypeError::Inconsistent);
                    }
                    previous = Some(path_key);
                    let key = SuffixRules.classify(&entry.path);
                    let count = remaining
                        .get_mut(&key)
                        .ok_or(RemoteTypeError::Inconsistent)?;
                    *count = count.checked_sub(1).ok_or(RemoteTypeError::Inconsistent)?;
                }
                let next = page.next.clone();
                total = total
                    .checked_add(page.entries.len())
                    .ok_or(RemoteTypeError::Inconsistent)?;
                append(page)?;
                let Some(next) = next else {
                    break;
                };
                request.after = Some(next);
            }
            if remaining.values().any(|count| *count != 0) {
                return Err(RemoteTypeError::Inconsistent);
            }
        }
        Ok(total)
    }

    fn validate_member(&self, member: &TypeMember) -> Result<(), RemoteTypeError> {
        let entry = &member.indexed.entry;
        if entry.kind != EntryKind::File || member.ancestry.first() != Some(&member.indexed) {
            return Err(RemoteTypeError::Inconsistent);
        }
        let browse = member
            .ancestry
            .last()
            .ok_or(RemoteTypeError::Inconsistent)?;
        if browse.entry.kind != EntryKind::Directory
            || browse.entry.id != self.scope.root
            || browse.entry.path != self.scope.browse_path
            || browse.entry.object != self.scope.browse_object
            || !entry.path.starts_with(&self.scope.browse_path)
            || !member.ancestry.windows(2).all(|pair| {
                let child = &pair[0].entry;
                let parent = &pair[1].entry;
                parent.kind == EntryKind::Directory
                    && child.parent == Some(parent.id)
                    && child.path.parent() == Some(parent.path.as_path())
            })
        {
            return Err(RemoteTypeError::Inconsistent);
        }
        if entry.object.is_none()
            || member
                .ancestry
                .iter()
                .any(|item| item.entry.stale || item.entry.coverage != Coverage::Complete)
        {
            return Err(RemoteTypeError::IncompleteScope);
        }
        Ok(())
    }
}

fn type_reason(key: &TypeKey) -> String {
    // Valid text is escaped later by the terminal renderer. An extension
    // with invalid text needs a lossless display label to retain its bytes.
    let label = match key {
        TypeKey::Extension(extension) => extension.to_str().map_or_else(
            || key.label(Glyphs::Utf8).into_owned(),
            |extension| format!(".{extension}"),
        ),
        TypeKey::NoExtension => key.label(Glyphs::Utf8).into_owned(),
    };
    let reason = format!("Marked file type ({label})");
    if reason.len() <= MAX_REASON_BYTES {
        reason
    } else {
        "Marked file type".to_owned()
    }
}

pub(super) fn wire_key(key: &TypeKey) -> api::TypeKey {
    match key {
        TypeKey::NoExtension => api::TypeKey::NoExtension,
        TypeKey::Extension(suffix) => api::TypeKey::Extension(suffix.clone()),
    }
}

pub(super) fn check_watermark(actual: Revision, expected: Revision) -> Result<(), RemoteTypeError> {
    if actual == expected {
        Ok(())
    } else {
        Err(RemoteTypeError::Changed)
    }
}

fn outcome<T>(result: &Result<T, RemoteTypeError>) -> Outcome {
    if result.is_ok() {
        Outcome::Success
    } else {
        Outcome::Error
    }
}

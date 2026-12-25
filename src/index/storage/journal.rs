use super::{
    MAX_PAYLOAD_BYTES, NativePath, Record, Stamp, VERSION, charge_payload, check_page,
    schema_version,
};
use crate::index::{
    Commit, CompletedScan, CompletedSubtreeScan, EntryDelta, EntryId, Error, Read, Revision,
    RootDelta, ScanIssue,
    generated::{
        PageCommits, PageLegacyCommits, ReadChunkedCommitSize, ReadCommitChunk, ReadCommitSize,
        ReadLegacyCommitSize,
    },
    queries::ReadQuery,
};
use crate::operation_metrics::measured;
use crate::snapshot::SnapshotTimes;
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::index) struct Scan {
    times: [Stamp; 3],
    issues: Vec<(NativePath, String, String)>,
}

macro_rules! issue_kinds {
    ($name:expr; $($variant:ident),* $(,)?) => {
        match $name {
            $(stringify!($variant) => io::ErrorKind::$variant,)*
            _ => io::ErrorKind::Other,
        }
    };
}

impl Scan {
    pub fn reference(&self) -> Stamp {
        self.times[2]
    }

    pub fn new(times: SnapshotTimes, issues: &[ScanIssue]) -> Self {
        Self {
            times: [
                times.started_at.into(),
                times.finished_at.into(),
                times.reference_at.into(),
            ],
            issues: issues
                .iter()
                .map(|issue| {
                    (
                        NativePath::new(&issue.path),
                        format!("{:?}", issue.kind),
                        issue.message.clone(),
                    )
                })
                .collect(),
        }
    }

    pub(super) fn decode(self) -> Result<CompletedScan, Error> {
        let [started_at, finished_at, reference_at] = self.times;
        Ok(CompletedScan {
            times: SnapshotTimes {
                started_at: started_at.decode()?,
                finished_at: finished_at.decode()?,
                reference_at: reference_at.decode()?,
            },
            issues: self
                .issues
                .into_iter()
                .map(|(path, kind, message)| {
                    let kind = decode_issue_kind(&kind);
                    Ok(ScanIssue {
                        path: path.decode()?,
                        kind,
                        message,
                    })
                })
                .collect::<Result<_, Error>>()?,
        })
    }
}

pub(crate) fn decode_issue_kind(kind: &str) -> io::ErrorKind {
    issue_kinds!(kind;
                    NotFound, PermissionDenied, ConnectionRefused, ConnectionReset, HostUnreachable,
                    NetworkUnreachable, ConnectionAborted, NotConnected, AddrInUse, AddrNotAvailable,
                    NetworkDown, BrokenPipe, AlreadyExists, WouldBlock, NotADirectory, IsADirectory,
                    DirectoryNotEmpty, ReadOnlyFilesystem, StaleNetworkFileHandle, InvalidInput,
                    InvalidData, TimedOut, WriteZero, StorageFull, NotSeekable, QuotaExceeded,
                    FileTooLarge, ResourceBusy, ExecutableFileBusy, Deadlock, CrossesDevices,
                    TooManyLinks, InvalidFilename, ArgumentListTooLong, Interrupted, Unsupported,
                    UnexpectedEof, OutOfMemory,
    )
}

#[derive(Serialize, Deserialize)]
pub(in crate::index) struct JournalRoot {
    pub root: NativePath,
    pub upsert: Vec<Record>,
    pub removed: Vec<EntryId>,
    pub reference: Stamp,
    pub scan: Option<Scan>,
    pub subtree_scans: Vec<StoredSubtreeScan>,
}

pub(in crate::index) struct StagedJournalRoot {
    pub root: NativePath,
    pub upsert_count: usize,
    pub removed_count: usize,
    pub reference: Stamp,
    pub scan: Option<Scan>,
    pub subtree_scans: Vec<StoredSubtreeScan>,
}

#[derive(Deserialize)]
struct JournalRootV1 {
    root: NativePath,
    upsert: Vec<Record>,
    removed: Vec<EntryId>,
    reference: Stamp,
    scan: Option<Scan>,
}

fn journal(format: i64, bytes: &[u8]) -> Result<Vec<JournalRoot>, Error> {
    match format {
        1 => Ok(bincode::deserialize::<Vec<JournalRootV1>>(bytes)?
            .into_iter()
            .map(|old| JournalRoot {
                root: old.root,
                upsert: old.upsert,
                removed: old.removed,
                reference: old.reference,
                scan: old.scan,
                subtree_scans: Vec::new(),
            })
            .collect()),
        2 => Ok(bincode::deserialize(bytes)?),
        _ => Err(Error::Invalid("unsupported index journal format")),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::index) struct StoredSubtreeScan {
    pub entry: EntryId,
    pub path: NativePath,
    pub scan: Scan,
}

impl StoredSubtreeScan {
    pub(super) fn decode(self) -> Result<CompletedSubtreeScan, Error> {
        Ok(CompletedSubtreeScan {
            entry: self.entry,
            path: self.path.decode()?,
            scan: self.scan.decode()?,
        })
    }
}

pub(in crate::index) fn commit_record(
    revision: Revision,
    journal: Vec<JournalRoot>,
) -> Result<Commit, Error> {
    let roots = journal
        .into_iter()
        .map(|root| {
            let mut entries: Vec<_> = root.removed.into_iter().map(EntryDelta::Remove).collect();
            for entry in root.upsert {
                entries.push(EntryDelta::Upsert(Box::new(entry.indexed()?)));
            }
            Ok(RootDelta {
                root: root.root.decode()?,
                entries,
                reference_at: root.reference.decode()?,
                completed_scan: root.scan.map(Scan::decode).transpose()?,
                subtree_scans: root
                    .subtree_scans
                    .into_iter()
                    .map(StoredSubtreeScan::decode)
                    .collect::<Result<_, Error>>()?,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(Commit { revision, roots })
}

impl Read {
    pub(crate) fn semantic_decoder(
        &self,
        revision: Revision,
    ) -> Result<Option<crate::index::replay::SemanticDecoder<'_>>, Error> {
        if revision > self.watermark || schema_version(&self.connection)? < VERSION {
            return Ok(None);
        }
        let revision =
            i64::try_from(revision.0).map_err(|_| Error::Invalid("invalid journal revision"))?;
        let Some(size) = ReadChunkedCommitSize::builder()
            .revision(revision)
            .build()
            .optional(&self.connection)?
            .and_then(|row| row.payload_size)
        else {
            return Ok(None);
        };
        let size = usize::try_from(size).map_err(|_| Error::Invalid("invalid journal size"))?;
        Ok(Some(crate::index::replay::SemanticDecoder::new(
            &self.connection,
            revision,
            size,
        )))
    }

    /// Ordered global commits after a consumer watermark, bounded by this read's watermark.
    pub fn commits_after(&self, after: Revision, limit: u32) -> Result<Vec<Commit>, Error> {
        measured("sqlite.replay", || self.read_commits_after(after, limit))
    }

    fn read_commits_after(&self, after: Revision, limit: u32) -> Result<Vec<Commit>, Error> {
        check_page(limit)?;
        if after > self.watermark {
            return Err(Error::Invalid("consumer watermark is ahead of the index"));
        }
        let mut total = 0;
        if schema_version(&self.connection)? < VERSION {
            return PageLegacyCommits::builder()
                .after(after.0 as i64)
                .through(self.watermark.0 as i64)
                .limit(limit.into())
                .max_bytes(MAX_PAYLOAD_BYTES.into())
                .build()
                .map(&self.connection, |row| {
                    charge_payload("commit replay page", &mut total, row.size)?;
                    commit_record(
                        Revision(row.revision as u64),
                        journal(row.format, &row.data)?,
                    )
                });
        }
        PageCommits::builder()
            .after(after.0 as i64)
            .through(self.watermark.0 as i64)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .limit(limit.into())
            .build()
            .map(&self.connection, |row| {
                charge_payload("commit replay page", &mut total, row.size)?;
                commit_record(
                    Revision(row.revision as u64),
                    if row.format == 3 {
                        crate::index::replay::read(&self.connection, row.revision, row.size)?
                    } else {
                        journal(row.format, &row.data)?
                    },
                )
            })
    }

    pub(crate) fn commit_chunk(
        &self,
        revision: Revision,
        ordinal: u32,
    ) -> Result<Option<(u64, Vec<u8>)>, Error> {
        if revision > self.watermark || schema_version(&self.connection)? < VERSION {
            return Ok(None);
        }
        let Some(size) = ReadChunkedCommitSize::builder()
            .revision(revision.0 as i64)
            .build()
            .optional(&self.connection)?
            .and_then(|row| row.payload_size)
        else {
            return Ok(None);
        };
        Ok(ReadCommitChunk::builder()
            .revision(revision.0 as i64)
            .ordinal(ordinal.into())
            .build()
            .optional(&self.connection)?
            .map(|row| (size as u64, row.data)))
    }

    pub(crate) fn commit_size(&self, revision: Revision) -> Result<Option<i64>, Error> {
        if schema_version(&self.connection)? < VERSION {
            return Ok(ReadLegacyCommitSize::builder()
                .revision(revision.0 as i64)
                .build()
                .optional(&self.connection)?
                .map(|row| row.size));
        }
        Ok(ReadCommitSize::builder()
            .revision(revision.0 as i64)
            .build()
            .optional(&self.connection)?
            .map(|row| row.size))
    }
}

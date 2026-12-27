use super::{
    NativePath,
    generated::*,
    queries::{self, ReadQuery, WriteQuery},
};
use crate::scan::Observation;
use rusqlite::Connection;
use std::{
    io,
    path::{Path, PathBuf},
};
use tempfile::TempPath;

const PAGE: i64 = 256;

/// A private disk-backed MFT record, link, and path queue for one scan.
pub(crate) struct MftStage {
    connection: Connection,
    file: TempPath,
    canonical_directory: Option<PathBuf>,
    paths: i64,
    records: usize,
}

pub(crate) struct Record {
    pub reference: u64,
    pub directory: bool,
    pub reparse: bool,
    pub observation: Observation,
}

pub(crate) struct QueuedPath {
    pub position: i64,
    pub record: i64,
    pub path: PathBuf,
    pub parent: Option<i64>,
}

impl MftStage {
    pub fn new(directory: &Path) -> io::Result<Self> {
        let stage_dir = super::staging::staging_dir(directory);
        std::fs::create_dir_all(&stage_dir)?;
        let file = tempfile::Builder::new()
            .prefix("zdirstat-mft-")
            .suffix(".sqlite")
            .tempfile_in(&stage_dir)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(io::Error::other)?;
        queries::batch(
            &connection,
            "CreateMftStage",
            include_str!("../../sql/mft_stage.sql"),
        )
        .map_err(io::Error::other)?;
        queries::batch(
            &connection,
            "BeginMftStage",
            include_str!("../../sql/begin_scan_stage.sql"),
        )
        .map_err(io::Error::other)?;
        Ok(Self {
            connection,
            file,
            canonical_directory: dunce::canonicalize(&stage_dir).ok(),
            paths: 0,
            records: 0,
        })
    }

    pub fn owns_path(&self, path: &Path) -> bool {
        if crate::scan::internal_paths::contains(path) {
            return true;
        }
        let stage: &Path = self.file.as_ref();
        let Some(stage_dir) = stage.parent() else {
            return false;
        };
        if super::staging::is_exact_dir(path, stage_dir, self.canonical_directory.as_deref()) {
            return true;
        }
        let Some(base) = stage.file_name() else {
            return false;
        };
        let matching_name = path.file_name().is_some_and(|name| {
            if name == base {
                return true;
            }
            ["-journal", "-wal", "-shm"].iter().any(|suffix| {
                let mut candidate = base.to_os_string();
                candidate.push(suffix);
                name == candidate
            })
        });
        if !matching_name {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        super::staging::is_exact_dir(parent, stage_dir, self.canonical_directory.as_deref())
    }

    pub fn insert_record(
        &mut self,
        number: u64,
        reference: u64,
        directory: bool,
        reparse: bool,
        observation: &Observation,
    ) -> io::Result<()> {
        let number = i64::try_from(number).map_err(io::Error::other)?;
        let data = bincode::serialize(observation).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            MftInsertRecord::builder()
                .number(number)
                .reference(reference as i64)
                .directory(i64::from(directory))
                .reparse(i64::from(reparse))
                .observation(&data)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        self.records += 1;
        if self.records.is_multiple_of(1024) {
            queries::without_tracing(|| {
                queries::batch(
                    &self.connection,
                    "FlushMftStage",
                    include_str!("../../sql/flush_scan_stage.sql"),
                )
            })
            .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub fn insert_link(&self, parent: u64, record: u64, name: &[u16]) -> io::Result<()> {
        let data = bincode::serialize(name).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            MftInsertLink::builder()
                .parent(parent as i64)
                .record(i64::try_from(record).map_err(io::Error::other)?)
                .name(&data)
                .build()
                .execute(&self.connection)
                .map_err(io::Error::other)
        })?;
        Ok(())
    }

    pub fn insert_expected_link(&self, parent: u64, record: u64, name: &[u16]) -> io::Result<()> {
        let data = bincode::serialize(name).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            MftInsertExpectedLink::builder()
                .parent(parent as i64)
                .record(i64::try_from(record).map_err(io::Error::other)?)
                .name(&data)
                .build()
                .execute(&self.connection)
                .map_err(io::Error::other)
        })?;
        Ok(())
    }

    pub fn has_missing_expected_link(&self) -> io::Result<bool> {
        Ok(
            queries::without_tracing(|| MftFindMissingExpectedLink.optional(&self.connection))
                .map_err(io::Error::other)?
                .map(|row| row.record)
                .is_some(),
        )
    }

    #[allow(dead_code)]
    pub fn has_record(&self, number: i64) -> io::Result<bool> {
        Ok(queries::without_tracing(|| {
            MftHasRecord::builder()
                .number(number)
                .build()
                .optional(&self.connection)
        })
        .map_err(io::Error::other)?
        .map(|row| row.number)
        .is_some())
    }

    pub fn record(&self, number: i64) -> io::Result<Option<Record>> {
        queries::without_tracing(|| {
            MftGetRecord::builder()
                .number(number)
                .build()
                .optional(&self.connection)
        })
        .map_err(io::Error::other)?
        .map(|row| {
            Ok(Record {
                reference: row.reference as u64,
                directory: row.directory != 0,
                reparse: row.reparse != 0,
                observation: bincode::deserialize(&row.observation).map_err(io::Error::other)?,
            })
        })
        .transpose()
    }

    pub fn has_path(&self, path: &Path) -> io::Result<bool> {
        use rusqlite::OptionalExtension;
        let native = NativePath::new(path);
        Ok(self
            .connection
            .prepare_cached("SELECT 1 FROM mft_paths WHERE path = ?1")
            .map_err(io::Error::other)?
            .query_row([&native.0], |row| row.get::<_, i64>(0))
            .optional()
            .map_err(io::Error::other)?
            .is_some())
    }

    pub fn append_path(
        &mut self,
        record: i64,
        path: &Path,
        parent: Option<i64>,
    ) -> io::Result<i64> {
        let position = self.paths;
        let native = NativePath::new(path);
        queries::without_tracing(|| {
            MftInsertPath::builder()
                .position(position)
                .record(record)
                .path(&native.0)
                .parent(parent)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        self.paths = self
            .paths
            .checked_add(1)
            .ok_or_else(|| io::Error::other("too many MFT paths"))?;
        Ok(position)
    }

    fn decode_path(
        position: i64,
        record: i64,
        path: Vec<u8>,
        parent: Option<i64>,
    ) -> io::Result<QueuedPath> {
        Ok(QueuedPath {
            position,
            record,
            path: NativePath(path).decode().map_err(io::Error::other)?,
            parent,
        })
    }

    pub fn next_path(&self) -> io::Result<Option<QueuedPath>> {
        queries::without_tracing(|| MftNextPath.optional(&self.connection))
            .map_err(io::Error::other)?
            .map(|row| Self::decode_path(row.position, row.record, row.path, row.parent))
            .transpose()
    }
    pub fn finish_path(&self, position: i64) -> io::Result<()> {
        queries::without_tracing(|| {
            MftFinishPath::builder()
                .position(position)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        Ok(())
    }
    pub fn visit_directory(&self, reference: u64) -> io::Result<()> {
        queries::without_tracing(|| {
            MftVisitDirectory::builder()
                .reference(reference as i64)
                .build()
                .execute(&self.connection)
        })
        .map_err(|_| io::Error::other("NTFS directory cycle or alias"))?;
        Ok(())
    }
    pub fn links(
        &self,
        parent: u64,
        after_record: i64,
        after_name: &[u8],
    ) -> io::Result<Vec<(i64, Vec<u8>)>> {
        queries::without_tracing(|| {
            MftPageLinks::builder()
                .parent(parent as i64)
                .after_record(after_record)
                .after_name(after_name)
                .limit(PAGE)
                .build()
                .map(&self.connection, |row| {
                    Ok::<_, rusqlite::Error>((row.record, row.name))
                })
        })
        .map_err(io::Error::other)
    }
    pub fn paths(&self, after: i64) -> io::Result<Vec<QueuedPath>> {
        queries::without_tracing(|| {
            MftPagePaths::builder()
                .after(after)
                .limit(PAGE)
                .build()
                .map(&self.connection, Ok::<_, rusqlite::Error>)
        })
        .map_err(io::Error::other)?
        .into_iter()
        .map(|row| Self::decode_path(row.position, row.record, row.path, row.parent))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
    use std::time::SystemTime;

    #[test]
    fn records_links_and_paths_are_paged_without_losing_native_data() {
        let temp = tempfile::tempdir().unwrap();
        let mut stage = MftStage::new(temp.path()).unwrap();
        let observation = Observation {
            path: PathBuf::new(),
            kind: EntryKind::File,
            object: Some(ObjectId { volume: 7, file: 9 }),
            links: Some(2),
            bytes: ByteSizes {
                apparent: Bytes::Known(5),
                allocated: Bytes::Unknown,
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        };
        stage
            .insert_record(42, u64::MAX, false, false, &observation)
            .unwrap();
        for n in 0..300 {
            stage.insert_link(u64::MAX, n, &[n as u16, 0xd800]).unwrap();
        }
        let first = stage.links(u64::MAX, -1, &[]).unwrap();
        assert_eq!(first.len(), 256);
        let last = first.last().unwrap();
        let second = stage.links(u64::MAX, last.0, &last.1).unwrap();
        assert_eq!(second.len(), 44);
        assert_eq!(
            bincode::deserialize::<Vec<u16>>(&first[0].1).unwrap(),
            vec![0, 0xd800]
        );
        let restored = stage.record(42).unwrap().unwrap();
        assert_eq!(restored.reference, u64::MAX);
        assert_eq!(restored.observation, observation);
        assert!(stage.record(43).unwrap().is_none());
        let root = temp.path().join("root");
        assert_eq!(stage.append_path(42, &root, None).unwrap(), 0);
        assert_eq!(stage.next_path().unwrap().unwrap().path, root);
        stage.finish_path(0).unwrap();
        assert!(stage.next_path().unwrap().is_none());
        assert_eq!(stage.paths(-1).unwrap().len(), 1);
        stage.visit_directory(u64::MAX).unwrap();
        assert!(stage.visit_directory(u64::MAX).is_err());
    }
}

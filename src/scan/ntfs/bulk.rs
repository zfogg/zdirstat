//! Sequential MFT collection for a live volume.
//!
//! This is a single pass over the logical MFT stream. It collects each name
//! from its base or extension record and attaches extensions only to the exact
//! sequence-bearing base reference. It is not a journal-fenced snapshot.
use std::{
    io::{self, BufReader, Read, Seek, SeekFrom},
    ops::ControlFlow,
};

use ntfs_mft::{MftFieldState, MftStream, MftStreamOptions, RawMft, RawMftEntry};

use super::{MftEvidence, MftRecords, ReadSeek, record_number};

// MftStream seeks to selected records. BufReader::seek discards its buffer,
// even when the target is already buffered; seek_relative preserves it.
pub(super) struct BufferedSeeker<R>(BufReader<R>);

impl<R: Read> BufferedSeeker<R> {
    pub(super) fn new(capacity: usize, reader: R) -> Self {
        Self(BufReader::with_capacity(capacity, reader))
    }
}

impl<R: Read + Seek> BufferedSeeker<R> {
    #[expect(
        clippy::seek_from_current,
        reason = "seeking discards BufReader's cache"
    )]
    fn discard_buffer(&mut self) -> io::Result<()> {
        self.0.seek(SeekFrom::Current(0))?;
        Ok(())
    }
}

pub(super) trait VerificationCache {
    fn invalidate_verification_cache(&mut self) -> io::Result<()>;
}

impl VerificationCache for ntfs_mft::MftByteReader {
    fn invalidate_verification_cache(&mut self) -> io::Result<()> {
        self.invalidate_cache();
        Ok(())
    }
}

impl<R: Read + Seek + VerificationCache> BufferedSeeker<R> {
    /// Drop both read-ahead buffers before a fresh metadata verification.
    pub(super) fn invalidate_cache(&mut self) -> io::Result<()> {
        // Seeking through BufReader discards its buffer and restores the
        // underlying reader's logical cursor before its own cache is cleared.
        self.discard_buffer()?;
        self.0.get_mut().invalidate_verification_cache()
    }
}

impl<R: Read> Read for BufferedSeeker<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.0.read(output)
    }
}

impl<R: Read + Seek> Seek for BufferedSeeker<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if let SeekFrom::Start(target) = position {
            let current = self.0.stream_position()?;
            if let Ok(delta) = i64::try_from(i128::from(target) - i128::from(current)) {
                self.0.seek_relative(delta)?;
                return Ok(target);
            }
        }
        self.0.seek(position)
    }
}

/// Read selected, sorted MFT references from a bounded buffered stream. Every
/// returned record must match the full sequence-bearing reference. The caller
/// must still verify the parent/name link and volume identity before use.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(super) fn visit_selected(
    _volume: &ntfs_mft::Volume,
    mft: &RawMft<'_>,
    serial: u64,
    references: &[u64],
    mut visit: impl FnMut(u64, io::Result<ntfs_mft::MftRecord>) -> io::Result<()>,
) -> io::Result<()> {
    if references
        .windows(2)
        .any(|pair| record_number(pair[0]) >= record_number(pair[1]))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MFT references must be ordered and unique by slot",
        ));
    }
    #[cfg(windows)]
    if mft.volume_serial() != serial {
        return Err(io::Error::other("NTFS record volume changed"));
    }
    #[cfg(not(windows))]
    let _ = serial;
    const BUFFER: std::num::NonZeroUsize = std::num::NonZeroUsize::new(4 * 1024 * 1024).unwrap();
    let source = mft
        .byte_reader_with_buffer_size(BUFFER)
        .map_err(io::Error::other)?;
    let options = MftStreamOptions::new(mft.file_record_size()).map_err(io::Error::other)?;
    // The volume reader already caches data. A second BufReader adds another
    // copy while providing no additional read-ahead.
    let mut stream = MftStream::from_reader(source, options).map_err(io::Error::other)?;
    for &reference in references {
        let number = record_number(reference);
        if number >= mft.record_count() {
            visit(
                reference,
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "MFT reference is outside the captured record range",
                )),
            )?;
            continue;
        }
        match mft.bitmap_usage(number) {
            Some(true) => {}
            Some(false) => {
                visit(
                    reference,
                    Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "NTFS MFT slot is no longer allocated",
                    )),
                )?;
                continue;
            }
            None => {
                return Err(io::Error::other(
                    "NTFS MFT allocation bitmap is unavailable",
                ));
            }
        }
        let record = stream.read_record(number).map_err(io::Error::other)?;
        if !record.entry.is_used
            || record.entry.base_reference().is_some()
            || record.entry.file_reference.get() != reference
        {
            visit(
                reference,
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "NTFS MFT reference changed",
                )),
            )?;
            continue;
        }
        visit(reference, Ok(record))?;
    }
    Ok(())
}

/// Compact two-bit-per-record snapshot of the MFT allocation bitmap so chunked
/// sequential scanning does not re-read `$MFT::$BITMAP` on every chunk.
pub(super) struct BitmapSnapshot {
    /// 2 bits per slot: 0 = unknown (`None`), 1 = unused (`Some(false)`), 2 = used (`Some(true)`).
    packed: Vec<u8>,
    record_count: u64,
}

impl BitmapSnapshot {
    pub(super) fn capture(mft: &RawMft<'_>, limit: u64) -> io::Result<Self> {
        Self::from_fn(limit, |number| mft.bitmap_usage(number))
    }

    fn from_fn(limit: u64, mut lookup: impl FnMut(u64) -> Option<bool>) -> io::Result<Self> {
        let count = usize::try_from(limit).map_err(io::Error::other)?;
        let bytes = count.div_ceil(4);
        let mut packed = Vec::new();
        packed.try_reserve_exact(bytes).map_err(io::Error::other)?;
        packed.resize(bytes, 0);
        for number in 0..limit {
            let code: u8 = match lookup(number) {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            };
            let idx = (number as usize) >> 2;
            let shift = ((number as usize) & 3) * 2;
            packed[idx] |= code << shift;
        }
        Ok(Self {
            packed,
            record_count: limit,
        })
    }

    pub(super) fn get(&self, number: u64) -> Option<bool> {
        if number >= self.record_count {
            return None;
        }
        let idx = (number as usize) >> 2;
        let shift = ((number as usize) & 3) * 2;
        match (self.packed[idx] >> shift) & 0b11 {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }
}

/// One base record read during a bounded sequential chunk pass.
pub(super) struct BulkBaseRecord {
    pub entry: RawMftEntry,
    pub evidence: MftEvidence,
}

/// One extension record read during a bounded sequential chunk pass.
pub(super) struct BulkExtensionRecord {
    pub ext_record: u64,
    pub base_reference: u64,
    pub links: Box<[ntfs_mft::RawMftLink]>,
}

/// Output of one bounded logical chunk `[start_record, next_record)`.
pub(super) struct BulkRecordChunk {
    pub bases: Vec<BulkBaseRecord>,
    pub extensions: Vec<BulkExtensionRecord>,
    pub next_record: u64,
    pub unaccounted_count: u64,
    pub unknown_bitmap_slots: u64,
}

/// Sequential logical `$MFT` chunk reader that streams bounded record windows
/// starting at any `next_record` without buffering the whole volume in RAM.
pub(super) struct BulkChunkStream {
    stream: MftStream<BufferedSeeker<ntfs_mft::MftByteReader>>,
    bitmap: BitmapSnapshot,
    total_records: u64,
    mft_record_count: u64,
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    cluster_size: u64,
    #[cfg(windows)]
    expensive_checks: u8,
}

impl BulkChunkStream {
    pub(super) fn open(mft: &RawMft<'_>, serial: u64) -> io::Result<Self> {
        if mft.volume_serial() != serial {
            return Err(io::Error::other("NTFS MFT volume changed"));
        }
        const BUFFER_BYTES: usize = 4 * 1024 * 1024;
        let source = mft.byte_reader().map_err(io::Error::other)?;
        let reader = BufferedSeeker::new(BUFFER_BYTES, source);
        let options = MftStreamOptions::new(mft.file_record_size()).map_err(io::Error::other)?;
        let stream = MftStream::from_reader(reader, options).map_err(io::Error::other)?;
        let total_records = stream.record_count();
        let bitmap = BitmapSnapshot::capture(mft, total_records)?;
        Ok(Self {
            stream,
            bitmap,
            total_records,
            mft_record_count: mft.record_count(),
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            cluster_size: mft.cluster_size(),
            #[cfg(windows)]
            expensive_checks: 0,
        })
    }

    pub(super) fn total_records(&self) -> u64 {
        self.total_records
    }

    /// Read up to `max_records` logical MFT records starting at `start_record`.
    pub(super) fn read_chunk(
        &mut self,
        volume: &ntfs_mft::Volume,
        start_record: u64,
        max_records: u64,
        mut cancel: impl FnMut() -> bool,
    ) -> io::Result<BulkRecordChunk> {
        if start_record > self.total_records {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT chunk start exceeds stream record count",
            ));
        }
        let end_record = start_record
            .saturating_add(max_records.max(1))
            .min(self.total_records);
        let mut bases = Vec::new();
        let mut extensions = Vec::new();
        let mut unaccounted_count = 0u64;
        let mut unknown_bitmap_slots = if start_record == 0 {
            self.mft_record_count.saturating_sub(self.total_records)
        } else {
            0
        };
        let mut lazy_mft: Option<RawMft<'_>> = None;
        let mut allocation_inspector = None;
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        let allow_sparse_compressed = !super::has_batch_inspection_hook();

        for number in start_record..end_record {
            if (number - start_record).is_multiple_of(1024) && cancel() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS scan cancelled",
                ));
            }
            let used = self.bitmap.get(number);
            if used.is_none() {
                unknown_bitmap_slots += 1;
            }
            let record = match self.stream.read_record(number) {
                Ok(record) => record,
                Err(error) if error.is_io_error() => return Err(io::Error::other(error)),
                Err(_) => {
                    if used == Some(true) {
                        unaccounted_count += 1;
                    }
                    continue;
                }
            };
            let mut entry = record.entry;
            if !entry.is_used || used == Some(false) {
                if entry.is_used != (used == Some(true)) && used.is_some() {
                    unaccounted_count += 1;
                }
                continue;
            }
            // Named stream descriptions are not consumed by scanner accounting.
            entry.alternate_data_streams = Box::new([]);
            if let Some(base) = entry.base_reference() {
                extensions.try_reserve(1).map_err(io::Error::other)?;
                extensions.push(BulkExtensionRecord {
                    ext_record: entry.record_number,
                    base_reference: base.get(),
                    links: entry.links,
                });
            } else {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                let in_mem = super::in_memory_evidence(
                    &self.stream,
                    &entry,
                    record.metadata,
                    self.cluster_size,
                    allow_sparse_compressed,
                );
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                let in_mem: Option<MftEvidence> = None;

                let evidence = match in_mem {
                    Some(evidence) => evidence,
                    None => {
                        #[cfg(windows)]
                        super::poll_expensive_verification(
                            &mut self.expensive_checks,
                            entry.is_sparse || entry.is_compressed,
                            || {
                                if cancel() {
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                }
                            },
                        )?;
                        let mft = match &lazy_mft {
                            Some(mft) => mft,
                            None => {
                                let opened = volume.raw_mft().map_err(io::Error::other)?;
                                lazy_mft.insert(opened)
                            }
                        };
                        super::batched_evidence(
                            mft,
                            &entry,
                            record.metadata,
                            &mut allocation_inspector,
                        )?
                    }
                };
                bases.try_reserve(1).map_err(io::Error::other)?;
                bases.push(BulkBaseRecord { entry, evidence });
            }
        }
        Ok(BulkRecordChunk {
            bases,
            extensions,
            next_record: end_record,
            unaccounted_count,
            unknown_bitmap_slots,
        })
    }
}

pub(super) fn collect(
    volume: &ntfs_mft::Volume,
    mft: &RawMft<'_>,
    serial: u64,
    mut progress: impl FnMut(u64, u64) -> ControlFlow<()>,
) -> io::Result<(MftRecords, Vec<MftEvidence>)> {
    const BUFFER_BYTES: usize = 4 * 1024 * 1024;
    #[cfg(windows)]
    let (source, ranges): (Box<dyn ReadSeek>, Option<Vec<std::ops::Range<u64>>>) =
        match super::extents::MftExtentReader::open(volume, mft, serial) {
            Ok(reader) => {
                let ranges = reader.record_ranges(mft.file_record_size());
                (Box::new(reader), Some(ranges))
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                (Box::new(mft.byte_reader().map_err(io::Error::other)?), None)
            }
            Err(error) => return Err(error),
        };
    #[cfg(not(windows))]
    let (source, ranges): (Box<dyn ReadSeek>, Option<Vec<std::ops::Range<u64>>>) = {
        let _ = (volume, serial);
        (Box::new(mft.byte_reader().map_err(io::Error::other)?), None)
    };
    let reader = BufferedSeeker::new(BUFFER_BYTES, source);
    // Extension records are merged during the sequential pass instead of
    // triggering a random seek for every attribute list.
    let options = MftStreamOptions::new(mft.file_record_size()).map_err(io::Error::other)?;
    let mut stream = MftStream::from_reader(reader, options).map_err(io::Error::other)?;
    let total = stream.record_count();
    let mut entries = Vec::<RawMftEntry>::new();
    let mut allocation_inspector = None;
    #[cfg(windows)]
    let mut expensive_checks = 0;
    let mut evidence = Vec::new();
    let mut extensions = Vec::new();
    let mut unaccounted_count = 0u64;
    let mut unaccounted_slots = Vec::new();
    let mut unknown_bitmap_slots = mft.record_count().saturating_sub(total);
    let ranges = ranges.unwrap_or_else(|| std::iter::once(0..total).collect());
    let mut processed = 0u64;
    for number in ranges.into_iter().flatten() {
        if processed.is_multiple_of(4096) && progress(processed, total).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        processed += 1;
        let result = stream.read_record(number);
        let used = mft.bitmap_usage(number);
        if used.is_none() {
            unknown_bitmap_slots += 1;
        }
        let record = match result {
            Ok(record) => record,
            Err(error) if error.is_io_error() => return Err(io::Error::other(error)),
            Err(_) => {
                if used == Some(true) {
                    unaccounted_count += 1;
                    if unaccounted_slots.len() < 4096 {
                        unaccounted_slots.push(number);
                    }
                }
                continue;
            }
        };
        let mut entry = record.entry;
        if !entry.is_used || used == Some(false) {
            if entry.is_used != (used == Some(true)) && used.is_some() {
                unaccounted_count += 1;
            }
            continue;
        }
        // Named stream descriptions are not consumed by scanner accounting.
        entry.alternate_data_streams = Box::new([]);
        if let Some(base) = entry.base_reference() {
            extensions.try_reserve(1).map_err(io::Error::other)?;
            extensions.push((base.get(), entry.links));
        } else {
            super::reserve_record_batch(&mut entries, 1)?;
            evidence.try_reserve(1).map_err(io::Error::other)?;
            #[cfg(windows)]
            super::poll_expensive_verification(
                &mut expensive_checks,
                entry.is_sparse || entry.is_compressed,
                || progress(processed - 1, total),
            )?;
            evidence.push(super::batched_evidence(
                mft,
                &entry,
                record.metadata,
                &mut allocation_inspector,
            )?);
            entries.push(entry);
        }
    }
    if processed != total {
        return Err(io::Error::other(
            "MFT retrieval runs do not cover every record",
        ));
    }
    // Extension references encode the slot number. A flat slot table avoids
    // a hash entry per live record and still checks the full sequence below.
    let mut positions = Vec::new();
    if !extensions.is_empty() {
        let count = usize::try_from(total).map_err(io::Error::other)?;
        positions
            .try_reserve_exact(count)
            .map_err(io::Error::other)?;
        positions.resize(count, usize::MAX);
        for (index, entry) in entries.iter().enumerate() {
            let slot = usize::try_from(entry.record_number).map_err(io::Error::other)?;
            let position = positions
                .get_mut(slot)
                .ok_or_else(|| io::Error::other("MFT record is out of range"))?;
            if *position != usize::MAX {
                return Err(io::Error::other("duplicate MFT record"));
            }
            *position = index;
        }
    }
    for (index, (base, links_from_extension)) in extensions.into_iter().enumerate() {
        if index.is_multiple_of(4096) && progress(total, total).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        let slot = usize::try_from(record_number(base)).map_err(io::Error::other)?;
        let index = positions.get(slot).copied().unwrap_or(usize::MAX);
        if index != usize::MAX && entries[index].file_reference.get() == base {
            let entry = &mut entries[index];
            let mut links = std::mem::take(&mut entry.links).into_vec();
            for link in links_from_extension.into_vec() {
                if !links.contains(&link) {
                    links.try_reserve(1).map_err(io::Error::other)?;
                    links.push(link);
                }
            }
            entry.links = links.into_boxed_slice();
            if let Some(metadata) = &mut evidence[index].metadata {
                // An MFT-only pass cannot prove nonresident attribute-list
                // completeness or reconstruct split data extents.
                metadata.file_names = MftFieldState::Present { complete: false };
                if !entry.has_unnamed_data {
                    metadata.unnamed_data = MftFieldState::Unknown;
                }
            }
        } else {
            unaccounted_count += 1;
        }
    }
    if progress(total, total).is_break() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    Ok((
        MftRecords {
            entries,
            unaccounted_slots,
            unaccounted_count,
            unknown_bitmap_slots,
        },
        evidence,
    ))
}

#[cfg(test)]
mod buffered_tests {
    use super::*;
    use std::{cell::Cell, io::Cursor, rc::Rc};

    struct Counted {
        bytes: Cursor<Vec<u8>>,
        seeks: Rc<Cell<usize>>,
    }

    impl Read for Counted {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.bytes.read(output)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.seeks.set(self.seeks.get() + 1);
            self.bytes.seek(position)
        }
    }

    struct Cached(BufReader<Cursor<Vec<u8>>>);
    impl Read for Cached {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.0.read(output)
        }
    }
    impl Seek for Cached {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            if let SeekFrom::Start(target) = position {
                let current = self.0.stream_position()?;
                let delta = i64::try_from(i128::from(target) - i128::from(current))
                    .map_err(io::Error::other)?;
                self.0.seek_relative(delta)?;
                Ok(target)
            } else {
                self.0.seek(position)
            }
        }
    }
    impl VerificationCache for Cached {
        #[expect(
            clippy::seek_from_current,
            reason = "seeking discards BufReader's cache"
        )]
        fn invalidate_verification_cache(&mut self) -> io::Result<()> {
            self.0.seek(SeekFrom::Current(0))?;
            Ok(())
        }
    }

    #[test]
    fn discarding_read_ahead_observes_mutated_source() {
        let source = Counted {
            bytes: Cursor::new(vec![1; 64]),
            seeks: Rc::new(Cell::new(0)),
        };
        let mut reader = BufferedSeeker::new(16, source);
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        reader.0.get_mut().bytes.get_mut()[0] = 2;
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [1], "the old read-ahead should reproduce the risk");
        reader.discard_buffer().unwrap();
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [2]);
    }

    #[test]
    fn verification_invalidates_both_read_ahead_layers() {
        let source = Cached(BufReader::with_capacity(32, Cursor::new(vec![1; 64])));
        let mut reader = BufferedSeeker::new(16, source);
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        reader.0.get_mut().0.get_mut().get_mut()[0] = 2;
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [1]);
        reader.invalidate_cache().unwrap();
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [2]);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with an NTFS image"]
    fn record_verification_rereads_changed_in_memory_record() {
        let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
        let volume = ntfs_mft::Volume::from_fixture_image(std::path::Path::new(&image)).unwrap();
        let mft = volume.raw_mft().unwrap();
        let size = mft.file_record_size();
        let mut bytes = vec![0; 6 * size];
        let mut source = mft.byte_reader().unwrap();
        source.seek(SeekFrom::Start(5 * size as u64)).unwrap();
        source.read_exact(&mut bytes[5 * size..]).unwrap();
        let record = &bytes[5 * size..];
        let mut attribute = u16::from_le_bytes(record[20..22].try_into().unwrap()) as usize;
        loop {
            let kind = u32::from_le_bytes(record[attribute..attribute + 4].try_into().unwrap());
            let length =
                u32::from_le_bytes(record[attribute + 4..attribute + 8].try_into().unwrap())
                    as usize;
            assert!(length >= 24 && attribute + length <= size);
            if kind == 0x10 {
                break;
            }
            attribute += length;
        }
        assert_eq!(record[attribute + 8], 0);
        let value =
            u16::from_le_bytes(record[attribute + 20..attribute + 22].try_into().unwrap()) as usize;
        let modified_byte = attribute + value + 8;
        assert!(modified_byte < size && modified_byte % 512 < 510);
        let cached = Cached(BufReader::with_capacity(16 * 1024, Cursor::new(bytes)));
        let reader = BufferedSeeker::new(16 * 1024, cached);
        let mut stream =
            MftStream::from_reader(reader, MftStreamOptions::new(size).unwrap()).unwrap();
        let old = stream.read_record(5).unwrap().entry;
        stream.reader_mut().0.get_mut().0.get_mut().get_mut()[5 * size + modified_byte] ^= 1;
        assert_eq!(
            stream.read_record(5).unwrap().entry.si_modified,
            old.si_modified
        );
        stream.reader_mut().invalidate_cache().unwrap();
        assert_ne!(
            stream.read_record(5).unwrap().entry.si_modified,
            old.si_modified
        );
    }

    #[test]
    fn selected_records_reuse_buffered_bytes() {
        let seeks = Rc::new(Cell::new(0));
        let source = Counted {
            bytes: Cursor::new((0..64).collect()),
            seeks: seeks.clone(),
        };
        let mut reader = BufferedSeeker(BufReader::with_capacity(16, source));
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        reader.seek(SeekFrom::Start(9)).unwrap();
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [9]);
        // stream_position may query the underlying offset, but seeking within
        // the buffer must not issue an additional underlying seek.
        let before = seeks.get();
        reader.seek(SeekFrom::Start(4)).unwrap();
        let after = seeks.get();
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [4]);
        assert_eq!(after - before, 1);
    }

    #[test]
    fn bitmap_snapshot_preserves_three_state_usage_and_bounds() {
        let snapshot = BitmapSnapshot::from_fn(25, |n| match n % 3 {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        })
        .unwrap();
        for n in 0..25 {
            let expected = match n % 3 {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            };
            assert_eq!(snapshot.get(n), expected, "mismatch at slot {n}");
        }
        assert_eq!(snapshot.get(25), None);
        assert_eq!(snapshot.get(u64::MAX), None);
    }
}

#[cfg(all(test, windows))]
mod windows_image_tests {
    use super::*;

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with allocated MFT records"]
    fn scattered_selected_records_match_individual_reads() {
        let image = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = ntfs_mft::Volume::from_fixture_image(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let mut expected = Vec::new();
        for number in (24..mft.record_count()).step_by(97) {
            if mft.bitmap_usage(number) == Some(true)
                && let Some(entry) = mft.read_record(number).unwrap()
                && entry.is_used
                && entry.base_reference().is_none()
            {
                expected.push((
                    entry.file_reference.get(),
                    entry.is_directory,
                    entry.file_name,
                ));
            }
        }
        assert!(expected.len() >= 100);
        let references: Vec<_> = expected.iter().map(|entry| entry.0).collect();
        let mut actual = Vec::new();
        let started = std::time::Instant::now();
        visit_selected(
            &volume,
            &mft,
            mft.volume_serial(),
            &references,
            |reference, record| {
                let entry = record?.entry;
                actual.push((reference, entry.is_directory, entry.file_name));
                Ok(())
            },
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(actual, expected);
        eprintln!(
            "matched {} scattered MFT records in {elapsed:?}",
            actual.len()
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{os::unix::fs::MetadataExt, path::PathBuf};

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn bulk_stream_reconstructs_extended_hard_links_and_cancels() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let first = root.path().join("first");
        std::fs::write(&first, b"hello").unwrap();
        for number in 0..20 {
            std::fs::hard_link(&first, root.path().join(format!("hardlink-{number:02}"))).unwrap();
        }
        let volume = ntfs_mft::Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let first_record = mft
            .read_record(std::fs::metadata(&first).unwrap().ino())
            .unwrap()
            .unwrap();
        let reference = first_record.file_reference.get();
        let mut selected = Vec::new();
        visit_selected(&volume, &mft, 0, &[reference], |found, record| {
            let record = record?;
            assert_eq!(record.entry.file_reference.get(), found);
            selected.push(found);
            Ok(())
        })
        .unwrap();
        assert_eq!(selected, [reference]);
        visit_selected(&volume, &mft, 0, &[reference ^ (1 << 48)], |_, result| {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
            Ok(())
        })
        .unwrap();
        visit_selected(&volume, &mft, 0, &[mft.record_count() + 1], |_, result| {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            collect(&volume, &mft, 0, |_, _| ControlFlow::Break(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let (records, evidence) =
            collect(&volume, &mft, 0, |_, _| ControlFlow::Continue(())).unwrap();
        assert_eq!(records.entries.len(), evidence.len());
        let paths = super::super::paths_under(
            &records.entries,
            std::fs::metadata(root.path()).unwrap().ino(),
            root.path(),
        )
        .unwrap();
        for number in 0..20 {
            assert!(
                paths
                    .iter()
                    .any(|path| path.path == root.path().join(format!("hardlink-{number:02}")))
            );
        }
        assert!(paths.iter().any(|path| path.path == first));
    }
}

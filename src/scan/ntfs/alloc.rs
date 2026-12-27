//! Extract physical allocation from a validated sparse/compressed MFT record.
//!
//! `ntfs-mft` exposes the logical allocation in its entry, but not the physical
//! cluster total. Return `None` whenever this bounded secondary check cannot
//! establish the complete initial unnamed `$DATA` runlist.

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}

#[cfg(test)]
fn physical_allocation(
    raw: &[u8],
    sequence: u16,
    real_size: u64,
    cluster_size: u64,
) -> Option<u64> {
    if raw.get(..4)? != b"FILE"
        || !raw.len().is_multiple_of(512)
        || cluster_size == 0
        || !cluster_size.is_power_of_two()
    {
        return None;
    }
    let mut record = raw.to_vec();
    let usa_offset = usize::from(u16_at(&record, 4)?);
    let usa_count = usize::from(u16_at(&record, 6)?);
    if usa_count != record.len() / 512 + 1
        || u16_at(&record, 16)? != sequence
        || u16_at(&record, 22)? & 1 == 0
        || u64_at(&record, 32)? != 0
        || usize::try_from(u32_at(&record, 28)?).ok()? != record.len()
    {
        return None;
    }
    let sentinel = u16_at(&record, usa_offset)?;
    for sector in 0..usa_count.checked_sub(1)? {
        let trailer = (sector + 1).checked_mul(512)?.checked_sub(2)?;
        if u16_at(&record, trailer)? != sentinel {
            return None;
        }
        let replacement = u16_at(&record, usa_offset.checked_add(2 * (sector + 1))?)?;
        record
            .get_mut(trailer..trailer + 2)?
            .copy_from_slice(&replacement.to_le_bytes());
    }
    physical_allocation_fixed(&record, sequence, real_size, cluster_size)
}

/// Interpret the fixed-up base bytes returned by the same successful
/// `MftStream::read_record` that produced the verified entry.
pub(super) fn physical_allocation_fixed(
    record: &[u8],
    sequence: u16,
    real_size: u64,
    cluster_size: u64,
) -> Option<u64> {
    if record.get(..4)? != b"FILE"
        || !record.len().is_multiple_of(512)
        || cluster_size == 0
        || !cluster_size.is_power_of_two()
        || u16_at(record, 16)? != sequence
        || u16_at(record, 22)? & 1 == 0
        || u64_at(record, 32)? != 0
        || usize::try_from(u32_at(record, 28)?).ok()? != record.len()
    {
        return None;
    }
    let usa_offset = usize::from(u16_at(record, 4)?);
    let usa_count = usize::from(u16_at(record, 6)?);
    if usa_count != record.len() / 512 + 1 {
        return None;
    }
    let used = usize::try_from(u32_at(record, 24)?).ok()?;
    if used > record.len() {
        return None;
    }
    let mut offset = usize::from(u16_at(record, 20)?);
    if offset < 48 || usa_offset.checked_add(usa_count.checked_mul(2)?)? > offset {
        return None;
    }
    let mut result = None;
    let mut terminated = false;
    while offset.checked_add(4)? <= used {
        let kind = u32_at(record, offset)?;
        if kind == u32::MAX {
            terminated = true;
            break;
        }
        let length = usize::try_from(u32_at(record, offset + 4)?).ok()?;
        if length < 16 || !length.is_multiple_of(8) || offset.checked_add(length)? > used {
            return None;
        }
        let attribute = record.get(offset..offset + length)?;
        // A list may reference additional unnamed-data extents. This bounded
        // check only sees the base record, so do not claim a complete total.
        if kind == 0x20 {
            return None;
        }
        if kind == 0x80 && *attribute.get(8)? == 1 && *attribute.get(9)? == 0 {
            if result.is_some()
                || u64_at(attribute, 16)? != 0
                || u64_at(attribute, 48)? != real_size
            {
                return None;
            }
            let highest_vcn = u64_at(attribute, 24)?;
            let runs_offset = usize::from(u16_at(attribute, 32)?);
            if runs_offset < 64 || runs_offset >= attribute.len() {
                return None;
            }
            let mut cursor = runs_offset;
            let mut logical_clusters = 0u64;
            let mut physical_clusters = 0u64;
            let mut previous_lcn = 0i128;
            loop {
                let header = *attribute.get(cursor)?;
                cursor += 1;
                if header == 0 {
                    break;
                }
                let length_bytes = usize::from(header & 0x0f);
                let offset_bytes = usize::from(header >> 4);
                if length_bytes == 0 || length_bytes > 8 || offset_bytes > 8 {
                    return None;
                }
                let encoded = attribute.get(cursor..cursor.checked_add(length_bytes)?)?;
                let mut length_value = [0u8; 8];
                length_value[..length_bytes].copy_from_slice(encoded);
                let clusters = u64::from_le_bytes(length_value);
                if clusters == 0 {
                    return None;
                }
                cursor = cursor.checked_add(length_bytes)?;
                if offset_bytes != 0 {
                    let encoded_offset =
                        attribute.get(cursor..cursor.checked_add(offset_bytes)?)?;
                    let sign = encoded_offset.last()? & 0x80 != 0;
                    let mut delta = if sign { [0xff; 8] } else { [0; 8] };
                    delta[..offset_bytes].copy_from_slice(encoded_offset);
                    previous_lcn =
                        previous_lcn.checked_add(i128::from(i64::from_le_bytes(delta)))?;
                    let lcn = u64::try_from(previous_lcn).ok()?;
                    lcn.checked_add(clusters)?;
                }
                cursor = cursor.checked_add(offset_bytes)?;
                logical_clusters = logical_clusters.checked_add(clusters)?;
                if offset_bytes != 0 {
                    physical_clusters = physical_clusters.checked_add(clusters)?;
                }
            }
            if highest_vcn.checked_add(1)? != logical_clusters {
                return None;
            }
            if logical_clusters.checked_mul(cluster_size)? < real_size {
                return None;
            }
            let allocated = physical_clusters.checked_mul(cluster_size)?;
            // Sparse/compressed headers store the physical total before the
            // runlist. Reject disagreements instead of guessing on corruption.
            if runs_offset < 72 || u64_at(attribute, 64)? != allocated {
                return None;
            }
            result = Some(allocated);
        }
        offset = offset.checked_add(length)?;
    }
    if terminated { result } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        let mut data = vec![0u8; 1024];
        data[..4].copy_from_slice(b"FILE");
        data[4..6].copy_from_slice(&48u16.to_le_bytes());
        data[6..8].copy_from_slice(&3u16.to_le_bytes());
        data[16..18].copy_from_slice(&7u16.to_le_bytes());
        data[20..22].copy_from_slice(&56u16.to_le_bytes());
        data[22..24].copy_from_slice(&1u16.to_le_bytes());
        data[24..28].copy_from_slice(&140u32.to_le_bytes());
        data[28..32].copy_from_slice(&1024u32.to_le_bytes());
        data[48..50].copy_from_slice(&0xaaaau16.to_le_bytes());
        data[510..512].copy_from_slice(&0xaaaau16.to_le_bytes());
        data[1022..1024].copy_from_slice(&0xaaaau16.to_le_bytes());
        let attr = &mut data[56..136];
        attr[..4].copy_from_slice(&0x80u32.to_le_bytes());
        attr[4..8].copy_from_slice(&80u32.to_le_bytes());
        attr[8] = 1;
        attr[24..32].copy_from_slice(&4u64.to_le_bytes());
        attr[32..34].copy_from_slice(&72u16.to_le_bytes());
        attr[48..56].copy_from_slice(&20480u64.to_le_bytes());
        attr[64..72].copy_from_slice(&8192u64.to_le_bytes());
        attr[72..80].copy_from_slice(&[0x11, 1, 0x10, 0x01, 3, 0x11, 1, 1]);
        // Include the run terminator and the 8-byte attribute alignment.
        data[56 + 4..56 + 8].copy_from_slice(&88u32.to_le_bytes());
        data[136] = 0;
        data[144..148].copy_from_slice(&u32::MAX.to_le_bytes());
        data[24..28].copy_from_slice(&148u32.to_le_bytes());
        data
    }

    #[test]
    fn sums_physical_runs_and_rejects_corrupt_evidence() {
        let valid = fixture();
        assert_eq!(physical_allocation(&valid, 7, 20480, 4096), Some(8192));
        let mut bad_fixup = valid.clone();
        bad_fixup[510] ^= 1;
        assert_eq!(physical_allocation(&bad_fixup, 7, 20480, 4096), None);
        let mut bad_total = valid;
        bad_total[56 + 64] ^= 1;
        assert_eq!(physical_allocation(&bad_total, 7, 20480, 4096), None);
    }

    #[test]
    fn rejects_bad_runs_and_missing_attribute_terminator() {
        let valid = fixture();
        assert_eq!(physical_allocation(&valid[..300], 7, 20480, 4096), None);
        let mut oversized_run = valid.clone();
        oversized_run[56 + 72] = 0x19;
        assert_eq!(physical_allocation(&oversized_run, 7, 20480, 4096), None);
        let mut negative_lcn = valid.clone();
        negative_lcn[56 + 74] = 0xff;
        assert_eq!(physical_allocation(&negative_lcn, 7, 20480, 4096), None);
        let mut no_end = valid;
        no_end[144..148].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(physical_allocation(&no_end, 7, 20480, 4096), None);
    }

    #[test]
    fn rejects_runlist_that_does_not_cover_logical_size() {
        let mut incomplete = fixture();
        incomplete[56 + 48..56 + 56].copy_from_slice(&40960u64.to_le_bytes());
        assert_eq!(physical_allocation(&incomplete, 7, 40960, 4096), None);
    }

    #[test]
    fn rejects_attribute_lists_that_may_hide_additional_extents() {
        let mut split = fixture();
        split[144..148].copy_from_slice(&0x20u32.to_le_bytes());
        split[148..152].copy_from_slice(&16u32.to_le_bytes());
        split[160..164].copy_from_slice(&u32::MAX.to_le_bytes());
        split[24..28].copy_from_slice(&164u32.to_le_bytes());
        assert_eq!(physical_allocation(&split, 7, 20480, 4096), None);
    }

    #[test]
    fn allocation_uses_the_same_record_generation_as_the_parser() {
        use std::{
            io::{self, Cursor, Read, Seek, SeekFrom},
            sync::{Arc, Mutex},
        };
        struct MutableReader(Arc<Mutex<Cursor<Vec<u8>>>>);
        impl Read for MutableReader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                self.0.lock().unwrap().read(output)
            }
        }
        impl Seek for MutableReader {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.0.lock().unwrap().seek(position)
            }
        }
        let first = fixture();
        let mut second = fixture();
        second[56 + 64..56 + 72].copy_from_slice(&4096u64.to_le_bytes());
        second[56 + 72..56 + 80].copy_from_slice(&[0x11, 1, 0x10, 0x01, 4, 0, 0, 0]);
        let shared = Arc::new(Mutex::new(Cursor::new(first)));
        let options = ntfs_mft::MftStreamOptions::new(1024).unwrap();
        let mut stream =
            ntfs_mft::MftStream::from_reader(MutableReader(shared.clone()), options).unwrap();
        stream.read_record(0).unwrap();
        *shared.lock().unwrap().get_mut() = second;
        assert_eq!(
            physical_allocation_fixed(stream.last_base_record_bytes().unwrap(), 7, 20480, 4096),
            Some(8192)
        );
        stream.read_record(0).unwrap();
        assert_eq!(
            physical_allocation_fixed(stream.last_base_record_bytes().unwrap(), 7, 20480, 4096),
            Some(4096)
        );
        shared.lock().unwrap().get_mut().fill(0);
        assert!(stream.read_record(0).is_err());
        assert!(stream.last_base_record_bytes().is_none());
    }
}

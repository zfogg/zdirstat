use super::{Data, Metadata, NativePath, Record, Rollup, Stamp};
use crate::index::{Coverage, EntryId, Error};
use crate::snapshot::{ByteSizes, Bytes, Counts, EntryKind, ObjectId};

const COMPACT_DATA_MAGIC: [u8; 2] = [0xFD, 0x02];

fn write_u64_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn read_u64_varint(input: &mut &[u8]) -> Result<u64, Error> {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    for _ in 0..10 {
        let (&byte, rest) = input
            .split_first()
            .ok_or(Error::Invalid("truncated compact index entry"))?;
        *input = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
    Err(Error::Invalid("invalid varint in compact index entry"))
}

fn write_u128_varint(out: &mut Vec<u8>, mut value: u128) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn read_u128_varint(input: &mut &[u8]) -> Result<u128, Error> {
    let mut value = 0_u128;
    let mut shift = 0_u32;
    for _ in 0..19 {
        let (&byte, rest) = input
            .split_first()
            .ok_or(Error::Invalid("truncated compact index entry"))?;
        *input = rest;
        value |= u128::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
    Err(Error::Invalid("invalid u128 varint in compact index entry"))
}

fn write_i128_varint(out: &mut Vec<u8>, value: i128) {
    let zigzag = ((value << 1) ^ (value >> 127)) as u128;
    let mut v = zigzag;
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn read_i128_varint(input: &mut &[u8]) -> Result<i128, Error> {
    let mut zigzag = 0_u128;
    let mut shift = 0_u32;
    for _ in 0..19 {
        let (&byte, rest) = input
            .split_first()
            .ok_or(Error::Invalid("truncated compact index timestamp"))?;
        *input = rest;
        zigzag |= u128::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            let signed = ((zigzag >> 1) as i128) ^ -((zigzag & 1) as i128);
            return Ok(signed);
        }
        shift += 7;
    }
    Err(Error::Invalid(
        "invalid timestamp varint in compact index entry",
    ))
}

fn encode_kind(kind: EntryKind) -> u32 {
    match kind {
        EntryKind::File => 0,
        EntryKind::Directory => 1,
        EntryKind::Symlink => 2,
        EntryKind::Other => 3,
    }
}

fn decode_kind(bits: u32) -> Result<EntryKind, Error> {
    match bits & 0b11 {
        0 => Ok(EntryKind::File),
        1 => Ok(EntryKind::Directory),
        2 => Ok(EntryKind::Symlink),
        3 => Ok(EntryKind::Other),
        _ => Err(Error::Invalid("invalid entry kind")),
    }
}

fn encode_coverage(coverage: Coverage) -> u32 {
    match coverage {
        Coverage::Unobserved => 0,
        Coverage::Partial => 1,
        Coverage::Complete => 2,
    }
}

fn decode_coverage(bits: u32) -> Result<Coverage, Error> {
    match bits & 0b11 {
        0 => Ok(Coverage::Unobserved),
        1 => Ok(Coverage::Partial),
        2 => Ok(Coverage::Complete),
        _ => Err(Error::Invalid("invalid coverage value")),
    }
}

fn encode_bytes_tag(bytes: Bytes) -> u32 {
    match bytes {
        Bytes::Unknown => 0,
        Bytes::Known(_) => 1,
        Bytes::Partial(_) => 2,
    }
}

fn write_bytes_value(out: &mut Vec<u8>, bytes: Bytes) {
    match bytes {
        Bytes::Unknown => {}
        Bytes::Known(v) | Bytes::Partial(v) => write_u64_varint(out, v),
    }
}

fn read_bytes(input: &mut &[u8], tag: u32) -> Result<Bytes, Error> {
    match tag & 0b11 {
        0 => Ok(Bytes::Unknown),
        1 => Ok(Bytes::Known(read_u64_varint(input)?)),
        2 => Ok(Bytes::Partial(read_u64_varint(input)?)),
        _ => Err(Error::Invalid("invalid bytes tag in compact index entry")),
    }
}

pub(in crate::index) fn encode_data(data: &Data) -> Result<Vec<u8>, Error> {
    let m = &data.metadata;
    let r = &data.rollup;
    let mut flags = 0_u32;
    flags |= encode_kind(m.kind);
    flags |= encode_coverage(m.direct) << 2;
    flags |= encode_coverage(r.coverage) << 4;
    if m.stale {
        flags |= 1 << 6;
    }
    if m.object.is_some() {
        flags |= 1 << 7;
    }
    if let Some(links) = m.links {
        flags |= 1 << 8;
        if links == 1 {
            flags |= 1 << 9;
        }
    }
    flags |= encode_bytes_tag(m.bytes.apparent) << 10;
    flags |= encode_bytes_tag(m.bytes.allocated) << 12;
    let contrib_matches = r.contribution == Some(m.bytes);
    if let Some(c) = r.contribution {
        flags |= 1 << 14;
        if contrib_matches {
            flags |= 1 << 15;
        } else {
            flags |= encode_bytes_tag(c.apparent) << 16;
            flags |= encode_bytes_tag(c.allocated) << 18;
        }
    }
    let leaf_counts = r.counts.files == 1 && r.counts.directories == 0;
    if leaf_counts {
        flags |= 1 << 20;
    }
    if m.observed.is_some() {
        flags |= 1 << 21;
    }
    let obj_obs_eq = m.object_observed.is_some() && m.object_observed == m.observed;
    if m.object_observed.is_some() {
        flags |= 1 << 22;
        if obj_obs_eq {
            flags |= 1 << 23;
        }
    }
    if m.modified.is_some() {
        flags |= 1 << 24;
    }
    if m.created.is_some() {
        flags |= 1 << 25;
    }
    let newest_eq = r.newest.is_some() && r.newest == m.modified;
    if r.newest.is_some() {
        flags |= 1 << 26;
        if newest_eq {
            flags |= 1 << 27;
        }
    }
    let earliest_eq = r.earliest.is_some() && r.earliest == m.created;
    if r.earliest.is_some() {
        flags |= 1 << 28;
        if earliest_eq {
            flags |= 1 << 29;
        }
    }

    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(&COMPACT_DATA_MAGIC);
    write_u64_varint(&mut out, u64::from(flags));
    if let Some(obj) = m.object {
        write_u64_varint(&mut out, obj.volume);
        write_u128_varint(&mut out, obj.file);
    }
    if let Some(links) = m.links
        && links != 1
    {
        write_u64_varint(&mut out, links);
    }
    write_bytes_value(&mut out, m.bytes.apparent);
    write_bytes_value(&mut out, m.bytes.allocated);
    if let Some(c) = r.contribution
        && !contrib_matches
    {
        write_bytes_value(&mut out, c.apparent);
        write_bytes_value(&mut out, c.allocated);
    }
    if !leaf_counts {
        write_u64_varint(&mut out, r.counts.files);
        write_u64_varint(&mut out, r.counts.directories);
    }
    if let Some(s) = m.observed {
        write_i128_varint(&mut out, s.0);
    }
    if let Some(s) = m.object_observed
        && !obj_obs_eq
    {
        write_i128_varint(&mut out, s.0);
    }
    if let Some(s) = m.modified {
        write_i128_varint(&mut out, s.0);
    }
    if let Some(s) = m.created {
        write_i128_varint(&mut out, s.0);
    }
    if let Some(s) = r.newest
        && !newest_eq
    {
        write_i128_varint(&mut out, s.0);
    }
    if let Some(s) = r.earliest
        && !earliest_eq
    {
        write_i128_varint(&mut out, s.0);
    }
    Ok(out)
}

pub(in crate::index) fn decode_data(bytes: &[u8]) -> Result<Data, Error> {
    if !bytes.starts_with(&COMPACT_DATA_MAGIC) {
        return Ok(bincode::deserialize(bytes)?);
    }
    let mut input = &bytes[COMPACT_DATA_MAGIC.len()..];
    let flags = u32::try_from(read_u64_varint(&mut input)?)
        .map_err(|_| Error::Invalid("invalid compact entry flags"))?;
    let kind = decode_kind(flags)?;
    let direct = decode_coverage(flags >> 2)?;
    let coverage = decode_coverage(flags >> 4)?;
    let stale = (flags & (1 << 6)) != 0;
    let object = if (flags & (1 << 7)) != 0 {
        let volume = read_u64_varint(&mut input)?;
        let file = read_u128_varint(&mut input)?;
        Some(ObjectId { volume, file })
    } else {
        None
    };
    let links = if (flags & (1 << 8)) != 0 {
        Some(if (flags & (1 << 9)) != 0 {
            1
        } else {
            read_u64_varint(&mut input)?
        })
    } else {
        None
    };
    let bytes_val = ByteSizes {
        apparent: read_bytes(&mut input, flags >> 10)?,
        allocated: read_bytes(&mut input, flags >> 12)?,
    };
    let contribution = if (flags & (1 << 14)) != 0 {
        Some(if (flags & (1 << 15)) != 0 {
            bytes_val
        } else {
            ByteSizes {
                apparent: read_bytes(&mut input, flags >> 16)?,
                allocated: read_bytes(&mut input, flags >> 18)?,
            }
        })
    } else {
        None
    };
    let counts = if (flags & (1 << 20)) != 0 {
        Counts {
            files: 1,
            directories: 0,
        }
    } else {
        Counts {
            files: read_u64_varint(&mut input)?,
            directories: read_u64_varint(&mut input)?,
        }
    };
    let observed = if (flags & (1 << 21)) != 0 {
        Some(Stamp(read_i128_varint(&mut input)?))
    } else {
        None
    };
    let object_observed = if (flags & (1 << 22)) != 0 {
        if (flags & (1 << 23)) != 0 {
            observed
        } else {
            Some(Stamp(read_i128_varint(&mut input)?))
        }
    } else {
        None
    };
    let modified = if (flags & (1 << 24)) != 0 {
        Some(Stamp(read_i128_varint(&mut input)?))
    } else {
        None
    };
    let created = if (flags & (1 << 25)) != 0 {
        Some(Stamp(read_i128_varint(&mut input)?))
    } else {
        None
    };
    let newest = if (flags & (1 << 26)) != 0 {
        if (flags & (1 << 27)) != 0 {
            modified
        } else {
            Some(Stamp(read_i128_varint(&mut input)?))
        }
    } else {
        None
    };
    let earliest = if (flags & (1 << 28)) != 0 {
        if (flags & (1 << 29)) != 0 {
            created
        } else {
            Some(Stamp(read_i128_varint(&mut input)?))
        }
    } else {
        None
    };
    if !input.is_empty() {
        return Err(Error::Invalid("trailing bytes in compact index entry"));
    }
    Ok(Data {
        metadata: Metadata {
            kind,
            object,
            links,
            bytes: bytes_val,
            observed,
            object_observed,
            modified,
            created,
            direct,
            stale,
        },
        rollup: Rollup {
            coverage,
            contribution,
            counts,
            newest,
            earliest,
        },
    })
}

pub(in crate::index) fn record(
    id: i64,
    path: Vec<u8>,
    parent: Option<i64>,
    bytes: &[u8],
) -> Result<Record, Error> {
    Ok(Record {
        id: EntryId(id as u64),
        path: NativePath(path),
        parent: parent.map(|id| EntryId(id as u64)),
        data: decode_data(bytes)?,
    })
}

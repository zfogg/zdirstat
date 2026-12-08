use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Take},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use flate2::bufread::MultiGzDecoder;
use tar::Header;

use crate::snapshot::EntryKind;

use super::{
    ArchiveError,
    tree::{Member, Tree},
};

pub(super) const BLOCK: usize = 512;

pub(super) fn has_signature(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..BLOCK) else {
        return false;
    };
    if zero(header) {
        bytes.get(BLOCK..2 * BLOCK).is_some_and(zero)
    } else {
        valid_header(Header::from_byte_slice(header))
    }
}

fn valid_header(header: &Header) -> bool {
    let bytes = header.as_bytes();
    let checksum = bytes[..148]
        .iter()
        .chain(&bytes[156..])
        .map(|&byte| u32::from(byte))
        .sum::<u32>()
        + 8 * u32::from(b' ');
    header.cksum().is_ok_and(|stored| stored == checksum)
}

pub(super) fn read_plain(file: File, length: u64, tree: &mut Tree) -> Result<(), ArchiveError> {
    walk(
        Input::Plain {
            reader: BufReader::new(file),
            length,
            position: 0,
        },
        tree,
        false,
    )
}

pub(super) fn read_gzip(file: File, length: u64, tree: &mut Tree) -> Result<(), ArchiveError> {
    if length > tree.limits.max_stream_bytes {
        return Err(ArchiveError::Limit("encoded gzip stream length"));
    }
    let reader = MultiGzDecoder::new(BufReader::new(file.take(length)));
    walk(
        Input::Gzip {
            reader,
            remaining: tree.limits.max_stream_bytes,
        },
        tree,
        true,
    )
}

fn walk(mut input: Input, tree: &mut Tree, gzip: bool) -> Result<(), ArchiveError> {
    let mut bytes = [0_u8; BLOCK];
    let mut first = true;
    let mut metadata_left = tree.limits.max_metadata_bytes;
    let mut pending = Extensions::default();
    let mut global_modified = None;
    loop {
        let count = input.fill(&mut bytes)?;
        if first && gzip && !(count == BLOCK && zero(&bytes)) && !has_signature(&bytes[..count]) {
            return if bytes.get(257..262) == Some(b"ustar") {
                Err(ArchiveError::corrupt("invalid TAR header inside gzip"))
            } else {
                Err(ArchiveError::Unsupported(
                    "gzip stream does not contain a TAR archive",
                ))
            };
        }
        first = false;
        if count != BLOCK {
            return Err(ArchiveError::corrupt("missing TAR header or end marker"));
        }
        if zero(&bytes) {
            if pending.is_pending() {
                return Err(ArchiveError::corrupt(
                    "TAR extension has no following member",
                ));
            }
            return input.finish(metadata_left);
        }
        tree.record()?;
        let header = Header::from_byte_slice(&bytes);
        if !valid_header(header) {
            return Err(ArchiveError::corrupt("invalid TAR header checksum"));
        }
        let ty = header.entry_type();
        let mut length = header
            .entry_size()
            .map_err(|_| ArchiveError::corrupt("invalid TAR size"))?;
        if ty.is_gnu_sparse() {
            return Err(ArchiveError::Unsupported("GNU sparse TAR member"));
        }
        if ty.is_pax_global_extensions() || ty.is_pax_local_extensions() {
            let data = input.extension(length, &mut metadata_left)?;
            let pax = parse_pax(&data, tree.limits.max_path_bytes)?;
            if ty.is_pax_global_extensions() {
                if pax.path.is_some() || pax.size.is_some() || pending.is_pending() {
                    return Err(ArchiveError::Unsupported(
                        "global PAX path, size or nested extension",
                    ));
                }
                if let Some(modified) = pax.modified {
                    global_modified = modified;
                }
            } else if pending.pax.replace(pax).is_some() {
                return Err(ArchiveError::corrupt("repeated local PAX header"));
            }
            continue;
        }
        if ty.is_gnu_longname() || ty.is_gnu_longlink() {
            if length > (tree.limits.max_path_bytes as u64).saturating_add(1) {
                return Err(ArchiveError::Limit("GNU TAR long name length"));
            }
            let mut name = input.extension(length, &mut metadata_left)?;
            if name.last() == Some(&0) {
                name.pop();
            }
            if ty.is_gnu_longname() {
                if pending.long_name.replace(name).is_some() {
                    return Err(ArchiveError::corrupt("repeated GNU TAR long name"));
                }
            } else if std::mem::replace(&mut pending.long_link, true) {
                return Err(ArchiveError::corrupt("repeated GNU TAR long link"));
            }
            continue;
        }
        let Extensions { long_name, pax, .. } = std::mem::take(&mut pending);
        let pax = pax.unwrap_or_default();
        let path = header.path_bytes();
        let name = pax
            .path
            .as_deref()
            .or(long_name.as_deref())
            .unwrap_or(&path);
        if let Some(size) = pax.size {
            length = size;
        }
        tree.member_length(length)?;
        let kind = if ty.is_symlink() {
            EntryKind::Symlink
        } else if ty.is_dir() {
            EntryKind::Directory
        } else if ty.is_file() || ty.is_contiguous() {
            EntryKind::File
        } else if ty.is_hard_link()
            || ty.is_character_special()
            || ty.is_block_special()
            || ty.is_fifo()
        {
            EntryKind::Other
        } else {
            return Err(ArchiveError::Unsupported("TAR member type"));
        };
        let modified = pax.modified.unwrap_or_else(|| {
            global_modified.or_else(|| {
                let field = &header.as_old().mtime;
                if field.iter().all(|&byte| matches!(byte, 0 | b' ')) {
                    return None;
                }
                UNIX_EPOCH.checked_add(Duration::from_secs(header.mtime().ok()?))
            })
        });
        input.skip(padded(length)?)?;
        tree.add(
            name,
            Member {
                kind,
                length,
                modified,
                compressed: None,
            },
        )?;
    }
}

fn zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == 0)
}

fn padded(length: u64) -> Result<u64, ArchiveError> {
    let block = BLOCK as u64;
    length
        .checked_add(block - 1)
        .map(|bytes| bytes / block * block)
        .ok_or(ArchiveError::Limit("TAR record length"))
}

#[derive(Default)]
struct Extensions {
    long_name: Option<Vec<u8>>,
    long_link: bool,
    pax: Option<Pax>,
}

impl Extensions {
    fn is_pending(&self) -> bool {
        self.long_name.is_some() || self.long_link || self.pax.is_some()
    }
}

#[derive(Default)]
struct Pax {
    path: Option<Vec<u8>>,
    size: Option<u64>,
    modified: Option<Option<SystemTime>>,
}

fn parse_pax(mut data: &[u8], max_path: usize) -> Result<Pax, ArchiveError> {
    let mut pax = Pax::default();
    while !data.is_empty() {
        let invalid = || ArchiveError::corrupt("invalid PAX record length or framing");
        let space = data
            .iter()
            .position(|&byte| byte == b' ')
            .ok_or_else(invalid)?;
        let length = decimal(&data[..space])
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(invalid)?;
        let record = data
            .get(space + 1..length)
            .and_then(|line| line.strip_suffix(b"\n"))
            .ok_or_else(invalid)?;
        data = &data[length..];
        let equal = record
            .iter()
            .position(|&byte| byte == b'=')
            .ok_or_else(invalid)?;
        let (key, value) = (&record[..equal], &record[equal + 1..]);
        match key {
            b"path" if value.len() > max_path => {
                return Err(ArchiveError::Limit("PAX path length"));
            }
            b"path" => pax.path = (!value.is_empty()).then(|| value.to_vec()),
            b"size" => {
                pax.size = if value.is_empty() {
                    None
                } else {
                    Some(decimal(value).ok_or_else(|| ArchiveError::corrupt("invalid PAX size"))?)
                }
            }
            b"mtime" => pax.modified = Some(pax_time(value)),
            b"SCHILY.filetype" if value == b"sparse" => {
                return Err(ArchiveError::Unsupported("sparse PAX TAR member"));
            }
            _ if key.starts_with(b"GNU.sparse.") => {
                return Err(ArchiveError::Unsupported("sparse PAX TAR member"));
            }
            _ => {}
        }
    }
    Ok(pax)
}

fn decimal(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn pax_time(value: &[u8]) -> Option<SystemTime> {
    let (negative, digits) = match value.strip_prefix(b"-") {
        Some(digits) => (true, digits),
        None => (false, value),
    };
    let mut parts = digits.splitn(2, |&byte| byte == b'.');
    let seconds = decimal(parts.next()?)?;
    let nanos = if let Some(fraction) = parts.next() {
        if fraction.is_empty() || !fraction.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let digits = fraction.len().min(9);
        decimal(&fraction[..digits])? as u32 * 10_u32.pow(9 - digits as u32)
    } else {
        0
    };
    let offset = Duration::new(seconds, nanos);
    if negative {
        UNIX_EPOCH.checked_sub(offset)
    } else {
        UNIX_EPOCH.checked_add(offset)
    }
}

enum Input {
    Plain {
        reader: BufReader<File>,
        length: u64,
        position: u64,
    },
    Gzip {
        reader: MultiGzDecoder<BufReader<Take<File>>>,
        remaining: u64,
    },
}

impl Input {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, ArchiveError> {
        match self {
            Self::Plain {
                reader,
                length,
                position,
            } => {
                let allowed = (*length - *position).min(buffer.len() as u64) as usize;
                let count = read(reader, &mut buffer[..allowed]).map_err(ArchiveError::Io)?;
                *position += count as u64;
                Ok(count)
            }
            Self::Gzip { reader, remaining } => {
                let allowed = (*remaining).min(buffer.len() as u64) as usize;
                if allowed == 0 {
                    return if read(reader, &mut [0]).map_err(gzip_error)? == 0 {
                        Ok(0)
                    } else {
                        Err(ArchiveError::Limit("decoded gzip stream length"))
                    };
                }
                let n = read(reader, &mut buffer[..allowed]).map_err(gzip_error)?;
                *remaining -= n as u64;
                Ok(n)
            }
        }
    }

    fn fill(&mut self, buffer: &mut [u8]) -> Result<usize, ArchiveError> {
        let mut filled = 0;
        while filled < buffer.len() {
            let bytes = self.read(&mut buffer[filled..])?;
            if bytes == 0 {
                break;
            }
            filled += bytes;
        }
        Ok(filled)
    }

    fn skip(&mut self, count: u64) -> Result<(), ArchiveError> {
        if let Self::Plain {
            reader,
            length,
            position,
        } = self
        {
            let end = position
                .checked_add(count)
                .filter(|&end| end <= *length)
                .ok_or_else(|| ArchiveError::corrupt("truncated TAR member"))?;
            if let Ok(distance) = i64::try_from(count) {
                reader.seek_relative(distance).map_err(ArchiveError::Io)?;
            } else {
                reader
                    .seek(SeekFrom::Start(end))
                    .map_err(ArchiveError::Io)?;
            }
            *position = end;
            return Ok(());
        }
        let mut buffer = [0; 8192];
        let mut left = count;
        while left > 0 {
            let n = left.min(buffer.len() as u64) as usize;
            let read = self.read(&mut buffer[..n])?;
            if read == 0 {
                return Err(ArchiveError::corrupt("truncated gzip TAR member"));
            }
            left -= read as u64;
        }
        Ok(())
    }

    fn extension(&mut self, length: u64, budget: &mut u64) -> Result<Vec<u8>, ArchiveError> {
        let extension_limit = (1 << 20).min(*budget);
        if length > extension_limit {
            return Err(ArchiveError::Limit("TAR extension metadata"));
        }
        *budget -= length;
        let mut data = vec![0; length as usize];
        if self.fill(&mut data)? != data.len() {
            return Err(ArchiveError::corrupt("truncated TAR extension"));
        }
        self.skip(padded(length)? - length)?;
        Ok(data)
    }

    fn finish(&mut self, mut budget: u64) -> Result<(), ArchiveError> {
        let mut footer = [0; BLOCK];
        if self.fill(&mut footer)? != BLOCK || !zero(&footer) {
            return Err(ArchiveError::corrupt("invalid second TAR end block"));
        }
        // Consume the gzip trailer and check its checksum without retaining decoded data.
        let mut tail = [0; 8192];
        loop {
            let n = self.read(&mut tail)?;
            if n == 0 {
                return Ok(());
            }
            budget = budget
                .checked_sub(n as u64)
                .ok_or(ArchiveError::Limit("TAR end padding"))?;
            if !zero(&tail[..n]) {
                return Err(ArchiveError::corrupt(
                    "unexpected data after TAR end marker",
                ));
            }
        }
    }
}

fn read(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn gzip_error(error: io::Error) -> ArchiveError {
    if matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    ) {
        ArchiveError::corrupt(format!("gzip: {error}"))
    } else {
        ArchiveError::Io(error)
    }
}

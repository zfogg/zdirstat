use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use super::{BackingImage, Compaction};

pub(super) fn raw(image: &mut BackingImage, capacity: Option<u64>, length: u64) {
    image.set_format("Host filesystem", "Raw disk", capacity);
    image.evidence = Some(
        if image
            .host_allocated
            .is_some_and(|allocated| allocated < length)
        {
            "The backing file is sparse or compressed. Host allocation records its current footprint."
        } else {
            "Releasing host extents depends on guest discard and the backing filesystem."
        },
    );
}

pub(super) fn qcow2(path: &Path, image: &mut BackingImage) -> io::Result<()> {
    image.provider = Some("QEMU");
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut header = [0; 104];
    file.read_exact(&mut header[..72])?;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid or unsupported QCOW2 header",
        )
    };
    let u32_at =
        |bytes: &[u8], offset| u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let u64_at =
        |bytes: &[u8], offset| u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap());
    let version = u32_at(&header, 4);
    let cluster_bits = u32_at(&header, 20);
    let capacity = u64_at(&header, 24);
    if &header[..4] != b"QFI\xfb"
        || !matches!(version, 2 | 3)
        || !(9..=21).contains(&cluster_bits)
        || length < 1 << cluster_bits
        || capacity == 0
        || capacity > i64::MAX as u64
    {
        return Err(invalid());
    }
    let cluster_size = 1 << cluster_bits;
    let region = |offset: u64, bytes: u64| {
        offset >= cluster_size
            && offset.is_multiple_of(cluster_size)
            && bytes != 0
            && offset.checked_add(bytes).is_some_and(|end| end <= length)
    };
    if !region(u64_at(&header, 40), u64::from(u32_at(&header, 36)) * 8)
        || !region(
            u64_at(&header, 48),
            u64::from(u32_at(&header, 56)) * cluster_size,
        )
    {
        return Err(invalid());
    }
    let mut incompatible = 0;
    if version == 3 {
        file.read_exact(&mut header[72..])?;
        let header_length = u64::from(u32_at(&header, 100));
        if !(104..=1 << cluster_bits).contains(&header_length) || !header_length.is_multiple_of(8) {
            return Err(invalid());
        }
        incompatible = u64_at(&header, 72);
    }
    image.set_format("QEMU", "QCOW2", Some(capacity));
    let backing_file = u64_at(&header, 8) != 0;
    let encryption = u32_at(&header, 32) != 0;
    let snapshots = u32_at(&header, 60) != 0;
    if backing_file || encryption || snapshots || incompatible != 0 {
        image.evidence =
            Some("Backing-chain, snapshot, encryption or format features require provider review.");
    } else if image.host_allocated.is_some_and(|bytes| bytes > 0) {
        image.compaction = Compaction::MayBenefit;
        image.evidence = Some(
            "QCOW2 allocates clusters on demand. Provider inspection must establish which clusters a rewrite or discard could release.",
        );
    }
    Ok(())
}

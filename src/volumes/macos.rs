use std::{
    collections::HashSet,
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    ptr,
    sync::mpsc,
    thread,
    time::Duration,
};

use plist::Value;

use super::{
    Activity, BackingImage, Compaction, FilesystemSpace, ImageTarget, MountedVolume, Report,
    existing_file, host_allocation,
};

pub(super) fn discover(report: &mut Report) -> Vec<ImageTarget> {
    match mounted() {
        Ok(mounts) => report.mounts = mounts,
        Err(error) => report
            .issues
            .push(format!("Mount inventory unavailable: {error}")),
    }
    let mut targets = match hdiutil(&["info".as_ref(), "-plist".as_ref()]).and_then(attached_images)
    {
        Ok(attached) => attached,
        Err(error) => {
            report
                .issues
                .push(format!("Apple disk image attachments unavailable: {error}"));
            Vec::new()
        }
    };
    if let Some(home) = std::env::var_os("HOME") {
        let directory =
            PathBuf::from(home).join("Library/Containers/com.docker.docker/Data/vms/0/data");
        for name in ["Docker.raw", "Docker.qcow2"] {
            existing_file(
                &mut targets,
                directory.join(name),
                "Docker Desktop",
                &mut report.issues,
            );
        }
    }
    targets
}

fn attached_images(data: Value) -> io::Result<Vec<ImageTarget>> {
    let images = data
        .as_dictionary()
        .and_then(|data| data.get("images"))
        .and_then(Value::as_array)
        .ok_or_else(|| io::Error::other("Unexpected hdiutil info response"))?;
    Ok(images
        .iter()
        .filter_map(|image| {
            let image = image.as_dictionary()?;
            let path = PathBuf::from(image.get("image-path")?.as_string()?);
            if !path.is_absolute() {
                return None;
            }
            let mut target = ImageTarget::new(path);
            target.activity = Activity::Active;
            if let Some(entities) = image.get("system-entities").and_then(Value::as_array) {
                target.mounts.extend(entities.iter().filter_map(|entity| {
                    let path = entity.as_dictionary()?.get("mount-point")?.as_string()?;
                    Some(PathBuf::from(path))
                }));
            }
            Some(target)
        })
        .collect())
}

pub(super) fn inspect(path: &Path, metadata: &fs::Metadata, image: &mut BackingImage) {
    image.provider = Some("Apple Disk Images");
    match hdiutil(&[
        "imageinfo".as_ref(),
        path.as_os_str(),
        "-plist".as_ref(),
        "-stdinpass".as_ref(),
    ])
    .and_then(|data| apple_format(&data))
    {
        Ok((format, capacity, compactable)) => {
            image.set_format("Apple Disk Images", format, capacity);
            image.compaction = if compactable {
                Compaction::MayBenefit
            } else {
                Compaction::Unsupported
            };
            image.evidence = Some(if compactable {
                "Apple reports a sparse disk image. The provider can release unused bands on supported guest filesystems."
            } else {
                "The Apple image provider does not report a compactable sparse format."
            });
            if metadata.is_dir() && format == "Sparse bundle" {
                match bundle_allocation(path, metadata) {
                    Ok(bytes) => image.host_allocated = Some(bytes),
                    Err(error) => image.issues.push(error.to_string()),
                }
            }
        }
        Err(error) => image.issues.push(error.to_string()),
    }
    if metadata.is_file() {
        image.host_allocated = host_allocation(path, &mut image.issues);
    }
}

fn apple_format(data: &Value) -> io::Result<(&'static str, Option<u64>, bool)> {
    let data = data
        .as_dictionary()
        .ok_or_else(|| io::Error::other("Unexpected hdiutil imageinfo response"))?;
    let capacity = data
        .get("Size Information")
        .and_then(Value::as_dictionary)
        .and_then(|sizes| sizes.get("Total Bytes"))
        .and_then(Value::as_unsigned_integer);
    match data.get("Format").and_then(Value::as_string) {
        Some("SPRS" | "UDSP") => Ok(("Sparse image", capacity, true)),
        Some("UDSB") => Ok(("Sparse bundle", capacity, true)),
        Some(_) => Ok(("Apple disk image", capacity, false)),
        None => Err(io::Error::other("hdiutil did not report an image format")),
    }
}

fn bundle_allocation(path: &Path, metadata: &fs::Metadata) -> io::Result<u64> {
    let mut total = 0u64;
    let mut observed = HashSet::new();
    let mut pending = vec![path.to_owned()];
    while let Some(path) = pending.pop() {
        let item = fs::symlink_metadata(&path)?;
        if item.dev() != metadata.dev() || !(item.is_file() || item.is_dir()) {
            return Err(io::Error::other(
                "Unexpected link, mount, or special entry in sparse bundle",
            ));
        }
        if observed.insert(item.ino()) {
            total = item
                .blocks()
                .checked_mul(512)
                .and_then(|bytes| total.checked_add(bytes))
                .ok_or_else(|| io::Error::other("Sparse bundle allocation overflow"))?;
            if item.is_dir() {
                for child in fs::read_dir(&path)? {
                    pending.push(child?.path());
                }
            }
        }
    }
    Ok(total)
}

fn hdiutil(args: &[&OsStr]) -> io::Result<Value> {
    let result = super::provider::output(
        Command::new("/usr/bin/hdiutil").args(args),
        super::provider::TIMEOUT,
    )
    .map_err(|error| io::Error::new(error.kind(), format!("hdiutil: {error}")))?;
    Value::from_reader_xml(result.as_slice()).map_err(io::Error::other)
}

fn mounted() -> io::Result<Vec<MountedVolume>> {
    let fresh = refresh_mounts(|| mount_records(libc::MNT_WAIT), Duration::from_secs(1));
    let (records, cached_warning) = match fresh {
        Ok(records) => (records, None),
        Err(error) => (
            mount_records(libc::MNT_NOWAIT)?,
            Some(format!("Cached filesystem usage: {error}")),
        ),
    };
    let os = |field: &[libc::c_char]| {
        let bytes: Vec<_> = field
            .iter()
            .take_while(|&&byte| byte != 0)
            .map(|&byte| byte as u8)
            .collect();
        OsStr::from_bytes(&bytes).to_owned()
    };
    Ok(records
        .into_iter()
        .map(|entry| {
            let space = FilesystemSpace::from_counts(
                entry.f_blocks,
                entry.f_bfree,
                entry.f_bavail,
                entry.f_bsize.into(),
            );
            MountedVolume {
                mount: os(&entry.f_mntonname).into(),
                source: os(&entry.f_mntfromname).into(),
                filesystem: Some(os(&entry.f_fstypename).to_string_lossy().into_owned()),
                space,
                issue: space
                    .is_none()
                    .then(|| "Filesystem reported inconsistent or overflowing counters".into())
                    .or_else(|| cached_warning.clone()),
            }
        })
        .collect())
}

fn refresh_mounts(
    sample: impl FnOnce() -> io::Result<Vec<libc::statfs>> + Send + 'static,
    timeout: Duration,
) -> io::Result<Vec<libc::statfs>> {
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new().spawn(move || {
        let _ = send.send(sample());
    })?;
    receive.recv_timeout(timeout).map_err(|error| {
        let kind = match error {
            mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
            mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::Other,
        };
        io::Error::new(kind, format!("Mount usage refresh failed: {error}"))
    })?
}

fn mount_records(flags: libc::c_int) -> io::Result<Vec<libc::statfs>> {
    // SAFETY: A null buffer requests the current number of mount records.
    let count = unsafe { libc::getfsstat(ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut records = vec![libc::statfs::default(); count as usize + 16];
    loop {
        let length = std::mem::size_of_val(records.as_slice())
            .try_into()
            .map_err(|_| io::Error::other("Mount table exceeds native buffer size"))?;
        // SAFETY: The buffer contains initialized statfs storage of the declared byte length.
        let count = unsafe { libc::getfsstat(records.as_mut_ptr(), length, flags) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if (count as usize) < records.len() {
            records.truncate(count as usize);
            break;
        }
        records.resize(records.len() + 16, libc::statfs::default());
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_mount_refresh_leaves_the_cached_table_available() {
        let (release, blocked) = mpsc::channel::<()>();
        let result = refresh_mounts(
            move || {
                let _ = blocked.recv();
                Ok(Vec::new())
            },
            Duration::from_millis(25),
        );
        drop(release);
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
        assert!(!mount_records(libc::MNT_NOWAIT).unwrap().is_empty());
    }
}

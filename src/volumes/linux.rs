use std::{ffi::OsStr, fs, io, os::unix::ffi::OsStrExt, path::Path};

use super::{Activity, ImageTarget, MountedVolume, Report, existing_file, mount_usage, unix};

struct Mount<'data> {
    device: &'data str,
    path: &'data [u8],
    source: &'data [u8],
    filesystem: &'data str,
}

pub(super) fn discover(report: &mut Report) -> Vec<ImageTarget> {
    let mount_info = match fs::read("/proc/self/mountinfo") {
        Ok(info) => info,
        Err(error) => {
            report
                .issues
                .push(format!("Mount inventory unavailable: {error}"));
            Vec::new()
        }
    };
    let mut targets = loop_devices(Path::new("/sys/class/block"), &mut report.issues);
    let mut mounts = Vec::new();
    for line in mount_info
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let Some(mount) = parse_mount(line) else {
            report
                .issues
                .push("A mountinfo entry could not be parsed.".into());
            continue;
        };
        if matches!(
            mount.filesystem,
            "proc"
                | "sysfs"
                | "devpts"
                | "cgroup"
                | "cgroup2"
                | "debugfs"
                | "tracefs"
                | "securityfs"
                | "bpf"
                | "pstore"
                | "configfs"
                | "mqueue"
                | "hugetlbfs"
                | "fusectl"
                | "nsfs"
                | "rpc_pipefs"
                | "binfmt_misc"
                | "autofs"
        ) {
            continue;
        }
        let path = decode(mount.path);
        // Resolve the kernel device number, which also identifies loop partitions and bind mounts.
        let device = Path::new("/sys/dev/block").join(mount.device);
        if let Ok(device) = device.canonicalize()
            && let Some(target) = targets
                .iter_mut()
                .find_map(|(loop_path, target)| device.starts_with(loop_path).then_some(target))
        {
            target.mounts.push(path.clone());
        }
        // Prefer block devices and common local virtual filesystems. The same deadline
        // still applies to every query, including FUSE and unfamiliar network providers.
        let lower_priority = mount.device.starts_with("0:")
            && !matches!(mount.filesystem, "overlay" | "tmpfs" | "ramfs");
        mounts.push((
            lower_priority,
            MountedVolume {
                mount: path,
                source: decode(mount.source),
                filesystem: Some(mount.filesystem.into()),
                space: None,
                issue: None,
            },
        ));
    }
    mounts.sort_by_key(|(lower_priority, _)| *lower_priority);
    report
        .mounts
        .extend(mounts.into_iter().map(|(_, mount)| mount));
    mount_usage::fill_usage(&mut report.mounts, mount_usage::BUDGET, |path| {
        (unix::space(path), None)
    });

    let mut targets: Vec<_> = targets.into_iter().map(|(_, target)| target).collect();
    if let Some(home) = std::env::var_os("HOME") {
        let directory = std::path::PathBuf::from(home).join(".docker/desktop/vms/0/data");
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

fn loop_devices(root: &Path, issues: &mut Vec<String>) -> Vec<(std::path::PathBuf, ImageTarget)> {
    let dirs = match fs::read_dir(root) {
        Ok(dirs) => dirs,
        Err(error) => {
            issues.push(format!("Loop device inspection unavailable: {error}"));
            return Vec::new();
        }
    };
    let mut devices = Vec::new();
    for entry in dirs {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(format!("Loop device listing incomplete: {error}"));
                continue;
            }
        };
        let name = entry.file_name();
        if !name
            .as_bytes()
            .strip_prefix(b"loop")
            .is_some_and(|rest| !rest.is_empty() && rest.iter().all(u8::is_ascii_digit))
        {
            continue;
        }
        let dir = entry.path();
        let backing = match fs::read(dir.join("loop/backing_file")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                issues.push(format!(
                    "Loop attachment evidence unavailable for {name:?}: {error}"
                ));
                continue;
            }
        };
        let path = Path::new(OsStr::from_bytes(
            backing.strip_suffix(b"\n").unwrap_or(&backing),
        ));
        if !path.is_absolute() {
            issues.push(format!(
                "Loop device {name:?} did not report an absolute backing path."
            ));
            continue;
        }
        if let Ok(device) = dir.canonicalize() {
            let sectors = read_count(&dir.join("size"));
            let discard = read_count(&dir.join("queue/discard_max_bytes"));
            let mut target = ImageTarget::new(path.to_owned());
            target.owner = Some("Linux loop device".into());
            target.activity = Activity::Active;
            target.raw_capacity = sectors.and_then(|value| value.checked_mul(512));
            target.raw_attachment = true;
            target.discard_supported = discard.is_some_and(|bytes| bytes > 0);
            devices.push((device, target));
        }
    }
    devices
}

fn read_count(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn parse_mount(line: &[u8]) -> Option<Mount<'_>> {
    let mut fields = line.split(|&byte| byte == b' ');
    let device = std::str::from_utf8(fields.nth(2)?).ok()?;
    let (major, minor) = device.split_once(':')?;
    major.parse::<u32>().ok()?;
    minor.parse::<u32>().ok()?;
    let path = fields.nth(1)?;
    fields.find(|field| *field == b"-")?;
    let filesystem = std::str::from_utf8(fields.next()?).ok()?;
    let source = fields.next()?;
    Some(Mount {
        device,
        path,
        source,
        filesystem,
    })
}

fn decode(field: &[u8]) -> std::path::PathBuf {
    let mut decoded = Vec::new();
    let mut input = field;
    while let Some((&byte, rest)) = input.split_first() {
        if byte == b'\\'
            && let Some(escape) = rest.get(..3)
            && let Some(byte) = match escape {
                b"040" => Some(b' '),
                b"011" => Some(b'\t'),
                b"012" => Some(b'\n'),
                b"134" => Some(b'\\'),
                _ => None,
            }
        {
            decoded.push(byte);
            input = &rest[3..];
        } else {
            decoded.push(byte);
            input = rest;
        }
    }
    Path::new(OsStr::from_bytes(&decoded)).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_fields_preserve_native_paths() {
        let mount =
            parse_mount(b"1 2 7:12 / /mnt/a\\040b\\134\xff rw shared:8 - ext4 /dev/loop12 rw")
                .unwrap();
        assert_eq!(mount.device, "7:12");
        assert_eq!(mount.filesystem, "ext4");
        assert_eq!(decode(mount.path).as_os_str().as_bytes(), b"/mnt/a b\\\xff");
        assert_eq!(decode(mount.source), Path::new("/dev/loop12"));
        assert!(parse_mount(b"1 2 ../../etc / /missing rw - ext4 /dev/loop12 rw").is_none());
        assert!(parse_mount(b"1 2 7:12 / /missing rw").is_none());
    }
}

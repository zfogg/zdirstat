use std::{fs, path::Path, process::Command};

use zdirstat::{
    map::Glyphs,
    volumes::{self, Activity, BackingImage, Compaction, FilesystemSpace, MountedVolume, Report},
};

fn qcow_header(path: &Path, features: u64) {
    let mut cluster = [0; 4 * 4096];
    cluster[..4].copy_from_slice(b"QFI\xfb");
    cluster[4..8].copy_from_slice(&3u32.to_be_bytes());
    cluster[20..24].copy_from_slice(&12u32.to_be_bytes());
    cluster[24..32].copy_from_slice(&(1u64 << 30).to_be_bytes());
    cluster[36..40].copy_from_slice(&512u32.to_be_bytes());
    cluster[40..48].copy_from_slice(&(3u64 * 4096).to_be_bytes());
    cluster[48..56].copy_from_slice(&4096u64.to_be_bytes());
    cluster[56..60].copy_from_slice(&1u32.to_be_bytes());
    cluster[72..80].copy_from_slice(&features.to_be_bytes());
    cluster[96..100].copy_from_slice(&4u32.to_be_bytes());
    cluster[100..104].copy_from_slice(&104u32.to_be_bytes());
    cluster[4096..4104].copy_from_slice(&8192u64.to_be_bytes());
    cluster[8192..8200].copy_from_slice(&[0, 1, 0, 1, 0, 1, 0, 1]);
    fs::write(path, cluster).unwrap();
}

#[test]
fn explicit_images_distinguish_capacity_from_host_allocation_and_partial_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let good = tmp.path().join("wide 文.qcow2");
    let chained = tmp.path().join("external.qcow2");
    let corrupt = tmp.path().join("truncated.qcow2");
    let raw = tmp.path().join("raw.img");
    let unsupported = tmp.path().join("ordinary.bin");
    let missing = tmp.path().join("missing.raw");
    qcow_header(&good, 0);
    qcow_header(&chained, 4);
    fs::write(&corrupt, b"QFI\xfb").unwrap();
    fs::write(&unsupported, b"not a recognized image").unwrap();
    fs::File::create(&raw)
        .unwrap()
        .set_len(8 * 1024 * 1024)
        .unwrap();

    let report = volumes::inspect(&[
        good.clone(),
        good.clone(),
        chained.clone(),
        corrupt.clone(),
        raw.clone(),
        unsupported.clone(),
        missing.clone(),
        tmp.path().to_owned(),
    ]);
    let find = |path: &Path| {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        report
            .images
            .iter()
            .find(|image| image.path == path)
            .unwrap()
    };
    let image = find(&good);
    assert_eq!(image.logical_capacity, Some(1 << 30));
    assert!(image.host_allocated.unwrap() < 1 << 30);
    assert_eq!(image.activity, Activity::Unknown);
    assert_eq!(image.provider, Some("QEMU"));
    assert_eq!(image.compaction, Compaction::MayBenefit);
    assert_eq!(image.unwritten_extent_upper_bound, None);
    assert!(image.guest_mounts.is_empty());
    assert_eq!(
        report
            .images
            .iter()
            .filter(|candidate| candidate.path == image.path)
            .count(),
        1
    );

    assert_eq!(find(&chained).compaction, Compaction::Unknown);
    assert!(find(&chained).evidence.unwrap().contains("provider review"));
    assert!(find(&corrupt).logical_capacity.is_none());
    assert!(!find(&corrupt).issues.is_empty());
    assert_eq!(find(&raw).logical_capacity, Some(8 * 1024 * 1024));
    assert!(find(&unsupported).host_allocated.is_some());
    assert!(find(&unsupported).format.is_none());
    assert!(!find(&unsupported).issues.is_empty());
    assert!(find(&missing).host_allocated.is_none());
    assert!(!find(&missing).issues.is_empty());
    assert!(!find(tmp.path()).issues.is_empty());
    assert_eq!(fs::metadata(&good).unwrap().len(), 16384);
}

#[test]
fn guest_deletion_changes_free_space_without_claiming_host_recovery() {
    let mount = Path::new("/fixture/guest").to_owned();
    let mut report = Report {
        mounts: vec![MountedVolume {
            mount: mount.clone(),
            source: "/dev/fixture".into(),
            filesystem: Some("fixture".into()),
            space: Some(FilesystemSpace {
                capacity: 128,
                free: 32,
                available: 24,
            }),
            issue: None,
        }],
        images: vec![BackingImage {
            path: "/fixture/disk.raw".into(),
            owner: Some("Fixture VM".into()),
            provider: Some("Fixture provider"),
            format: Some("Raw disk"),
            logical_capacity: Some(256),
            host_allocated: Some(96),
            activity: Activity::Active,
            guest_mounts: vec![mount],
            compaction: Compaction::MayBenefit,
            unwritten_extent_upper_bound: None,
            evidence: Some("The guest can advertise unused blocks."),
            issues: Vec::new(),
        }],
        ..Report::default()
    };
    let before = report.lines(Glyphs::Utf8).join("\n");
    let space = report.mounts[0].space.as_mut().unwrap();
    space.free += 32;
    space.available += 32;
    let after = report.lines(Glyphs::Utf8).join("\n");
    for rendered in [&before, &after] {
        assert!(rendered.contains("Image logical capacity: 256 B | Host allocated: 96 B"));
        assert!(rendered.contains("Activity: active (attached)"));
        assert!(rendered.contains("Host reclaim estimate: unknown"));
    }
    assert!(before.contains("Guest filesystem free at /fixture/guest: 32 B"));
    assert!(after.contains("Guest filesystem free at /fixture/guest: 64 B"));
}

#[test]
fn executable_exposes_the_same_volume_view_and_validates_options() {
    let tmp = tempfile::tempdir().unwrap();
    let image = tmp.path().join("report 文.qcow2");
    qcow_header(&image, 0);
    let run = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
        command.env("PROGRAMDATA", tmp.path().join("programdata"));
        command.env("APPDATA", tmp.path().join("appdata"));
        command
    };
    let output = run()
        .args(["--volumes", "--disk-image"])
        .arg(&image)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Mounted filesystems\n"));
    assert!(stdout.contains("Filesystem capacity:"));
    assert!(stdout.contains("Backing images\n"));
    assert!(stdout.contains("report 文.qcow2"));
    assert!(stdout.contains("Image logical capacity: 1073741824 B"));
    assert!(stdout.contains("Host reclaim estimate: unknown"));
    assert!(!stdout.contains('\x1b'));

    let output = run().arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("--volumes"));
    for args in [
        ["--disk-image", "unsupported.raw"],
        ["--volumes", "."],
        ["--volumes", "--metric=apparent"],
        ["--volumes", "--format=png"],
    ] {
        let output = run().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    let output = run().args(["--volumes", "--tui"]).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires an interactive terminal"));
}

#[test]
fn terminal_labels_escape_control_characters_in_provider_data() {
    let mut report = Report::default();
    report.issues.push("provider\x1b[2J\nnew line".into());
    let lines = report.lines(Glyphs::Utf8);
    assert!(lines.last().unwrap().contains("provider"));
    assert!(!lines.iter().any(|line| line.contains(['\x1b', '\n'])));
}

#[cfg(windows)]
#[test]
fn windows_virtual_disk_reports_fixed_and_dynamic_allocation() {
    use std::{
        os::windows::{
            ffi::OsStrExt,
            io::{FromRawHandle, OwnedHandle},
        },
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::Storage::Vhd::{
        CREATE_VIRTUAL_DISK_FLAG_FULL_PHYSICAL_ALLOCATION, CREATE_VIRTUAL_DISK_FLAG_NONE,
        CREATE_VIRTUAL_DISK_PARAMETERS, CREATE_VIRTUAL_DISK_PARAMETERS_0,
        CREATE_VIRTUAL_DISK_PARAMETERS_0_1, CREATE_VIRTUAL_DISK_VERSION_2, CreateVirtualDisk,
        VIRTUAL_DISK_ACCESS_NONE, VIRTUAL_STORAGE_TYPE, VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
        VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };

    const SIZE: u64 = 32 * 1024 * 1024;
    let temporary = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for (name, flags) in [
        ("dynamic.vhdx", CREATE_VIRTUAL_DISK_FLAG_NONE),
        (
            "fixed.vhdx",
            CREATE_VIRTUAL_DISK_FLAG_FULL_PHYSICAL_ALLOCATION,
        ),
    ] {
        let path = temporary.path().join(name);
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let storage = VIRTUAL_STORAGE_TYPE {
            DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
            VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
        };
        let parameters = CREATE_VIRTUAL_DISK_PARAMETERS {
            Version: CREATE_VIRTUAL_DISK_VERSION_2,
            Anonymous: CREATE_VIRTUAL_DISK_PARAMETERS_0 {
                Version2: CREATE_VIRTUAL_DISK_PARAMETERS_0_1 {
                    MaximumSize: SIZE,
                    ..CREATE_VIRTUAL_DISK_PARAMETERS_0_1::default()
                },
            },
        };
        let mut handle = null_mut();
        // SAFETY: All structures match the SDK and the path is NUL terminated. The fixture remains detached.
        let result = unsafe {
            CreateVirtualDisk(
                &storage,
                wide.as_ptr(),
                VIRTUAL_DISK_ACCESS_NONE,
                null_mut(),
                flags,
                0,
                &parameters,
                null(),
                &mut handle,
            )
        };
        assert_eq!(
            result,
            0,
            "{}",
            std::io::Error::from_raw_os_error(result as i32)
        );
        // SAFETY: A successful call returned an owned handle.
        drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        paths.push(path.canonicalize().unwrap());
    }
    let report = volumes::inspect(&paths);
    let image = |index: usize| {
        report
            .images
            .iter()
            .find(|image| image.path == paths[index])
            .unwrap()
    };
    let dynamic = image(0);
    let fixed = image(1);
    assert_eq!(dynamic.logical_capacity, Some(SIZE), "{dynamic:?}");
    assert_eq!(dynamic.activity, Activity::Detached, "{dynamic:?}");
    assert_eq!(dynamic.compaction, Compaction::MayBenefit);
    assert_eq!(dynamic.unwritten_extent_upper_bound, None);
    assert!(dynamic.host_allocated.unwrap() < SIZE);
    assert_eq!(fixed.logical_capacity, Some(SIZE));
    assert_eq!(fixed.compaction, Compaction::Unsupported);
    assert!(fixed.host_allocated.unwrap() >= SIZE);
}

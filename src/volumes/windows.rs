use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
};

use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, ERROR_NO_MORE_ITEMS,
            HANDLE, INVALID_HANDLE_VALUE,
        },
        Storage::{
            FileSystem::{
                DISK_SPACE_INFORMATION, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose,
                GetDiskFreeSpaceExW, GetLogicalDriveStringsW, GetVolumeInformationW,
                GetVolumePathNamesForVolumeNameW,
            },
            Vhd::{
                GET_VIRTUAL_DISK_INFO, GET_VIRTUAL_DISK_INFO_IS_LOADED,
                GET_VIRTUAL_DISK_INFO_PROVIDER_SUBTYPE, GET_VIRTUAL_DISK_INFO_SIZE,
                GetVirtualDiskInformation, OPEN_VIRTUAL_DISK_FLAG_NO_PARENTS, OpenVirtualDisk,
                VIRTUAL_DISK_ACCESS_GET_INFO, VIRTUAL_STORAGE_TYPE,
                VIRTUAL_STORAGE_TYPE_DEVICE_VHD, VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
                VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
            },
        },
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
                RegGetValueW, RegOpenKeyExW,
            },
        },
    },
    core::w,
};

use super::{
    Activity, BackingImage, Compaction, FilesystemSpace, ImageTarget, MountedVolume, Report,
    existing_file, mount_usage,
};

pub(super) fn discover(report: &mut Report) -> Vec<ImageTarget> {
    let mut mounts = BTreeMap::new();
    if let Err(error) = local_mounts(&mut mounts, &mut report.issues) {
        report
            .issues
            .push(format!("Local volume inventory incomplete: {error}"));
    }
    let mut buffer = vec![0; 128];
    loop {
        // SAFETY: The buffer is writable for the declared number of UTF-16 units.
        let units =
            unsafe { GetLogicalDriveStringsW(buffer.len() as u32, buffer.as_mut_ptr()) } as usize;
        if units == 0 {
            report.issues.push(format!(
                "Drive letters unavailable: {}",
                io::Error::last_os_error()
            ));
            break;
        }
        if units >= buffer.len() {
            buffer.resize(units + 1, 0);
            continue;
        }
        // Local drive letters already have their volume GUID as source. This also picks up mapped shares.
        for path in multi_paths(&buffer[..units]) {
            mounts.entry(path.clone()).or_insert(path);
        }
        break;
    }
    report
        .mounts
        .extend(mounts.into_iter().map(|(mount, source)| MountedVolume {
            mount,
            source,
            filesystem: None,
            space: None,
            issue: None,
        }));
    // Give GUID-backed local volumes priority over mapped or otherwise unclassified drives.
    report
        .mounts
        .sort_by_key(|volume| volume.mount == volume.source);
    mount_usage::fill_usage(&mut report.mounts, mount_usage::BUDGET, probe_mount);

    let mut targets = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local).join("Docker");
        for relative in [
            r"wsl\disk\docker_data.vhdx",
            r"wsl\data\ext4.vhdx",
            r"vm-data\DockerDesktop.vhdx",
        ] {
            existing_file(
                &mut targets,
                local.join(relative),
                "Docker Desktop",
                &mut report.issues,
            );
        }
    }
    if let Some(program_data) = std::env::var_os("ProgramData") {
        existing_file(
            &mut targets,
            PathBuf::from(program_data).join(r"DockerDesktop\vm-data\DockerDesktop.vhdx"),
            "Docker Desktop",
            &mut report.issues,
        );
    }
    wsl_images(&mut targets, &mut report.issues);
    targets
}

fn probe_mount(path: &Path) -> (io::Result<FilesystemSpace>, Option<String>) {
    let path = wide(path.as_os_str());
    let usage = space(&path);
    let mut fs = [0; 128];
    // SAFETY: The root is NUL terminated and the filesystem name buffer is writable.
    let filesystem = (unsafe {
        GetVolumeInformationW(
            path.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } != 0)
        .then(|| String::from_utf16_lossy(&fs[..nul(&fs)]));
    (usage, filesystem)
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn nul(units: &[u16]) -> usize {
    units
        .iter()
        .position(|&word| word == 0)
        .unwrap_or(units.len())
}

fn multi_paths(units: &[u16]) -> impl Iterator<Item = PathBuf> {
    units
        .split(|&word| word == 0)
        .take_while(|path| !path.is_empty())
        .map(|path| PathBuf::from(OsString::from_wide(path)))
}

struct Volumes(HANDLE);

impl Drop for Volumes {
    fn drop(&mut self) {
        // SAFETY: FindFirstVolumeW returned this enumeration handle.
        unsafe { FindVolumeClose(self.0) };
    }
}

fn local_mounts(
    mounts: &mut BTreeMap<PathBuf, PathBuf>,
    issues: &mut Vec<String>,
) -> io::Result<()> {
    let mut buffer = [0; 64]; // A volume GUID path has a fixed length.
    // SAFETY: The output buffer has the provided capacity.
    let handle = unsafe { FindFirstVolumeW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let handle = Volumes(handle);
    loop {
        let source = PathBuf::from(OsString::from_wide(&buffer[..nul(&buffer)]));
        match mount_paths(&buffer) {
            Ok(paths) => mounts.extend(paths.into_iter().map(|path| (path, source.clone()))),
            Err(error) => issues.push(format!("Mount paths for {source:?} unavailable: {error}")),
        }
        buffer.fill(0);
        // SAFETY: The enumeration handle is live and the output buffer is writable.
        if unsafe { FindNextVolumeW(handle.0, buffer.as_mut_ptr(), buffer.len() as u32) } == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(())
            } else {
                Err(error)
            };
        }
    }
}

fn mount_paths(volume: &[u16]) -> io::Result<Vec<PathBuf>> {
    let mut buffer = vec![0; 128];
    loop {
        let mut needed = 0;
        // SAFETY: The volume name is NUL terminated and both outputs are writable.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                volume.as_ptr(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut needed,
            )
        };
        if ok != 0 {
            return Ok(multi_paths(&buffer).collect());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) || needed as usize <= buffer.len() {
            return Err(error);
        }
        buffer.resize(needed as usize, 0);
    }
}

pub(super) fn available_space(path: &Path) -> io::Result<u64> {
    space(&wide(path.as_os_str())).map(|space| space.available)
}

fn space(root: &[u16]) -> io::Result<FilesystemSpace> {
    type QuerySpace = unsafe extern "system" fn(*const u16, *mut DISK_SPACE_INFORMATION) -> i32;
    // SAFETY: Kernel32 is loaded by the process. The NUL-terminated export name identifies QuerySpace.
    let query = unsafe {
        GetProcAddress(
            GetModuleHandleW(w!("kernel32.dll")),
            c"GetDiskSpaceInformationW".as_ptr().cast(),
        )
        .map(|function| std::mem::transmute::<_, QuerySpace>(function))
    };
    if let Some(query) = query {
        let mut info = DISK_SPACE_INFORMATION::default();
        // SAFETY: The name is a NUL-terminated root and info is a writable SDK struct.
        if unsafe { query(root.as_ptr(), &mut info) } == 0 {
            let unit = u64::from(info.SectorsPerAllocationUnit) * u64::from(info.BytesPerSector);
            return checked_space(
                info.ActualTotalAllocationUnits,
                info.ActualAvailableAllocationUnits,
                info.CallerAvailableAllocationUnits,
                unit,
            );
        }
    }
    let (mut available, mut capacity, mut free) = (0, 0, 0);
    // SAFETY: The root is NUL terminated and all three outputs are writable.
    if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut capacity, &mut free) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // GetDiskFreeSpaceExW's total can be limited by quota. Preserve free bytes separately.
    checked_space(capacity, free, available, 1)
}

fn checked_space(
    capacity: u64,
    free: u64,
    available: u64,
    unit: u64,
) -> io::Result<FilesystemSpace> {
    FilesystemSpace::from_counts(capacity, free, available, unit)
        .ok_or_else(|| io::Error::other("Volume reported inconsistent or overflowing counters"))
}

pub(super) fn inspect(path: &Path, vhdx: bool, image: &mut BackingImage) -> io::Result<()> {
    image.provider = Some("Microsoft Virtual Disk");
    let path = wide(path.as_os_str());
    let storage = VIRTUAL_STORAGE_TYPE {
        DeviceId: if vhdx {
            VIRTUAL_STORAGE_TYPE_DEVICE_VHDX
        } else {
            VIRTUAL_STORAGE_TYPE_DEVICE_VHD
        },
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    let mut handle = null_mut();
    // SAFETY: The path is NUL terminated; the storage type and handle slot match the Win32 API.
    status(unsafe {
        OpenVirtualDisk(
            &storage,
            path.as_ptr(),
            VIRTUAL_DISK_ACCESS_GET_INFO,
            OPEN_VIRTUAL_DISK_FLAG_NO_PARENTS,
            null(),
            &mut handle,
        )
    })?;
    // SAFETY: OpenVirtualDisk returned an owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let info = |version| {
        use std::os::windows::io::AsRawHandle;
        let mut info = GET_VIRTUAL_DISK_INFO {
            Version: version,
            ..GET_VIRTUAL_DISK_INFO::default()
        };
        let mut size = size_of::<GET_VIRTUAL_DISK_INFO>() as u32;
        // SAFETY: The handle is live and the API writes the version-selected member into info.
        status(unsafe {
            GetVirtualDiskInformation(handle.as_raw_handle(), &mut size, &mut info, null_mut())
        })?;
        Ok::<_, io::Error>(info.Anonymous)
    };
    // SAFETY: Each successful query initializes the matching union member.
    let capacity =
        info(GET_VIRTUAL_DISK_INFO_SIZE).map(|result| unsafe { result.Size.VirtualSize });
    let loaded =
        info(GET_VIRTUAL_DISK_INFO_IS_LOADED).map(|result| unsafe { result.IsLoaded != 0 });
    let subtype = info(GET_VIRTUAL_DISK_INFO_PROVIDER_SUBTYPE)
        .map(|result| unsafe { result.ProviderSubtype });
    let capacity = keep_result(capacity, &mut image.issues);
    image.set_format(
        "Microsoft Virtual Disk",
        if vhdx { "VHDX" } else { "VHD" },
        capacity,
    );
    match keep_result(loaded, &mut image.issues) {
        Some(true) => image.activity = Activity::Active,
        Some(false) if image.activity != Activity::Active && image.owner.is_none() => {
            image.activity = Activity::Detached
        }
        _ => {}
    }
    match keep_result(subtype, &mut image.issues) {
        Some(3) => {
            image.compaction = Compaction::MayBenefit;
            image.evidence = Some(
                "The provider reports a dynamically expanding virtual disk. Releasing host blocks requires provider-supported compaction.",
            );
        }
        Some(2 | 4) => {
            image.compaction = Compaction::Unsupported;
            image.evidence = Some(
                "The provider reports a fixed disk or a differencing disk with a parent dependency.",
            );
        }
        _ => image
            .issues
            .push("Virtual disk type was not established.".into()),
    }
    Ok(())
}

fn keep_result<T>(result: io::Result<T>, issues: &mut Vec<String>) -> Option<T> {
    result.map_err(|error| issues.push(error.to_string())).ok()
}

fn status(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: RegOpenKeyExW created an owned registry handle.
        unsafe { RegCloseKey(self.0) };
    }
}

fn wsl_images(targets: &mut Vec<ImageTarget>, issues: &mut Vec<String>) {
    let mut key = null_mut();
    // SAFETY: This opens a documented current-user key with read access and a writable output slot.
    let code = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Lxss"),
            0,
            KEY_READ,
            &mut key,
        )
    };
    if code == ERROR_FILE_NOT_FOUND {
        return;
    }
    if let Err(error) = status(code) {
        issues.push(format!("WSL registration unavailable: {error}"));
        return;
    }
    let key = Key(key);
    let running = wsl_running().unwrap_or_else(|error| {
        issues.push(format!("WSL activity unavailable: {error}"));
        BTreeSet::new()
    });
    for index in 0.. {
        let mut child = [0; 256]; // Registry key names may contain at most 255 UTF-16 units.
        let mut length = (child.len() - 1) as u32;
        // SAFETY: The key is live and the two outputs are writable.
        let code = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                child.as_mut_ptr(),
                &mut length,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if code == ERROR_NO_MORE_ITEMS {
            break;
        }
        if let Err(error) = status(code) {
            issues.push(format!("WSL registration listing incomplete: {error}"));
            break;
        }
        let Ok(Some(name)) = string_value(&key, &child, w!("DistributionName")) else {
            continue;
        };
        let read_path =
            |value| string_value(&key, &child, value).map(|value| value.map(PathBuf::from));
        let path = match (read_path(w!("BasePath")), read_path(w!("VhdFileName"))) {
            (Ok(Some(base)), Ok(file)) => base.join(file.unwrap_or_else(|| "ext4.vhdx".into())),
            (Err(error), _) | (_, Err(error)) => {
                issues.push(format!("WSL registration for {name:?} incomplete: {error}"));
                continue;
            }
            _ => continue,
        };
        if path.is_absolute() {
            let start = targets.len();
            existing_file(
                targets,
                path,
                &format!("WSL ({})", name.to_string_lossy()),
                issues,
            );
            if let Some(new) = targets.get_mut(start)
                && running.contains(&name)
            {
                new.activity = Activity::Active;
            }
        }
    }
}

fn wsl_running() -> io::Result<BTreeSet<OsString>> {
    let system = std::env::var_os("SystemRoot")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "SystemRoot is unavailable"))?;
    let result = super::provider::output(
        Command::new(PathBuf::from(system).join(r"System32\wsl.exe")).args([
            "--list",
            "--running",
            "--quiet",
        ]),
        super::provider::TIMEOUT,
    )?;
    let words: Vec<_> = result
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    Ok(words
        .split(|&word| word == u16::from(b'\n'))
        .map(|line| line.strip_prefix(&[0xfeff]).unwrap_or(line))
        .map(|line| line.strip_suffix(&[13]).unwrap_or(line))
        .map(|line| OsString::from_wide(&line[..nul(line)]))
        .filter(|name| !name.is_empty())
        .collect())
}

fn string_value(key: &Key, child: &[u16], value: *const u16) -> io::Result<Option<OsString>> {
    let mut bytes = 0;
    // SAFETY: The subkey and value are NUL terminated and the result size points to writable memory.
    let code = unsafe {
        RegGetValueW(
            key.0,
            child.as_ptr(),
            value,
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut bytes,
        )
    };
    if code == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    status(code)?;
    let mut data = vec![0; (bytes as usize).div_ceil(2)];
    // SAFETY: The UTF-16 buffer is writable for the requested byte count.
    status(unsafe {
        RegGetValueW(
            key.0,
            child.as_ptr(),
            value,
            RRF_RT_REG_SZ,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut bytes,
        )
    })?;
    Ok(Some(OsString::from_wide(&data[..nul(&data)])))
}

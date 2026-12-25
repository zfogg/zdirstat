//! Focused opt-in test of the production Windows root/volume binding proof.
//!
//! Run only through `scripts/ci-ntfs-clone.ps1` on a disposable hosted Windows
//! runner. It supplies two verified cloned NTFS fixture directories.

#[cfg(all(windows, feature = "ntfs-root-proof-tests"))]
#[test]
#[ignore = "requires two mounted NTFS clones and elevated raw-volume access"]
fn cloned_ntfs_root_binding_rejects_cross_volume() {
    use std::path::PathBuf;
    use zdirstat::scan::{probe_windows_retained_root_path, probe_windows_root_volume_binding};

    assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    assert_eq!(
        std::env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted")
    );
    assert_eq!(std::env::var("RUNNER_OS").as_deref(), Ok("Windows"));
    let first = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_CLONE_A").unwrap());
    let second = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_CLONE_B").unwrap());
    assert_ne!(first, second);
    let a = probe_windows_root_volume_binding(&first, &first).unwrap();
    let b = probe_windows_root_volume_binding(&second, &second).unwrap();
    assert_eq!(a, b, "the fixture must have cloned NTFS identity");
    for (root, other) in [(&first, &second), (&second, &first)] {
        let error = probe_windows_root_volume_binding(root, other).unwrap_err();
        assert_eq!(
            error.to_string(),
            "NTFS root and volume identities disagree"
        );
    }
    let first_drive = first.ancestors().last().unwrap().to_string_lossy();
    let second_drive = second.ancestors().last().unwrap().to_string_lossy();
    let first_device = alias::device(first_drive.trim_end_matches('\\'))
        .unwrap()
        .unwrap();
    let second_device = alias::device(second_drive.trim_end_matches('\\'))
        .unwrap()
        .unwrap();
    assert_ne!(first_device, second_device);
    let (mut alias, letter) = alias::Alias::unused().unwrap();
    alias.set(first_device).unwrap();
    let alias_root = PathBuf::from(format!("{}:\\fixture", letter));
    let result = probe_windows_retained_root_path(&alias_root, || {
        alias.clear()?;
        alias.set(second_device)
    });
    alias.clear().unwrap();
    assert_eq!(result.unwrap_err().to_string(), "NTFS scan root changed");
}

#[cfg(all(windows, feature = "ntfs-root-proof-tests"))]
mod alias {
    use std::io;
    use windows_sys::Win32::Storage::FileSystem::{
        DDD_EXACT_MATCH_ON_REMOVE, DDD_NO_BROADCAST_SYSTEM, DDD_RAW_TARGET_PATH,
        DDD_REMOVE_DEFINITION, DefineDosDeviceW, QueryDosDeviceW,
    };

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    pub fn device(name: &str) -> io::Result<Option<Vec<u16>>> {
        let name = wide(name);
        let mut target = vec![0u16; 32768];
        // SAFETY: the name is NUL terminated and the target buffer is writable.
        let len =
            unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
        if len == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(2) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        target.truncate(
            target
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(len as usize),
        );
        Ok(Some(target))
    }

    pub struct Alias {
        name: Vec<u16>,
        target: Option<Vec<u16>>,
    }

    impl Alias {
        pub fn unused() -> io::Result<(Self, char)> {
            for letter in (b'D'..=b'Z').rev() {
                let letter = char::from(letter);
                let name = format!("{letter}:");
                if device(&name)?.is_none() {
                    return Ok((
                        Self {
                            name: wide(&name),
                            target: None,
                        },
                        letter,
                    ));
                }
            }
            Err(io::Error::other("no unused drive alias"))
        }

        pub fn set(&mut self, mut target: Vec<u16>) -> io::Result<()> {
            let name = String::from_utf16_lossy(&self.name[..self.name.len() - 1]);
            if self.target.is_some() || device(&name)?.is_some() {
                return Err(io::Error::other("fixture alias is already assigned"));
            }
            target.push(0);
            // SAFETY: both strings are NUL terminated and live for the call.
            if unsafe {
                DefineDosDeviceW(
                    DDD_RAW_TARGET_PATH | DDD_NO_BROADCAST_SYSTEM,
                    self.name.as_ptr(),
                    target.as_ptr(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            self.target = Some(target);
            Ok(())
        }

        pub fn clear(&mut self) -> io::Result<()> {
            if let Some(target) = &self.target {
                // SAFETY: this exact mapping was created by the fixture.
                if unsafe {
                    DefineDosDeviceW(
                        DDD_REMOVE_DEFINITION
                            | DDD_EXACT_MATCH_ON_REMOVE
                            | DDD_RAW_TARGET_PATH
                            | DDD_NO_BROADCAST_SYSTEM,
                        self.name.as_ptr(),
                        target.as_ptr(),
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                self.target = None;
            }
            Ok(())
        }
    }

    impl Drop for Alias {
        fn drop(&mut self) {
            if let Err(error) = self.clear() {
                eprintln!("failed to remove disposable NTFS fixture alias: {error}");
                assert!(
                    std::thread::panicking(),
                    "could not remove NTFS fixture alias: {error}"
                );
            }
        }
    }
}

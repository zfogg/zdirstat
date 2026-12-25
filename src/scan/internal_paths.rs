//! Exact temporary directories owned by active scan previews.
//!
//! A filesystem root can contain the process temporary directory. Exclude only
//! directories registered by this process, not filenames matching a pattern.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

static HAS_PATHS: AtomicBool = AtomicBool::new(false);

#[derive(Clone, PartialEq, Eq)]
struct RegisteredPath {
    canonical: PathBuf,
    #[cfg(windows)]
    short: Option<PathBuf>,
}

fn paths() -> &'static Mutex<Vec<RegisteredPath>> {
    static PATHS: OnceLock<Mutex<Vec<RegisteredPath>>> = OnceLock::new();
    PATHS.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) struct InternalDirectory(RegisteredPath);

impl InternalDirectory {
    pub(crate) fn register(path: &Path) -> io::Result<Self> {
        let path = dunce::canonicalize(path)?;
        #[cfg(windows)]
        let short = short_path(&path);
        Ok(Self::insert(
            path,
            #[cfg(windows)]
            short,
        ))
    }

    /// Register one known file path, including a sidecar that may not exist
    /// yet. Its parent must already exist and is resolved before registration.
    pub(crate) fn register_file(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "internal file has no parent")
        })?;
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "internal file has no name")
        })?;
        let parent = dunce::canonicalize(parent)?;
        #[cfg(windows)]
        let short = short_path(&parent.join(name))
            .or_else(|| short_path(&parent).map(|parent| parent.join(name)));
        Ok(Self::insert(
            parent.join(name),
            #[cfg(windows)]
            short,
        ))
    }

    fn insert(path: PathBuf, #[cfg(windows)] short: Option<PathBuf>) -> Self {
        let mut registered = paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = RegisteredPath {
            canonical: path,
            #[cfg(windows)]
            short,
        };
        registered.push(entry.clone());
        HAS_PATHS.store(true, Ordering::Release);
        Self(entry)
    }
}

impl Drop for InternalDirectory {
    fn drop(&mut self) {
        let mut paths = paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = paths.iter().position(|path| path == &self.0) {
            paths.swap_remove(index);
        }
        HAS_PATHS.store(!paths.is_empty(), Ordering::Release);
    }
}

pub(crate) fn contains(path: &Path) -> bool {
    if !HAS_PATHS.load(Ordering::Acquire) {
        return false;
    }
    let path = dunce::simplified(path);
    #[cfg(target_os = "macos")]
    let private_alias = ["/tmp", "/var", "/etc"]
        .iter()
        .find(|prefix| path.starts_with(*prefix))
        .and_then(|_| path.strip_prefix("/").ok())
        .map(|suffix| Path::new("/private").join(suffix));
    paths()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|directory| {
            let canonical = dunce::simplified(&directory.canonical);
            #[cfg(target_os = "macos")]
            {
                path.starts_with(canonical)
                    || private_alias
                        .as_ref()
                        .is_some_and(|alias| alias.starts_with(canonical))
            }
            #[cfg(windows)]
            {
                path.starts_with(canonical)
                    || directory.short.as_ref().is_some_and(|short| {
                        matches_short_components(path, canonical, dunce::simplified(short))
                    })
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            {
                path.starts_with(canonical)
            }
        })
}

#[cfg(windows)]
fn matches_short_components(path: &Path, canonical: &Path, short: &Path) -> bool {
    // Preserve spelling here: Windows directories can opt into case-sensitive
    // names, so folding case could hide a distinct user directory.
    let mut candidate = path.components();
    let mut abbreviated = short.components();
    for component in canonical.components() {
        let (Some(actual), Some(alias)) = (candidate.next(), abbreviated.next()) else {
            return false;
        };
        if actual != component && actual != alias {
            return false;
        }
    }
    abbreviated.next().is_none()
}

#[cfg(windows)]
fn short_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let input: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut output = vec![0u16; 32_768];
    // SAFETY: both buffers are valid, and the input is NUL terminated.
    let len =
        unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) };
    if len == 0 || len as usize >= output.len() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        &output[..len as usize],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, ops::ControlFlow};

    #[cfg(windows)]
    #[test]
    fn windows_short_alias_matches_registered_directory_and_deleted_child() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let temp = tempfile::tempdir().unwrap();
        let internal = temp.path().join("internal directory with long name");
        fs::create_dir(&internal).unwrap();
        let input: Vec<u16> = internal.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut output = vec![0u16; 32_768];
        // SAFETY: both buffers are valid, and the input is NUL terminated.
        let len =
            unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) };
        assert!(len > 0 && (len as usize) < output.len());
        let alias = PathBuf::from(std::ffi::OsString::from_wide(&output[..len as usize]));
        if !alias.as_os_str().to_string_lossy().contains('~') {
            // 8.3 aliases are optional on Windows volumes.
            return;
        }
        let registration = InternalDirectory::register(&internal).unwrap();
        assert!(contains(&alias));
        assert!(contains(&alias.join("deleted-child")));
        assert!(!contains(&temp.path().join("unrelated")));
        fs::remove_dir(&internal).unwrap();
        assert!(contains(&alias));
        assert!(contains(&alias.join("deleted-child")));
        drop(registration);
        assert!(!contains(&alias));
    }

    #[cfg(windows)]
    #[test]
    fn mixed_short_and_long_components_keep_exact_directory_boundaries() {
        let long = Path::new(r"C:\Users\Long User\Internal Directory");
        let short = Path::new(r"C:\Users\LONGUS~1\INTERN~1");
        assert!(matches_short_components(
            Path::new(r"C:\Users\LONGUS~1\Internal Directory\missing"),
            long,
            short
        ));
        assert!(matches_short_components(
            Path::new(r"C:\Users\Long User\INTERN~1\missing"),
            long,
            short
        ));
        assert!(!matches_short_components(
            Path::new(r"C:\Users\LONGUS~1\Internal Directory Other\missing"),
            long,
            short
        ));
    }

    #[cfg(windows)]
    #[test]
    fn registered_file_retains_its_short_name_after_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a long registered filename.sqlite");
        fs::write(&file, b"state").unwrap();
        let canonical = dunce::canonicalize(&file).unwrap();
        let Some(short) = short_path(&canonical) else {
            return;
        };
        if short == canonical {
            return; // The volume may not generate 8.3 names.
        }
        let registration = InternalDirectory::register_file(&file).unwrap();
        fs::remove_file(file).unwrap();
        assert!(contains(&short));
        assert!(!contains(&short.with_file_name("unrelated")));
        drop(registration);
        assert!(!contains(&short));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_temp_alias_matches_registered_directory_for_missing_events() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let internal = temp.path().join("internal");
        fs::create_dir(&internal).unwrap();
        let _registration = InternalDirectory::register(&internal).unwrap();
        assert!(contains(&internal.join("already-deleted")));
        assert!(!contains(&temp.path().join("user-file")));
    }

    #[test]
    fn active_preview_directory_is_excluded_but_similar_user_files_are_scanned() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let internal = root.join("zdirstat-preview-owned");
        fs::create_dir_all(&internal).unwrap();
        fs::write(internal.join("preview.sqlite"), b"temporary").unwrap();
        fs::write(root.join("zdirstat-preview-user"), b"keep").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let internal = dunce::canonicalize(internal).unwrap();
        let registration = InternalDirectory::register(&internal).unwrap();
        let index = crate::index::Index::open(fixture.path().join("index.sqlite")).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        let read = index.read().unwrap();
        assert!(read.by_path(&root, &internal).unwrap().is_none());
        assert!(
            read.by_path(&root, &root.join("zdirstat-preview-user"))
                .unwrap()
                .is_some()
        );
        drop(read);
        drop(registration);
        assert!(!contains(&internal));
    }
}

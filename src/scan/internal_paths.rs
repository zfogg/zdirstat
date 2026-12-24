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

fn paths() -> &'static Mutex<Vec<PathBuf>> {
    static PATHS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    PATHS.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) struct InternalDirectory(Vec<PathBuf>);

impl InternalDirectory {
    pub(crate) fn register(path: &Path) -> io::Result<Self> {
        let resolved = dunce::canonicalize(path)?;
        Ok(Self::insert(resolved, path))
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
        Ok(Self::insert(dunce::canonicalize(parent)?.join(name), path))
    }

    fn insert(path: PathBuf, original: &Path) -> Self {
        let aliases = vec![path];
        // Temporary paths on Windows may use 8.3 names even though
        // canonicalization expands them. Watcher events and the temporary
        // file owner can report either spelling.
        #[cfg(windows)]
        let aliases = {
            let mut aliases = aliases;
            if original.is_absolute() {
                let original = dunce::simplified(original).to_path_buf();
                if !aliases.contains(&original) {
                    aliases.push(original);
                }
            }
            aliases
        };
        #[cfg(not(windows))]
        let _ = original;
        let mut registered = paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registered.extend(aliases.iter().cloned());
        HAS_PATHS.store(true, Ordering::Release);
        Self(aliases)
    }
}

impl Drop for InternalDirectory {
    fn drop(&mut self) {
        let mut paths = paths()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for alias in &self.0 {
            if let Some(index) = paths.iter().position(|path| path == alias) {
                paths.swap_remove(index);
            }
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
            let directory = dunce::simplified(directory);
            #[cfg(target_os = "macos")]
            {
                path.starts_with(directory)
                    || private_alias
                        .as_ref()
                        .is_some_and(|alias| alias.starts_with(directory))
            }
            #[cfg(not(target_os = "macos"))]
            {
                path.starts_with(directory)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, ops::ControlFlow};

    #[cfg(windows)]
    #[test]
    fn windows_original_spelling_remains_excluded_until_its_last_owner_drops() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().join("canonical");
        let original = temp.path().join("original");
        let first = InternalDirectory::insert(canonical.clone(), &original);
        let second = InternalDirectory::insert(canonical.clone(), &original);
        assert!(contains(&canonical.join("child")));
        assert!(contains(&original.join("child")));
        assert!(!contains(&temp.path().join("original-other")));
        drop(first);
        assert!(contains(&original));
        drop(second);
        assert!(!contains(&original));
        assert!(!contains(&canonical));
    }

    #[cfg(windows)]
    #[test]
    fn windows_short_parent_spelling_is_excluded_for_new_sidecar() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("long preview directory name");
        fs::create_dir(&parent).unwrap();
        let wide: Vec<u16> = parent.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut output = vec![0u16; 32768];
        // SAFETY: both buffers are valid and the input is NUL-terminated.
        let len =
            unsafe { GetShortPathNameW(wide.as_ptr(), output.as_mut_ptr(), output.len() as u32) }
                as usize;
        assert!(len > 0 && len < output.len());
        let short = PathBuf::from(std::ffi::OsString::from_wide(&output[..len]));
        let sidecar = short.join("preview.sqlite-wal");
        let _registration = InternalDirectory::register_file(&sidecar).unwrap();
        assert!(contains(&sidecar));
        assert!(contains(
            &dunce::canonicalize(&parent)
                .unwrap()
                .join("preview.sqlite-wal")
        ));
        assert!(!contains(&short.join("unrelated")));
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

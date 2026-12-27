//! Conservative detection of operating system and package-managed paths.
use std::path::{Path, PathBuf};

fn overlaps(path: &Path, protected: &Path) -> bool {
    path.starts_with(protected) || protected.starts_with(path)
}

pub(super) fn protected(path: &Path) -> bool {
    let mut roots: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        for name in [
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
        ] {
            if let Some(value) = std::env::var_os(name) {
                roots.push(value.into());
            }
        }
        if let Some(drive_root) = path.ancestors().last().filter(|root| root.is_absolute()) {
            roots.push(drive_root.join("Windows"));
        }
    }
    #[cfg(target_os = "macos")]
    roots.extend(
        [
            "/System",
            "/Library",
            "/Applications",
            "/usr",
            "/bin",
            "/sbin",
            "/etc",
            "/private/etc",
            "/private/var/db",
            "/opt/homebrew",
            "/opt/local",
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    #[cfg(all(unix, not(target_os = "macos")))]
    roots.extend(
        [
            "/bin",
            "/sbin",
            "/usr",
            "/lib",
            "/lib64",
            "/etc",
            "/boot",
            "/opt",
            "/snap",
            "/var/lib",
            "/var/cache",
            "/home/linuxbrew/.linuxbrew",
            "/opt/homebrew",
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    let resolved = path.canonicalize().ok();
    roots.into_iter().any(|root| {
        matches_root(path, &root)
            || resolved
                .as_deref()
                .is_some_and(|path| matches_root(path, &root))
    })
}

fn matches_root(path: &Path, root: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        let path = crate::util::path::clean_path(path);
        let root = crate::util::path::clean_path(root);
        let path = path.to_string_lossy().to_lowercase().replace('/', "\\");
        let root = root.to_string_lossy().to_lowercase().replace('/', "\\");
        overlaps(Path::new(&path), Path::new(&root))
    }
    #[cfg(not(target_os = "windows"))]
    {
        overlaps(path, root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_respects_path_components_and_ancestors() {
        assert!(overlaps(Path::new("/usr/bin/tool"), Path::new("/usr")));
        assert!(overlaps(Path::new("/"), Path::new("/usr")));
        assert!(!overlaps(Path::new("/usr-local/file"), Path::new("/usr")));
    }

    #[cfg(unix)]
    #[test]
    fn package_and_system_paths_are_protected() {
        for path in [
            "/usr/local/Cellar/example",
            "/opt/homebrew/Cellar/example",
            "/usr/bin/example",
            "/etc/example",
        ] {
            assert!(protected(Path::new(path)), "{path}");
        }
        assert!(!protected(Path::new("/tmp/zdirstat-user-data")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn both_etc_spellings_protect_missing_descendants() {
        for path in [
            "/etc/zdirstat-missing/child",
            "/private/etc/zdirstat-missing/child",
        ] {
            assert!(protected(Path::new(path)), "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_are_case_insensitive_and_component_aware() {
        let root = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"));
        assert!(protected(&root.join("System32").join("example.dll")));
        assert!(protected(root.parent().unwrap()));
        assert!(!protected(&root.with_file_name("Windows-old").join("file")));
    }
}

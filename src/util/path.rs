//! Shared filesystem path cleanup, Windows verbatim stripping, and home expansion.

use std::{
    borrow::Cow,
    env, io,
    path::{Component, Path, PathBuf},
};

/// Strip a Windows extended-length verbatim prefix (`\\?\` or `\\?\UNC\`) for
/// human-readable configuration, comparison, and display.
pub fn simplify_windows_verbatim_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            std::path::Prefix::VerbatimUNC(server, share) => {
                let mut unc = std::ffi::OsString::from(r"\\");
                unc.push(server);
                unc.push(r"\");
                unc.push(share);
                let mut normal = PathBuf::from(unc);
                normal.extend(path.components().skip(2).map(|part| part.as_os_str()));
                return Cow::Owned(normal);
            }
            std::path::Prefix::VerbatimDisk(drive) if path.components().count() == 1 => {
                return Cow::Owned(PathBuf::from(format!("{}:", drive as char)));
            }
            _ => {}
        }
    }
    Cow::Borrowed(dunce::simplified(path))
}

/// Clean user-supplied or canonicalized paths:
/// - Strips Windows `\\?\` and `\\?\UNC\` verbatim prefixes when safe.
/// - Normalizes bare Windows drive specifiers (`C:`, `c:`, `\\?\C:`) to `C:\`
///   without altering drive-relative paths that include a subpath (e.g. `C:foo`).
pub fn clean_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    {
        let mut components = path.components();
        if let (Some(Component::Prefix(prefix)), None) = (components.next(), components.next())
            && let std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) =
                prefix.kind()
        {
            return Cow::Owned(PathBuf::from(format!("{}:\\", drive as char)));
        }
    }
    simplify_windows_verbatim_path(path)
}

/// Expand a leading `~` component to the current user's home directory.
pub fn expand_home(path: &Path) -> io::Result<PathBuf> {
    let mut components = path.components();
    if components.next() == Some(Component::Normal("~".as_ref())) {
        let home = env::home_dir()
            .ok_or_else(|| io::Error::other("could not find the current user's home directory"))?;
        return Ok(home.join(components.as_path()));
    }
    Ok(path.to_owned())
}

/// Expand a leading `~` and apply [`clean_path`] (Windows verbatim stripping and
/// bare drive-root normalization like `C:` -> `C:\`).
pub fn normalize_input_path(path: &Path) -> io::Result<PathBuf> {
    let cleaned = clean_path(path);
    expand_home(cleaned.as_ref())
}

/// Default root directory for elevated/system-scope indexing (`C:\` on Windows, `/` on Unix).
pub fn default_system_root() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/")
    }
}

/// Default scan/service root based on process elevation: filesystem root when
/// elevated (`C:\` on Windows, `/` on Unix), otherwise the user's home directory.
pub fn default_root(elevated: bool) -> io::Result<PathBuf> {
    if elevated {
        return Ok(default_system_root());
    }
    env::home_dir()
        .ok_or_else(|| io::Error::other("cannot resolve the current user's home; supply --root"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_system_root_matches_platform() {
        #[cfg(windows)]
        assert_eq!(default_system_root(), PathBuf::from(r"C:\"));
        #[cfg(not(windows))]
        assert_eq!(default_system_root(), PathBuf::from("/"));
        assert_eq!(default_root(true).unwrap(), default_system_root());
    }

    #[test]
    fn expand_home_preserves_ordinary_paths() {
        let plain = Path::new("relative/sub");
        assert_eq!(expand_home(plain).unwrap(), plain);
        if let Some(home) = env::home_dir() {
            assert_eq!(expand_home(Path::new("~")).unwrap(), home);
            assert_eq!(expand_home(Path::new("~/sub")).unwrap(), home.join("sub"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn cleans_windows_verbatim_and_bare_drive_roots() {
        assert_eq!(
            clean_path(Path::new(r"\\?\C:\")).as_ref(),
            Path::new(r"C:\")
        );
        assert_eq!(
            clean_path(Path::new(r"\\?\C:\Users\demo")).as_ref(),
            Path::new(r"C:\Users\demo")
        );
        assert_eq!(
            clean_path(Path::new(r"\\?\UNC\server\share\file")).as_ref(),
            Path::new(r"\\server\share\file")
        );
        assert_eq!(clean_path(Path::new("C:")).as_ref(), Path::new(r"C:\"));
        assert_eq!(clean_path(Path::new("c:")).as_ref(), Path::new(r"C:\"));
        assert_eq!(clean_path(Path::new("d:")).as_ref(), Path::new(r"D:\"));
        assert_eq!(clean_path(Path::new(r"\\?\C:")).as_ref(), Path::new(r"C:\"));
        assert_eq!(
            clean_path(Path::new("C:relative")).as_ref(),
            Path::new("C:relative")
        );
        assert_eq!(
            normalize_input_path(Path::new("c:")).unwrap(),
            PathBuf::from(r"C:\")
        );
    }
}

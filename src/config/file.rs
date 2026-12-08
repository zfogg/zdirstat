use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use tempfile::NamedTempFile;
use toml_edit::DocumentMut;

use super::Error;

#[cfg(unix)]
#[path = "file_unix.rs"]
mod unix;
#[cfg(windows)]
#[path = "file_windows.rs"]
mod windows;

#[derive(Clone, Debug)]
pub(super) struct ConfigFile {
    /// The path selected by the user, with its parent resolved.
    pub path: PathBuf,
    /// The file a save replaces. Editing a symlink preserves the link.
    pub destination: PathBuf,
    pub original: Option<String>,
    pub document: DocumentMut,
}

impl ConfigFile {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let path =
            resolve_selection(path).map_err(|error| Error::at("resolve config", path, error))?;
        let destination =
            resolve_file(&path).map_err(|error| Error::at("resolve config", &path, error))?;
        let original =
            read(&destination).map_err(|error| Error::at("read config", &destination, error))?;
        let content = original.as_deref().unwrap_or_default();
        let document = content
            .parse()
            .map_err(|error| Error::parse(&destination, content, &error))?;
        Ok(Self {
            path,
            destination,
            original,
            document,
        })
    }

    pub fn replace(&mut self, document: DocumentMut) -> Result<(), Error> {
        let mut content = document.to_string();
        if self.original.as_ref().is_some_and(|original| {
            original.contains("\r\n")
                && original.match_indices('\n').all(|(position, _)| {
                    original.as_bytes().get(position.wrapping_sub(1)) == Some(&b'\r')
                })
        }) {
            // toml_edit normalizes structural newlines. Keep the original preference.
            content = content.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        self.write(&content)
            .map_err(|error| Error::at("save config", &self.destination, error))?;
        self.original = Some(content);
        self.document = document;
        Ok(())
    }

    fn write(&self, content: &str) -> io::Result<()> {
        let parent = self.destination.parent().expect("config file has a parent");
        fs::create_dir_all(parent)?;
        let _lock = lock(&self.destination)?;
        self.check_unchanged()?;
        let mut temp = NamedTempFile::new_in(parent)?;
        if self.original.is_some() {
            let source = File::open(&self.destination)?;
            let metadata = source.metadata()?;
            let permissions = metadata.permissions();
            if permissions.readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "file is read-only",
                ));
            }
            #[cfg(unix)]
            unix::copy_access(&source, &metadata, temp.as_file())?;
            #[cfg(not(unix))]
            temp.as_file().set_permissions(permissions)?;
            #[cfg(windows)]
            windows::copy_access(&self.destination, temp.path())?;
        }
        temp.write_all(content.as_bytes())?;
        temp.as_file().sync_all()?;
        self.check_unchanged()?;
        if self.original.is_some() {
            temp.persist(&self.destination)?;
        } else {
            temp.persist_noclobber(&self.destination)?;
        }
        Ok(())
    }

    pub fn delete(&self) -> Result<(), Error> {
        let remove = || {
            let _lock = lock(&self.destination)?;
            self.check_unchanged()?;
            // Remove the selected symlink itself, if there is one.
            fs::remove_file(&self.path)
        };
        remove().map_err(|error| Error::at("delete config", &self.path, error))
    }

    fn check_unchanged(&self) -> io::Result<()> {
        if resolve_selection(&self.path)? != self.path
            || resolve_file(&self.path)? != self.destination
            || read(&self.destination)? != self.original
        {
            return Err(io::Error::other(
                "file changed since it was loaded; reload or review your draft against the current file",
            ));
        }
        Ok(())
    }
}

fn lock(path: &Path) -> io::Result<File> {
    let mut name = OsString::from(".");
    name.push(path.file_name().expect("config file has a name"));
    name.push(".zdirstat.lock");
    let lock_path = path.with_file_name(name);
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock.lock()?;
    Ok(lock)
}

fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::read_to_string(path).map(Some),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular TOML file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn resolve_selection(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a config filename"))?;
    Ok(resolve_file(path.parent().expect("absolute config path"))?.join(name))
}

fn resolve_file(path: &Path) -> io::Result<PathBuf> {
    match dunce::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Ok(_) => Err(error), // A dangling link is not a missing file.
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
                    let parent = path.parent().ok_or(error)?;
                    let parent = resolve_file(parent)?;
                    if path.ends_with("..") {
                        return Ok(parent.parent().unwrap_or(&parent).to_path_buf());
                    }
                    let name = path.file_name().ok_or(missing)?;
                    Ok(parent.join(name))
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

//! Capture launch settings without modifying the process environment.

use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default)]
pub struct Environment {
    process: HashMap<OsString, OsString>,
    dotenv: HashMap<String, String>,
    dotenv_path: Option<PathBuf>,
}

impl Environment {
    pub fn capture() -> Self {
        Self::from_process(env::vars_os())
    }

    pub fn from_process(values: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self {
            process: values.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn with_dotenv(mut self, path: &Path) -> io::Result<Self> {
        let entries = match dotenvy::from_path_iter(path) {
            Ok(entries) => entries,
            Err(dotenvy::Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(self);
            }
            Err(dotenvy::Error::Io(error)) => return Err(error),
            Err(_) => return Err(io::Error::other("cannot open dotenv")),
        };
        for (index, entry) in entries.enumerate() {
            // dotenvy's parser error carries the input text, which may contain
            // credentials. Report the entry number without including that text.
            let (key, value) = entry.map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid dotenv entry {}", index + 1),
                )
            })?;
            self.dotenv.insert(key, value);
        }
        self.dotenv_path = Some(path.into());
        Ok(self)
    }

    pub fn process(&self, name: &str) -> Option<&OsStr> {
        self.process
            .get(OsStr::new(name))
            .or_else(|| {
                #[cfg(windows)]
                {
                    self.process.iter().find_map(|(key, value)| {
                        key.to_str()
                            .filter(|key| key.eq_ignore_ascii_case(name))
                            .map(|_| value)
                    })
                }
                #[cfg(not(windows))]
                {
                    None
                }
            })
            .map(OsString::as_os_str)
    }

    pub fn dotenv(&self, name: &str) -> Option<(&str, &Path)> {
        Some((self.dotenv.get(name)?, self.dotenv_path.as_deref()?))
    }
}

pub fn parse_boolean(value: &OsStr) -> Option<bool> {
    let value = value.to_str()?.trim();
    if ["1", "true", "yes", "on"]
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word))
    {
        Some(true)
    } else if ["0", "false", "no", "off"]
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word))
    {
        Some(false)
    } else {
        None
    }
}

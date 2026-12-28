//! Capture launch settings without modifying the process environment.

use std::{
    borrow::Cow,
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    io,
    num::NonZeroU16,
    path::{Path, PathBuf},
};

/// Repository/launch dotenv filenames in ascending precedence order.
pub const DOTENV_FILES: [&str; 2] = [".env", ".env.local"];
/// Environment variable overriding the loopback port used by test suites.
pub const TEST_PORT_ENV: &str = "ZDIRSTAT_TEST_PORT";
/// Default loopback port used by test suites to avoid the live service port (`8118`).
pub const DEFAULT_TEST_PORT: u16 = 18118;

#[derive(Clone, Debug, Default)]
pub struct Environment {
    process: HashMap<OsString, OsString>,
    dotenv: HashMap<String, (String, PathBuf)>,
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
        let origin = path.to_path_buf();
        for (index, entry) in entries.enumerate() {
            // dotenvy's parser error carries the input text, which may contain
            // credentials. Report the entry number without including that text.
            let (key, value) = entry.map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid dotenv entry {}", index + 1),
                )
            })?;
            self.dotenv.insert(key, (value, origin.clone()));
        }
        Ok(self)
    }

    /// Load optional `.env` and `.env.local` files from `dir` via `dotenvy`.
    /// Entries in `.env.local` override `.env` while preserving each key's origin.
    pub fn with_dotenv_dir(mut self, dir: &Path) -> Result<Self, (PathBuf, io::Error)> {
        for filename in DOTENV_FILES {
            let path = dir.join(filename);
            self = self.with_dotenv(&path).map_err(|error| (path, error))?;
        }
        Ok(self)
    }

    pub fn process(&self, name: &str) -> Option<&OsStr> {
        let value = self.process.get(OsStr::new(name));
        #[cfg(windows)]
        let value = value.or_else(|| {
            self.process.iter().find_map(|(key, value)| {
                key.to_str()
                    .filter(|key| key.eq_ignore_ascii_case(name))
                    .map(|_| value)
            })
        });
        value.map(OsString::as_os_str)
    }

    pub fn dotenv(&self, name: &str) -> Option<(&str, &Path)> {
        let (value, path) = self.dotenv.get(name)?;
        Some((value.as_str(), path.as_path()))
    }

    /// Resolve a variable with precedence: process environment > `.env.local` > `.env`.
    pub fn get(&self, name: &str) -> Option<Cow<'_, OsStr>> {
        if let Some(value) = self.process(name) {
            return Some(Cow::Borrowed(value));
        }
        self.dotenv(name)
            .map(|(value, _)| Cow::Borrowed(OsStr::new(value)))
    }

    /// Iterate all loaded dotenv `(key, value, origin)` entries.
    pub fn dotenv_entries(&self) -> impl Iterator<Item = (&str, &str, &Path)> {
        self.dotenv
            .iter()
            .map(|(key, (value, path))| (key.as_str(), value.as_str(), path.as_path()))
    }

    /// Resolve `ZDIRSTAT_TEST_PORT` (process env > `.env.local` > `.env` > `18118`).
    pub fn test_port(&self) -> Result<u16, String> {
        if let Some(raw) = self.process(TEST_PORT_ENV) {
            let text = raw.to_str().ok_or_else(|| {
                format!("invalid {TEST_PORT_ENV} from process environment: non-UTF-8 value")
            })?;
            return parse_test_port(text, "process environment");
        }
        if let Some((raw, origin)) = self.dotenv(TEST_PORT_ENV) {
            return parse_test_port(raw, &origin.display().to_string());
        }
        Ok(DEFAULT_TEST_PORT)
    }
}

fn parse_test_port(raw: &str, origin: &str) -> Result<u16, String> {
    raw.trim()
        .parse::<NonZeroU16>()
        .map(NonZeroU16::get)
        .map_err(|_| {
            format!("invalid {TEST_PORT_ENV} from {origin}: expected an integer in 1..=65535")
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_dir_layers_env_and_env_local_for_all_variables() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join(".env"),
            "SHARED=from-env\nONLY_ENV=alpha\nZDIRSTAT_TEST_PORT=19001\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join(".env.local"),
            "SHARED=from-local\nONLY_LOCAL=beta\nZDIRSTAT_TEST_PORT=19002\n",
        )
        .unwrap();

        let env =
            Environment::from_process([(OsString::from("SHARED"), OsString::from("from-process"))])
                .with_dotenv_dir(temp.path())
                .unwrap();

        assert_eq!(
            env.get("SHARED").as_deref(),
            Some(OsStr::new("from-process"))
        );
        assert_eq!(env.dotenv("SHARED").unwrap().0, "from-local");
        assert!(env.dotenv("SHARED").unwrap().1.ends_with(".env.local"));
        assert_eq!(env.get("ONLY_ENV").as_deref(), Some(OsStr::new("alpha")));
        assert!(env.dotenv("ONLY_ENV").unwrap().1.ends_with(".env"));
        assert_eq!(env.get("ONLY_LOCAL").as_deref(), Some(OsStr::new("beta")));
        assert!(env.dotenv("ONLY_LOCAL").unwrap().1.ends_with(".env.local"));
        assert_eq!(env.test_port().unwrap(), 19002);
    }

    #[test]
    fn test_port_respects_precedence_and_validates_origin() {
        let temp = tempfile::tempdir().unwrap();
        let empty = Environment::from_process([])
            .with_dotenv_dir(temp.path())
            .unwrap();
        assert_eq!(empty.test_port().unwrap(), DEFAULT_TEST_PORT);

        std::fs::write(temp.path().join(".env"), "ZDIRSTAT_TEST_PORT=19101\n").unwrap();
        let from_env = Environment::from_process([])
            .with_dotenv_dir(temp.path())
            .unwrap();
        assert_eq!(from_env.test_port().unwrap(), 19101);

        std::fs::write(temp.path().join(".env.local"), "ZDIRSTAT_TEST_PORT=19102\n").unwrap();
        let from_local = Environment::from_process([])
            .with_dotenv_dir(temp.path())
            .unwrap();
        assert_eq!(from_local.test_port().unwrap(), 19102);

        let from_process =
            Environment::from_process([(OsString::from(TEST_PORT_ENV), OsString::from("19103"))])
                .with_dotenv_dir(temp.path())
                .unwrap();
        assert_eq!(from_process.test_port().unwrap(), 19103);

        let bad_process =
            Environment::from_process([(OsString::from(TEST_PORT_ENV), OsString::from("0"))])
                .with_dotenv_dir(temp.path())
                .unwrap();
        assert!(
            bad_process
                .test_port()
                .unwrap_err()
                .contains("process environment")
        );

        std::fs::write(temp.path().join(".env.local"), "ZDIRSTAT_TEST_PORT=bad\n").unwrap();
        let bad_local = Environment::from_process([])
            .with_dotenv_dir(temp.path())
            .unwrap();
        assert!(bad_local.test_port().unwrap_err().contains(".env.local"));
    }
}

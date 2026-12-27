//! Shared configuration resolution, inspection and persistence for CLI and TUI.

mod document;
mod file;
mod key;
mod settings;

pub use document::{Change, Draft, Entry, Located, Origin, Review, ValueKind};
pub use key::KeyPath;
pub use settings::{
    AppSettings, DisplayDepth, GlyphPreference, IconPreference, OutputFormat, ScanMethodPreference,
    TreeDepth,
};

use std::{
    env,
    ffi::OsStr,
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
};

use crate::util::env::{Environment, parse_boolean};
use file::ConfigFile;

const VIM_ENV: &str = "ZDIRSTAT_VIM_KEYS";
const FILENAME: &str = "config.toml";

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct Error(String);

impl Error {
    pub fn message(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    fn at(action: &str, path: &Path, error: impl fmt::Display) -> Self {
        Self(format!("Cannot {action} {}: {error}", path.display()))
    }

    fn parse(path: &Path, input: &str, error: &toml_edit::TomlError) -> Self {
        if let Some(span) = error.span() {
            let prefix = &input.as_bytes()[..span.start.min(input.len())];
            let mut lines = prefix.rsplit(|&byte| byte == b'\n');
            let column = lines.next().map_or(1, |line| line.len() + 1);
            return Self::at(
                "parse config",
                path,
                format!(
                    "line {}, column {column}: {}",
                    lines.count() + 1,
                    error.message()
                ),
            );
        }
        Self::at("parse config", path, error.message())
    }
}

/// Parse a single TOML expression. Diagnostics identify the error without
/// echoing the user-supplied value.
pub fn parse_value(input: &str) -> Result<toml_edit::Value, Error> {
    input.parse().map_err(|error: toml_edit::TomlError| {
        let offset = error.span().map_or(1, |span| span.start + 1);
        Error::message(format!(
            "Invalid TOML value at byte {offset}: {}",
            error.message()
        ))
    })
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Scope {
    #[default]
    User,
    System,
    Repo,
    File(PathBuf),
}

impl Scope {
    pub fn parse(name: &OsStr) -> Self {
        match name.to_str() {
            Some("user") => Self::User,
            Some("system") => Self::System,
            Some("repo") => Self::Repo,
            _ => Self::File(name.into()),
        }
    }

    pub const fn name(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
            Self::Repo => "repo",
            Self::File(_) => "file",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    cwd: PathBuf,
    system: PathBuf,
    user: Option<PathBuf>,
    legacy_user: Option<PathBuf>,
    environment: Environment,
    cli_vim: Option<bool>,
    trusted_repo: bool,
    verified_personal: bool,
}

impl Config {
    /// Capture environment once. `cwd` is the launch directory or the explicitly
    /// configured environment location of a service, never a scan argument.
    pub fn startup(cwd: PathBuf, cli_vim: Option<bool>, trusted_repo: bool) -> Result<Self, Error> {
        let dotenv = cwd.join(".env");
        let env = Environment::capture()
            .with_dotenv(&dotenv)
            .map_err(|error| Error::at("load dotenv", &dotenv, error))?;
        let home = env::home_dir();
        let config_home = env
            .process("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| home.as_ref().map(|path| path.join(".config")));
        let program_data = env
            .process("PROGRAMDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let system_base = if cfg!(windows) {
            program_data.unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        } else if cfg!(target_os = "macos") {
            PathBuf::from("/Library/Application Support")
        } else {
            PathBuf::from("/etc")
        };
        let system = system_base.join("zdirstat").join(FILENAME);
        let mut candidates = Vec::new();
        if cfg!(windows) {
            if let Some(appdata) = env
                .process("APPDATA")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            {
                candidates.push(appdata.join("zdirstat").join(FILENAME));
            }
            if let Some(home) = &home {
                candidates.push(home.join(".config").join("zdirstat").join(FILENAME));
                candidates.push(home.join(".zdirstat").join(FILENAME));
            }
        } else if let Some(base) = &config_home {
            candidates.push(base.join("zdirstat").join(FILENAME));
        }
        let user = select_user_config(&candidates)?;
        let legacy_user = config_home.map(|path| path.join("zwindirstat").join(FILENAME));
        Ok(Self {
            legacy_user,
            ..Self::new(cwd, system, user, env, cli_vim, trusted_repo)
        })
    }

    /// Construct a resolver with injected paths and environment.
    pub fn new(
        cwd: PathBuf,
        system: PathBuf,
        user: Option<PathBuf>,
        environment: Environment,
        cli_vim: Option<bool>,
        trusted_repo: bool,
    ) -> Self {
        Self {
            cwd,
            system,
            user,
            legacy_user: None,
            environment,
            cli_vim,
            trusted_repo,
            verified_personal: false,
        }
    }

    /// #21 supplies this fact after a successful proof or valid positive cache.
    pub fn with_verified_personal(mut self, verified: bool) -> Self {
        self.verified_personal = verified;
        self
    }

    pub fn vim_bindings(&self) -> Result<bool, Error> {
        let files = self.layers(None)?;
        let file_value = files
            .iter()
            .rev()
            .find_map(|(_, file)| document::vim_value(&file.document));
        Ok(self.resolve_vim(file_value)?.0)
    }

    /// Resolve all typed application settings across process env, `.env`,
    /// layered config files (including an optional explicit scope), and defaults.
    pub fn settings(&self, selected: Option<&Scope>) -> Result<AppSettings, Error> {
        let layers = self.layers(selected)?;
        settings::resolve_all(&self.environment, &layers)
    }

    /// Best-effort appearance resolution for early CLI help/error exits before
    /// full command dispatch. Explicit CLI flags win over env, `.env`, and config files.
    pub fn startup_appearance(
        cwd: &Path,
        selected: Option<&Scope>,
        trusted_repo: bool,
        cli_color: Option<crate::palette::ColorChoice>,
        cli_theme: Option<crate::palette::Theme>,
    ) -> crate::appearance::Appearance {
        let resolved = Self::startup(cwd.to_path_buf(), None, trusted_repo)
            .ok()
            .and_then(|config| config.settings(selected).ok());
        let env_color = || {
            env::var(settings::ENV_COLOR)
                .ok()
                .as_deref()
                .and_then(settings::parse_color_choice)
        };
        let env_theme = || {
            env::var(settings::ENV_COLORSCHEME)
                .ok()
                .as_deref()
                .and_then(settings::parse_colorscheme)
                .flatten()
        };
        crate::appearance::Appearance {
            color: cli_color
                .or_else(|| resolved.map(|s| s.color))
                .or_else(env_color)
                .unwrap_or_default(),
            theme: cli_theme
                .or_else(|| resolved.and_then(|s| s.colorscheme))
                .or_else(env_theme),
        }
    }

    pub(super) fn setting_env_overlays(&self) -> Result<Vec<(KeyPath, Located)>, Error> {
        settings::env_overlays(&self.environment)
    }

    pub fn open(&self, scope: Scope) -> Result<Draft, Error> {
        crate::operation_metrics::measured("config.open", || Draft::new(self.clone(), scope))
    }

    /// Resolve client connection settings through the existing trusted config layers.
    pub fn api_client(
        &self,
        overrides: crate::api::ClientOverrides,
        explicit: Option<&Path>,
    ) -> Result<crate::api::Client, Box<dyn std::error::Error + Send + Sync>> {
        use crate::api::{Client, DEFAULT_ENDPOINT};

        let scope = explicit.map(|path| Scope::File(path.into()));
        let layers = self.layers(scope.as_ref())?;
        let selected = |key: &str, variable: &str| -> Result<Option<OsString>, Error> {
            if let Some(value) = self.environment.process(variable) {
                return Ok(Some(value.to_owned()));
            }
            if let Some((value, _)) = self.environment.dotenv(variable) {
                return Ok(Some(value.into()));
            }
            for (_, file) in layers.iter().rev() {
                if let Some(item) = file.document.get("api").and_then(|api| api.get(key)) {
                    let value = item.as_str().ok_or_else(|| {
                        Error::at(
                            "resolve API setting",
                            &file.destination,
                            format!("api.{key} must be a string"),
                        )
                    })?;
                    if key == "endpoint" {
                        return Ok(Some(value.into()));
                    }
                    let path = file
                        .destination
                        .parent()
                        .expect("config path has a parent")
                        .join(value);
                    return Ok(Some(path.into_os_string()));
                }
            }
            Ok(None)
        };
        let endpoint = match overrides.endpoint {
            Some(endpoint) => endpoint,
            None => selected("endpoint", "ZDIRSTAT_ENDPOINT")?
                .map_or_else(
                    || Ok(DEFAULT_ENDPOINT.to_owned()),
                    |value| value.into_string(),
                )
                .map_err(|_| Error::message("API endpoint must be Unicode"))?,
        };
        let path = |explicit: Option<PathBuf>, key, variable| -> Result<Option<PathBuf>, Error> {
            match explicit {
                Some(path) => Ok(Some(path)),
                None => Ok(selected(key, variable)?.map(Into::into)),
            }
        };
        let token = path(
            overrides.token_file,
            "token_file",
            "ZDIRSTAT_API_TOKEN_FILE",
        )?;
        let ca = path(overrides.ca_file, "ca_file", "ZDIRSTAT_API_CA_FILE")?;
        Ok(Client::new(&endpoint, token.as_deref(), ca.as_deref())?)
    }

    fn resolve_vim(&self, file_value: Option<bool>) -> Result<(bool, Option<Origin>), Error> {
        if let Some(value) = self.cli_vim {
            return Ok((value, Some(Origin::CommandLine)));
        }
        if let Some(value) = self.environment.process(VIM_ENV) {
            let parsed = parse_boolean(value).ok_or_else(|| {
                Error::message(format!(
                    "Invalid boolean for {VIM_ENV} from the process environment; use true or false"
                ))
            })?;
            return Ok((parsed, Some(Origin::Environment)));
        }
        if let Some((value, path)) = self.environment.dotenv(VIM_ENV) {
            let parsed = parse_boolean(value.as_ref()).ok_or_else(|| {
                Error::at(
                    "resolve dotenv setting",
                    path,
                    format!("invalid boolean for {VIM_ENV}; use true or false"),
                )
            })?;
            return Ok((parsed, Some(Origin::Dotenv(path.into()))));
        }
        match file_value {
            Some(value) => Ok((value, None)),
            None if self.verified_personal => Ok((true, Some(Origin::Personal))),
            None => Ok((false, Some(Origin::Default))),
        }
    }

    fn layers(&self, selected: Option<&Scope>) -> Result<Vec<(Scope, ConfigFile)>, Error> {
        let mut scopes = vec![Scope::System];
        let selecting_user_path = if let Some(scope @ Scope::File(_)) = selected {
            let explicit = self.path(scope)?;
            [self.user.as_ref(), self.legacy_user.as_ref()]
                .into_iter()
                .flatten()
                .any(|candidate| {
                    explicit == *candidate
                        || dunce::canonicalize(candidate)
                            .ok()
                            .is_some_and(|candidate| {
                                dunce::canonicalize(&explicit)
                                    .is_ok_and(|explicit| explicit == candidate)
                            })
                })
        } else {
            false
        };
        if !selecting_user_path && (self.user.is_some() || selected == Some(&Scope::User)) {
            scopes.push(Scope::User);
        }
        if selected == Some(&Scope::Repo) || (self.trusted_repo && self.repository()?.is_some()) {
            scopes.push(Scope::Repo);
        }
        if let Some(scope @ Scope::File(_)) = selected {
            scopes.push(scope.clone());
        }
        let mut layers = Vec::with_capacity(scopes.len());
        for scope in scopes {
            let path = self.path(&scope)?;
            // An absent implicit system config contributes no settings. Check
            // the file before resolving its parent: a protected legacy state
            // directory can be inaccessible even when this config is absent.
            // Explicit selections and existing links still go through load.
            if scope == Scope::System && selected != Some(&Scope::System) && !file_exists(&path)? {
                continue;
            }
            let file = ConfigFile::load(&path)?;
            document::validate(&file.document)
                .map_err(|error| Error::at("validate config", &file.destination, error))?;
            layers.push((scope, file));
        }
        Ok(layers)
    }

    fn path(&self, scope: &Scope) -> Result<PathBuf, Error> {
        match scope {
            Scope::System => Ok(self.system.clone()),
            Scope::User => self.user_path(),
            Scope::Repo => self
                .repository()?
                .map(|root| root.join(".zdirstat.toml"))
                .ok_or_else(|| {
                    Error::message(format!(
                        "Cannot locate the repository root above {}",
                        self.cwd.display()
                    ))
                }),
            Scope::File(path) => {
                if path.as_os_str().is_empty() {
                    return Err(Error::message("Enter a config filename"));
                }
                if let Ok(tail) = path.strip_prefix("~") {
                    let home = self
                        .environment
                        .process(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                        .and_then(|path| Path::new(path).is_absolute().then(|| PathBuf::from(path)))
                        .ok_or_else(|| {
                            Error::message("Cannot determine the current user's home directory")
                        })?;
                    return Ok(home.join(tail));
                }
                // absolutize resolves Windows drive-relative paths before walking parents.
                std::path::absolute(self.cwd.join(path))
                    .map_err(|error| Error::at("resolve config", path, error))
            }
        }
    }

    fn user_path(&self) -> Result<PathBuf, Error> {
        let path = self.user.as_ref().ok_or_else(|| {
            Error::message("Cannot determine the user config path; set an absolute XDG_CONFIG_HOME or use --config PATH")
        })?;
        if let Some(legacy) = &self.legacy_user
            && file_exists(legacy)?
        {
            if !file_exists(path)? {
                return Ok(legacy.clone());
            }
            return Err(Error::message(format!(
                "Both legacy config {} and canonical config {} exist. Check for conflicts before migrating; use --config PATH to work on one file at a time",
                legacy.display(),
                path.display(),
            )));
        }
        Ok(path.clone())
    }

    fn repository(&self) -> Result<Option<PathBuf>, Error> {
        for parent in self.cwd.ancestors() {
            if file_exists(&parent.join(".git"))? {
                return Ok(Some(parent.into()));
            }
        }
        Ok(None)
    }
}

fn select_user_config(candidates: &[PathBuf]) -> Result<Option<PathBuf>, Error> {
    for path in candidates {
        if file_exists(path)? {
            return Ok(Some(path.clone()));
        }
    }
    Ok(candidates.first().cloned())
}

fn file_exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::at("inspect config location", path, error)),
    }
}

#[cfg(test)]
mod path_tests {
    use super::{Config, Scope, select_user_config};
    use crate::util::env::Environment;
    use std::fs;

    #[test]
    fn existing_user_config_follows_priority_without_migration() {
        let root = tempfile::tempdir().unwrap();
        let candidates: Vec<_> = ["appdata", "dotconfig", "dotdir"]
            .into_iter()
            .map(|name| root.path().join(name).join("config.toml"))
            .collect();
        assert_eq!(
            select_user_config(&candidates).unwrap(),
            Some(candidates[0].clone())
        );
        for index in (0..candidates.len()).rev() {
            fs::create_dir_all(candidates[index].parent().unwrap()).unwrap();
            fs::write(&candidates[index], format!("value = {index}\n")).unwrap();
            assert_eq!(
                select_user_config(&candidates).unwrap(),
                Some(candidates[index].clone())
            );
        }
        assert_eq!(fs::read_to_string(&candidates[2]).unwrap(), "value = 2\n");
    }

    #[test]
    fn missing_implicit_system_config_does_not_hide_explicit_system_scope() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("missing-system").join("config.toml");
        let user = root.path().join("user").join("config.toml");
        fs::create_dir_all(user.parent().unwrap()).unwrap();
        fs::write(&user, "vimBindings = true\n").unwrap();
        let config = Config::new(
            root.path().to_owned(),
            system.clone(),
            Some(user),
            Environment::default(),
            None,
            false,
        );
        assert!(config.vim_bindings().unwrap());
        let expected = dunce::canonicalize(root.path())
            .unwrap()
            .join("missing-system")
            .join("config.toml");
        assert_eq!(config.open(Scope::System).unwrap().path(), expected);
        fs::create_dir_all(system.parent().unwrap()).unwrap();
        fs::write(&system, "invalid = [\n").unwrap();
        assert!(
            config.vim_bindings().is_err(),
            "an existing invalid system file must not be skipped"
        );
    }
}

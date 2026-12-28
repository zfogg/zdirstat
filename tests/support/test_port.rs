use std::{path::Path, process::Command, sync::OnceLock};

use zdirstat::util::env::Environment;

static TEST_ENV: OnceLock<Environment> = OnceLock::new();
static RESOLVED_PORT: OnceLock<u16> = OnceLock::new();

/// Centrally captured test environment loaded once from process env + `.env` + `.env.local`
/// in the repository root via `dotenvy`.
pub fn test_env() -> &'static Environment {
    TEST_ENV.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        Environment::capture()
            .with_dotenv_dir(root)
            .unwrap_or_else(|(path, error)| panic!("cannot load {}: {error}", path.display()))
    })
}

pub fn port() -> u16 {
    *RESOLVED_PORT.get_or_init(|| {
        test_env()
            .test_port()
            .unwrap_or_else(|error| panic!("{error}"))
    })
}

pub fn endpoint() -> String {
    format!("http://127.0.0.1:{}", port())
}

pub fn configure_command(command: &mut Command) -> &mut Command {
    command.env("ZDIRSTAT_ENDPOINT", endpoint())
}

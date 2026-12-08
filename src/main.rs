use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use zdirstat::snapshot::{LocalSnapshotProvider, Snapshot};

const HELP: &str = "+Usage: zdirstat <COMMAND>

Commands:
  render --scan PATH   Render a local disk map
  tui --scan PATH      Open a local disk map in the terminal

Local scanning and map output are staged for M1 integration.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Render,
    Tui,
}

impl Command {
    fn name(self) -> &'static str {
        match self {
            Self::Render => "render",
            Self::Tui => "tui",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help(Option<Command>),
    Scan(Command, PathBuf),
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    fn is_help(arg: &OsStr) -> bool {
        arg == "--help" || arg == "-h"
    }

    let Some(command) = args.next() else {
        return Ok(Invocation::Help(None));
    };
    let command = match command.to_str() {
        Some("render") => Command::Render,
        Some("tui") => Command::Tui,
        _ if is_help(&command) && args.next().is_none() => return Ok(Invocation::Help(None)),
        _ => return Err(format!("unknown command {command:?}. See zdirstat --help")),
    };

    let option = args.next();
    if option.as_deref().is_some_and(is_help) && args.next().is_none() {
        return Ok(Invocation::Help(Some(command)));
    }
    if option.as_deref() == Some(OsStr::new("--scan"))
        && let Some(path) = args.next()
        && !path.is_empty()
        && !path.as_encoded_bytes().starts_with(b"-")
        && args.next().is_none()
    {
        return Ok(Invocation::Scan(command, path.into()));
    }
    Err(format!("usage: zdirstat {} --scan PATH", command.name()))
}

fn dispatch(
    command: Command,
    root: &Path,
    provider: &impl LocalSnapshotProvider,
    present: impl FnOnce(Command, &Snapshot) -> Result<(), String>,
) -> Result<(), String> {
    let snapshot = provider
        .open(root)
        .map_err(|error| format!("{} --scan {root:?}: {error}", command.name()))?;
    present(command, &snapshot)
}

struct StagedProvider;

impl LocalSnapshotProvider for StagedProvider {
    type Error = io::Error;

    fn open(&self, _root: &Path) -> io::Result<Snapshot> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "local scanning is unavailable until M1 integration (#27)",
        ))
    }
}

fn main() -> ExitCode {
    match parse(env::args_os().skip(1)) {
        Ok(Invocation::Help(None)) => println!("{HELP}"),
        Ok(Invocation::Help(Some(command))) => {
            println!("Usage: zdirstat {} --scan PATH", command.name());
            println!("Local scanning and map output are staged for M1 integration.");
        }
        Ok(Invocation::Scan(command, path)) => {
            let result = dispatch(command, &path, &StagedProvider, |command, _snapshot| {
                Err(format!("{} output is unavailable", command.name()))
            });
            if let Err(error) = result {
                eprintln!("zdirstat: {error}");
                return ExitCode::FAILURE;
            }
        }
        Err(error) => {
            eprintln!("zdirstat: {error}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
#[path = "../tests/support/snapshot.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use zdirstat::snapshot::{Bytes, Coverage};

    struct FixtureProvider<'a> {
        expected_root: &'a Path,
        calls: Cell<usize>,
    }

    impl LocalSnapshotProvider for FixtureProvider<'_> {
        type Error = std::convert::Infallible;

        fn open(&self, root: &Path) -> Result<Snapshot, Self::Error> {
            assert_eq!(root.as_os_str(), self.expected_root.as_os_str());
            self.calls.set(self.calls.get() + 1);
            Ok(fixture::snapshot(root))
        }
    }

    #[test]
    fn both_commands_dispatch_through_the_same_local_provider() {
        let root = Path::new("fixture with spaces");
        let provider = FixtureProvider {
            expected_root: root,
            calls: Cell::new(0),
        };
        for expected in [Command::Render, Command::Tui] {
            let args = [expected.name().into(), "--scan".into(), root.into()];
            let Invocation::Scan(command, path) = parse(args.into_iter()).unwrap() else {
                panic!("expected a scan command");
            };
            dispatch(command, &path, &provider, |mode, snapshot| {
                assert_eq!(mode, expected);
                assert_eq!(snapshot.root().path, root);
                assert_eq!(snapshot.root().coverage, Coverage::Partial);
                assert_eq!(snapshot.root().subtree_bytes.allocated, Bytes::Partial(80));
                assert_eq!(snapshot.times().reference_at, fixture::reference_time());
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(provider.calls.get(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn cli_preserves_non_unicode_paths() {
        use std::os::unix::ffi::OsStringExt;

        let root = OsString::from_vec(b"fixture-\xff".to_vec());
        let provider = FixtureProvider {
            expected_root: Path::new(&root),
            calls: Cell::new(0),
        };
        let args = ["render".into(), "--scan".into(), root.clone()];
        let Invocation::Scan(command, path) = parse(args.into_iter()).unwrap() else {
            panic!("expected a scan command");
        };
        dispatch(command, &path, &provider, |_, snapshot| {
            assert_eq!(snapshot.root().path.as_os_str(), root.as_os_str());
            Ok(())
        })
        .unwrap();
    }
}

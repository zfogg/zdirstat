use std::{
    io::{self, Read},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
#[cfg(any(target_os = "macos", windows))]
pub(super) const TIMEOUT: Duration = Duration::from_secs(3);

// Files keep pipe backpressure and inherited descriptors from extending the deadline.
pub(super) fn output(command: &mut Command, timeout: Duration) -> io::Result<Vec<u8>> {
    let mut stdout = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::null())
        .spawn()?;
    let end = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                cancel(child);
                return Err(error);
            }
        }
        if stdout
            .metadata()
            .is_ok_and(|metadata| metadata.len() > MAX_OUTPUT)
        {
            cancel(child);
            return Err(io::Error::other(
                "provider response exceeded the inspection limit",
            ));
        }
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            cancel(child);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "provider query timed out",
            ));
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    };
    if !status.success() {
        return Err(io::Error::other(format!(
            "provider query failed ({status})"
        )));
    }
    use std::io::{Seek, SeekFrom};
    stdout.seek(SeekFrom::Start(0))?;
    let mut buffer = Vec::new();
    stdout.take(MAX_OUTPUT + 1).read_to_end(&mut buffer)?;
    if buffer.len() as u64 > MAX_OUTPUT {
        return Err(io::Error::other(
            "provider response exceeded the inspection limit",
        ));
    }
    Ok(buffer)
}

fn cancel(mut child: Child) {
    let _ = child.kill();
    // A process blocked in kernel I/O may take time to acknowledge termination.
    let _ = thread::Builder::new().spawn(move || child.wait());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controlled_provider_process() {
        if std::env::var_os("ZDIRSTAT_TEST_STALLED_PROVIDER").is_some() {
            thread::sleep(Duration::from_secs(20));
        }
    }

    #[test]
    fn stalled_provider_returns_a_partial_report_without_blocking() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "volumes::provider::tests::controlled_provider_process",
            ])
            .env("ZDIRSTAT_TEST_STALLED_PROVIDER", "1");
        let start = Instant::now();
        let error = output(&mut command, Duration::from_millis(120)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));
        let report = super::super::Report {
            mounts: vec![super::super::MountedVolume {
                mount: "/known/mount".into(),
                source: "fixture".into(),
                filesystem: Some("ext4".into()),
                space: Some(super::super::FilesystemSpace {
                    capacity: 100,
                    free: 40,
                    available: 35,
                }),
                issue: None,
            }],
            issues: vec![error.to_string()],
            ..super::super::Report::default()
        };
        let lines = report.lines(crate::map::Glyphs::Ascii).join("\n");
        assert!(lines.contains("Filesystem capacity: 100 B | Free: 40 B"));
        assert!(lines.contains("Incomplete: provider query timed out"));
    }
}

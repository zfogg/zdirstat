use std::{
    cell::Cell,
    fs::{self, File},
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, SystemTime},
};

use zdirstat::{
    candidates::{Candidate, Reason, Report, Rules},
    index::{Change, Index, Update},
    scan::NativeSnapshotProvider,
    snapshot::{Bytes, Coverage, EntryKind, LocalSnapshotProvider, ScanIssue, Snapshot},
};

fn write(root: &Path, path: &str, content: &[u8]) -> PathBuf {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    path
}

fn at<'a>(report: &'a Report, path: &str) -> Option<&'a Candidate> {
    let path = report.root.join(path);
    report.candidates().iter().find(|item| item.path == path)
}

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .arg("cleanup")
        .arg("--candidates")
        .args(args)
        .arg(root)
        .output()
        .unwrap()
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn whole_directories_collapse_at_highest_supported_ancestor_and_can_expand() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "app/Cargo.toml", b"[package]");
    write(root, "app/target/debug/crate.rlib", b"artifact");
    write(
        root,
        "app/target/debug/cache/__pycache__/module.pyc",
        b"cache",
    );
    write(root, "app/src/main.rs", b"source");
    write(root, "mixed/.cache/index.cache", b"cache");
    write(root, "mixed/.cache/notes.pdf", b"normal data");
    write(
        root,
        "mixed/.cache/nested/__pycache__/x.pyc",
        b"nested cache",
    );
    write(root, "generic/target/debug/no-project.o", b"ambiguous");
    write(root, "ignored/.git/logs/cache.cache", b"repository");
    write(root, "libs/package.json", b"{}");
    write(
        root,
        "libs/node_modules/package/index.js",
        b"generated dependency",
    );
    write(root, "libs/node_modules/package/package.json", b"{}");
    write(root, "Library/Caches/tool/entry.bin", b"mac style cache");
    write(
        root,
        "Windows/INetCache/tool/entry.dat",
        b"windows style cache",
    );
    let snapshot = NativeSnapshotProvider.open(root).unwrap();
    let report = Report::from_snapshot(&snapshot, &Rules::default(), |_| None);
    let build = at(&report, "app/target").unwrap();
    assert_eq!(build.reasons, [Reason::Build]);
    assert_eq!(build.group, None);
    assert_eq!(build.descendants.files, 2);
    let nested = at(&report, "app/target/debug/cache/__pycache__").unwrap();
    assert_eq!(nested.group, Some(build.id));
    assert_eq!(report.members(build.id).len(), 3);
    assert_eq!(report.members(nested.id).len(), 1);
    assert_eq!(
        at(&report, "app/target/debug/crate.rlib").unwrap().group,
        Some(build.id)
    );
    for path in [
        "app",
        "app/src/main.rs",
        "mixed/.cache",
        "mixed/.cache/notes.pdf",
        "generic/target",
        "ignored/.git/logs/cache.cache",
    ] {
        assert!(at(&report, path).is_none(), "{path}");
    }
    for path in [
        "mixed/.cache/index.cache",
        "mixed/.cache/nested/__pycache__",
        "generic/target/debug/no-project.o",
        "libs/node_modules",
        "Library/Caches",
        "Windows/INetCache",
    ] {
        assert_eq!(at(&report, path).unwrap().group, None, "{path}");
    }

    let collapsed = stdout(cli(root, &[]));
    assert!(collapsed.contains("Whole directory: 2 files"));
    assert!(collapsed.contains(&format!(
        "Grouping evidence: Cargo target directory with marker {:?}",
        Path::new("app").join("Cargo.toml")
    )));
    assert!(collapsed.contains("Grouping evidence: recognized cache directory name \"Caches\""));
    assert!(!collapsed.contains("crate.rlib"));
    assert!(stdout(cli(root, &["--expand-candidates"])).contains("crate.rlib"));
    let flagged = stdout(cli(
        root,
        &["--flag-candidate", "app/target/debug/crate.rlib"],
    ));
    assert!(
        flagged
            .lines()
            .any(|line| line.starts_with("[flagged]") && line.contains("crate.rlib"))
    );
    assert!(flagged.contains("Flagged 1 path(s)"));
    assert!(root.join("app/target/debug/crate.rlib").is_file());
}

#[test]
fn exclusions_and_age_size_boundaries_keep_individual_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let old = write(root, "temp/old.TmP", b"12");
    let future = write(root, "temp/future.tmp", b"12");
    let new = write(root, "temp/new.tmp", b"12");
    write(root, ".cache/keep/index.cache", b"123");
    write(root, ".cache/content.cache", b"123");
    write(root, "size/exact.bin", b"1234");
    write(root, "size/under.bin", b"123");
    let now = SystemTime::now();
    File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(now - Duration::from_secs(5))
        .unwrap();
    File::options()
        .write(true)
        .open(&future)
        .unwrap()
        .set_modified(now + Duration::from_secs(3600))
        .unwrap();
    File::options()
        .write(true)
        .open(&new)
        .unwrap()
        .set_modified(now)
        .unwrap();
    let snapshot = NativeSnapshotProvider.open(root).unwrap();
    let age = snapshot
        .times()
        .reference_at
        .duration_since(
            snapshot
                .entries()
                .find(|entry| entry.path == old)
                .unwrap()
                .modified_at
                .unwrap(),
        )
        .unwrap();
    let rules = Rules {
        large_bytes: 4,
        temporary_age: age,
        exclusions: vec![".cache/keep".into()],
    };
    let report = Report::from_snapshot(&snapshot, &rules, |_| None);
    assert_eq!(at(&report, "temp/old.TmP").unwrap().age, Some(age));
    assert_eq!(at(&report, "temp/future.tmp").unwrap().age, None);
    for path in [
        "temp",
        "temp/new.tmp",
        ".cache",
        ".cache/keep/index.cache",
        "size/under.bin",
    ] {
        assert!(at(&report, path).is_none(), "{path}");
    }
    assert_eq!(
        at(&report, "size/exact.bin").unwrap().reasons,
        [Reason::Large]
    );
    assert_eq!(at(&report, ".cache/content.cache").unwrap().group, None);
    let stricter = Rules {
        temporary_age: age + Duration::from_nanos(1),
        ..rules
    };
    let strict = Report::from_snapshot(&snapshot, &stricter, |_| None);
    assert!(at(&strict, "temp/old.TmP").is_none());
    let report = stdout(cli(
        root,
        &[
            "--candidate-min-bytes",
            "4",
            "--candidate-temp-age",
            "0",
            "--candidate-exclude",
            ".cache/keep",
        ],
    ));
    assert!(
        report.contains("new.tmp")
            && report.contains("exact.bin")
            && report.contains("content.cache")
    );
    assert!(!report.contains("under.bin") && !report.contains("index.cache"));
}

#[test]
fn project_and_output_markers_require_the_right_location_and_kind() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for path in [
        "fake-manifest/Cargo.toml/source",
        "internal-manifest/target/Cargo.toml",
        "adjacent-cache-tag/CACHEDIR.TAG",
        "directory-cache-tag/target/CACHEDIR.TAG/file",
        "real-manifest/Cargo.toml",
        "real-cache-tag/target/CACHEDIR.TAG",
    ] {
        write(root, path, b"fixture");
        let parent = path.split('/').next().unwrap();
        write(root, &format!("{parent}/target/x.o"), b"build artifact");
    }
    write(root, "pnpm-sibling/.pnpm/package/index.js", b"fixture");
    write(root, "pnpm-sibling/node_modules/x.o", b"build artifact");
    write(root, "pnpm-file/node_modules/.pnpm", b"fixture");
    write(root, "pnpm-file/node_modules/x.o", b"build artifact");
    write(
        root,
        "pnpm-real/node_modules/.pnpm/package/index.js",
        b"installed dependency",
    );
    let snapshot = NativeSnapshotProvider.open(root).unwrap();
    let report = Report::from_snapshot(&snapshot, &Rules::default(), |_| None);
    for directory in [
        "fake-manifest/target",
        "internal-manifest/target",
        "adjacent-cache-tag/target",
        "directory-cache-tag/target",
        "pnpm-sibling/node_modules",
        "pnpm-file/node_modules",
    ] {
        assert!(at(&report, directory).is_none(), "{directory}");
        assert_eq!(
            at(&report, &format!("{directory}/x.o")).unwrap().group,
            None
        );
    }
    for (directory, marker) in [
        ("real-manifest/target", "real-manifest/Cargo.toml"),
        (
            "real-cache-tag/target",
            "real-cache-tag/target/CACHEDIR.TAG",
        ),
        ("pnpm-real/node_modules", "pnpm-real/node_modules/.pnpm"),
    ] {
        let group = at(&report, directory).unwrap();
        assert_eq!(group.kind, EntryKind::Directory);
        assert_eq!(
            group.grouping.as_ref().unwrap().marker,
            Some(root.join(marker))
        );
    }
    let display = stdout(cli(root, &[]));
    assert!(display.contains(&format!(
        "Grouping evidence: JavaScript dependency directory with marker {:?}",
        Path::new("pnpm-real").join("node_modules").join(".pnpm")
    )));
}

#[test]
fn indexed_candidates_and_link_estimates_use_one_pinned_revision() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("tree");
    let file = write(&root, ".cache/first.cache", &vec![7; 16_384]);
    let other = root.join("second.cache");
    fs::hard_link(&file, &other).unwrap();
    let external = write(&root, ".cache/external.cache", &vec![6; 16_384]);
    fs::hard_link(&external, temp.path().join("outside.cache")).unwrap();
    let database = temp.path().join("index.db");
    let index = Index::open(&database).unwrap();
    let initial = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    let revision = index.commit(&[initial]).unwrap().unwrap().revision;
    let read = Index::read_existing(&database).unwrap();
    let rules = Rules::default();
    let report = Report::from_index(&read, &root, &rules).unwrap().unwrap();
    let probes = Cell::new(0);
    let failed = Report::from_index_cancellable(&read, &root, &rules, &|| {
        probes.set(probes.get() + 1);
        probes.get() >= 3
    })
    .unwrap_err();
    assert!(matches!(failed, zdirstat::index::Error::Scan(error)
        if error.kind() == std::io::ErrorKind::Interrupted));
    assert_eq!(report.revision, Some(revision));
    let group = at(&report, ".cache").unwrap();
    let first = at(&report, ".cache/first.cache").unwrap();
    let second = at(&report, "second.cache").unwrap();
    let external = at(&report, ".cache/external.cache").unwrap();
    assert_eq!(first.links, Some(2));
    assert_eq!(report.estimate([first.id]), Some(Bytes::Known(0)));
    assert_eq!(report.estimate([external.id]), Some(Bytes::Known(0)));
    assert_eq!(report.estimate([group.id]), Some(Bytes::Known(0)));
    assert_eq!(
        report.estimate([group.id, first.id, first.id, second.id]),
        Some(first.observed_bytes.allocated)
    );
    assert_eq!(
        report.estimate([zdirstat::snapshot::EntryId(u64::MAX)]),
        None
    );
    let Bytes::Known(allocated) = first.observed_bytes.allocated else {
        panic!("the hard-link fixture must expose allocated bytes");
    };
    let local = stdout(cli(
        &root,
        &[
            "--flag-candidate",
            ".cache",
            "--flag-candidate",
            ".cache/first.cache",
            "--flag-candidate",
            "second.cache",
        ],
    ));
    assert!(local.contains(&format!(
        "Flagged 3 path(s) | combined estimated reclaim {allocated} B"
    )));

    index
        .commit(&[Update::changes(
            root.clone(),
            revision,
            vec![Change::MarkStale {
                path: file.clone(),
                at: SystemTime::now() + Duration::from_secs(1),
            }],
        )])
        .unwrap()
        .unwrap();
    let pinned = Report::from_index(&read, &root, &rules).unwrap().unwrap();
    assert_eq!(pinned.revision, report.revision);
    assert!(at(&pinned, ".cache").is_some());
    let fresh = Report::from_index(&index.read().unwrap(), &root, &rules)
        .unwrap()
        .unwrap();
    assert_ne!(fresh.revision, report.revision);
    assert!(at(&fresh, ".cache").is_none());
    let stale = at(&fresh, ".cache/first.cache").unwrap();
    assert!(stale.stale);
    assert_eq!(stale.coverage, Coverage::Unobserved);
    assert_eq!(fresh.estimate([stale.id]), Some(Bytes::Unknown));
    assert_eq!(at(&fresh, ".cache/external.cache").unwrap().group, None);

    fs::rename(&root, temp.path().join("relocated")).unwrap();
    let checked = stdout(cli(
        &root,
        &[
            "--candidate-index",
            database.to_str().unwrap(),
            "--expand-candidates",
        ],
    ));
    assert!(checked.contains("index revision 2"));
    assert!(
        checked.contains("first.cache")
            && checked.contains("stale")
            && checked.contains("second.cache")
    );
    assert!(!root.exists());
}

#[test]
fn a_missing_observation_blocks_its_group_but_not_an_independent_branch() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "mixed/.cache/seen.cache", b"evidence");
    write(root, "complete/.cache/seen.cache", b"evidence");
    let snapshot = NativeSnapshotProvider.open(root).unwrap();
    let partial = Snapshot::new(
        snapshot.root().id,
        snapshot.entries().cloned(),
        snapshot.times(),
        snapshot.attribution(),
        vec![ScanIssue {
            path: root.join("mixed/.cache/denied/missing"),
            kind: std::io::ErrorKind::PermissionDenied,
            message: "fixture".into(),
        }],
    )
    .unwrap();
    let report = Report::from_snapshot(&partial, &Rules::default(), |_| None);
    assert!(at(&report, "mixed/.cache").is_none());
    assert_eq!(at(&report, "mixed/.cache/seen.cache").unwrap().group, None);
    let independent = at(&report, "complete/.cache").unwrap();
    assert_eq!(independent.kind, EntryKind::Directory);
    assert_eq!(report.estimate([independent.id]), Some(Bytes::Unknown));
}

#[test]
fn cli_failure_paths_create_no_index_or_flags_and_render_no_candidate_rows() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let archive = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archives/nested.zip");
    let missing = root.join("missing.db");
    let invalid = write(root, "invalid.db", b"not SQLite");
    let original = fs::read(&invalid).unwrap();
    let empty = write(root, "empty.db", b"");
    for (path, options, expected) in [
        (
            root,
            vec!["--candidate-index", missing.to_str().unwrap()],
            "open index",
        ),
        (
            root,
            vec!["--candidate-index", invalid.to_str().unwrap()],
            "open index",
        ),
        (
            root,
            vec!["--candidate-index", empty.to_str().unwrap()],
            "unsupported index schema",
        ),
        (
            root,
            vec!["--flag-candidate", "new.tmp"],
            "no cleanup candidate",
        ),
        (
            root,
            vec!["--candidate-exclude", "../outside"],
            "without '..'",
        ),
        (&archive, vec![], "require a filesystem directory"),
        (root, vec!["--tui"], "unexpected argument"),
        (root, vec!["--indexed"], "unexpected argument"),
    ] {
        let output = cli(path, &options);
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{options:?}"
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{options:?}: {error}");
    }
    assert!(stdout(cli(root, &[])).contains("No matching candidates."));
    assert!(!missing.exists());
    assert!(fs::read(empty).unwrap().is_empty());
    assert_eq!(fs::read(invalid).unwrap(), original);
}

#[test]
fn candidate_route_help_and_cleanup_modes_are_isolated() {
    let temp = tempfile::tempdir().unwrap();
    write(temp.path(), "file.bin", b"fixture");
    let binary = || Command::new(env!("CARGO_BIN_EXE_zdirstat"));
    let help = binary().args(["cleanup", "--help"]).output().unwrap();
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("--candidates") && text.contains("--candidate-min-bytes"));
    assert!(text.contains("--path") && text.contains("--execute"));

    for args in [
        vec!["--candidates"],
        vec!["cleanup", "--candidate-min-bytes", "1"],
        vec!["cleanup", "--candidates", "--execute"],
        vec!["cleanup", "--candidates", "--path", "file.bin"],
        vec![
            "cleanup",
            "--candidates",
            "--candidate-min-bytes",
            "invalid",
        ],
    ] {
        let result = binary().args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        assert!(result.stdout.is_empty());
    }

    let result = binary()
        .args(["cleanup", "--candidates", "--root"])
        .arg(temp.path())
        .args(["--candidate-min-bytes", "1"])
        .output()
        .unwrap();
    let report = stdout(result);
    assert!(report.contains("file.bin"));
    let preview = binary()
        .args(["cleanup", "--root"])
        .arg(temp.path())
        .args(["--path", "file.bin", "--preview"])
        .output()
        .unwrap();
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(temp.path().join("file.bin").exists());
}

#[cfg(unix)]
#[test]
fn symlinks_veto_grouping_and_non_unicode_names_keep_native_identity() {
    use std::{
        ffi::OsString,
        os::unix::{ffi::OsStringExt, fs::symlink},
    };

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, ".cache/known.cache", b"contents");
    symlink("../outside", root.join(".cache/link.cache")).unwrap();
    let hostile = root.join("bad\u{1b} 雪.cache");
    fs::write(&hostile, b"native").unwrap();
    let non_unicode = root.join(OsString::from_vec(b"native\xff.cache".to_vec()));
    let supports_non_unicode = match fs::write(&non_unicode, b"native") {
        Ok(()) => true,
        // APFS requires valid UTF-8 for names.
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => false,
        Err(error) => panic!("create non-Unicode fixture: {error}"),
    };
    let snapshot = NativeSnapshotProvider.open(root).unwrap();
    let report = Report::from_snapshot(&snapshot, &Rules::default(), |_| None);
    assert!(at(&report, ".cache").is_none());
    assert!(at(&report, ".cache/link.cache").is_none());
    assert!(report.candidates().iter().any(|item| item.path == hostile));
    if supports_non_unicode {
        assert!(
            report
                .candidates()
                .iter()
                .any(|item| item.path == non_unicode)
        );
    }
    let output = stdout(cli(root, &[]));
    assert!(!output.as_bytes().contains(&0x1b));
    assert!(output.contains(".cache"));
}

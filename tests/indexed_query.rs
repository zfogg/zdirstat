use std::{
    fs,
    ops::ControlFlow,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant, SystemTime},
};

use serde_json::Value;
use tempfile::TempDir;
use zdirstat::{
    index::{Change, Index, IndexedEntry, Revision, Update},
    query::{self, CandidateMatch, Error, Filters, Match, Query, Source, View},
    snapshot::{ByteMetric, EntryId, Snapshot},
};

struct Fixture {
    _temp: TempDir,
    db: PathBuf,
    first: PathBuf,
    second: PathBuf,
}

fn write(root: &Path, name: &str, bytes: &[u8], modified: SystemTime) {
    let file = fs::File::create(root.join(name)).unwrap();
    std::io::Write::write_all(&mut &file, bytes).unwrap();
    file.set_modified(modified).unwrap();
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let db = base.join("committed.sqlite");
        let first = base.join("one");
        let second = base.join("two");
        fs::create_dir_all(first.join(".hidden")).unwrap();
        fs::create_dir_all(first.join("logs")).unwrap();
        fs::create_dir(&second).unwrap();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(31 * 86400);
        write(&first, "logs/Café.log", b"hello", old);
        write(&first, "logs/other.log", b"world", old);
        write(&first, ".hidden/private.log", b"hidden", now);
        write(&second, "Café.log", b"hi", now);
        write(
            &second,
            "future.log",
            b"future",
            now + Duration::from_secs(86400),
        );
        let index = Index::open(&db).unwrap();
        let scan_first = index.scan(&first, |_| ControlFlow::Continue(())).unwrap();
        let scan_second = index.scan(&second, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan_first, scan_second]).unwrap();
        Self {
            _temp: temp,
            db,
            first,
            second,
        }
    }

    fn read(&self) -> zdirstat::index::Read {
        Index::read_existing(&self.db).unwrap()
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
        cmd.arg("--index-file").arg(&self.db).arg("--color=never");
        cmd
    }
}

fn query(view: View, text: &str, filters: &str) -> Query {
    Query {
        view,
        text: text.into(),
        scope: None,
        metric: ByteMetric::Apparent,
        filters: Filters::parse(filters).unwrap(),
    }
}

fn json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_search_and_locate_share_filters_ranking_and_stable_pages_after_reopen() {
    let fixture = Fixture::new();
    let output = |cursor: Option<&str>| {
        let mut cmd = fixture.cli();
        cmd.args([
            "--view",
            "search",
            "--query",
            ".log",
            "--filter",
            "type=file",
            "--filter",
            "sort=size",
            "--metric",
            "apparent",
            "--results",
            "json",
            "--limit",
            "2",
        ]);
        if let Some(cursor) = cursor {
            cmd.args(["--cursor", cursor]);
        }
        let output = cmd.output().unwrap();
        assert!(
            !output.stderr.contains(&0x1b),
            "redirected query output contained terminal controls"
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains("Loading index"));
        json(output)
    };
    let first = output(None);
    let next = first["next"].as_str().unwrap();
    let second = output(Some(next));
    let all: Vec<_> = first["hits"]
        .as_array()
        .unwrap()
        .iter()
        .chain(second["hits"].as_array().unwrap())
        .collect();
    assert_eq!(first["revision"], second["revision"]);
    assert!(second["next"].is_null());
    assert_eq!(all.len(), 4);
    assert!(
        all[0]["path"]["text"]
            .as_str()
            .unwrap()
            .ends_with("future.log")
    );
    assert!(
        all[1]["path"]["text"]
            .as_str()
            .unwrap()
            .ends_with("Café.log")
    );
    assert!(
        all[2]["path"]["text"]
            .as_str()
            .unwrap()
            .ends_with("other.log")
    );
    assert_eq!(all[3]["bytes"]["apparent"]["Known"], 2);
    assert_eq!(all[0]["reason"], "name contains text");

    let located = json(
        fixture
            .cli()
            .args([
                "--view",
                "locate",
                "--query",
                "logs/Café.log",
                "--filter",
                "field=path",
                "--results",
                "json",
            ])
            .arg(&fixture.first)
            .output()
            .unwrap(),
    );
    assert_eq!(located["hits"].as_array().unwrap().len(), 1);
    assert_eq!(located["hits"][0]["reason"], "exact path");

    let wrong_cursor = fixture
        .cli()
        .args(["--view", "list", "--cursor", next])
        .output()
        .unwrap();
    assert!(!wrong_cursor.status.success());
    assert!(wrong_cursor.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong_cursor.stderr).contains("different query options"));
}

#[test]
fn revision_change_rejects_cursor_and_map_jump_keeps_exact_identity() {
    let fixture = Fixture::new();
    let read = fixture.read();
    let query = query(View::Search, ".log", "type=file");
    let first = query::page(&read, &query, 1, None, &|| false).unwrap();
    let hit = &first.hits[0];
    assert!(
        hit.map(&read, first.revision)
            .unwrap()
            .entry(hit.indexed.entry.id)
            .is_some()
    );

    let index = Index::open(&fixture.db).unwrap();
    let path = fixture.first.join("logs/Café.log");
    let update = Update::changes(
        fixture.first.clone(),
        read.root_revision(&fixture.first).unwrap(),
        vec![Change::MarkStale {
            path: path.clone(),
            at: SystemTime::now() + Duration::from_secs(2),
        }],
    );
    index.commit(&[update]).unwrap().unwrap();
    let new_read = fixture.read();
    let cursor = first.next.as_deref();
    assert!(matches!(
        query::page(&new_read, &query, 1, cursor, &|| false),
        Err(Error::Changed { .. })
    ));
    assert!(matches!(
        hit.map(&new_read, first.revision),
        Err(Error::Changed { .. })
    ));
    assert_eq!(
        query::page(&read, &query, 1, cursor, &|| false)
            .unwrap()
            .revision,
        first.revision
    );

    fs::remove_file(&path).unwrap();
    let locate = json(
        fixture
            .cli()
            .args([
                "--view",
                "locate",
                "--query",
                "Café.log",
                "--results",
                "json",
            ])
            .arg(&fixture.first)
            .output()
            .unwrap(),
    );
    assert_eq!(locate["hits"][0]["stale"], true);
    assert_eq!(locate["hits"][0]["coverage"], "unobserved");
    assert!(locate["hits"][0]["observed_at"].is_string());
}

#[test]
fn scope_patterns_hidden_case_and_age_work_without_live_files() {
    let fixture = Fixture::new();
    fs::remove_dir_all(&fixture.first).unwrap();
    let read = fixture.read();
    let mut request = query(
        View::Search,
        "CAFÉ*",
        "pattern=true case=insensitive field=name min-age=30d max-bytes=5 type=file",
    );
    request.scope = Some(fixture.first.join("logs"));
    let response = query::page(&read, &request, 10, None, &|| false).unwrap();
    assert_eq!(response.hits.len(), 1);
    assert_eq!(response.hits[0].matched, Match::PatternName);
    assert_eq!(
        response.hits[0].indexed.entry.path,
        fixture.first.join("logs/Café.log")
    );

    let mut request = query(View::List, "", "type=file hidden=true sort=oldest");
    let hits = query::page(&read, &request, 10, None, &|| false)
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 5);
    assert!(hits[0].indexed.entry.path.ends_with("Café.log"));
    assert!(hits[4].indexed.entry.path.ends_with("future.log"));
    request.scope = Some(fixture.second.join("missing"));
    assert!(matches!(
        query::page(&read, &request, 10, None, &|| false),
        Err(Error::Unindexed(_))
    ));

    let invalid = fixture
        .cli()
        .args([
            "--view",
            "locate",
            "--query",
            "x\\",
            "--filter",
            "pattern=true",
        ])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("pattern ends in an escape"));
}

#[test]
fn missing_and_invalid_database_fail_without_creating_or_changing_input() {
    let fixture = Fixture::new();
    let bad = fixture.db.with_file_name("missing.sqlite");
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_zdirstat"))
            .args(["--view", "list", "--index-file"])
            .arg(&bad)
            .output()
            .unwrap()
    };
    let missing = run();
    assert!(!missing.status.success());
    assert!(!bad.exists());
    assert!(missing.stdout.is_empty());
    fs::write(&bad, b"not a database").unwrap();
    assert!(!run().status.success());
    assert_eq!(fs::read(&bad).unwrap(), b"not a database");
}

#[cfg(unix)]
#[test]
fn native_names_round_trip_and_human_output_escapes_controls() {
    use std::os::unix::ffi::OsStrExt;
    let fixture = Fixture::new();
    let raw = std::ffi::OsStr::from_bytes(b"line\n\x1b[31m-\xff.txt");
    let native = match fs::write(fixture.second.join(raw), b"data") {
        Ok(()) => raw,
        #[cfg(target_os = "macos")]
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => {
            let fallback = std::ffi::OsStr::new("line\n\x1b[31m-valid.txt");
            fs::write(fixture.second.join(fallback), b"data").unwrap();
            fallback
        }
        Err(error) => panic!("could not write the native path fixture: {error}"),
    };
    let path = fixture.second.join(native);
    let index = Index::open(&fixture.db).unwrap();
    let scan = index
        .scan(&fixture.second, |_| ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[scan]).unwrap();
    let run = |format: &str| {
        fixture
            .cli()
            .args(["--view", "locate", "--query"])
            .arg(native)
            .args(["--results", format])
            .output()
            .unwrap()
    };
    let nul = run("paths0");
    assert!(nul.status.success());
    assert_eq!(nul.stdout, [path.as_os_str().as_bytes(), &[0]].concat());
    let json = json(run("json"));
    if let Some(path) = path.to_str() {
        assert_eq!(json["hits"][0]["path"]["text"], path);
    } else {
        assert_eq!(json["hits"][0]["path"]["encoding"], "unix-bytes");
        assert_eq!(
            json["hits"][0]["path"]["hex"],
            hex::encode(path.as_os_str().as_bytes())
        );
    }
    let table = run("table");
    assert!(!table.stdout.contains(&27));
    assert!(String::from_utf8_lossy(&table.stdout).contains("\\n"));
}

struct Candidates<'a>(&'a zdirstat::index::Read, PathBuf, EntryId);

impl Source for Candidates<'_> {
    fn revision(&self) -> Revision {
        self.0.watermark()
    }
    fn roots(&self) -> Result<Vec<PathBuf>, Error> {
        Ok(vec![self.1.clone()])
    }
    fn reference(&self, root: &Path) -> Result<SystemTime, Error> {
        Source::reference(self.0, root)
    }
    fn entries(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        Source::entries(self.0, root, after, limit)
    }
    fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, Error> {
        Source::snapshot(self.0, root)
    }
    fn candidates(
        &self,
        root: &Path,
        category: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<CandidateMatch>, Error> {
        query::cancelled(cancel)?;
        assert_eq!(root, self.1);
        assert_eq!(category, Some("cache"));
        Ok(vec![CandidateMatch {
            entry: self.2,
            category: zdirstat::candidates::Reason::Cache,
            reason: "cache evidence".into(),
        }])
    }
}

#[test]
fn candidate_membership_cancel_and_map_use_the_same_source() {
    let fixture = Fixture::new();
    let read = fixture.read();
    let id = read
        .by_path(&fixture.first, &fixture.first.join("logs/other.log"))
        .unwrap()
        .unwrap()
        .entry
        .id;
    let source = Candidates(&read, fixture.first.clone(), id);
    let request = query(View::List, "", "category=cache");
    let result = query::page(&source, &request, 10, None, &|| false).unwrap();
    assert_eq!(result.hits.len(), 1);
    let hit = &result.hits[0];
    assert_eq!(hit.indexed.entry.id, id);
    assert_eq!(hit.candidate_reason.as_deref(), Some("cache evidence"));

    let calls = std::cell::Cell::new(0);
    let cancel = || {
        calls.set(calls.get() + 1);
        calls.get() >= 7
    };
    assert!(matches!(
        query::page(&source, &request, 10, None, &cancel),
        Err(Error::Cancelled)
    ));
    assert_eq!(calls.get(), 7);
}

struct Counted<'a> {
    read: &'a zdirstat::index::Read,
    visited: std::cell::Cell<usize>,
}

impl Source for Counted<'_> {
    fn revision(&self) -> Revision {
        self.read.watermark()
    }

    fn roots(&self) -> Result<Vec<PathBuf>, Error> {
        Source::roots(self.read)
    }

    fn reference(&self, root: &Path) -> Result<SystemTime, Error> {
        Source::reference(self.read, root)
    }

    fn entries(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        Source::entries(self.read, root, after, limit)
    }

    fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, Error> {
        Source::snapshot(self.read, root)
    }

    fn orders_by_native_path(&self) -> bool {
        true
    }

    fn visit(
        &self,
        root: &Path,
        scope: Option<&Path>,
        start: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, Error>,
    ) -> Result<bool, Error> {
        Source::visit(self.read, root, scope, start, cancel, &mut |entry| {
            self.visited.set(self.visited.get() + 1);
            visit(entry)
        })
    }
}

#[test]
fn scoped_seek_excludes_adjacent_prefixes_and_reuses_the_native_key() {
    let fixture = Fixture::new();
    let root = &fixture.first;
    for directory in ["narrow", "narrow-", "narrow2"] {
        fs::create_dir(root.join(directory)).unwrap();
        for name in ["a", "z", "ä", "š", "손"] {
            fs::write(root.join(directory).join(name), b"x").unwrap();
        }
    }
    let index = Index::open(&fixture.db).unwrap();
    index
        .commit(&[index.scan(root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = fixture.read();
    let source = Counted {
        read: &read,
        visited: std::cell::Cell::new(0),
    };
    let mut request = query(View::List, "", "sort=path type=file");
    request.scope = Some(root.join("narrow"));
    let complete = query::page(&source, &request, 50, None, &|| false).unwrap();
    assert_eq!(source.visited.replace(0), 6);
    let mut paths = Vec::new();
    let mut cursor = None;
    loop {
        let page = query::page(&source, &request, 2, cursor.as_deref(), &|| false).unwrap();
        assert!(source.visited.replace(0) <= 4);
        paths.extend(page.hits.into_iter().map(|hit| hit.indexed.entry.path));
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        paths,
        complete
            .hits
            .into_iter()
            .map(|hit| hit.indexed.entry.path)
            .collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "extensive"]
fn indexed_reopen_search_baseline() {
    let fixture = Fixture::new();
    let large = fixture.second.join("generated");
    let narrow = fixture.second.join("narrow");
    fs::create_dir(&large).unwrap();
    fs::create_dir(&narrow).unwrap();
    for id in 0..65_536 {
        fs::write(large.join(format!("{id:05}.flat")), b"fixture").unwrap();
    }
    for id in 0..32 {
        fs::write(narrow.join(format!("{id:05}.flat")), b"fixture").unwrap();
    }
    let index = Index::open(&fixture.db).unwrap();
    let update = index
        .scan(&fixture.second, |_| ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    drop(index);
    fs::remove_dir_all(&large).unwrap();
    fs::remove_dir_all(&narrow).unwrap();

    let measure = |label: &str,
                   request: &Query,
                   cursor: Option<&str>,
                   expected: std::ops::RangeInclusive<usize>| {
        let start = Instant::now();
        let read = fixture.read();
        let source = Counted {
            read: &read,
            visited: std::cell::Cell::new(0),
        };
        let page = query::page(&source, request, 50, cursor, &|| false).unwrap();
        let visited = source.visited.get();
        eprintln!(
            "{label}: {:?}, {visited} rows decoded and {} hits",
            start.elapsed(),
            page.hits.len()
        );
        assert!(
            expected.contains(&visited),
            "{label}: unexpected {visited} rows"
        );
        page
    };
    let mut ranked = query(View::Search, ".flat", "sort=size type=file");
    ranked.scope = Some(fixture.second.clone());
    let first = measure("first ranked page", &ranked, None, 65_573..=65_573);
    measure(
        "second ranked page",
        &ranked,
        first.next.as_deref(),
        65_573..=65_573,
    );
    ranked.scope = Some(narrow);
    measure("ranked page in narrow subtree", &ranked, None, 33..=33);

    let mut keyed = query(View::List, "", "sort=path type=file");
    keyed.scope = Some(fixture.second.clone());
    let first = measure("first path-ordered page", &keyed, None, 51..=54);
    assert_eq!(first.hits.len(), 50);
    let read = fixture.read();
    let mut cursor = None;
    for _ in 0..60 {
        cursor = query::page(&read, &keyed, 1000, cursor.as_deref(), &|| false)
            .unwrap()
            .next;
        assert!(cursor.is_some());
    }
    let deep = measure(
        "path-ordered page after 60,000 hits",
        &keyed,
        cursor.as_deref(),
        51..=54,
    );
    assert_eq!(deep.hits.len(), 50);
    assert_ne!(
        first.hits[0].indexed.entry.id,
        deep.hits[0].indexed.entry.id
    );
}

#[test]
fn cli_category_filter_uses_candidate_provider_and_keeps_grouped_matches() {
    let fixture = Fixture::new();
    let root = &fixture.first;
    let cache_root = root.join(".cache");
    fs::create_dir_all(&cache_root).unwrap();
    fs::write(cache_root.join("artifact.bin"), b"cache").unwrap();
    fs::write(root.join("object.o"), b"build output").unwrap();
    let index = Index::open(&fixture.db).unwrap();
    index
        .commit(&[index.scan(root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let report = json(
        fixture
            .cli()
            .args([
                "--view",
                "list",
                "--filter",
                "category=cache",
                "--filter",
                "hidden=true",
                "--results",
                "json",
            ])
            .arg(root)
            .output()
            .unwrap(),
    );
    let hits = report["hits"].as_array().unwrap();
    assert!(
        hits.iter()
            .any(|hit| hit["path"]["text"].as_str().unwrap().ends_with(".cache"))
    );
    assert!(hits.iter().any(|hit| {
        hit["path"]["text"]
            .as_str()
            .unwrap()
            .ends_with("artifact.bin")
            && hit["candidate_reason"].is_string()
    }));
    assert!(
        hits.iter()
            .all(|hit| !hit["path"]["text"].as_str().unwrap().ends_with(".log"))
    );

    let ranked = json(
        fixture
            .cli()
            .args([
                "--view",
                "list",
                "--filter",
                "sort=category",
                "--filter",
                "hidden=true",
                "--results",
                "json",
            ])
            .arg(root)
            .output()
            .unwrap(),
    );
    let hits = ranked["hits"].as_array().unwrap();
    assert_eq!(hits[0]["candidate_category"], "build");
    assert_eq!(hits[1]["candidate_category"], "cache");
    assert_eq!(hits[2]["candidate_category"], "cache");
    assert!(
        hits[3..]
            .iter()
            .all(|hit| hit["candidate_category"].is_null())
    );

    let by_type = query(View::List, "", "sort=type");
    let page = query::page(&fixture.read(), &by_type, 20, None, &|| false).unwrap();
    let kinds: Vec<_> = page.hits.iter().map(|hit| hit.kind()).collect();
    assert!(kinds.windows(2).all(|pair| pair[0] <= pair[1]));
}

#[cfg(target_os = "linux")]
#[test]
fn searches_independent_volume_identities() {
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::new();
    let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if fs::metadata(other.path()).unwrap().dev() == fs::metadata(&fixture.first).unwrap().dev() {
        return;
    }
    fs::write(other.path().join("Café.log"), b"tmpfs").unwrap();
    let index = Index::open(&fixture.db).unwrap();
    index
        .commit(&[index
            .scan(other.path(), |_| ControlFlow::Continue(()))
            .unwrap()])
        .unwrap();
    let hits = query::page(
        &fixture.read(),
        &query(View::Locate, "Café.log", ""),
        10,
        None,
        &|| false,
    )
    .unwrap()
    .hits;
    assert_eq!(hits.len(), 3);
    let volumes: std::collections::HashSet<_> = hits
        .iter()
        .map(|hit| hit.indexed.entry.object.unwrap().volume)
        .collect();
    assert_eq!(volumes.len(), 2);
}

#[test]
fn managed_search_reuses_local_ranking_and_reports_revision_changes() {
    use std::{
        sync::{Arc, Mutex},
        thread,
    };
    use zdirstat::api::{Api, ListenerConfig, Refresh, RefreshReply};

    struct Configured {
        roots: Vec<PathBuf>,
        requests: Mutex<Vec<PathBuf>>,
    }
    impl Refresh for Configured {
        fn roots(&self) -> Vec<PathBuf> {
            self.roots.clone()
        }
        fn request(&self, root: &Path) -> RefreshReply {
            assert!(self.roots.iter().any(|configured| configured == root));
            self.requests.lock().unwrap().push(root.to_path_buf());
            if root == self.roots[0] {
                RefreshReply::Fresh
            } else {
                RefreshReply::Queued
            }
        }
    }

    let fixture = Fixture::new();
    let index = Index::open(&fixture.db).unwrap();
    let first_scan = fixture.first.join("logs");
    let configured = Arc::new(Configured {
        roots: vec![fixture.first.clone(), first_scan.clone()],
        requests: Mutex::default(),
    });
    let api = Api::new(index.clone(), configured.clone()).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let server = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let server = ListenerConfig {
                    port: 0,
                    ..ListenerConfig::default()
                }
                .bind(api)
                .await
                .unwrap();
                let address = server
                    .addresses()
                    .iter()
                    .find(|address| address.is_ipv4())
                    .unwrap();
                send.send(format!("http://{address}")).unwrap();
                server
                    .serve(async {
                        let _ = shutdown.await;
                    })
                    .await
                    .unwrap();
            });
    });
    let endpoint = receive.recv_timeout(Duration::from_secs(10)).unwrap();
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
        cmd.current_dir(&fixture.first)
            .env("PROGRAMDATA", fixture.first.join("test-programdata"))
            .env("APPDATA", fixture.first.join("test-appdata"))
            .args(["--endpoint", &endpoint]);
        for var in ["ZDIRSTAT_API_TOKEN_FILE", "ZDIRSTAT_API_CA_FILE"] {
            cmd.env_remove(var);
        }
        cmd
    };
    let report = [
        "--view",
        "search",
        "--query",
        ".log",
        "--filter",
        "type=file",
        "--filter",
        "sort=path",
        "--limit",
        "1",
        "--results",
        "json",
    ];
    let remote = json(command().args(report).arg(&fixture.first).output().unwrap());
    let local = json(
        fixture
            .cli()
            .args(report)
            .arg(&fixture.first)
            .output()
            .unwrap(),
    );
    assert_eq!(local, remote);
    assert_eq!(
        configured.requests.lock().unwrap().as_slice(),
        std::slice::from_ref(&fixture.first)
    );

    let cursor = remote["next"].as_str().unwrap();
    let next = command()
        .args(report)
        .args(["--cursor", cursor])
        .arg(&fixture.first)
        .output()
        .unwrap();
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    assert_eq!(
        configured.requests.lock().unwrap().as_slice(),
        std::slice::from_ref(&fixture.first)
    );

    let pending = command().args(report).arg(&first_scan).output().unwrap();
    assert!(!pending.status.success());
    assert!(pending.stdout.is_empty());
    assert!(String::from_utf8_lossy(&pending.stderr).contains("first committed scan is pending"));
    assert_eq!(
        *configured.requests.lock().unwrap(),
        [fixture.first.clone(), first_scan.clone()]
    );
    let inherited = command()
        .args(report)
        .arg(first_scan.join("other.log"))
        .output()
        .unwrap();
    assert!(!inherited.status.success());
    assert!(inherited.stdout.is_empty());
    assert!(String::from_utf8_lossy(&inherited.stderr).contains("first committed scan is pending"));
    let available_offline = json(
        fixture
            .cli()
            .args(report)
            .arg(first_scan.join("other.log"))
            .output()
            .unwrap(),
    );
    assert_eq!(available_offline["hits"].as_array().unwrap().len(), 1);
    let combined = json(command().args(report).output().unwrap());
    assert_eq!(combined["revision"], remote["revision"]);
    assert_eq!(combined["hits"].as_array().unwrap().len(), 1);

    fs::write(first_scan.join("000-fresh.log"), b"later").unwrap();
    index
        .commit(&[index
            .scan(&first_scan, |_| ControlFlow::Continue(()))
            .unwrap()])
        .unwrap();
    let reopened = json(command().args(report).arg(&first_scan).output().unwrap());
    assert!(
        reopened["hits"][0]["path"]["text"]
            .as_str()
            .unwrap()
            .ends_with("000-fresh.log")
    );

    let read = fixture.read();
    let path = fixture.first.join("logs/other.log");
    let update = Update::changes(
        fixture.first.clone(),
        read.root_revision(&fixture.first).unwrap(),
        vec![Change::MarkStale {
            path,
            at: SystemTime::now() + Duration::from_secs(2),
        }],
    );
    index.commit(&[update]).unwrap();
    let changed = command()
        .args(report)
        .args(["--cursor", cursor])
        .arg(&fixture.first)
        .output()
        .unwrap();
    assert!(!changed.status.success());
    assert!(changed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&changed.stderr).contains("revision changed"));

    stop.send(()).unwrap();
    server.join().unwrap();
    let offline = command().args(report).output().unwrap();
    assert!(!offline.status.success());
    let message = String::from_utf8_lossy(&offline.stderr);
    assert!(
        message.contains(&endpoint) && message.contains("Start zdirstat server"),
        "{message}"
    );
}

#[cfg(windows)]
#[test]
fn conventional_scope_and_locate_resolve_verbatim_index_paths() {
    let fixture = Fixture::new();
    let conventional = fixture.second.with_file_name("verbatim-only");
    fs::create_dir(&conventional).unwrap();
    let path = conventional.join("Café.log");
    fs::write(&path, b"native").unwrap();
    let native = fs::canonicalize(&conventional).unwrap();
    assert_ne!(native, conventional);
    let index = Index::open(&fixture.db).unwrap();
    index
        .commit(&[index.scan(&native, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let result = json(
        fixture
            .cli()
            .args([
                "--view",
                "locate",
                "--filter",
                "field=path",
                "--results",
                "json",
                "--query",
            ])
            .arg(&path)
            .arg(&native)
            .output()
            .unwrap(),
    );
    assert_eq!(result["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["hits"][0]["path"]["text"],
        native.join("Café.log").to_str().unwrap()
    );

    let mut request = query(View::Locate, path.to_str().unwrap(), "field=path");
    request.scope = Some(conventional);
    let read = fixture.read();
    assert_eq!(
        query::page(&read, &request, 10, None, &|| false)
            .unwrap()
            .hits
            .len(),
        1
    );
}

#[test]
fn explicit_indexed_query_uses_the_selected_local_database() {
    let fixture = Fixture::new();
    let output = Command::new(env!("CARGO_BIN_EXE_zdirstat"))
        .args(["--indexed", "--view", "list", "--index-file"])
        .arg(&fixture.db)
        .env("ZDIRSTAT_ENDPOINT", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn refresh_index_search_returns_fresh_local_entries() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.first.join("logs/other.log")).unwrap();
    fs::write(fixture.first.join("new-after-index.txt"), b"new").unwrap();
    let output = fixture
        .cli()
        .args([
            "--indexed",
            "--refresh-index",
            "--scan-method",
            "walk",
            "--view",
            "list",
            "--results",
            "json",
        ])
        .arg(&fixture.first)
        .output()
        .unwrap();
    let page = json(output);
    let paths: Vec<_> = page["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|hit| hit["path"]["text"].as_str())
        .collect();
    assert!(
        paths
            .iter()
            .any(|path| path.ends_with("new-after-index.txt")),
        "{paths:?}"
    );
    assert!(
        !paths.iter().any(|path| path.ends_with("other.log")),
        "{paths:?}"
    );
    let unscoped = fixture
        .cli()
        .current_dir(&fixture.first)
        .args([
            "--indexed",
            "--refresh-index",
            "--scan-method",
            "walk",
            "--view",
            "list",
            "--results",
            "json",
        ])
        .output()
        .unwrap();
    let page = json(unscoped);
    let paths: Vec<_> = page["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|hit| hit["path"]["text"].as_str())
        .collect();
    assert!(
        !paths.iter().any(|path| path.ends_with("future.log")),
        "{paths:?}"
    );
}

#[test]
fn refresh_search_requires_explicit_indexed_mode() {
    let fixture = Fixture::new();
    let output = fixture
        .cli()
        .args(["--refresh-index", "--view", "list"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--indexed"));
}

#[test]
fn refreshed_search_uses_the_refreshed_root_when_indexes_overlap() {
    let fixture = Fixture::new();
    let nested = fixture.first.join("logs");
    fs::remove_file(nested.join("other.log")).unwrap();
    fs::write(nested.join("fresh.log"), b"fresh").unwrap();
    let output = fixture
        .cli()
        .args([
            "--indexed",
            "--refresh-index",
            "--scan-method",
            "walk",
            "--view",
            "list",
            "--results",
            "json",
        ])
        .arg(&nested)
        .output()
        .unwrap();
    let page = json(output);
    let paths: Vec<_> = page["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|hit| hit["path"]["text"].as_str())
        .collect();
    assert!(
        paths.iter().any(|path| path.ends_with("fresh.log")),
        "{paths:?}"
    );
    assert!(
        !paths.iter().any(|path| path.ends_with("other.log")),
        "{paths:?}"
    );
}

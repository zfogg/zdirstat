#![cfg(target_os = "linux")]
mod extensive {

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use std::{
        fs,
        ops::ControlFlow,
        path::{Path, PathBuf},
        process::Command,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use zdirstat::{
        api::{Api, Client, ListenerConfig, Refresh, RefreshReply},
        cleanup::{
            CleanupMode, IndexedMarkWithReasons, IndexedMarks, IndexedScopeMarks, NativeCleanupRoot,
        },
        docker::{DockerDisposition, DockerEngine, DockerKind},
        index::{Index, selection::SelectionMark},
        tui::{
            cleanup_review::{
                MixedDockerInput, MixedReviewWorker, MixedWorkerReply, UnstagedUnionWorkerConfig,
            },
            input::Input,
        },
    };

    struct FixtureRefresh(Vec<PathBuf>);
    impl Refresh for FixtureRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            self.0.clone()
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }
    async fn next(worker: &MixedReviewWorker) -> MixedWorkerReply {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(reply) = worker.try_reply().unwrap() {
                    return reply;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker reply timed out")
    }
    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn docker(args: &[&str]) -> std::process::Output {
        Command::new("docker").args(args).output().unwrap()
    }

    /// Run only against a freshly started, isolated daemon whose entire data root
    /// and Unix socket are disposable. The harness sets both environment values.
    #[tokio::test]
    #[ignore = "extensive"]
    async fn mixed_worker_removes_disposable_files_and_volume() {
        let Some(socket) = std::env::var_os("ZDIRSTAT_DISPOSABLE_DOCKER_SOCKET") else {
            eprintln!("set ZDIRSTAT_DISPOSABLE_DOCKER_SOCKET to run the isolated Docker test");
            return;
        };
        let socket = PathBuf::from(socket);
        let parent = socket.parent().unwrap();
        assert_eq!(
            fs::canonicalize(parent).unwrap().parent().unwrap(),
            Path::new("/tmp")
        );
        assert!(
            parent
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("zdirstat-docker-test.")
        );
        assert_eq!(socket.file_name().unwrap(), "engine.sock");
        assert_eq!(
            std::env::var("DOCKER_HOST").unwrap(),
            format!("unix://{}", socket.display())
        );
        assert_eq!(
            PathBuf::from(std::env::var_os("DOCKER_CONFIG").unwrap()),
            parent.join("config")
        );
        assert!(std::env::var_os("DOCKER_CONTEXT").is_none());
        let volume = format!("zdirstat-disposable-{}", std::process::id());
        let replaced = format!("zdirstat-replaced-{}", std::process::id());
        assert!(docker(&["volume", "create", &volume]).status.success());
        assert!(
            docker(&["volume", "create", "--label", "fixture=old", &replaced])
                .status
                .success()
        );
        let engine = DockerEngine::default();
        let objects: Vec<_> = engine
            .inventory(None)
            .unwrap()
            .objects
            .into_iter()
            .filter(|object| {
                object.object_ref.kind() == DockerKind::Volume
                    && (object.object_ref.id() == volume || object.object_ref.id() == replaced)
            })
            .collect();
        assert_eq!(objects.len(), 2);
        assert!(
            objects
                .iter()
                .all(|object| object.disposition == DockerDisposition::UnusedVolume)
        );

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let file = root.join("file");
        fs::write(&file, b"disposable fixture").unwrap();
        let other_root = fs::canonicalize(temp.path()).unwrap().join("other-root");
        fs::create_dir(&other_root).unwrap();
        let other_file = other_root.join("other-file");
        fs::write(&other_file, b"second disposable fixture").unwrap();
        let roots = vec![root.clone(), other_root.clone()];
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let mut scopes = Vec::new();
        for (root, path) in [(&root, &file), (&other_root, &other_file)] {
            let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
            let entry = read.by_path(root, path).unwrap().unwrap().entry;
            let mut marks = IndexedMarks::new(temp.path(), root, revision).unwrap();
            marks
                .append_with_reasons(
                    root,
                    revision,
                    &[IndexedMarkWithReasons {
                        mark: SelectionMark {
                            path: entry.path,
                            object: entry.object,
                            kind: entry.kind,
                            created: entry.created_at,
                        },
                        reasons: vec!["Old cache candidate".into(), "Selected type".into()],
                    }],
                )
                .unwrap();
            scopes.push(IndexedScopeMarks {
                root: root_entry,
                marks,
            });
        }
        drop(read);
        let api = Api::new(index, Arc::new(FixtureRefresh(roots.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let refreshed = Arc::new(AtomicUsize::new(0));
        let refreshed_worker = refreshed.clone();
        let worker = MixedReviewWorker::start_from_scopes(UnstagedUnionWorkerConfig {
            directory: temp.path().into(),
            client,
            scopes,
            authorized_local_roots: roots
                .iter()
                .map(|root| NativeCleanupRoot::capture(root).unwrap())
                .collect(),
            docker: MixedDockerInput::Owned(objects),
            expected_docker: 2,
            engine,
            refresh: Box::new(move |_| {
                refreshed_worker.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        })
        .unwrap();
        let mut widget = match next(&worker).await {
            MixedWorkerReply::Ready(widget) => widget,
            _ => panic!("expected ready"),
        };
        worker.submit(widget.initial_request()).unwrap();
        let page = match next(&worker).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected review page"),
        };
        widget.set_page(page).unwrap();
        let area = ratatui::layout::Rect::new(0, 0, 180, 20);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        widget.draw(
            area,
            &mut buffer,
            ratatui::style::Style::default(),
            zdirstat::map::Glyphs::Utf8,
        );
        let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("Old cache candidate"));
        assert!(rendered.contains("Selected type"));
        let mut input = Input::new(false);
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Char('p'))))
            .unwrap();
        match next(&worker).await {
            MixedWorkerReply::Mode {
                review_id,
                request_id,
                mode: CleanupMode::Permanent,
                estimate,
            } => widget
                .set_mode(review_id, request_id, CleanupMode::Permanent, estimate)
                .unwrap(),
            _ => panic!("expected permanent mode"),
        }
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &key(KeyCode::Enter));
        assert!(file.exists());
        assert!(other_file.exists());
        assert!(docker(&["volume", "inspect", &volume]).status.success());
        assert!(docker(&["volume", "inspect", &replaced]).status.success());
        assert!(docker(&["volume", "rm", &replaced]).status.success());
        assert!(
            docker(&["volume", "create", "--label", "fixture=new", &replaced])
                .status
                .success()
        );
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &key(KeyCode::Char('y')));
        widget.event(&mut input, &key(KeyCode::Enter));
        widget.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Enter)))
            .unwrap();
        let request = match next(&worker).await {
            MixedWorkerReply::Results {
                review_id,
                request_id,
                execution_error,
                refresh_error,
                docker_error,
                close_error,
            } => {
                assert!(execution_error.is_none(), "filesystem execution failed");
                assert!(refresh_error.is_none(), "fixture refresh failed");
                assert!(docker_error.is_none(), "Docker result storage failed");
                assert!(close_error.is_none(), "staged session close failed");
                widget
                    .show_results(review_id, request_id, execution_error, refresh_error)
                    .unwrap()
            }
            _ => panic!("expected results"),
        };
        worker.submit(request).unwrap();
        let page = match next(&worker).await {
            MixedWorkerReply::Page(page) => page,
            _ => panic!("expected filesystem results"),
        };
        widget.set_page(page).unwrap();
        worker
            .submit(widget.event(&mut input, &key(KeyCode::Tab)))
            .unwrap();
        match next(&worker).await {
            MixedWorkerReply::Page(page) => {
                assert_eq!((page.total, page.rows.len()), (2, 2));
                widget.set_page(page).unwrap();
                let area = ratatui::layout::Rect::new(0, 0, 180, 20);
                let mut buffer = ratatui::buffer::Buffer::empty(area);
                widget.draw(
                    area,
                    &mut buffer,
                    ratatui::style::Style::default(),
                    zdirstat::map::Glyphs::Utf8,
                );
                let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert!(
                    rendered.contains("Changed"),
                    "replaced volume must report changed identity"
                );
            }
            _ => panic!("expected Docker results"),
        }
        assert!(!file.exists());
        assert!(!other_file.exists());
        assert_eq!(refreshed.load(Ordering::SeqCst), 2);
        assert!(!docker(&["volume", "inspect", &volume]).status.success());
        assert!(
            docker(&["volume", "inspect", &replaced]).status.success(),
            "replacement must remain"
        );
        assert!(
            docker(&["info", "--format", "{{.ID}}"]).status.success(),
            "daemon must still be available"
        );
        worker.cancel();
        assert!(matches!(
            next(&worker).await,
            MixedWorkerReply::Closed { error: None }
        ));
        server.abort();
    }
}

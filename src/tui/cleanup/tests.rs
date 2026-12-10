use super::*;

use std::{fs, net::Ipv4Addr, time::Duration};

use axum::{
    Json, Router,
    routing::{get, post},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

use crate::{
    api::{ReconcileReply, RootStatus, Status},
    palette::{ColorDepth, Theme},
};

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

async fn wait(review: &mut Review, marks: &mut CleanupSelection) -> Option<Arc<Snapshot>> {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (changed, refreshed) = review.poll(marks).unwrap();
            if changed {
                return refreshed;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

fn content(review: &mut Review) -> String {
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut terminal = Terminal::new(TestBackend::new(180, 24)).unwrap();
    terminal
        .draw(|frame| review.draw(frame, frame.area(), palette, Glyphs::Ascii))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..24)
        .map(|y| {
            (0..180)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn app_review_preserves_confirmed_targets_and_reports_reconciliation_outcomes() {
    for (reply, expected) in [
        (ReconcileReply::Complete, "index reconciled"),
        (
            ReconcileReply::StillRunning,
            "Index reconciliation still running",
        ),
        (
            ReconcileReply::Failed("fixture scan failed".into()),
            "fixture scan failed",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let selected = root.join("selected.txt");
        fs::write(&selected, b"selected").unwrap();
        let snapshot = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let entry = snapshot
            .entries()
            .find(|entry| entry.path == selected)
            .unwrap();
        let mut marks = CleanupSelection::default();
        toggle_path(&mut marks, &snapshot, entry.id, vec![]);
        let roots = vec![RootStatus {
            root: root.clone(),
            configured: Some(true),
            revision: Revision(1),
            reference_at: None,
        }];
        let router = Router::new()
            .route(
                "/v1/status",
                get(move || async move {
                    Json(Status {
                        pid: 1,
                        watermark: Revision(1),
                        roots,
                        progress: vec![],
                    })
                }),
            )
            .route("/v1/reconcile", post(move || async move { Json(reply) }));
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let mut remote = Review::open(
            marks.clone(),
            Some(snapshot.clone()),
            Some(Revision(1)),
            false,
            None,
            false,
            None,
        )
        .unwrap();
        wait(&mut remote, &mut marks).await;
        assert!(content(&mut remote).contains("filesystem execution requires a local scan"));
        assert!(content(&mut remote).contains("Reviewed index revision 1"));
        assert_eq!(remote.event(&key(KeyCode::Enter)).unwrap(), Outcome::Wait);
        assert!(selected.exists());

        let mut review = Review::open(
            marks.clone(),
            Some(snapshot),
            None,
            true,
            Some(client),
            false,
            None,
        )
        .unwrap();
        wait(&mut review, &mut marks).await;
        assert!(content(&mut review).contains("Trash  |  1 target"));
        fs::write(root.join("later.txt"), b"later").unwrap();
        review.event(&key(KeyCode::Char('p'))).unwrap();
        review.event(&key(KeyCode::Enter)).unwrap();
        review.event(&Event::Paste("TRASH".into())).unwrap();
        review.event(&key(KeyCode::Enter)).unwrap();
        assert!(selected.exists());
        review.event(&key(KeyCode::Esc)).unwrap();
        review.event(&key(KeyCode::Enter)).unwrap();
        review
            .event(&Event::Paste("DELETE PERMANENTLY".into()))
            .unwrap();
        review.event(&key(KeyCode::Enter)).unwrap();
        let refreshed = wait(&mut review, &mut marks).await.unwrap();
        let text = content(&mut review);
        assert!(text.contains(expected), "{text}");
        assert!(text.contains("Removed"), "{text}");
        assert!(marks.filesystem().is_empty());
        assert!(!selected.exists());
        assert!(
            refreshed
                .entries()
                .any(|entry| entry.path.ends_with("later.txt"))
        );
        server.abort();
    }
}

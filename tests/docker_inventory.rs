use std::process::{Command, Output};

use zdirstat::docker::{
    DockerActivity, DockerDisposition, DockerEngine, DockerErrorKind, DockerInventory, DockerKind,
    DockerObject, DockerReclaim, DockerRevalidation,
};

#[test]
fn missing_docker_context_is_reported_without_an_engine_connection() {
    let temp = tempfile::Builder::new()
        .prefix("zdirstat-unknown-context-")
        .tempdir()
        .unwrap();
    let name = temp.path().file_name().unwrap().to_str().unwrap();
    let error = DockerEngine::default().inventory(Some(name)).unwrap_err();
    assert_eq!(error.kind, DockerErrorKind::ContextUnavailable);
}

mod extensive {
    use super::*;
    use std::{io::Write, process::Stdio};
    use zdirstat::cleanup::{CleanupMode, CleanupOutcome, CleanupSelection};

    struct Fixture {
        executable: std::ffi::OsString,
        context: String,
        containers: Vec<String>,
        tags: Vec<String>,
        volumes: Vec<String>,
    }

    impl Fixture {
        fn command(&self, args: &[&str]) -> Output {
            Command::new(&self.executable)
                .args(["--context", &self.context])
                .args(args)
                .output()
                .expect("start Docker CLI")
        }

        fn docker(&self, args: &[&str]) -> String {
            let output = self.command(args);
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for name in &self.containers {
                let _ = self.command(&["container", "rm", "--force", "--", name]);
            }
            for tag in &self.tags {
                let _ = self.command(&["image", "rm", "--no-prune", "--", tag]);
            }
            for name in &self.volumes {
                let _ = self.command(&["volume", "rm", "--", name]);
            }
        }
    }

    fn row<'a>(inventory: &'a DockerInventory, kind: DockerKind, id: &str) -> &'a DockerObject {
        inventory
            .objects
            .iter()
            .find(|row| row.object_ref.kind() == kind && row.object_ref.id() == id)
            .unwrap_or_else(|| panic!("missing {kind:?} {id}"))
    }

    #[test]
    #[ignore = "extensive"]
    fn disposable_docker_inventory_and_revalidation() {
        let Ok(context) = std::env::var("ZDIRSTAT_TEST_DOCKER_CONTEXT") else {
            eprintln!("set ZDIRSTAT_TEST_DOCKER_CONTEXT to run the disposable Docker test");
            return;
        };
        let base = std::env::var("ZDIRSTAT_TEST_DOCKER_IMAGE")
            .unwrap_or_else(|_| "busybox:1.37".to_owned());
        let temp = tempfile::Builder::new()
            .prefix("zdirstat-docker-")
            .tempdir()
            .unwrap();
        let name = temp
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        let active = format!("{name}-active");
        let stopped = format!("{name}-stopped");
        let used_tag = format!("{name}:used");
        let unused_tag = format!("{name}:unused");
        let held_volume = format!("{name}-held");
        let unused_volume = format!("{name}-unused");
        let fixture = Fixture {
            executable: std::env::var_os("ZDIRSTAT_TEST_DOCKER_CLI")
                .unwrap_or_else(|| "docker".into()),
            context,
            containers: vec![active.clone(), stopped.clone()],
            tags: vec![used_tag.clone(), unused_tag.clone()],
            volumes: vec![held_volume.clone(), unused_volume.clone()],
        };
        let mount = format!("type=volume,source={held_volume},target=/zdirstat-fixture");
        // A tmpfs at /data also prevents redis:alpine from creating an anonymous
        // volume when it is used as the locally available shell image.
        fixture.docker(&["volume", "create", &held_volume]);
        fixture.docker(&["volume", "create", &unused_volume]);
        let active_id = fixture.docker(&[
            "run",
            "--pull=never",
            "--detach",
            "--name",
            &active,
            "--network=none",
            "--tmpfs",
            "/data",
            "--mount",
            &mount,
            "--entrypoint",
            "/bin/sh",
            &base,
            "-c",
            "exec sleep 600",
        ]);
        fixture.docker(&[
            "exec",
            &active,
            "/bin/sh",
            "-c",
            "printf fixture >/tmp/zdirstat; printf data >/zdirstat-fixture/held",
        ]);
        fixture.docker(&[
            "commit",
            "--change",
            "LABEL zdirstat.test.role=used",
            &active,
            &used_tag,
        ]);
        fixture.docker(&[
            "commit",
            "--change",
            "LABEL zdirstat.test.role=unused",
            &active,
            &unused_tag,
        ]);
        let used = fixture.docker(&["image", "inspect", "--format", "{{.Id}}", &used_tag]);
        let unused = fixture.docker(&["image", "inspect", "--format", "{{.Id}}", &unused_tag]);
        let stopped_id = fixture.docker(&[
            "create",
            "--pull=never",
            "--name",
            &stopped,
            "--network=none",
            "--tmpfs",
            "/data",
            "--mount",
            &mount,
            "--entrypoint",
            "/bin/sh",
            &used_tag,
            "-c",
            "exit 0",
        ]);
        fixture.docker(&["start", "--attach", &stopped]);

        let cli = DockerEngine::default();
        let inventory = cli.inventory(Some(&fixture.context)).unwrap();
        assert_eq!(inventory.context.name(), fixture.context);
        assert_eq!(inventory.disk_usage_error, None);
        assert_eq!(
            row(&inventory, DockerKind::Container, &active_id).activity,
            Some(DockerActivity::Active)
        );
        assert_eq!(
            row(&inventory, DockerKind::Container, &stopped_id).disposition,
            DockerDisposition::StoppedContainer
        );
        let writable: u64 = fixture
            .docker(&[
                "container",
                "inspect",
                "--size",
                "--format",
                "{{.SizeRw}}",
                &stopped_id,
            ])
            .parse()
            .unwrap();
        let stopped_object = row(&inventory, DockerKind::Container, &stopped_id);
        let expected = match stopped_object.size {
            Some(size) => {
                assert_eq!(size, writable);
                DockerReclaim::Estimated(writable)
            }
            None => DockerReclaim::Unknown,
        };
        assert_eq!(stopped_object.reclaim, expected);
        let held = row(&inventory, DockerKind::Volume, &held_volume);
        assert_eq!(held.disposition, DockerDisposition::InUse);
        assert!(held.size.is_some_and(|size| size >= 4), "{held:?}");
        assert_eq!(held.containers.len(), 2);
        assert!(
            held.containers
                .iter()
                .any(|reference| reference.activity == DockerActivity::Stopped)
        );
        assert!(
            held.containers
                .iter()
                .any(|reference| reference.activity == DockerActivity::Active)
        );
        let used_image = row(&inventory, DockerKind::Image, &used);
        assert_eq!(used_image.disposition, DockerDisposition::InUse);
        assert!(
            used_image
                .containers
                .iter()
                .any(|reference| reference.id == stopped_id)
        );

        let unused_image = row(&inventory, DockerKind::Image, &unused);
        assert_eq!(unused_image.disposition, DockerDisposition::UnusedImage);
        if let Some(shared) = unused_image.shared_image_bytes {
            assert!(shared > 0, "{unused_image:?}");
            assert_eq!(
                unused_image.reclaim,
                DockerReclaim::Estimated(unused_image.size.unwrap() - shared)
            );
        } else {
            assert_eq!(unused_image.reclaim, DockerReclaim::Unknown);
            eprintln!("Engine does not report shared-image bytes for this storage backend");
        }

        let unused_volume_ref = &row(&inventory, DockerKind::Volume, &unused_volume).object_ref;
        assert!(matches!(
            cli.revalidate(unused_volume_ref).unwrap(),
            DockerRevalidation::Eligible(_)
        ));
        let mut docker_cleanup = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
        let mut child = docker_cleanup
            .args([
                "cleanup",
                "--docker-context",
                &fixture.context,
                "--docker-object",
            ])
            .arg(format!("volume:{unused_volume}"))
            .args(["--permanent", "--execute"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"DELETE PERMANENTLY\n")
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stdout).contains("Removed"));
        assert!(matches!(
            cli.revalidate(unused_volume_ref).unwrap(),
            DockerRevalidation::Gone
        ));
        // The daemon can reuse a volume name. Distinct labels make the new
        // identity observable even when both creations occur in one second.
        fixture.docker(&[
            "volume",
            "create",
            "--label",
            "zdirstat.recreated=true",
            &unused_volume,
        ]);
        let mut stale = CleanupSelection::default();
        stale.flag_docker(row(&inventory, DockerKind::Volume, &unused_volume).clone());
        let stale_results = stale
            .plan(None, CleanupMode::Permanent)
            .confirm("DELETE PERMANENTLY")
            .unwrap()
            .execute(&cli, |_| panic!("Docker is not a filesystem-root refresh"));
        assert!(matches!(
            stale_results.items[0].outcome,
            CleanupOutcome::Changed(_)
        ));
        assert!(
            fixture
                .command(&["volume", "inspect", &unused_volume])
                .status
                .success()
        );

        let stopped_ref = &row(&inventory, DockerKind::Container, &stopped_id).object_ref;
        let mut cleanup = CleanupSelection::default();
        cleanup.flag_docker(row(&inventory, DockerKind::Container, &stopped_id).clone());
        cleanup.flag_docker(unused_image.clone());
        let plan = cleanup.plan(None, CleanupMode::Trash);
        assert!(plan.rows().iter().all(|row| row.blocked.is_some()));
        let results = plan
            .with_mode(CleanupMode::Permanent)
            .confirm("DELETE PERMANENTLY")
            .unwrap()
            .execute(&cli, |_| panic!("Docker is not a filesystem-root refresh"));
        assert!(
            results
                .items
                .iter()
                .all(|item| item.outcome == CleanupOutcome::Removed),
            "{results:?}"
        );
        assert!(
            !fixture
                .command(&["image", "inspect", &unused])
                .status
                .success()
        );
        assert!(
            fixture
                .command(&["container", "inspect", &active_id])
                .status
                .success()
        );
        assert!(matches!(
            cli.revalidate(stopped_ref).unwrap(),
            DockerRevalidation::Gone
        ));
        assert!(matches!(
            cli.revalidate(&used_image.object_ref).unwrap(),
            DockerRevalidation::Eligible(_)
        ));
    }
}

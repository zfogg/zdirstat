use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use clap_builder::{Arg, ArgAction, ArgMatches, Command, builder::PathBufValueParser};
use zdirstat::{
    api::{ClientOverrides, RefreshReply},
    candidates::{Report, Rules},
    cleanup::{CleanupMode, CleanupOutcome, CleanupSelection, FilesystemMark},
    config::Config,
    docker::{DockerEngine, DockerKind},
    snapshot::Snapshot,
    tui::FrameError,
};

use crate::{candidate_cli, local_input};

pub(super) fn command() -> Command {
    let path = |name| {
        Arg::new(name)
            .long(name)
            .value_parser(PathBufValueParser::new())
    };
    let toggle = |name| Arg::new(name).long(name).action(ArgAction::SetTrue);
    Command::new("cleanup")
        .about("Review and optionally execute selected filesystem or Docker cleanup")
        .args([
            path("root")
                .value_name("ROOT")
                .help("Local scan root (default: working directory)"),
            path("path")
                .value_name("PATH")
                .action(ArgAction::Append)
                .help("Flag an exact path below the scan root (repeatable)"),
            toggle("docker-list").help("List eligible Docker objects and their exact selectors"),
            Arg::new("docker-context")
                .long("docker-context")
                .value_name("CONTEXT")
                .help("Docker context (default: effective Docker context)"),
            Arg::new("docker-object")
                .long("docker-object")
                .value_name("KIND:ID")
                .action(ArgAction::Append)
                .help("Flag an exact Docker selector from --docker-list (repeatable)"),
            toggle("preview")
                .conflicts_with("execute")
                .help("Show the plan without changing targets (default)"),
            toggle("execute").help("Show the plan and read its confirmation phrase from stdin"),
            toggle("permanent").help("Choose permanent mode explicitly (required for Docker)"),
            toggle("refresh-index")
                .requires("path")
                .requires("execute")
                .help(
                    "Also request catch-up for the affected root from the configured zdirstat API",
                ),
            Arg::new("endpoint")
                .long("endpoint")
                .requires("refresh-index")
                .value_name("URL"),
            path("api-config")
                .requires("refresh-index")
                .value_name("FILE"),
            path("api-token-file")
                .requires("refresh-index")
                .value_name("FILE"),
            path("api-ca-file")
                .requires("refresh-index")
                .value_name("FILE"),
        ])
}

fn select_paths(
    options: &ArgMatches,
    snapshot: &Snapshot,
    selection: &mut CleanupSelection,
) -> Result<(), FrameError> {
    if snapshot.archive().is_some() {
        return Err("archive members are read-only".into());
    }
    let root = dunce::simplified(&snapshot.root().path);
    let entries: HashMap<_, _> = snapshot
        .entries()
        .map(|entry| (dunce::simplified(&entry.path), entry.id))
        .collect();
    let candidates = Report::from_snapshot(snapshot, &Rules::default(), |_| None);
    for path in options.get_many::<PathBuf>("path").into_iter().flatten() {
        let path = local_input::expand_home(path)?;
        if path
            .components()
            .any(|component| component == Component::ParentDir)
            || (!path.is_absolute()
                && (path.has_root()
                    || path
                        .components()
                        .next()
                        .is_some_and(|component| matches!(component, Component::Prefix(_)))))
        {
            return Err(format!(
                "select an absolute or root-relative path without traversal components: {path:?}"
            )
            .into());
        }
        let path = root.join(path);
        let id = entries.get(dunce::simplified(&path)).ok_or_else(|| {
            format!("path is outside the local scan or was not observed: {path:?}")
        })?;
        let reasons = candidates.candidate(*id).map_or_else(
            || vec!["Explicit path selection".into()],
            |candidate| {
                candidate
                    .reasons
                    .iter()
                    .map(|reason| reason.description().into())
                    .collect()
            },
        );
        selection.flag_filesystem(
            FilesystemMark::from_snapshot(snapshot, *id, reasons)
                .ok_or_else(|| format!("the scan root cannot be selected: {path:?}"))?,
        );
    }
    Ok(())
}

fn docker_selector(kind: DockerKind, id: &str) -> String {
    let kind = match kind {
        DockerKind::Container => "container",
        DockerKind::Image => "image",
        DockerKind::Volume => "volume",
    };
    format!("{kind}:{id}")
}

fn select_docker(
    options: &ArgMatches,
    docker: &DockerEngine,
    selection: &mut CleanupSelection,
    out: &mut impl Write,
) -> Result<(), FrameError> {
    let objects = options.get_many::<String>("docker-object");
    let list = options.get_flag("docker-list");
    if !list && objects.is_none() {
        return Ok(());
    }
    let inventory = docker.inventory(
        options
            .get_one::<String>("docker-context")
            .map(String::as_str),
    )?;
    if list {
        writeln!(
            out,
            "Docker candidates in context {:?}",
            inventory.context.name()
        )?;
        for object in inventory.candidates() {
            let selector = docker_selector(object.object_ref.kind(), object.object_ref.id());
            writeln!(
                out,
                "{selector:?} | {:?} | {:?} | {:?}",
                object.disposition, object.names, object.reclaim
            )?;
        }
    }
    for selector in objects.into_iter().flatten() {
        let object = inventory
            .objects
            .iter()
            .find(|object| {
                docker_selector(object.object_ref.kind(), object.object_ref.id()) == *selector
            })
            .ok_or_else(|| {
                format!("Docker object was not listed in the selected context: {selector:?}")
            })?;
        selection.flag_docker(object.clone());
    }
    Ok(())
}

pub(super) fn run(options: &ArgMatches, out: &mut impl Write) -> Result<(), FrameError> {
    let docker = DockerEngine::default();
    let mut selection = CleanupSelection::default();
    let snapshot = if options.contains_id("path") {
        let root = options
            .get_one::<PathBuf>("root")
            .map_or(Path::new("."), PathBuf::as_path);
        let snapshot = local_input::open(root)?;
        select_paths(options, &snapshot, &mut selection)?;
        Some(snapshot)
    } else {
        None
    };
    select_docker(options, &docker, &mut selection, out)?;
    if selection.filesystem().is_empty() && selection.docker().is_empty() {
        return if options.get_flag("docker-list") && !options.get_flag("execute") {
            Ok(())
        } else {
            Err("select at least one --path or --docker-object to review".into())
        };
    }
    let mode = if options.get_flag("permanent") {
        CleanupMode::Permanent
    } else {
        CleanupMode::Trash
    };
    let plan = selection.plan(snapshot.as_ref(), mode);
    writeln!(
        out,
        "Cleanup preview | {mode:?} | {} targets",
        plan.rows().len()
    )?;
    if let Some(snapshot) = &snapshot {
        writeln!(out, "Local scan scope {:?}", snapshot.root().path)?;
    }
    for row in plan.rows() {
        writeln!(
            out,
            "{:?} | reasons {:?} | estimated {} B | coverage {} | {} member(s)",
            row.target,
            row.reasons,
            candidate_cli::bytes(row.estimate),
            row.coverage.map_or("n/a", |coverage| coverage.as_str()),
            row.members.len()
        )?;
        if let Some(reason) = row.blocked {
            writeln!(out, "  Blocked: {reason}")?;
        }
        for path in &row.members {
            writeln!(out, "  {path:?}")?;
        }
    }
    if snapshot.is_some() {
        writeln!(
            out,
            "Potential filesystem reclaim after removing selected links{}: {} allocated B",
            if mode == CleanupMode::Trash {
                " and emptying the selected Trash items"
            } else {
                ""
            },
            candidate_cli::bytes(plan.filesystem_estimate())
        )?;
    }
    if !options.get_flag("execute") {
        return Ok(());
    }
    if !plan.rows().iter().any(|row| row.blocked.is_none()) {
        return Err("no executable targets in this cleanup plan".into());
    }
    let index = if options.get_flag("refresh-index") {
        let config = Config::startup(std::env::current_dir()?, None, false)?;
        let client = config.api_client(
            ClientOverrides {
                endpoint: options.get_one("endpoint").cloned(),
                token_file: options.get_one("api-token-file").cloned(),
                ca_file: options.get_one("api-ca-file").cloned(),
            },
            options
                .get_one::<PathBuf>("api-config")
                .map(PathBuf::as_path),
        )?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Some((client, runtime))
    } else {
        None
    };
    writeln!(
        out,
        "Type {} to execute this plan, or press Enter to cancel.",
        mode.confirmation()
    )?;
    out.flush()?;
    let mut input = String::new();
    io::stdin().lock().read_line(&mut input)?;
    let Ok(confirmed) = plan.confirm(input.trim_end_matches(['\r', '\n'])) else {
        writeln!(out, "Cleanup cancelled.")?;
        return Ok(());
    };
    let results = confirmed.execute(&docker, |root| {
        let scanned = local_input::open(root);
        let requested = index.as_ref().map(|(client, runtime)| {
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match client.refresh(root).await {
                            Ok(RefreshReply::Queued | RefreshReply::Fresh) => return Ok(()),
                            Ok(RefreshReply::AlreadyPending | RefreshReply::Busy) => {
                                // An earlier scan can have started before cleanup.
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            Err(error) => {
                                return Err(format!("indexed refresh request failed: {error}"));
                            }
                        }
                    }
                })
                .await
                .map_err(|_| "timed out requesting a post-cleanup indexed refresh".to_owned())?
            })
        });
        scanned.map_err(|error| error.to_string())?;
        requested.transpose()?;
        Ok(())
    });
    let mut incomplete = false;
    for item in results.items {
        incomplete |= !matches!(
            item.outcome,
            CleanupOutcome::Removed | CleanupOutcome::Trashed
        );
        writeln!(out, "{:?} | {:?}", item.target, item.outcome)?;
        for path in item.changed_paths {
            writeln!(out, "  Removed from source: {path:?}")?;
        }
    }
    for refresh in results.refresh {
        if let Some(error) = refresh.error {
            incomplete = true;
            writeln!(out, "Refresh failed for {:?}: {error}", refresh.root)?;
        } else {
            writeln!(
                out,
                "Rescanned {:?}{}",
                refresh.root,
                if index.is_some() {
                    " and requested indexed refresh"
                } else {
                    ""
                }
            )?;
        }
    }
    if incomplete {
        Err("cleanup completed with unresolved targets or refresh errors".into())
    } else {
        Ok(())
    }
}

use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    path::{Component, Path, PathBuf},
};

use clap_builder::{Arg, ArgAction, ArgMatches, Command, builder::PathBufValueParser};
use serde_json::{Value, json};
use zdirstat::{
    api::{ClientOverrides, Error as ApiError},
    candidates::{Report, Rules},
    cleanup::{CleanupMode, CleanupOutcome, CleanupSelection, FilesystemMark},
    config::{Config, OutputFormat},
    docker::{DockerEngine, DockerKind},
    snapshot::Snapshot,
    tui::FrameError,
};

use crate::{candidate_cli, config_cli, local_input};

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
                .conflicts_with("candidate-root")
                .help("Local scan root (default: working directory)"),
            Arg::new("candidate-root")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .requires("candidates")
                .help("Root to inspect for candidates (defaults to the working directory)"),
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
                .help("Also reconcile the affected root through the configured zdirstat API"),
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
        .args(candidate_cli::arguments())
        .arg(config_cli::selector(false))
        .arg(config_cli::trust_repo(false))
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
    json_output: bool,
) -> Result<Option<Value>, FrameError> {
    let objects = options.get_many::<String>("docker-object");
    let list = options.get_flag("docker-list");
    if !list && objects.is_none() {
        return Ok(None);
    }
    let inventory = docker.inventory(
        options
            .get_one::<String>("docker-context")
            .map(String::as_str),
    )?;
    let mut docker_list_json = None;
    if list {
        if json_output {
            let items: Vec<Value> = inventory
                .candidates()
                .map(|object| {
                    let selector =
                        docker_selector(object.object_ref.kind(), object.object_ref.id());
                    json!({
                        "selector": selector,
                        "disposition": format!("{:?}", object.disposition),
                        "names": object.names,
                        "reclaim": format!("{:?}", object.reclaim),
                    })
                })
                .collect();
            docker_list_json = Some(json!({
                "context": inventory.context.name(),
                "candidates": items,
            }));
        } else {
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
    Ok(docker_list_json)
}

pub(super) fn run(
    options: &ArgMatches,
    out: &mut impl Write,
    output_format: OutputFormat,
) -> Result<(), FrameError> {
    if options.get_flag("execute") && crate::flag_is_set(options, "json") {
        return Err("--json cannot be used with interactive --execute confirmation".into());
    }
    let json_output = output_format == OutputFormat::Json && !options.get_flag("execute");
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
    let docker_list = select_docker(options, &docker, &mut selection, out, json_output)?;
    if selection.filesystem().is_empty() && selection.docker().is_empty() {
        return if options.get_flag("docker-list") && !options.get_flag("execute") {
            if let Some(docker_list) = docker_list {
                serde_json::to_writer(
                    &mut *out,
                    &json!({
                        "kind": "docker_list",
                        "context": docker_list["context"],
                        "candidates": docker_list["candidates"],
                    }),
                )?;
                writeln!(out)?;
            }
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
    if json_output {
        let rows: Vec<Value> = plan
            .rows()
            .iter()
            .map(|row| {
                let members: Vec<String> = row
                    .members
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect();
                json!({
                    "target": format!("{:?}", row.target),
                    "reasons": row.reasons,
                    "estimate": row.estimate,
                    "coverage": row.coverage.map(|coverage| coverage.as_str()),
                    "blocked": row.blocked,
                    "members": members,
                })
            })
            .collect();
        serde_json::to_writer(
            &mut *out,
            &json!({
                "kind": "cleanup_preview",
                "mode": format!("{mode:?}"),
                "scope": snapshot.as_ref().map(|s| s.root().path.to_string_lossy().into_owned()),
                "docker_list": docker_list,
                "targets": rows,
                "filesystem_estimate": snapshot.as_ref().map(|_| plan.filesystem_estimate()),
            }),
        )?;
        writeln!(out)?;
        return Ok(());
    }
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
    let mut pending_index = None;
    let results = confirmed.execute(&docker, |root| {
        let scanned = local_input::open(root);
        let requested = index.as_ref().map(|(client, runtime)| {
            match runtime.block_on(client.reconcile_after_local_mutation(root)) {
                Err(ApiError::ReconcileStillRunning) => {
                    pending_index = Some(root.to_owned());
                    Ok(())
                }
                result => result.map_err(|error| error.to_string()),
            }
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
                if pending_index.as_ref() == Some(&refresh.root) {
                    " and queued indexed reconciliation, which is still running"
                } else if index.is_some() {
                    " and reconciled the committed index"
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

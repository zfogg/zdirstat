use std::{
    ffi::OsString,
    io::{self, Write},
    process::ExitCode,
};

use clap_builder::{
    Arg, ArgAction, ArgMatches, Command,
    builder::{OsStringValueParser, PossibleValuesParser},
};
use serde_json::{Value as Json, json};
use zdirstat::{
    config::{
        Change, Config, Draft, Entry, Error, Located, OutputFormat, Review, Scope, parse_value,
    },
    map::Glyphs,
};

pub fn selector(global: bool) -> Arg {
    Arg::new("config")
        .long("config")
        .global(global)
        .value_name("user|system|repo|PATH")
        .value_parser(OsStringValueParser::new())
        .help("Select the configuration file (default: user)")
}

pub fn trust_repo(global: bool) -> Arg {
    Arg::new("trust-repo-config")
        .long("trust-repo-config")
        .global(global)
        .action(ArgAction::SetTrue)
        .help("Include settings from the launch repository")
}

pub fn vim_flag(global: bool) -> Arg {
    Arg::new("vim-bindings")
        .long("vim-bindings")
        .visible_alias("vim-keys")
        .global(global)
        .value_name("true|false")
        .value_parser(clap_builder::value_parser!(bool))
        .num_args(0..=1)
        .require_equals(true)
        .default_missing_value("true")
        .help("Temporarily override Vim bindings (standard default: false)")
}

pub fn command() -> Command {
    let key = Arg::new("key")
        .value_name("KEY")
        .help("Canonical dotted setting path");
    let value = Arg::new("value")
        .long("value")
        .value_name("TOML")
        .allow_hyphen_values(true)
        .help("A typed TOML value, including quotes for strings");
    let dry_run = Arg::new("dry-run")
        .long("dry-run")
        .global(true)
        .action(ArgAction::SetTrue)
        .help("Review the planned change without writing");
    Command::new("config")
        .about("Inspect or edit TOML configuration")
        .subcommand_required(true)
        .arg(selector(true))
        .arg(trust_repo(true))
        .arg(vim_flag(true))
        .arg(dry_run)
        .arg(
            Arg::new("config-format")
                .long("format")
                .global(true)
                .value_parser(PossibleValuesParser::new(["text", "json"]))
                .help("Output format (default: text)"),
        )
        .subcommand(
            Command::new("create")
                .about("Create a missing file or add a local setting")
                .arg(key.clone().requires("value"))
                .arg(value.clone().requires("key")),
        )
        .subcommand(
            Command::new("edit")
                .about("Edit an existing local setting")
                .arg(key.clone().required(true))
                .arg(value.required(true)),
        )
        .subcommand(Command::new("list").about("List settings with their origins"))
        .subcommand(
            Command::new("get")
                .about("Read a setting with its origin")
                .arg(key.clone().required(true)),
        )
        .subcommand(
            Command::new("delete")
                .about("Remove a local override or a confirmed file")
                .arg(key.required_unless_present("file").conflicts_with("file"))
                .arg(
                    Arg::new("file")
                        .long("file")
                        .action(ArgAction::SetTrue)
                        .help("Remove the selected config file"),
                )
                .arg(
                    Arg::new("yes")
                        .long("yes")
                        .visible_alias("confirm")
                        .requires("file")
                        .action(ArgAction::SetTrue)
                        .help("Confirm file removal"),
                ),
        )
}

pub fn scope(matches: &ArgMatches) -> Scope {
    matches
        .get_one::<OsString>("config")
        .map_or(Scope::User, |value| Scope::parse(value))
}

pub fn explicit_scope(matches: &ArgMatches) -> Option<Scope> {
    matches
        .try_get_one::<OsString>("config")
        .ok()
        .flatten()
        .map(|value| Scope::parse(value))
}

pub fn startup(matches: &ArgMatches) -> Result<Config, Box<dyn std::error::Error + Send + Sync>> {
    let vim = matches
        .try_get_one::<bool>("vim-bindings")
        .ok()
        .flatten()
        .copied();
    let trust_repo = matches
        .try_get_one::<bool>("trust-repo-config")
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false);
    Ok(Config::startup(std::env::current_dir()?, vim, trust_repo)?)
}

pub fn run(
    matches: &ArgMatches,
    output: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (action, args) = matches.subcommand().expect("validated config subcommand");
    let config = startup(args)?;
    let selected_scope = scope(args);
    let settings = config.settings(Some(&selected_scope))?;
    let mut draft = config.open(selected_scope)?;
    let dry_run = args.get_flag("dry-run");
    let cli_json = crate::flag_is_set(args, "json");
    let cli_text = crate::flag_is_set(args, "text");
    let config_format = args.get_one::<String>("config-format").map(String::as_str);
    if cli_json && config_format == Some("text") {
        return Err(Error::message("--json conflicts with --format text").into());
    }
    if cli_text && config_format == Some("json") {
        return Err(Error::message("--text conflicts with --format json").into());
    }
    let json = if cli_json || config_format == Some("json") {
        true
    } else if cli_text || config_format == Some("text") {
        false
    } else {
        settings.output == OutputFormat::Json
    };
    let glyphs = crate::resolve_effective_glyphs(
        args,
        settings.glyphs,
        io::IsTerminal::is_terminal(&io::stdout()),
    );
    let key = args
        .try_get_one::<String>("key")
        .unwrap_or(None)
        .map(|key| key.parse())
        .transpose()?;
    if matches!(action, "list" | "get") {
        let entries = match key {
            Some(key) => vec![
                draft
                    .get(&key)?
                    .ok_or_else(|| Error::message(format!("Unknown setting {key}")))?,
            ],
            None => draft.list()?,
        };
        return report(output, &draft, &entries, None, dry_run, json, glyphs);
    }
    let change = match (action, key) {
        ("create", None) => Change::CreateFile,
        ("create" | "edit", Some(key)) => {
            let text = args.get_one::<String>("value").expect("validated value");
            let value =
                parse_value(text).map_err(|error| Error::message(format!("{key}: {error}")))?;
            if action == "create" {
                Change::Create(key, value)
            } else {
                Change::Edit(key, value)
            }
        }
        ("delete", None) => {
            if !dry_run && !args.get_flag("yes") {
                return Err(Error::message(format!(
                    "Confirm removal of {} with --file --yes, or preview with --dry-run",
                    draft.path().display()
                ))
                .into());
            }
            Change::DeleteFile
        }
        ("delete", Some(key)) => Change::Delete(key),
        _ => unreachable!("validated config command"),
    };
    draft.stage(change)?;
    let change = draft.changes()[0].clone();
    let entries = if let Some(key) = change.change.key() {
        // Include the key even when the operation removes its last known value.
        vec![draft.get(key)?.unwrap_or_else(|| Entry {
            key: key.clone(),
            local: None,
            saved: None,
            effective: None,
            default: None,
            shadowed: None,
        })]
    } else if matches!(change.change, Change::DeleteFile) {
        draft.list()?
    } else {
        Vec::new()
    };
    let target = draft.destination().to_path_buf();
    if !dry_run {
        writeln!(
            io::stderr().lock(),
            "Config target {}",
            safe(&target.display().to_string())
        )?;
        draft.save()?;
    }
    report(
        output,
        &draft,
        &entries,
        Some((&change, &target)),
        dry_run,
        json,
        glyphs,
    )
}

fn safe(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

fn report(
    output: &mut impl Write,
    draft: &Draft,
    entries: &[Entry],
    operation: Option<(&Review, &std::path::Path)>,
    dry_run: bool,
    machine: bool,
    glyphs: Glyphs,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if machine {
        let results = entries
            .iter()
            .map(|entry| {
                json!({
                    "key": entry.key.to_string(),
                    "segments": entry.key.segments(),
                    "effective": json_value(&entry.effective),
                    "saved": json_value(&entry.saved),
                    "local": json_value(&entry.local),
                    "default": json_value(&entry.default),
                    "shadowed": json_value(&entry.shadowed),
                })
            })
            .collect::<Vec<_>>();
        let target = operation.map_or_else(|| draft.destination(), |(_, target)| target);
        serde_json::to_writer(
            &mut *output,
            &json!({
                "target": target.to_string_lossy(),
                "selected": draft.path().to_string_lossy(),
                "scope": draft.scope().name(),
                "exists": draft.exists(),
                "action": operation.map(|(review, _)| review.change.action()),
                "before": operation.map(|(review, _)| json_value(&review.before)),
                "after": operation.map(|(review, _)| json_value(&review.after)),
                "dryRun": dry_run,
                "settings": results,
            }),
        )?;
        writeln!(output)?;
        return Ok(());
    }
    let target = operation.map_or_else(|| draft.destination(), |(_, target)| target);
    let selected = safe(&draft.path().display().to_string());
    let resolved = safe(&target.display().to_string());
    let arrow = match glyphs {
        Glyphs::Utf8 => "→",
        Glyphs::Ascii => "->",
    };
    let sep = match glyphs {
        Glyphs::Utf8 => "·",
        Glyphs::Ascii => "|",
    };
    if selected == resolved {
        writeln!(output, "Config {} ({})", selected, draft.scope().name())?;
    } else {
        writeln!(
            output,
            "Config {} ({}) {arrow} {}",
            selected,
            draft.scope().name(),
            resolved
        )?;
    }
    if let Some((review, _)) = operation {
        let status = if dry_run { "Preview" } else { "Applied" };
        writeln!(output, "{status} {sep} {}", review.change.action())?;
        if let Some(key) = review.change.key() {
            let show = |value: &Option<Located>| {
                value
                    .as_ref()
                    .map_or_else(|| "<unset>".into(), |value| safe(&value.toml()))
            };
            writeln!(
                output,
                "  {key} local: {} -> {}",
                show(&review.before),
                show(&review.after)
            )?;
        }
    } else if !draft.exists() {
        writeln!(output, "Selected file is missing")?;
    }
    for entry in entries {
        match &entry.effective {
            Some(value) => writeln!(
                output,
                "{}: {}  [{}]",
                entry.key,
                safe(&value.toml()),
                safe(&value.origin.to_string())
            )?,
            None => writeln!(output, "{}: <unset>", entry.key)?,
        }
        if let Some(value) = &entry.shadowed {
            writeln!(
                output,
                "  Shadowed TOML: {}  [{}]",
                safe(&value.toml()),
                safe(&value.origin.to_string())
            )?;
        }
        if let Some(saved) = &entry.saved
            && entry
                .effective
                .as_ref()
                .is_some_and(|effective| effective.toml() != saved.toml())
        {
            writeln!(
                output,
                "  TOML: {}  [{}]",
                safe(&saved.toml()),
                safe(&saved.origin.to_string())
            )?;
        }
        if let Some(local) = &entry.local
            && entry
                .saved
                .as_ref()
                .is_none_or(|saved| saved.toml() != local.toml())
        {
            writeln!(output, "  Selected file: {}", safe(&local.toml()))?;
        }
    }
    Ok(())
}

fn json_value(value: &Option<Located>) -> Json {
    value.as_ref().map_or(Json::Null, |located| {
        json!({
            "type": located.kind().name(),
            "toml": located.toml(),
            "origin": located.origin.to_string(),
        })
    })
}

pub fn finish(matches: &ArgMatches, diagnostic: impl FnOnce(&str)) -> ExitCode {
    match run(matches, &mut io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            diagnostic(&error.to_string());
            ExitCode::FAILURE
        }
    }
}

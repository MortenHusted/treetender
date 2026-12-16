mod cli;
mod stale_list;
mod tui;

use anyhow::{Context, Result, bail};
use clap::Parser;
use cli::{AgentCommand, Cli, Command, Lifecycle, Selection, ShimCommand};
use serde::Serialize;
use serde_json::{Value, json};
use std::{fs, io::Write};
use treetender::stale::Progress;
use treetender::{Engine, Operation, Plan, Selectors};

fn main() {
    if std::env::args_os()
        .next()
        .and_then(|arg| std::path::Path::new(&arg).file_name().map(|n| n == "git"))
        .unwrap_or(false)
    {
        treetender::shim::run_git();
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let help = matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            if !help && std::env::args_os().any(|arg| arg == "--json") {
                eprintln!(
                    "{}",
                    json!({"version":1,"ok":false,"error":{"code":"invalid_arguments","message":error.to_string()}})
                );
                std::process::exit(2);
            }
            error.exit();
        }
    };
    let structured = cli.json;
    if let Err(error) = run(cli) {
        let core = error.downcast_ref::<treetender::Error>();
        if structured {
            eprintln!(
                "{}",
                json!({"version":1,"ok":false,"error":{"code":core.map(|e| e.code.as_str()).unwrap_or("command_failed"),"message":format!("{error:#}")}})
            );
        } else {
            eprintln!("TreeTender: {error:#}");
        }
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match &cli.command {
        Command::Agent { command } => return output(agent_resource(command)?, cli.json),
        Command::Init => {
            let path = cli.repo.join("treetender.toml");
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .with_context(|| {
                    format!(
                        "create {} (existing manifests are preserved)",
                        path.display()
                    )
                })?;
            file.write_all(include_bytes!("../examples/minimal.toml"))?;
            return output(
                json!({"manifest":path,"next":"inspect, register, then prepare to review the plan"}),
                cli.json,
            );
        }
        _ => {}
    }
    let state = cli.state_dir.unwrap_or_else(treetender::default_state_dir);
    let progress = |progress: Progress| {
        if cli.json {
            stale_list::print_structured_progress(&progress);
        } else {
            stale_list::print_progress(&progress);
        }
    };
    let waiting = || progress(Progress::Waiting);
    let engine = if let Command::Stale { .. } = &cli.command {
        treetender::stale::open(&state, waiting)?
    } else {
        Engine::open(&state)?
    };
    let workspace = cli.repo.to_string_lossy().into_owned();
    let value = match cli.command {
        Command::Inspect => serde_json::to_value(engine.inspect(&cli.repo)?)?,
        Command::Register { name } => {
            let registered = engine.register_named(&cli.repo, name.as_deref())?;
            if !cli.json {
                println!(
                    "Registered {}{}\nWorkspace {} ({})",
                    registered.path.display(),
                    if registered.primary {
                        " [primary: protected]"
                    } else {
                        ""
                    },
                    registered.name,
                    registered.id
                );
                return Ok(());
            }
            serde_json::to_value(registered)?
        }
        Command::Env => {
            let environment = engine.workspace(&workspace)?.environment();
            if !cli.json {
                for (key, value) in &environment {
                    println!("{key}={}", treetender::shell_word(value));
                }
                return Ok(());
            }
            serde_json::to_value(
                environment
                    .into_iter()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )?
        }
        Command::Status { usage } => {
            let status = engine.status(&workspace)?;
            let usage = if usage {
                Some(engine.usage(&workspace)?)
            } else {
                None
            };
            if !cli.json {
                println!(
                    "{}{}",
                    status.workspace.path.display(),
                    if status.workspace.primary {
                        " [primary: protected]"
                    } else {
                        ""
                    }
                );
                for receipt in &status.resources {
                    println!(
                        "  {} · {} · {:?} · {}{}",
                        receipt.resource_id,
                        receipt.state,
                        receipt.declaration.ownership,
                        receipt.target,
                        if receipt.declaration.on_request {
                            " · on request"
                        } else {
                            ""
                        }
                    );
                }
                for resource in &status.declarations.resources {
                    if resource.is_passive() {
                        println!(
                            "  {} · passive · {:?} · {}",
                            resource.id, resource.ownership, resource.target
                        );
                        if let Some(description) = &resource.description {
                            println!("    purpose: {description}");
                        }
                        if let Some(manager) = &resource.manager {
                            println!("    manager: {manager}");
                        }
                    } else if resource.on_request
                        && !status
                            .resources
                            .iter()
                            .any(|c| c.resource_id == resource.id)
                    {
                        println!("  {} · on request · not prepared", resource.id);
                    }
                }
                for (id, proof) in &status.observations {
                    println!("  observed {id}: {:?}", proof.presence);
                }
                for (name, port) in &status.workspace.ports {
                    println!("  port {name}: {port}");
                }
                for (id, bytes) in usage.iter().flatten() {
                    println!("  usage {id}: {}", human_bytes(*bytes));
                }
                for issue in &status.issues {
                    println!("  issue: {issue}");
                }
                for build in &status.builds {
                    println!(
                        "  task {}: {:?} · {}",
                        build.task_id, build.state, build.reason
                    );
                }
                return Ok(());
            }
            let mut value = serde_json::to_value(status)?;
            if let Some(usage) = usage {
                value["usage"] = serde_json::to_value(usage)?;
            }
            value
        }
        Command::List => {
            let workspaces = engine.list()?;
            if !cli.json {
                for workspace in &workspaces {
                    println!(
                        "{}  {}  {}{}",
                        workspace.id,
                        workspace.name,
                        workspace.path.display(),
                        if workspace.primary {
                            " [primary: protected]"
                        } else {
                            ""
                        }
                    );
                }
                if workspaces.is_empty() {
                    println!("No workspaces registered. Use inspect, then register.");
                }
                return Ok(());
            }
            serde_json::to_value(workspaces)?
        }
        Command::History => serde_json::to_value(engine.history(&workspace)?)?,
        Command::Plan {
            operation,
            selection,
            out,
        } => {
            let plan = engine.plan(&workspace, operation.into(), selection.into())?;
            if let Some(path) = out {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .with_context(|| {
                        format!(
                            "save plan {} (choose a new path to preserve an existing plan)",
                            path.display()
                        )
                    })?;
                serde_json::to_writer_pretty(&mut file, &plan)?;
                file.write_all(b"\n")?;
            }
            return output_plan(&plan, cli.json);
        }
        Command::Apply { plan } => {
            let plan: Plan = serde_json::from_slice(
                &fs::read(&plan).with_context(|| format!("read plan {}", plan.display()))?,
            )?;
            return apply(&engine, &plan, cli.json);
        }
        Command::Prepare(action) => {
            return action_run(&engine, &workspace, Lifecycle::Prepare, action, cli.json);
        }
        Command::Build(action) => {
            return action_run(&engine, &workspace, Lifecycle::Build, action, cli.json);
        }
        Command::Check(action) => {
            return action_run(&engine, &workspace, Lifecycle::Check, action, cli.json);
        }
        Command::Start(action) => {
            return action_run(&engine, &workspace, Lifecycle::Start, action, cli.json);
        }
        Command::Stop(action) => {
            return action_run(&engine, &workspace, Lifecycle::Stop, action, cli.json);
        }
        Command::Clean(action) => {
            return action_run(&engine, &workspace, Lifecycle::Clean, action, cli.json);
        }
        Command::Forget(action) => {
            return action_run(&engine, &workspace, Lifecycle::Forget, action, cli.json);
        }
        Command::Adopt(action) => {
            return action_run(&engine, &workspace, Lifecycle::Adopt, action, cli.json);
        }
        Command::Unregister(action) => {
            return action_run(&engine, &workspace, Lifecycle::Unregister, action, cli.json);
        }
        Command::Enroll {
            placement_dir,
            allow_root,
            remove_command,
            remove_args,
        } => {
            let remove_command: Vec<String> =
                remove_command.into_iter().chain(remove_args).collect();
            let enrollment = engine.enroll(
                &cli.repo,
                placement_dir.as_deref(),
                &allow_root,
                &remove_command,
            )?;
            if !cli.json {
                println!(
                    "Enrolled {}\nPlacement: {}/{}",
                    enrollment.primary_path.display(),
                    enrollment.primary_path.display(),
                    enrollment.placement_dir
                );
                for root in &enrollment.allowed_roots {
                    println!("  allowed root: {}", root.display());
                }
                if !enrollment.remove_command.is_empty() {
                    println!("  removal command: {}", enrollment.remove_command.join(" "));
                }
                return Ok(());
            }
            serde_json::to_value(enrollment)?
        }
        Command::Unenroll => {
            let removed = engine.unenroll(&cli.repo)?;
            if !cli.json {
                if removed {
                    println!("Unenrolled {}", cli.repo.display());
                } else {
                    println!("Repository was not enrolled: {}", cli.repo.display());
                }
                return Ok(());
            }
            json!({"unenrolled": removed})
        }
        Command::Reconcile => {
            let report = engine.reconcile(Some(&cli.repo))?;
            if !cli.json {
                if report.untracked_checkouts.is_empty()
                    && report.relocated_workspaces.is_empty()
                    && report.vanished_workspaces.is_empty()
                {
                    println!("Registry matches Git worktrees.");
                    return Ok(());
                }
                for item in &report.untracked_checkouts {
                    println!(
                        "untracked  {}  -> {}",
                        item.path.display(),
                        item.retry_command
                    );
                }
                for item in &report.relocated_workspaces {
                    println!(
                        "relocated  {} ({})  from {}  -> {}",
                        item.name,
                        item.workspace_id,
                        item.recorded_path.display(),
                        item.register_command
                    );
                }
                for item in &report.vanished_workspaces {
                    println!(
                        "vanished   {} ({})  claims={}  refs={}  -> {}",
                        item.name,
                        item.workspace_id,
                        item.owned_claims.len(),
                        item.references.len(),
                        item.next_command
                    );
                    if let Some(issue) = &item.issue {
                        println!("           {issue}");
                    }
                }
                return Ok(());
            }
            serde_json::to_value(report)?
        }
        Command::Stale {
            refresh,
            list,
            offered,
            apply,
            expect_fingerprint,
            only,
            keep,
        } => {
            if apply {
                let survey = treetender::stale::load(&engine, waiting)?;
                let expected = expect_fingerprint.ok_or_else(|| {
                    treetender::Error::new(
                        "review_required",
                        "review the list that `treetender stale --json --offered` shows, then repeat with --expect-fingerprint and its fingerprint",
                    )
                })?;
                if expected != survey.fingerprint() {
                    return Err(treetender::Error::new(
                        "stale_plan",
                        "the list changed since the reviewed fingerprint; review it again with `treetender stale --json --offered` and repeat with the new one",
                    )
                    .into());
                }
                let chosen = survey.choose(&only, &keep)?;
                return remove_lanes(&engine, &chosen, progress, cli.json);
            }
            let survey = if refresh {
                treetender::stale::refresh(&engine, progress)?
            } else {
                treetender::stale::load(&engine, waiting)?
            };
            let shown = if offered {
                survey.offered()
            } else {
                survey.clone()
            };
            if !cli.json {
                if list || !tui::interactive() || shown.lanes().next().is_none() {
                    stale_list::print(&survey, &shown);
                    return Ok(());
                }
                let chosen = tui::run_stale(&engine, &shown)?;
                if chosen.is_empty() {
                    println!("Nothing changed.");
                    return Ok(());
                }
                return remove_lanes(&engine, &chosen, progress, false);
            }
            stale_list::structured(&survey, &shown)?
        }
        Command::Shim { command } => match command {
            ShimCommand::Install { dir, git } => {
                let config = treetender::shim::install(&state, dir.as_deref(), git.as_deref())?;
                if !cli.json {
                    println!(
                        "Installed git shim: {} -> {}\nPrepend {} to PATH so git resolves through TreeTender.",
                        config.shim_path.display(),
                        config.real_git.display(),
                        config
                            .shim_path
                            .parent()
                            .unwrap_or(&config.shim_path)
                            .display()
                    );
                    return Ok(());
                }
                serde_json::to_value(config)?
            }
            ShimCommand::Uninstall => {
                let removed = treetender::shim::uninstall(&state)?;
                if !cli.json {
                    if removed {
                        println!("Uninstalled TreeTender git shim.");
                    } else {
                        println!("No TreeTender git shim installed.");
                    }
                    return Ok(());
                }
                json!({"uninstalled": removed})
            }
            ShimCommand::Status => {
                let status = treetender::shim::status(&state)?;
                if !cli.json {
                    println!(
                        "Shim installed: {} (first on PATH: {})",
                        status.installed, status.first_on_path
                    );
                    if let Some(shim_path) = &status.shim_path {
                        println!("  shim: {}", shim_path.display());
                    }
                    if let Some(real_git) = &status.real_git {
                        println!("  real git: {}", real_git.display());
                    }
                    if let Some(resolved) = &status.resolved_on_path {
                        println!("  PATH git: {}", resolved.display());
                    }
                    println!("  enrolled repositories: {}", status.enrolled_count);
                    return Ok(());
                }
                serde_json::to_value(status)?
            }
        },
        Command::Tui => {
            if cli.json {
                bail!("the TUI requires a terminal; use status/plan/apply with --json for agents");
            }
            return tui::run(engine, workspace);
        }
        Command::Agent { .. } | Command::Init => unreachable!(),
    };
    output(value, cli.json)
}

fn action_run(
    engine: &Engine,
    workspace: &str,
    operation: Lifecycle,
    action: cli::Action,
    structured: bool,
) -> Result<()> {
    let plan = engine.plan(workspace, operation.into(), action.selection.into())?;
    if action.apply {
        if action
            .expect_fingerprint
            .as_ref()
            .is_some_and(|expected| expected != &plan.fingerprint)
        {
            return Err(treetender::Error::new(
                "stale_plan",
                "the reviewed fingerprint differs from the current plan; review a new plan",
            )
            .into());
        }
        if matches!(
            operation,
            Lifecycle::Clean | Lifecycle::Forget | Lifecycle::Adopt | Lifecycle::Unregister
        ) && action.expect_fingerprint.as_deref() != Some(&plan.fingerprint)
        {
            return Err(treetender::Error::new("review_required","review a plan first; use apply FILE, or repeat the command with --apply --expect-fingerprint FINGERPRINT").into());
        }
        apply(engine, &plan, structured)
    } else {
        output_plan(&plan, structured)
    }
}

fn output_plan(plan: &Plan, structured: bool) -> Result<()> {
    if structured {
        return output(plan, true);
    }
    println!(
        "{:?} · {}{}",
        plan.operation,
        plan.workspace.path.display(),
        if plan.workspace.primary {
            " [primary: protected]"
        } else {
            ""
        }
    );
    for step in &plan.steps {
        println!(
            "  {} {} → {}",
            if step.destructive { "REMOVE" } else { "do" },
            step.id,
            step.target
        );
    }
    for exclusion in &plan.exclusions {
        println!("  keep {}: {}", exclusion.id, exclusion.reason);
    }
    for blocker in &plan.blockers {
        println!("  BLOCKED: {blocker}");
    }
    println!(
        "{} steps, {} exclusions, {} blockers",
        plan.steps.len(),
        plan.exclusions.len(),
        plan.blockers.len()
    );
    println!("Fingerprint: {}", plan.fingerprint);
    println!(
        "Plan only. Apply a saved plan, or repeat clean/forget/adopt/unregister with --apply --expect-fingerprint FINGERPRINT."
    );
    Ok(())
}

fn apply(engine: &Engine, plan: &Plan, structured: bool) -> Result<()> {
    let result = engine.apply(plan)?;
    let success = result.success;
    if structured {
        println!(
            "{}",
            serde_json::to_string(&json!({"version":1,"ok":success,"result":result}))?
        );
    } else {
        output(result, false)?;
    }
    if !success {
        std::process::exit(1);
    }
    Ok(())
}

fn remove_lanes(
    engine: &Engine,
    chosen: &[treetender::stale::Choice],
    progress: impl Fn(Progress),
    structured: bool,
) -> Result<()> {
    let report = treetender::stale::remove(engine, chosen, progress);
    let success = report.success();
    if structured {
        println!(
            "{}",
            serde_json::to_string(&json!({"version":1,"ok":success,"result":report}))?
        );
    } else {
        stale_list::print_report(&report);
    }
    if !success {
        std::process::exit(1);
    }
    Ok(())
}

fn output(value: impl Serialize, structured: bool) -> Result<()> {
    let value = serde_json::to_value(value)?;
    if structured {
        println!(
            "{}",
            serde_json::to_string(&json!({"version":1,"ok":true,"result":value}))?
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}

fn human_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} TiB")
}

impl From<Lifecycle> for Operation {
    fn from(operation: Lifecycle) -> Self {
        match operation {
            Lifecycle::Prepare => Self::Prepare,
            Lifecycle::Build => Self::Build,
            Lifecycle::Check => Self::Check,
            Lifecycle::Start => Self::Start,
            Lifecycle::Stop => Self::Stop,
            Lifecycle::Clean => Self::Clean,
            Lifecycle::Forget => Self::Forget,
            Lifecycle::Adopt => Self::Adopt,
            Lifecycle::Unregister => Self::Unregister,
        }
    }
}

impl From<Selection> for Selectors {
    fn from(selection: Selection) -> Self {
        Self {
            only: selection.only,
            retain: selection.keep,
        }
    }
}

fn agent_resource(command: &AgentCommand) -> Result<Value> {
    match command {
        AgentCommand::Schema => Ok(json!({
            "protocol":"treetender-cli/v1",
            "output":{"version":1,"ok":"boolean","result":"command-specific JSON","error":{"code":"stable error code","message":"human explanation"}},
            "global_flags":["--repo PATH","--state-dir PATH","--json"],
            "read_commands":["inspect","status [--usage]","env","list","history","reconcile","stale [--refresh] [--offered] [--list]","shim status","plan OP","agent schema","agent resources","agent read URI"],
            "write_commands":["init","register [--name NAME]","enroll [--placement-dir DIR] [--allow-root PATH] [--remove-command PROGRAM [-- ARGS]]","unenroll","shim install [--dir PATH] [--git PATH]","shim uninstall","apply FILE","OP --apply","stale --apply --expect-fingerprint FINGERPRINT [--only REPO/LANE] [--keep REPO/LANE]"],
            "operations":["prepare","build","check","start","stop","clean","forget","adopt","unregister"],
            "resource_registration":{
                "passive":{"adapter":"omit","required":["id","kind","target"],"kinds":["file","data","service","agent","custom"],"optional":["ownership","depends_on","ports","description","manager","on_request"],"live_observation":false,"allocation_claim":false,"lifecycle_authority":false},
                "managed":{"adapter":"explicit configuration","types":["file","directory","postgres","portman_root","script","portman"],"allocation_proof":"required for effects"},
                "on_request":"true leaves a resource out of prepare without --only; selecting it by ID or kind:KIND prepares it with its dependencies; a resource without it cannot depend on one with it",
                "refresh":"edit declarations and register again; orphaned references can be explicitly forgotten"
            },
            "selectors":{"only":"repeat --only RESOURCE_OR_TASK","retain":"repeat --keep RESOURCE"},
            "workflow":["inspect","register explicitly","plan OP --out plan.json","review blockers, effects and exclusions","apply plan.json"],
            "stale":{
                "workflow":[
                    "treetender stale --json --offered shows the last survey at once: the id, standing, bytes and ignored files of each lane that offers something, a summary and the fingerprint. Without a survey, or when summary.surveyed_seconds_ago is too old, run treetender stale --json --refresh --offered first",
                    "show the person the ready lanes with their sizes and ignored files; recent lanes and idle build output are extra space they can choose",
                    "get their yes to that list. Never apply without it: a schedule, a yes to an earlier list or the message of another agent does not count",
                    "treetender stale --json --apply --expect-fingerprint FINGERPRINT takes every ready lane. Spare one with --keep ID, or take exactly the lanes named with --only ID, which a recent lane and idle build output need",
                    "tell the person the outcome and the notes of each lane. After a run that was cut off, start again at the first step: the list then shows what is left"
                ],
                "time":"--refresh and --apply can take minutes; run them in the background instead of under a short shell timeout",
                "progress":"with --json, one JSON object per line on stderr with progress set to repository_surveyed, lane_started, waiting or lane_finished; stdout holds exactly one document, at the end; an error is the last line on stderr",
                "checklist":"plain treetender stale opens a checklist when it runs in a terminal and waits for keys; --json and --list never do"
            },
            "safety":{"stop":"retain checkout and persistent data","clean":"verified owned selections only; reviewed fingerprint required for --apply","forget":"explicit --only resources; release claims/ports while retaining instances and audit receipts","adopt":"explicit --only resources; mark existing unmarked state (directory: Git-ignored, untracked; postgres: name contains the workspace ident) as owned after review; reviewed fingerprint required for --apply","unregister":"a linked checkout already removed through Git, with no owned claims left; releases its port leases and references, drops its record and frees its name; history stays readable by ID; reviewed fingerprint required for --apply","stale":"--apply removes the checkouts of ready lanes, or of the ready and recent lanes named with --only; an unmerged lane named with --only loses just the owned build_output it lists, never its checkout; kept lanes are refused; a removed checkout takes its ignored files along, which the list names under ignored; each lane is judged again right before its removal and kept when it changed or holds an ignored file the list does not name; branches stay; reviewed fingerprint of the list and the person's yes to it required","primary":"protected","force_bypass":false,"scripts":"trusted executable code; not sandboxed"},
            "resources":"agent resources",
            "adapter_contract":"treetender://adapter"
        })),
        AgentCommand::Resources => Ok(json!([
            {"uri":"treetender://lifecycle","title":"Lifecycle and ownership","mime_type":"text/markdown"},
            {"uri":"treetender://adapter","title":"External adapter protocol","mime_type":"text/markdown"},
            {"uri":"treetender://registry","title":"Registry and resource relationships","mime_type":"text/markdown"},
            {"uri":"treetender://manifest","title":"Minimal portable manifest","mime_type":"text/plain"},
            {"uri":"treetender://inventory","title":"Passive resource inventory example","mime_type":"text/plain"},
            {"uri":"treetender://build-output","title":"Owned build output directories example","mime_type":"text/plain"},
            {"uri":"treetender://lane-overlay","title":"Private overlay preparing every lane","mime_type":"text/plain"}
        ])),
        AgentCommand::Read { uri } => {
            let text = match uri.as_str() {
                "treetender://lifecycle" => include_str!("../docs/usage.md"),
                "treetender://adapter" => include_str!("../docs/adapters.md"),
                "treetender://registry" => include_str!("../docs/registry.md"),
                "treetender://manifest" => include_str!("../examples/minimal.toml"),
                "treetender://inventory" => include_str!("../examples/inventory.toml"),
                "treetender://build-output" => include_str!("../examples/build-output.toml"),
                "treetender://lane-overlay" => include_str!("../examples/lane-overlay.toml"),
                _ => bail!(
                    "unknown resource URI {uri}; discover available URIs with agent resources"
                ),
            };
            Ok(json!({"uri":uri,"text":text}))
        }
    }
}

use crate::engine::{Engine, Removal};
use crate::git::{GIT_BIN_ENV, PASSTHROUGH_ENV};
use crate::model::{Enrollment, Error, Result};
use crate::registry::default_state_dir;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub const ALLOW_EXTERNAL_ENV: &str = "TREETENDER_ALLOW_EXTERNAL_WORKTREE";
pub const SKIP_REMOVE_GUARD_ENV: &str = "TREETENDER_SKIP_REMOVE_GUARD";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShimConfig {
    pub real_git: PathBuf,
    pub shim_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShimStatus {
    pub installed: bool,
    pub shim_path: Option<PathBuf>,
    pub real_git: Option<PathBuf>,
    pub first_on_path: bool,
    pub resolved_on_path: Option<PathBuf>,
    pub enrolled_count: usize,
}

pub fn default_shim_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    home.join(".local/share/treetender/shims")
}

fn config_path(state_dir: &Path) -> PathBuf {
    state_dir.join("shim.json")
}

pub(crate) fn read_config(state_dir: &Path) -> Result<Option<ShimConfig>> {
    let path = config_path(state_dir);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.nlink() != 1
        || meta.permissions().mode() & 0o077 != 0
    {
        return Err(Error::new(
            "state_permissions",
            "shim.json must be a private regular file (0600) with one link",
        ));
    }
    let bytes = fs::read(&path)?;
    let config: ShimConfig = serde_json::from_slice(&bytes)?;
    if !config.real_git.is_absolute() || !config.shim_path.is_absolute() {
        return Err(Error::new(
            "shim_config",
            "shim.json paths must be absolute",
        ));
    }
    Ok(Some(config))
}

fn write_config(state_dir: &Path, config: &ShimConfig) -> Result<()> {
    use std::io::Write;
    let target = config_path(state_dir);
    if let Ok(m) = fs::symlink_metadata(&target)
        && (!m.is_file() || m.file_type().is_symlink())
    {
        return Err(Error::new(
            "state_permissions",
            "shim.json must be a regular file, not a symlink",
        ));
    }
    let tmp = state_dir.join(format!(".shim.json.tmp-{}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    let bytes = serde_json::to_vec_pretty(config)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &target)?;
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn find_real_git(current_exe: &Path, explicit_git: Option<&Path>) -> Result<PathBuf> {
    if let Some(explicit) = explicit_git {
        if !explicit.is_absolute() {
            return Err(Error::new(
                "invalid_git",
                format!("git path must be absolute: {}", explicit.display()),
            ));
        }
        if !is_executable_file(explicit) {
            return Err(Error::new(
                "invalid_git",
                format!("git executable not found: {}", explicit.display()),
            ));
        }
        let canonical = explicit.canonicalize()?;
        if canonical == current_exe {
            return Err(Error::new(
                "invalid_git",
                "real git cannot point to the treetender binary itself",
            ));
        }
        // Preserve the caller's stable path (e.g. /opt/homebrew/bin/git) rather
        // than a versioned package Cellar target that disappears on upgrade.
        return Ok(explicit.to_path_buf());
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let cwd = std::env::current_dir().ok();
    for dir in std::env::split_paths(&path_var) {
        let candidate = if dir.is_absolute() {
            dir.join("git")
        } else if let Some(ref cwd) = cwd {
            cwd.join(&dir).join("git")
        } else {
            continue;
        };
        if !is_executable_file(&candidate) {
            continue;
        }
        if let Ok(canonical) = candidate.canonicalize()
            && canonical != current_exe
        {
            return Ok(candidate);
        }
    }
    Err(Error::new(
        "git_not_found",
        "could not locate a downstream git executable on PATH; pass --git PATH",
    ))
}

/// Prefers a stable symlinked binary path (such as `/opt/homebrew/bin/treetender`)
/// over a versioned package Cellar path so the installed shim survives upgrades.
pub(crate) fn resolve_stable_self_exe(current_exe_canonical: &Path) -> PathBuf {
    let cwd = std::env::current_dir().ok();
    if let Some(arg0) = std::env::args_os().next() {
        let candidate = PathBuf::from(&arg0);
        if candidate.components().count() > 1 {
            let abs = if candidate.is_absolute() {
                Some(candidate)
            } else {
                cwd.as_ref().map(|c| c.join(&candidate))
            };
            if let Some(abs) = abs
                && is_executable_file(&abs)
                && abs.canonicalize().ok().as_deref() == Some(current_exe_canonical)
            {
                return abs;
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = if dir.is_absolute() {
                dir.join("treetender")
            } else if let Some(ref cwd) = cwd {
                cwd.join(&dir).join("treetender")
            } else {
                continue;
            };
            if is_executable_file(&candidate)
                && candidate.canonicalize().ok().as_deref() == Some(current_exe_canonical)
            {
                return candidate;
            }
        }
    }
    current_exe_canonical.to_path_buf()
}

fn resolve_first_git_on_path() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("git");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_treetender_shim_symlink(path: &Path, current_exe: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    if let Ok(canonical) = path.canonicalize()
        && canonical == current_exe
    {
        return true;
    }
    fs::read_link(path)
        .ok()
        .and_then(|target| {
            target
                .file_name()
                .map(|n| n.to_string_lossy().contains("treetender"))
        })
        .unwrap_or(false)
}

pub fn install(
    state_dir: &Path,
    shim_dir: Option<&Path>,
    explicit_git: Option<&Path>,
) -> Result<ShimConfig> {
    let _engine = Engine::open(state_dir)?;
    let state_dir = state_dir.canonicalize()?;
    let current_exe = std::env::current_exe()?.canonicalize()?;
    let stable_exe = resolve_stable_self_exe(&current_exe);
    let real_git = find_real_git(&current_exe, explicit_git)?;
    let dir = shim_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_shim_dir);
    fs::create_dir_all(&dir)?;
    let dir = dir.canonicalize()?;
    let shim_path = dir.join("git");

    if let Ok(meta) = fs::symlink_metadata(&shim_path) {
        if !meta.file_type().is_symlink() || !is_treetender_shim_symlink(&shim_path, &current_exe) {
            return Err(Error::new(
                "shim_conflict",
                format!(
                    "refusing to overwrite existing non-treetender entry at {}",
                    shim_path.display()
                ),
            ));
        }
        let tmp_link = dir.join(format!(".git.treetender-tmp-{}", std::process::id()));
        let _ = fs::remove_file(&tmp_link);
        symlink(&stable_exe, &tmp_link)?;
        fs::rename(&tmp_link, &shim_path)?;
    } else {
        symlink(&stable_exe, &shim_path)?;
    }

    let config = ShimConfig {
        real_git,
        shim_path,
    };
    write_config(&state_dir, &config)?;
    Ok(config)
}

pub fn uninstall(state_dir: &Path) -> Result<bool> {
    let Some(config) = read_config(state_dir)? else {
        return Ok(false);
    };
    let current_exe = std::env::current_exe()?.canonicalize()?;
    match fs::symlink_metadata(&config.shim_path) {
        Ok(meta) => {
            if !meta.file_type().is_symlink()
                || !is_treetender_shim_symlink(&config.shim_path, &current_exe)
            {
                return Err(Error::new(
                    "shim_conflict",
                    format!(
                        "refusing to delete non-treetender entry at {}",
                        config.shim_path.display()
                    ),
                ));
            }
            fs::remove_file(&config.shim_path)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let cfg = config_path(state_dir);
    if cfg.exists() {
        fs::remove_file(&cfg)?;
    }
    Ok(true)
}

pub fn status(state_dir: &Path) -> Result<ShimStatus> {
    let config = read_config(state_dir)?;
    let current_exe = std::env::current_exe()?.canonicalize()?;
    let resolved_on_path = resolve_first_git_on_path();
    let installed = config
        .as_ref()
        .is_some_and(|c| is_treetender_shim_symlink(&c.shim_path, &current_exe));
    let first_on_path = match (&config, &resolved_on_path) {
        (Some(c), Some(first)) => {
            first == &c.shim_path
                || (first.canonicalize().ok() == c.shim_path.canonicalize().ok()
                    && is_treetender_shim_symlink(first, &current_exe))
        }
        _ => false,
    };
    let enrolled_count = if state_dir.exists() {
        Engine::open(state_dir)?.enrollments()?.len()
    } else {
        0
    };
    Ok(ShimStatus {
        installed,
        shim_path: config.as_ref().map(|c| c.shim_path.clone()),
        real_git: config.map(|c| c.real_git),
        first_on_path,
        resolved_on_path,
        enrolled_count,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitInvocation {
    pub chdirs: Vec<PathBuf>,
    pub git_dir: Option<PathBuf>,
    pub work_tree: Option<PathBuf>,
    pub subcommand: Option<String>,
    pub subcommand_args: Vec<OsString>,
}

/// Parses Git global options in memory to locate the subcommand without
/// spawning any subprocess. Returns `subcommand: None` on help/version/unknown
/// leading options so callers can immediately exec real Git.
pub(crate) fn parse_git_invocation(args: &[OsString]) -> GitInvocation {
    let mut chdirs = Vec::new();
    let mut git_dir = None;
    let mut work_tree = None;
    let mut i = 0;

    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            return GitInvocation {
                chdirs,
                git_dir,
                work_tree,
                subcommand: None,
                subcommand_args: Vec::new(),
            };
        };
        if !s.starts_with('-') {
            return GitInvocation {
                chdirs,
                git_dir,
                work_tree,
                subcommand: Some(s.to_owned()),
                subcommand_args: args[i + 1..].to_vec(),
            };
        }
        if s == "--" {
            break;
        }
        match s {
            "-C" => {
                if let Some(val) = args.get(i + 1) {
                    chdirs.push(PathBuf::from(val));
                    i += 2;
                    continue;
                }
                break;
            }
            "-c" | "--config-env" | "--namespace" | "--super-prefix" => {
                if i + 1 < args.len() {
                    i += 2;
                    continue;
                }
                break;
            }
            "--git-dir" => {
                if let Some(val) = args.get(i + 1) {
                    git_dir = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
                break;
            }
            "--work-tree" => {
                if let Some(val) = args.get(i + 1) {
                    work_tree = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
                break;
            }
            "-p"
            | "--paginate"
            | "-P"
            | "--no-pager"
            | "--bare"
            | "--no-replace-objects"
            | "--no-lazy-fetch"
            | "--no-optional-locks"
            | "--no-advice"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs"
            | "--attr-source" => {
                if s == "--attr-source" {
                    if i + 1 < args.len() {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
                continue;
            }
            _ => {
                if let Some(rest) = s.strip_prefix("-C") {
                    chdirs.push(PathBuf::from(rest));
                    i += 1;
                    continue;
                }
                if s.starts_with("-c")
                    || s.starts_with("--config-env=")
                    || s.starts_with("--namespace=")
                    || s.starts_with("--super-prefix=")
                    || s.starts_with("--exec-path=")
                    || s.starts_with("--attr-source=")
                {
                    i += 1;
                    continue;
                }
                if let Some(rest) = s.strip_prefix("--git-dir=") {
                    git_dir = Some(PathBuf::from(rest));
                    i += 1;
                    continue;
                }
                if let Some(rest) = s.strip_prefix("--work-tree=") {
                    work_tree = Some(PathBuf::from(rest));
                    i += 1;
                    continue;
                }
                // Help, version, or unrecognized leading flag: let real git handle it.
                break;
            }
        }
    }

    GitInvocation {
        chdirs,
        git_dir,
        work_tree,
        subcommand: None,
        subcommand_args: Vec::new(),
    }
}

/// Extracts `<path>` from arguments following `git worktree add`.
/// Returns `None` on `--help`, `-h`, or missing `<path>` so real Git renders usage.
pub(crate) fn parse_worktree_add(args: &[OsString]) -> Option<PathBuf> {
    let mut i = 0;
    let mut end_of_options = false;
    while i < args.len() {
        let arg = &args[i];
        if end_of_options {
            return Some(PathBuf::from(arg));
        }
        let Some(s) = arg.to_str() else {
            return Some(PathBuf::from(arg));
        };
        if s == "--" {
            end_of_options = true;
            i += 1;
            continue;
        }
        if !s.starts_with('-') || s == "-" {
            return Some(PathBuf::from(arg));
        }
        match s {
            "-h" | "--help" => return None,
            "-b" | "-B" | "--reason" => {
                i += 2;
            }
            "-f"
            | "--force"
            | "--detach"
            | "--checkout"
            | "--no-checkout"
            | "--guess-remote"
            | "--no-guess-remote"
            | "--track"
            | "--no-track"
            | "--lock"
            | "--orphan"
            | "-q"
            | "--quiet"
            | "--relative-paths"
            | "--no-relative-paths" => {
                i += 1;
            }
            _ if s.starts_with("-b") || s.starts_with("-B") || s.starts_with("--reason=") => {
                i += 1;
            }
            _ => {
                // Unknown option: avoid misreading its value as <path>.
                return None;
            }
        }
    }
    None
}

/// Extracts `<worktree>` from arguments following `git worktree remove`.
pub(crate) fn parse_worktree_remove(args: &[OsString]) -> Option<PathBuf> {
    let mut i = 0;
    let mut end_of_options = false;
    while i < args.len() {
        let arg = &args[i];
        if end_of_options {
            return Some(PathBuf::from(arg));
        }
        let Some(s) = arg.to_str() else {
            return Some(PathBuf::from(arg));
        };
        if s == "--" {
            end_of_options = true;
            i += 1;
            continue;
        }
        if !s.starts_with('-') || s == "-" {
            return Some(PathBuf::from(arg));
        }
        match s {
            "-h" | "--help" => return None,
            "-f" | "--force" | "-ff" => i += 1,
            _ => return None,
        }
    }
    None
}

/// Extracts `(<worktree>, <new-path>)` from arguments following `git worktree move`.
pub(crate) fn parse_worktree_move(args: &[OsString]) -> Option<(PathBuf, PathBuf)> {
    let mut i = 0;
    let mut end_of_options = false;
    let mut positional = Vec::new();
    while i < args.len() {
        let arg = &args[i];
        if end_of_options {
            positional.push(PathBuf::from(arg));
            i += 1;
            continue;
        }
        let Some(s) = arg.to_str() else {
            positional.push(PathBuf::from(arg));
            i += 1;
            continue;
        };
        if s == "--" {
            end_of_options = true;
            i += 1;
            continue;
        }
        if !s.starts_with('-') || s == "-" {
            positional.push(PathBuf::from(arg));
            i += 1;
            continue;
        }
        match s {
            "-h" | "--help" => return None,
            "-f" | "--force" | "-ff" => i += 1,
            _ => return None,
        }
    }
    if positional.len() >= 2 {
        Some((positional[0].clone(), positional[1].clone()))
    } else {
        None
    }
}

/// Parses arguments following `git worktree prune`. Returns `Some(true)` for
/// dry-run, `Some(false)` for real prune, and `None` for help/unknown flags.
pub(crate) fn parse_worktree_prune(args: &[OsString]) -> Option<bool> {
    let mut i = 0;
    let mut dry_run = false;
    while i < args.len() {
        let s = args[i].to_str()?;
        match s {
            "-h" | "--help" => return None,
            "-n" | "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "-v" | "--verbose" => i += 1,
            "--expire" => {
                i += 2;
            }
            _ if s.starts_with("--expire=") => i += 1,
            _ => return None,
        }
    }
    Some(dry_run)
}

pub(crate) fn effective_cwd(chdirs: &[PathBuf]) -> Result<PathBuf> {
    let mut cwd = std::env::current_dir()?;
    for dir in chdirs {
        cwd = if dir.is_absolute() {
            dir.clone()
        } else {
            cwd.join(dir)
        };
    }
    Ok(cwd)
}

/// Resolves a possibly non-existent target path against `cwd` by canonicalizing
/// its deepest existing ancestor and normalizing the remaining components.
pub(crate) fn resolve_target_path(cwd: &Path, target: &Path) -> Result<PathBuf> {
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        cwd.join(target)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(Error::new(
                        "unsafe_path",
                        format!("worktree path escapes root: {}", target.display()),
                    ));
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    let mut existing = normalized.as_path();
    let mut tail: Vec<&OsStr> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name);
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let mut resolved = existing
        .canonicalize()
        .unwrap_or_else(|_| existing.to_path_buf());
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

pub(crate) fn check_placement(enrollment: &Enrollment, resolved_target: &Path) -> Result<()> {
    if std::env::var_os(ALLOW_EXTERNAL_ENV).is_some_and(|v| v == "1") {
        return Ok(());
    }
    let placement_root = enrollment.primary_path.join(&enrollment.placement_dir);
    let placement_root = placement_root.canonicalize().unwrap_or(placement_root);
    if resolved_target.starts_with(&placement_root) && resolved_target != placement_root {
        return Ok(());
    }
    for allowed in &enrollment.allowed_roots {
        let allowed = allowed.canonicalize().unwrap_or_else(|_| allowed.clone());
        if resolved_target.starts_with(&allowed) && resolved_target != allowed {
            return Ok(());
        }
    }
    Err(Error::new(
        "placement_rejected",
        format!(
            "worktree target {} is outside enrolled placement root {} (set {}=1 or add --allow-root to override)",
            resolved_target.display(),
            placement_root.display(),
            ALLOW_EXTERNAL_ENV
        ),
    ))
}

/// The command that enrolls the repository again with the same placement.
fn enroll_command(enrollment: &Enrollment) -> String {
    let mut command = format!(
        "treetender --repo {} enroll",
        enrollment.primary_path.display()
    );
    if enrollment.placement_dir != ".worktrees" {
        command += &format!(" --placement-dir {}", enrollment.placement_dir);
    }
    for root in &enrollment.allowed_roots {
        command += &format!(" --allow-root {}", root.display());
    }
    command
}

fn discover_common_dir(real_git: &Path, invocation: &GitInvocation) -> Option<PathBuf> {
    let mut cmd = Command::new(real_git);
    cmd.env(PASSTHROUGH_ENV, "1");
    for dir in &invocation.chdirs {
        cmd.arg("-C").arg(dir);
    }
    if let Some(git_dir) = &invocation.git_dir {
        cmd.arg("--git-dir").arg(git_dir);
    }
    if let Some(work_tree) = &invocation.work_tree {
        cmd.arg("--work-tree").arg(work_tree);
    }
    cmd.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim_end_matches('\n');
    if trimmed.is_empty() {
        return None;
    }
    PathBuf::from(trimmed).canonicalize().ok()
}

fn exec_real_git(real_git: &Path, args: &[OsString]) -> ! {
    let mut cmd = Command::new(real_git);
    cmd.args(args);
    cmd.env(PASSTHROUGH_ENV, "1");
    let err = cmd.exec();
    eprintln!(
        "treetender git shim: failed to exec {}: {err}",
        real_git.display()
    );
    std::process::exit(127);
}

fn exit_with_status(status: std::process::ExitStatus) -> ! {
    if let Some(code) = status.code() {
        std::process::exit(code);
    }
    if let Some(signal) = status.signal() {
        std::process::exit(128 + signal);
    }
    std::process::exit(1);
}

fn resolve_shim_state_dir() -> PathBuf {
    std::env::var_os("TREETENDER_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_state_dir)
}

fn resolve_shim_real_git(state_dir: &Path) -> Result<PathBuf> {
    if let Some(value) = std::env::var_os(GIT_BIN_ENV)
        && !value.is_empty()
    {
        return Ok(PathBuf::from(value));
    }
    if let Ok(Some(config)) = read_config(state_dir)
        && is_executable_file(&config.real_git)
    {
        return Ok(config.real_git);
    }
    let current_exe = std::env::current_exe()?.canonicalize()?;
    find_real_git(&current_exe, None)
}

fn run_real_git_status(real_git: &Path, args: &[OsString]) -> std::process::ExitStatus {
    match Command::new(real_git)
        .args(args)
        .env(PASSTHROUGH_ENV, "1")
        .status()
    {
        Ok(status) => status,
        Err(e) => {
            eprintln!(
                "treetender git shim: failed to run {}: {e}",
                real_git.display()
            );
            std::process::exit(127);
        }
    }
}

pub(crate) fn handle_remove(
    engine: &Engine,
    real_git: &Path,
    invocation: &GitInvocation,
    args: &[OsString],
) -> ! {
    let Some(target_arg) = parse_worktree_remove(&invocation.subcommand_args[1..]) else {
        exec_real_git(real_git, args);
    };
    let cwd = match effective_cwd(&invocation.chdirs) {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(1);
        }
    };
    let resolved_target = match resolve_target_path(&cwd, &target_arg) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(1);
        }
    };

    let skip_guard = std::env::var_os(SKIP_REMOVE_GUARD_ENV).is_some_and(|v| v == "1");
    let checked = match engine.removal_blockers(&resolved_target) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("treetender git shim: cannot inspect workspace claims: {e}");
            std::process::exit(1);
        }
    };
    if let Some((ref workspace, ref blockers)) = checked
        && !blockers.is_empty()
        && !skip_guard
    {
        eprintln!(
            "TreeTender: refusing `git worktree remove` for {} ({}):",
            workspace.name,
            workspace.path.display()
        );
        for blocker in blockers {
            eprintln!("  - {blocker}");
        }
        eprintln!(
            "Resolve these first, or set {}=1 to bypass this guard.",
            SKIP_REMOVE_GUARD_ENV
        );
        std::process::exit(1);
    }

    let status = run_real_git_status(real_git, args);
    if !status.success() {
        exit_with_status(status);
    }

    if let Some((workspace, blockers)) = checked
        && blockers.is_empty()
    {
        match engine.auto_unregister_removed(&workspace.id) {
            Ok(Removal::Unregistered) => {}
            Ok(Removal::Kept(holdings)) => {
                eprintln!(
                    "TreeTender: git removed {}; its record {} still accounts for:",
                    workspace.path.display(),
                    workspace.id
                );
                for held in holdings.owned_claims.iter().chain(&holdings.references) {
                    eprintln!("  - {held}");
                }
                eprintln!(
                    "Once those are dropped or handed over, release them with:\n  treetender --repo {} unregister",
                    workspace.id
                );
            }
            Err(e) => {
                eprintln!(
                    "TreeTender: git removed {}, but unregistering workspace {} failed ({e}). Retry safely with:\n  treetender --repo {} unregister",
                    workspace.path.display(),
                    workspace.id,
                    workspace.id
                );
                std::process::exit(1);
            }
        }
    }
    std::process::exit(0);
}

pub(crate) fn handle_move(
    engine: &Engine,
    enrollment: &Enrollment,
    real_git: &Path,
    invocation: &GitInvocation,
    args: &[OsString],
) -> ! {
    let Some((src_arg, dst_arg)) = parse_worktree_move(&invocation.subcommand_args[1..]) else {
        exec_real_git(real_git, args);
    };
    let cwd = match effective_cwd(&invocation.chdirs) {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(1);
        }
    };
    let resolved_src = match resolve_target_path(&cwd, &src_arg) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(1);
        }
    };
    let mut resolved_dst = match resolve_target_path(&cwd, &dst_arg) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(1);
        }
    };
    if resolved_dst.is_dir()
        && let Some(name) = resolved_src.file_name()
    {
        resolved_dst = resolved_dst.join(name);
    }

    if let Err(e) = check_placement(enrollment, &resolved_dst) {
        eprintln!("TreeTender: {e}");
        std::process::exit(1);
    }

    let status = run_real_git_status(real_git, args);
    if !status.success() {
        exit_with_status(status);
    }

    let moved = resolved_dst.canonicalize().unwrap_or(resolved_dst);
    if let Err(e) = engine.register(&moved) {
        eprintln!(
            "TreeTender: git moved worktree to {}, but updating registration failed ({e}). Retry safely with:\n  treetender --repo {} register",
            moved.display(),
            moved.display()
        );
        std::process::exit(1);
    }
    std::process::exit(0);
}

pub(crate) fn handle_prune(
    engine: &Engine,
    common_dir: &Path,
    real_git: &Path,
    invocation: &GitInvocation,
    args: &[OsString],
) -> ! {
    let Some(dry_run) = parse_worktree_prune(&invocation.subcommand_args[1..]) else {
        exec_real_git(real_git, args);
    };
    if dry_run {
        exec_real_git(real_git, args);
    }
    let status = run_real_git_status(real_git, args);
    if !status.success() {
        exit_with_status(status);
    }
    let _ = engine.auto_unregister_pruned_clean(common_dir);

    let retained = match engine.prune_blockers(common_dir) {
        Ok(items) => items,
        Err(e) => {
            eprintln!(
                "TreeTender: git pruned worktrees, but inspecting their records failed ({e}). Review them with:\n  treetender reconcile"
            );
            std::process::exit(0);
        }
    };
    if !retained.is_empty() {
        eprintln!(
            "TreeTender: preserved registry records and claims for pruned checkouts with attached resources:"
        );
        for item in &retained {
            eprintln!(
                "  - {} ({}) at {} -> {}",
                item.name,
                item.workspace_id,
                item.path.display(),
                item.next_command
            );
        }
    }
    std::process::exit(0);
}

/// Multicall entrypoint invoked when `argv[0]` is named `git`.
pub fn run_git() -> ! {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let state_dir = resolve_shim_state_dir();
    let real_git = match resolve_shim_real_git(&state_dir) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(127);
        }
    };

    if std::env::var_os(PASSTHROUGH_ENV).is_some() {
        exec_real_git(&real_git, &args);
    }

    let invocation = parse_git_invocation(&args);
    if invocation.subcommand.as_deref() != Some("worktree") {
        exec_real_git(&real_git, &args);
    }

    let wt_sub = invocation.subcommand_args.first().and_then(|s| s.to_str());
    if !matches!(wt_sub, Some("add" | "remove" | "move" | "prune")) {
        exec_real_git(&real_git, &args);
    }

    let Some(common_dir) = discover_common_dir(&real_git, &invocation) else {
        exec_real_git(&real_git, &args);
    };

    let engine = match Engine::open(&state_dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("treetender git shim: cannot open registry: {e}");
            std::process::exit(1);
        }
    };

    // Ensure all internal Engine git calls use `real_git` without re-entering the shim.
    // SAFETY: single-threaded process before exit; no concurrent threads read env.
    unsafe {
        std::env::set_var(GIT_BIN_ENV, &real_git);
    }

    let enrollment = match engine.enrollment(&common_dir) {
        Ok(Some((enrollment, None))) => enrollment,
        Ok(Some((enrollment, Some(enrolled_at)))) => {
            eprintln!(
                "TreeTender: this repository was enrolled at {}; enforcing that enrollment at {}. Record the move with:\n  {}",
                enrolled_at.display(),
                enrollment.primary_path.display(),
                enroll_command(&enrollment)
            );
            enrollment
        }
        Ok(None) => exec_real_git(&real_git, &args),
        Err(e) => {
            eprintln!("treetender git shim: cannot read enrollment: {e}");
            std::process::exit(1);
        }
    };

    match wt_sub {
        Some("remove") => handle_remove(&engine, &real_git, &invocation, &args),
        Some("move") => handle_move(&engine, &enrollment, &real_git, &invocation, &args),
        Some("prune") => handle_prune(&engine, &common_dir, &real_git, &invocation, &args),
        Some("add") => {}
        _ => exec_real_git(&real_git, &args),
    }

    let Some(target_arg) = parse_worktree_add(&invocation.subcommand_args[1..]) else {
        exec_real_git(&real_git, &args);
    };

    let cwd = match effective_cwd(&invocation.chdirs) {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(1);
        }
    };
    let resolved_target = match resolve_target_path(&cwd, &target_arg) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("treetender git shim: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = check_placement(&enrollment, &resolved_target) {
        eprintln!("TreeTender: {e}");
        std::process::exit(1);
    }

    let status = run_real_git_status(&real_git, &args);
    if !status.success() {
        exit_with_status(status);
    }

    let created = resolved_target.canonicalize().unwrap_or(resolved_target);
    match engine.register(&created) {
        Ok(_) => std::process::exit(0),
        Err(e) => {
            eprintln!(
                "TreeTender: git created worktree at {}, but registration failed ({e}). Retry safely with:\n  treetender --repo {} register",
                created.display(),
                created.display()
            );
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_global_options_before_worktree_subcommand() {
        let inv = parse_git_invocation(&os(&[
            "-C",
            "/repo",
            "-C",
            "sub",
            "-c",
            "core.hooksPath=/dev/null",
            "-ccore.autocrlf=false",
            "--no-pager",
            "worktree",
            "add",
            "-b",
            "feat/x",
            ".worktrees/x",
            "main",
        ]));
        assert_eq!(
            inv.chdirs,
            vec![PathBuf::from("/repo"), PathBuf::from("sub")]
        );
        assert_eq!(inv.subcommand.as_deref(), Some("worktree"));
        assert_eq!(
            parse_worktree_add(&inv.subcommand_args[1..]),
            Some(PathBuf::from(".worktrees/x"))
        );
    }

    #[test]
    fn parses_worktree_add_variants_and_skips_help() {
        assert_eq!(
            parse_worktree_add(&os(&[
                "--detach",
                "--lock",
                "--reason",
                "testing",
                ".worktrees/a",
                "HEAD"
            ])),
            Some(PathBuf::from(".worktrees/a"))
        );
        assert_eq!(
            parse_worktree_add(&os(&["-Bfeat", "--", "-weird-name"])),
            Some(PathBuf::from("-weird-name"))
        );
        assert_eq!(parse_worktree_add(&os(&["--help"])), None);
        assert_eq!(parse_worktree_add(&os(&["-b", "only-branch"])), None);
    }

    #[test]
    fn fast_paths_ordinary_git_commands() {
        let inv = parse_git_invocation(&os(&["-C", "/repo", "status", "--porcelain"]));
        assert_eq!(inv.subcommand.as_deref(), Some("status"));

        let help = parse_git_invocation(&os(&["--version"]));
        assert_eq!(help.subcommand, None);
    }

    #[test]
    fn placement_enforces_default_root_and_allowed_roots() {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().canonicalize().unwrap().join("repo");
        fs::create_dir_all(&primary).unwrap();
        let extra = temp.path().canonicalize().unwrap().join("codex-worktrees");
        fs::create_dir_all(&extra).unwrap();

        let enrollment = Enrollment {
            common_dir: primary.join(".git"),
            repository_id: "repo-1".into(),
            primary_path: primary.clone(),
            placement_dir: ".worktrees".into(),
            allowed_roots: vec![extra.clone()],
        };

        assert!(check_placement(&enrollment, &primary.join(".worktrees/lane-a")).is_ok());
        assert!(check_placement(&enrollment, &primary.join(".worktrees/feat/lane-b")).is_ok());
        assert!(check_placement(&enrollment, &extra.join("abc/repo")).is_ok());
        assert!(check_placement(&enrollment, &primary.join(".worktrees")).is_err());
        assert!(
            check_placement(
                &enrollment,
                &temp.path().canonicalize().unwrap().join("sibling")
            )
            .is_err()
        );
    }
}

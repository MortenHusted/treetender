use crate::model::{Error, Result, Workspace};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug)]
pub struct Discovery {
    pub path: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub primary_path: PathBuf,
}
pub fn clean_environment(command: &mut Command) {
    for key in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    ] {
        command.env_remove(key);
    }
}
pub const PASSTHROUGH_ENV: &str = "TREETENDER_GIT_PASSTHROUGH";
pub const GIT_BIN_ENV: &str = "TREETENDER_GIT";

/// Resolves the downstream Git executable TreeTender should invoke, bypassing
/// any installed TreeTender PATH shim.
///
/// Order:
/// 1. `TREETENDER_GIT` environment override (when set and non-empty),
/// 2. persisted `real_git` in `<state_dir>/shim.json` (when private and absolute),
/// 3. `"git"` on `PATH`.
pub fn resolve_git_binary() -> PathBuf {
    resolve_git_binary_in(None)
}

pub(crate) fn resolve_git_binary_in(state_dir: Option<&Path>) -> PathBuf {
    if let Some(value) = std::env::var_os(GIT_BIN_ENV)
        && !value.is_empty()
    {
        return PathBuf::from(value);
    }
    let root = state_dir
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("TREETENDER_STATE_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(crate::registry::default_state_dir);
    if let Some(path) = read_configured_real_git(&root) {
        return path;
    }
    PathBuf::from("git")
}

fn read_configured_real_git(state_dir: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let config_path = state_dir.join("shim.json");
    let meta = std::fs::symlink_metadata(&config_path).ok()?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.nlink() != 1
        || meta.permissions().mode() & 0o077 != 0
    {
        return None;
    }
    let bytes = std::fs::read(&config_path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let real_git = value.get("real_git")?.as_str()?;
    let path = PathBuf::from(real_git);
    let executable = std::fs::metadata(&path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    if path.is_absolute() && executable {
        Some(path)
    } else {
        None
    }
}

pub(crate) fn git_command() -> Command {
    let mut command = Command::new(resolve_git_binary());
    command.env(PASSTHROUGH_ENV, "1");
    clean_environment(&mut command);
    command
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let mut command = git_command();
    command.arg("-C").arg(path).args(args);
    let output = command.output()?;
    if !output.status.success() {
        return Err(Error::new(
            "git",
            String::from_utf8_lossy(&output.stderr).trim(),
        ));
    }
    String::from_utf8(output.stdout)
        .map(|s| s.trim_end_matches('\n').to_owned())
        .map_err(|e| Error::new("git", e.to_string()))
}
/// Whether Git tracks anything at or below this checkout-relative path.
pub(crate) fn tracked(root: &Path, path: &str) -> Result<bool> {
    Ok(!git(root, &["--literal-pathspecs", "ls-files", "-z", "--", path])?.is_empty())
}

/// Which of these checkout-relative paths Git tracks anything at or below,
/// read with one Git process.
pub(crate) fn tracked_among(root: &Path, paths: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--"];
    args.extend(paths.iter().map(String::as_str));
    let listing = git(root, &args)?;
    Ok(paths
        .iter()
        .filter(|path| {
            listing
                .split('\0')
                .any(|file| !file.is_empty() && Path::new(file).starts_with(path.as_str()))
        })
        .cloned()
        .collect())
}

/// Whether Git ignores this checkout-relative directory. The `./` prefix keeps
/// a name starting with `:` from being read as pathspec magic.
pub(crate) fn ignored(root: &Path, path: &str) -> Result<bool> {
    let mut command = git_command();
    command
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "-q", "--"])
        .arg(format!("./{path}/"));
    match command.output()?.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::new(
            "git",
            format!("cannot determine whether {path} is ignored"),
        )),
    }
}

pub const EXCLUDE_START: &str = "# >>> treetender managed";
pub const EXCLUDE_END: &str = "# <<< treetender managed";

/// One checkout as `git worktree list` reports it, at its canonical path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    /// None when HEAD is detached.
    pub branch: Option<String>,
    /// The reason given to `git worktree lock`, possibly empty.
    pub locked: Option<String>,
    pub bare: bool,
}

/// Every worktree of the repository, the main one first.
pub fn worktrees(root: &Path) -> Result<Vec<Worktree>> {
    let listing = git(
        root,
        &[
            "-c",
            "core.quotePath=false",
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
    )?;
    let mut worktrees: Vec<Worktree> = Vec::new();
    for part in listing.split('\0').filter(|part| !part.is_empty()) {
        let (key, value) = part.split_once(' ').unwrap_or((part, ""));
        if key == "worktree" {
            let path = PathBuf::from(value);
            worktrees.push(Worktree {
                path: path.canonicalize().unwrap_or(path),
                head: String::new(),
                branch: None,
                locked: None,
                bare: false,
            });
            continue;
        }
        let Some(current) = worktrees.last_mut() else {
            continue;
        };
        match key {
            "HEAD" => current.head = value.to_owned(),
            "branch" => {
                current.branch = Some(value.strip_prefix("refs/heads/").unwrap_or(value).into());
            }
            "locked" => current.locked = Some(value.to_owned()),
            "bare" => current.bare = true,
            _ => {}
        }
    }
    Ok(worktrees)
}

/// Returns canonical paths of all non-bare checkouts reported by `git worktree list`.
pub fn list_worktrees(root: &Path) -> Result<Vec<PathBuf>> {
    Ok(worktrees(root)?
        .into_iter()
        .filter(|w| !w.bare)
        .map(|w| w.path)
        .collect())
}

/// Checkout-relative paths listed in the TreeTender-managed block of
/// `$GIT_COMMON_DIR/info/exclude`.
pub(crate) fn managed_excludes(common_dir: &Path) -> Result<BTreeSet<String>> {
    let text = match std::fs::read_to_string(common_dir.join("info/exclude")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(text
        .lines()
        .skip_while(|line| *line != EXCLUDE_START)
        .skip(1)
        .take_while(|line| *line != EXCLUDE_END)
        .map(|line| line.trim_start_matches('/').to_owned())
        .collect())
}

/// Maintains a delimited TreeTender-managed block in `$GIT_COMMON_DIR/info/exclude`
/// for untracked managed plumbing paths so they do not make worktrees appear dirty.
/// Preserves all user-authored lines outside the block and never mutates `.gitignore`.
pub fn sync_managed_excludes(common_dir: &Path, entries: &[String]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let info_dir = common_dir.join("info");
    if !info_dir.exists() {
        std::fs::create_dir_all(&info_dir)?;
    }
    let exclude_path = info_dir.join("exclude");
    let existing = match std::fs::symlink_metadata(&exclude_path) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(Error::new(
                    "unsafe_path",
                    "Git info/exclude must be a regular file, not a symlink",
                ));
            }
            std::fs::read_to_string(&exclude_path)?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };

    let mut preserved = Vec::new();
    let mut in_block = false;
    for line in existing.lines() {
        if line == EXCLUDE_START {
            in_block = true;
            continue;
        }
        if line == EXCLUDE_END {
            in_block = false;
            continue;
        }
        if !in_block {
            preserved.push(line);
        }
    }
    while preserved.last().is_some_and(|l| l.is_empty()) {
        preserved.pop();
    }

    let mut unique: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for entry in entries {
        let trimmed = entry.trim().trim_start_matches('/').trim_end_matches('/');
        if !trimmed.is_empty() && !trimmed.contains('\n') && !trimmed.contains('\r') {
            unique.insert(format!("/{trimmed}"));
        }
    }

    let mut rendered = String::new();
    for line in &preserved {
        rendered.push_str(line);
        rendered.push('\n');
    }
    if !unique.is_empty() {
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str(EXCLUDE_START);
        rendered.push('\n');
        for entry in &unique {
            rendered.push_str(entry);
            rendered.push('\n');
        }
        rendered.push_str(EXCLUDE_END);
        rendered.push('\n');
    }

    if rendered == existing {
        return Ok(());
    }

    let tmp = info_dir.join(format!(
        ".exclude.treetender-tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.write_all(rendered.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &exclude_path)?;
    Ok(())
}

pub fn discover(path: &Path) -> Result<Discovery> {
    if git(path, &["rev-parse", "--is-bare-repository"])? == "true" {
        return Err(bare_layout());
    }
    let root = PathBuf::from(git(path, &["rev-parse", "--show-toplevel"])?).canonicalize()?;
    let git_dir =
        PathBuf::from(git(&root, &["rev-parse", "--absolute-git-dir"])?).canonicalize()?;
    let common = git(
        &root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common_dir = PathBuf::from(common).canonicalize()?;
    let listing = git(
        &root,
        &[
            "-c",
            "core.quotePath=false",
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
    )?;
    let first = listing
        .split('\0')
        .next()
        .and_then(|s| s.strip_prefix("worktree "))
        .ok_or_else(|| Error::new("git", "cannot determine primary checkout"))?;
    if listing
        .split('\0')
        .take_while(|part| !part.is_empty())
        .any(|part| part == "bare")
    {
        return Err(bare_layout());
    }
    Ok(Discovery {
        path: root,
        git_dir,
        common_dir,
        primary_path: PathBuf::from(first),
    })
}

fn bare_layout() -> Error {
    Error::new(
        "unsupported_bare_layout",
        "bare repository worktree layouts need an explicit primary checkout designation and are not supported yet",
    )
}

/// The primary checkout of a workspace that its own files prove is still where
/// it was registered, read without starting Git: the identity markers match and
/// the checkout's `.git` leads to its recorded Git directory. None proves
/// nothing, so the caller asks Git.
pub(crate) fn recorded_primary(workspace: &Workspace) -> Option<PathBuf> {
    let Workspace {
        path,
        git_dir,
        common_dir,
        ..
    } = workspace;
    let marked = |directory: &Path, id: &str| {
        identity(directory, false).ok().flatten().as_deref() == Some(id)
    };
    if common_dir.file_name()? != ".git"
        || !safe_directory_exists(path).ok()?
        || !safe_directory_exists(git_dir).ok()?
        || !marked(common_dir, &workspace.repository_id)
        || !marked(git_dir, &workspace.id)
    {
        return None;
    }
    let entry = path.join(".git");
    let kind = std::fs::symlink_metadata(&entry).ok()?.file_type();
    let leads_to = if kind.is_dir() {
        entry
    } else if kind.is_file() {
        let pointer = std::fs::read_to_string(&entry).ok()?;
        let target = pointer.strip_prefix("gitdir: ")?.trim_end_matches('\n');
        path.join(target).canonicalize().ok()?
    } else {
        return None;
    };
    if &leads_to != git_dir || (git_dir == common_dir) != workspace.primary {
        return None;
    }
    common_dir.parent().map(Path::to_path_buf)
}

/// Whether this exact checkout still occupies its registered location.
/// False means the old Git identity is gone/replaced. A missing/rebound path with
/// live old Git metadata is ambiguous (possibly moved), so it returns an error.
/// Unsafe paths also return errors instead of proving disappearance.
pub fn is_current(workspace: &Workspace) -> Result<bool> {
    if !safe_directory_exists(&workspace.common_dir)?
        || identity(&workspace.common_dir, false)?.as_deref() != Some(&workspace.repository_id)
    {
        return Err(Error::new(
            "checkout_location_unknown",
            "repository location or identity is unavailable; it may have moved or been deleted; repair and register the repository at its current location before cleanup or releasing references",
        ));
    }
    let path_exists = safe_directory_exists(&workspace.path)?;
    if !safe_directory_exists(&workspace.git_dir)?
        || identity(&workspace.git_dir, false)?.as_deref() != Some(&workspace.id)
    {
        return Ok(false);
    }
    if !path_exists {
        return Err(location_unknown());
    }
    match std::fs::symlink_metadata(workspace.path.join(".git")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(location_unknown()),
        Err(e) => return Err(e.into()),
        Ok(m) if m.file_type().is_symlink() => {
            return Err(Error::new(
                "unsafe_path",
                "checkout Git metadata cannot be a symlink",
            ));
        }
        _ => (),
    }
    let d = discover(&workspace.path)?;
    let current = d.path == workspace.path
        && d.git_dir == workspace.git_dir
        && d.common_dir == workspace.common_dir
        && (d.git_dir == d.common_dir) == workspace.primary
        && identity(&d.git_dir, false)?.as_deref() == Some(&workspace.id)
        && identity(&d.common_dir, false)?.as_deref() == Some(&workspace.repository_id);
    if current {
        Ok(true)
    } else {
        Err(location_unknown())
    }
}

/// Whether repository `repository_id` has left `recorded` for `live`: the
/// recorded common directory no longer holds its marker, or is an alias of the
/// live one. An unreadable marker counts as still there.
pub fn repository_left(recorded: &Path, repository_id: &str, live: &Path) -> bool {
    recorded != live
        && match identity(recorded, false) {
            Ok(Some(id)) if id == repository_id => {
                recorded.canonicalize().ok().as_deref() == Some(live)
            }
            Ok(_) => true,
            Err(_) => false,
        }
}

/// The record of a linked checkout rebound to the repository's live common
/// directory, once the repository has left the recorded one. Git keeps a
/// linked checkout's metadata under the same name in a moved repository, so a
/// lane that moved with it stays unknown until registered at its new path, and
/// one removed before the move is gone.
pub fn follow_repository(workspace: &Workspace, common_dir: &Path) -> Option<Workspace> {
    let name = workspace.git_dir.strip_prefix(&workspace.common_dir).ok()?;
    repository_left(&workspace.common_dir, &workspace.repository_id, common_dir).then(|| {
        Workspace {
            git_dir: common_dir.join(name),
            common_dir: common_dir.to_path_buf(),
            ..workspace.clone()
        }
    })
}

fn location_unknown() -> Error {
    Error::new(
        "checkout_location_unknown",
        "recorded location is missing or rebound while its Git identity is still live; if moved, run git worktree repair <new-path> then register it; if deleted, git worktree prune --expire now explicitly asserts deletion",
    )
}

fn safe_directory_exists(path: &Path) -> Result<bool> {
    if !path.is_absolute() {
        return Err(Error::new("unsafe_path", "checkout path must be absolute"));
    }
    let mut prefix = PathBuf::from("/");
    for part in path.components().skip(1) {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err(Error::new(
                "unsafe_path",
                "checkout path must be normalized",
            ));
        }
        prefix.push(part);
        match std::fs::symlink_metadata(&prefix) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => (),
            Ok(_) => {
                return Err(Error::new(
                    "unsafe_path",
                    format!(
                        "checkout path contains a symlink or non-directory: {}",
                        prefix.display()
                    ),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

pub(crate) fn identity(directory: &Path, create: bool) -> Result<Option<String>> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = directory.join("treetender-id");
    let mut options = std::fs::OpenOptions::new();
    options.read(true).custom_flags(libc::O_NOFOLLOW);
    match options.open(&path) {
        Ok(mut file) => {
            use std::io::Read;
            let mut id = String::new();
            file.read_to_string(&mut id)?;
            uuid::Uuid::parse_str(&id)
                .map_err(|_| Error::new("identity", "invalid Git identity marker"))?;
            Ok(Some(id))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            let id = uuid::Uuid::new_v4().to_string();
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?;
            file.write_all(id.as_bytes())?;
            file.sync_all()?;
            std::fs::File::open(directory)?.sync_all()?;
            Ok(Some(id))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn configured_real_git_requires_private_regular_file_with_absolute_path() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("shim.json");

        std::fs::write(&config, r#"{"real_git":"/usr/bin/git"}"#).unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_configured_real_git(temp.path()), None);

        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_configured_real_git(temp.path()),
            Some(PathBuf::from("/usr/bin/git"))
        );

        std::fs::write(&config, r#"{"real_git":"relative/git"}"#).unwrap();
        assert_eq!(read_configured_real_git(temp.path()), None);

        std::fs::remove_file(&config).unwrap();
        let target = temp.path().join("real.json");
        std::fs::write(&target, r#"{"real_git":"/usr/bin/git"}"#).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &config).unwrap();
        assert_eq!(read_configured_real_git(temp.path()), None);
    }
}

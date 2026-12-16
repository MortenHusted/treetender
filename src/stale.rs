//! Finished lanes across every enrolled repository. A survey only proposes: it
//! fetches, measures and saves one file in the state directory.
use crate::engine::Engine;
use crate::git::{self, Worktree};
use crate::model::{Enrollment, Error, Result};
use crate::{adapter, directory, processes, registry};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VERSION: u32 = 1;
const FILE: &str = "stale.json";
const QUIET: Duration = Duration::from_secs(2 * 24 * 60 * 60);
const GIT_TIMEOUT_SECS: u64 = 120;
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const REGISTRY_BUSY: &str = "registry_busy";

/// Repeats work that another session's hold on the registry interrupts. The
/// waits of all its calls together end after `PATIENCE`.
struct Patience<F> {
    left: Duration,
    announced: bool,
    announce: F,
}

impl<F: FnMut()> Patience<F> {
    fn new(announce: F) -> Self {
        Self {
            left: PATIENCE,
            announced: false,
            announce,
        }
    }

    fn retry<T>(&mut self, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
        // Counted from the first failure, so slow work before it costs nothing.
        let mut since = None;
        loop {
            let result = attempt();
            let waited = since.map_or(Duration::ZERO, |first: Instant| first.elapsed());
            let busy = matches!(&result, Err(e) if e.code == REGISTRY_BUSY);
            if !busy || waited >= self.left {
                self.left = self.left.saturating_sub(waited);
                return result;
            }
            since.get_or_insert_with(Instant::now);
            if !std::mem::replace(&mut self.announced, true) {
                (self.announce)();
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Survey {
    pub version: u32,
    /// Seconds since the Unix epoch.
    pub surveyed_at: u64,
    pub repositories: Vec<Repository>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Repository {
    /// The shortest end of the primary checkout's path that no other
    /// repository in the survey shares.
    pub name: String,
    pub common_dir: PathBuf,
    pub primary_path: PathBuf,
    /// Why none of its lanes could be judged.
    pub issue: Option<Error>,
    pub lanes: Vec<Lane>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Lane {
    /// Path below the placement directory, or the whole path outside it.
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: String,
    /// Allocated bytes; None when the checkout could not be measured.
    pub bytes: Option<u64>,
    pub uncommitted: usize,
    /// Seconds since the Unix epoch.
    pub last_activity: Option<u64>,
    pub standing: Standing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Standing {
    /// Merged, clean, unused and quiet.
    Ready {
        merged: MergeProof,
    },
    /// Like `Ready`, but used too recently to propose.
    Recent,
    Unmerged,
    Kept {
        reasons: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergeProof {
    /// HEAD is in the default branch.
    Ancestor,
    /// Merging HEAD into the default branch changes nothing.
    SameTree,
    /// The default branch has an equal patch for every commit.
    SamePatches,
}

impl Standing {
    fn kept(error: Error) -> Self {
        Self::Kept {
            reasons: vec![error.message],
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Ready { .. } => 0,
            Self::Recent => 1,
            Self::Unmerged => 2,
            Self::Kept { .. } => 3,
        }
    }
}

/// The freshly fetched default branch that lanes are compared with.
struct Baseline {
    commit: String,
    tree: String,
}

impl Baseline {
    fn fetch(enrollment: &Enrollment) -> Result<Self> {
        let root = &enrollment.primary_path;
        if git::identity(&enrollment.common_dir, false)?.as_deref()
            != Some(&enrollment.repository_id)
        {
            return Err(Error::new(
                "repository_changed",
                "another repository is at the enrolled location; enroll it again",
            ));
        }
        let remotes = run_git(root, &["remote"])?;
        let remote = remotes
            .lines()
            .find(|name| *name == "origin")
            .or(match remotes.lines().collect::<Vec<_>>()[..] {
                [only] => Some(only),
                _ => None,
            })
            .ok_or_else(|| {
                Error::new(
                    "no_remote",
                    "no remote named origin, and not exactly one other to use instead",
                )
            })?;
        let tracking = format!("refs/remotes/{remote}/");
        let default = run_git(root, &["symbolic-ref", &format!("{tracking}HEAD")])
            .ok()
            .and_then(|name| name.strip_prefix(&tracking).map(str::to_owned))
            .ok_or_else(|| {
                Error::new(
                    "no_default_branch",
                    format!(
                        "the default branch of {remote} is unknown; run `git remote set-head {remote} --auto`"
                    ),
                )
            })?;
        fetch(root, remote, &default)
            .map_err(|e| Error::new("fetch_failed", format!("fetch failed: {}", e.message)))?;
        Self::read(root, &format!("{tracking}{default}"))
    }

    fn read(root: &Path, default: &str) -> Result<Self> {
        let commit = format!("{default}^{{commit}}");
        let tree = format!("{default}^{{tree}}");
        Ok(Self {
            commit: run_git(root, &["rev-parse", "--verify", "--quiet", &commit])?,
            tree: run_git(root, &["rev-parse", "--verify", "--quiet", &tree])?,
        })
    }

    /// How `head` is proven to be in the default branch. A Git error proves nothing.
    fn proof(&self, checkout: &Path, head: &str) -> Option<MergeProof> {
        let base = self.commit.as_str();
        if run_git(checkout, &["merge-base", "--is-ancestor", head, base]).is_ok() {
            return Some(MergeProof::Ancestor);
        }
        if self.merges_without_change(checkout, head) {
            return Some(MergeProof::SameTree);
        }
        // `git cherry` leaves merge commits out, so it must account for every commit.
        let patches = run_git(checkout, &["cherry", base, head]).ok()?;
        let range = format!("{base}..{head}");
        let commits = run_git(checkout, &["rev-list", "--count", &range]).ok()?;
        (patches.lines().all(|line| line.starts_with("- "))
            && patches.lines().count().to_string() == commits)
            .then_some(MergeProof::SamePatches)
    }

    /// A configured merge driver such as `merge=ours` can drop the lane's
    /// changes, and the result would then pass for already merged. Every driver
    /// is made to report a conflict instead.
    fn merges_without_change(&self, checkout: &Path, head: &str) -> bool {
        let Ok(settings) = run_git(checkout, &["config", "--name-only", "--list"]) else {
            return false;
        };
        let drivers: Vec<String> = settings
            .lines()
            .filter(|key| key.starts_with("merge.") && key.ends_with(".driver"))
            .map(|key| format!("{key}=false"))
            .collect();
        let mut merge: Vec<&str> = drivers.iter().flat_map(|d| ["-c", d]).collect();
        merge.extend(["merge-tree", "--write-tree", &self.commit, head]);
        run_git(checkout, &merge).is_ok_and(|out| out.lines().next() == Some(&self.tree))
    }
}

/// Runs Git with a bounded wait and without asking anyone anything.
fn run_git(directory: &Path, args: &[&str]) -> Result<String> {
    run_git_with(directory, args, vec![])
}

fn run_git_with(
    directory: &Path,
    args: &[&str],
    mut environment: Vec<(String, String)>,
) -> Result<String> {
    let mut command = vec![git::resolve_git_binary().to_string_lossy().into_owned()];
    command.push("--no-optional-locks".into());
    command.extend(args.iter().map(|arg| (*arg).to_owned()));
    for (key, value) in [
        (git::PASSTHROUGH_ENV, "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_ASKPASS", ""),
        ("SSH_ASKPASS_REQUIRE", "never"),
    ] {
        environment.push((key.into(), value.into()));
    }
    let output = adapter::run(&command, directory, &environment, None, GIT_TIMEOUT_SECS)?;
    String::from_utf8(output)
        .map(|text| text.trim_end_matches('\n').to_owned())
        .map_err(|e| Error::new("git", e.to_string()))
}

/// Updates only the remote default branch, and starts no maintenance: `git gc`
/// rewrites every lane's reflog, which would make them all look used.
fn fetch(root: &Path, remote: &str, default: &str) -> Result<()> {
    let ssh = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .or_else(|| run_git(root, &["config", "core.sshCommand"]).ok())
        .filter(|command| !command.is_empty())
        .unwrap_or_else(|| "ssh".into());
    run_git_with(
        root,
        &[
            "-c",
            "credential.interactive=false",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            remote,
            &format!("+refs/heads/{default}:refs/remotes/{remote}/{default}"),
        ],
        vec![(
            "GIT_SSH_COMMAND".into(),
            format!("{ssh} -o BatchMode=yes -o ConnectTimeout=20"),
        )],
    )
    .map(|_| ())
}

/// Opens the registry, also when another session holds it at that moment.
/// `waiting` is called once in that case.
pub fn open(state_dir: &Path, waiting: impl FnMut()) -> Result<Engine> {
    Patience::new(waiting).retry(|| Engine::open(state_dir))
}

/// Surveys every enrolled repository and saves the result. One that cannot be
/// judged keeps its lanes with the reason and never stops the others.
/// `waiting` is called once if another session holds the registry.
pub fn refresh(engine: &Engine, waiting: impl FnMut()) -> Result<Survey> {
    let mut patience = Patience::new(waiting);
    let enrollments: Vec<Enrollment> = patience
        .retry(|| engine.enrollments())?
        .into_iter()
        .filter(|e| e.primary_path.exists())
        .collect();
    let primaries: Vec<&Path> = enrollments
        .iter()
        .map(|e| e.primary_path.as_path())
        .collect();
    let working = processes::working_directories();
    let survey = Survey {
        version: VERSION,
        surveyed_at: seconds(SystemTime::now()),
        repositories: enrollments
            .iter()
            .map(|e| {
                let name = short_name(&e.primary_path, &primaries);
                survey_repository(engine, e, name, &working, &mut patience)
            })
            .collect(),
    };
    save(engine, &survey)?;
    Ok(survey)
}

/// The last saved survey.
pub fn load(engine: &Engine) -> Result<Survey> {
    let path = engine.state_dir().join(FILE);
    registry::check_private_file(&path, FILE)?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::new(
                "no_survey",
                "lanes have not been surveyed yet; run `treetender stale --refresh`",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let saved: serde_json::Value = serde_json::from_slice(&bytes)?;
    if saved["version"] != VERSION {
        return Err(Error::new(
            "survey_version",
            "another TreeTender version saved this survey; run `treetender stale --refresh`",
        ));
    }
    Ok(serde_json::from_value(saved)?)
}

fn save(engine: &Engine, survey: &Survey) -> Result<()> {
    registry::write_private_file(
        &engine.state_dir().join(FILE),
        &serde_json::to_vec_pretty(survey)?,
    )
}

fn survey_repository(
    engine: &Engine,
    enrollment: &Enrollment,
    name: String,
    working: &Result<Vec<PathBuf>>,
    patience: &mut Patience<impl FnMut()>,
) -> Repository {
    let baseline = Baseline::fetch(enrollment);
    let (mut lanes, unlisted) = match git::worktrees(&enrollment.primary_path) {
        Ok(worktrees) => (
            worktrees
                .iter()
                .skip(1)
                .map(|worktree| {
                    let mut lane = patience
                        .retry(|| {
                            examine(engine, enrollment, &baseline, worktree, &worktrees, working)
                        })
                        .unwrap_or_else(|e| Lane::kept(enrollment, worktree, e));
                    lane.bytes = directory::checkout_usage(&worktree.path).ok();
                    lane
                })
                .collect(),
            None,
        ),
        Err(e) => (Vec::new(), Some(e)),
    };
    lanes.sort_by_key(|lane| (lane.standing.rank(), Reverse(lane.bytes), lane.name.clone()));
    Repository {
        name,
        common_dir: enrollment.common_dir.clone(),
        primary_path: enrollment.primary_path.clone(),
        issue: baseline.err().or(unlisted),
        lanes,
    }
}

/// Everything about one lane except its size. An error means that the registry
/// was busy; any other trouble keeps the lane.
fn examine(
    engine: &Engine,
    enrollment: &Enrollment,
    baseline: &Result<Baseline>,
    worktree: &Worktree,
    worktrees: &[Worktree],
    working: &Result<Vec<PathBuf>>,
) -> Result<Lane> {
    let mut lane = Lane::unjudged(enrollment, worktree);
    match judge(engine, baseline, worktree, worktrees, working, &mut lane) {
        Ok(standing) => lane.standing = standing,
        Err(e) if e.code == REGISTRY_BUSY => return Err(e),
        Err(e) => lane.standing = Standing::kept(e),
    }
    Ok(lane)
}

impl Lane {
    fn unjudged(enrollment: &Enrollment, worktree: &Worktree) -> Self {
        let placement = enrollment.primary_path.join(&enrollment.placement_dir);
        let placement = placement.canonicalize().unwrap_or(placement);
        Self {
            name: worktree
                .path
                .strip_prefix(&placement)
                .unwrap_or(&worktree.path)
                .to_string_lossy()
                .into_owned(),
            path: worktree.path.clone(),
            branch: worktree.branch.clone(),
            head: worktree.head.clone(),
            bytes: None,
            uncommitted: 0,
            last_activity: None,
            standing: Standing::Unmerged,
        }
    }

    fn kept(enrollment: &Enrollment, worktree: &Worktree, error: Error) -> Self {
        Self {
            standing: Standing::kept(error),
            ..Self::unjudged(enrollment, worktree)
        }
    }
}

fn judge(
    engine: &Engine,
    baseline: &Result<Baseline>,
    worktree: &Worktree,
    worktrees: &[Worktree],
    working: &Result<Vec<PathBuf>>,
    lane: &mut Lane,
) -> Result<Standing> {
    let path = &worktree.path;
    if !path.exists() {
        return Err(Error::new(
            "checkout_missing",
            "the checkout is gone, but Git still lists it; run `git worktree prune`",
        ));
    }
    let baseline = baseline.as_ref().map_err(Clone::clone)?;
    let found = git::discover(path)?;
    if found.path != *path || found.git_dir == found.common_dir {
        return Err(Error::new("not_a_lane", "not a linked checkout"));
    }
    // Explicit flags, so configuration cannot hide changes.
    lane.uncommitted = run_git(
        path,
        &[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )?
    .lines()
    .count();
    let last_activity = last_activity(engine, path, &found.git_dir)?;
    lane.last_activity = Some(seconds(last_activity));
    let mut reasons = Vec::new();
    if let Some(reason) = &worktree.locked {
        reasons.push(match reason.as_str() {
            "" => "locked".into(),
            reason => format!("locked: {reason}"),
        });
    }
    let Some(merged) = baseline.proof(path, &worktree.head) else {
        return Ok(if reasons.is_empty() {
            Standing::Unmerged
        } else {
            Standing::Kept { reasons }
        });
    };
    match lane.uncommitted {
        0 => {}
        1 => reasons.push("1 uncommitted change".into()),
        n => reasons.push(format!("{n} uncommitted changes")),
    }
    match working {
        Ok(directories) if directories.iter().any(|d| d.starts_with(path)) => {
            reasons.push("a process is working in it".into());
        }
        Ok(_) => {}
        Err(e) => reasons.push(e.message.clone()),
    }
    // Removing a checkout deletes every checkout below it, ignored or not.
    for other in worktrees {
        if other.path != *path && other.path.starts_with(path) {
            reasons.push(format!(
                "contains another checkout: {}",
                other.path.display()
            ));
        }
    }
    if let Some(operation) = unfinished_operation(&found.git_dir) {
        reasons.push(format!("a {operation} is in progress"));
    }
    if worktree.branch.is_none()
        && merged != MergeProof::Ancestor
        && run_git(
            path,
            &["for-each-ref", "--count=1", "--contains", &worktree.head],
        )?
        .is_empty()
    {
        reasons.push("its detached commits are on no branch".into());
    }
    Ok(if !reasons.is_empty() {
        Standing::Kept { reasons }
    } else if last_activity.elapsed().is_ok_and(|idle| idle >= QUIET) {
        Standing::Ready { merged }
    } else {
        Standing::Recent
    })
}

/// A paused rebase or bisect moves HEAD away from the lane's own commits and
/// can leave a clean tree.
fn unfinished_operation(git_dir: &Path) -> Option<&'static str> {
    [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
    ]
    .into_iter()
    .find(|(file, _)| git_dir.join(file).exists())
    .map(|(_, operation)| operation)
}

/// When Git or a build last wrote to the lane. The index is left out, because
/// `git status` from an editor rewrites it.
fn last_activity(engine: &Engine, checkout: &Path, git_dir: &Path) -> Result<SystemTime> {
    let mut newest = std::fs::metadata(git_dir.join("HEAD"))?.modified()?;
    let mut written = vec![git_dir.join("logs/HEAD")];
    if let Some(id) = git::identity(git_dir, false)? {
        for directory in engine.owned_directories(&id)?.into_values() {
            match std::fs::read_dir(checkout.join(directory)) {
                Ok(entries) => {
                    for entry in entries {
                        written.push(entry?.path());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    for path in written {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => newest = newest.max(metadata.modified()?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(newest)
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn short_name(path: &Path, all: &[&Path]) -> String {
    let parts: Vec<_> = path.iter().collect();
    (1..=parts.len())
        .map(|length| parts[parts.len() - length..].iter().collect::<PathBuf>())
        .find(|end| all.iter().filter(|other| other.ends_with(end)).count() == 1)
        .unwrap_or_else(|| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_ends_when_the_time_is_spent() {
        let mut announced = 0;
        let mut patience = Patience::new(|| announced += 1);
        patience.left = Duration::from_millis(500);
        let mut attempts = 0;
        for _ in 0..2 {
            let result: Result<()> = patience.retry(|| {
                attempts += 1;
                Err(Error::new(REGISTRY_BUSY, "held"))
            });
            assert_eq!(result.unwrap_err().code, REGISTRY_BUSY);
        }
        assert_eq!(attempts, 3, "one retry, then none for the second call");
        assert_eq!(announced, 1);
    }

    #[test]
    fn repositories_with_one_directory_name_get_names_that_differ() {
        let (first, second) = (Path::new("/code/one/app"), Path::new("/code/two/app"));
        let all = [first, second, Path::new("/code/tool")];
        assert_eq!(short_name(first, &all), "one/app");
        assert_eq!(short_name(second, &all), "two/app");
        assert_eq!(short_name(all[2], &all), "tool");
    }
}

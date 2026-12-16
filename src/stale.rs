//! Finished lanes across every enrolled repository. A survey only proposes: it
//! fetches, measures and saves one file in the state directory. `remove` judges
//! each chosen lane again before it touches it.
use crate::engine::{Engine, Removal};
use crate::git::{self, Worktree};
use crate::model::{Enrollment, Error, Operation, Result, Selectors};
use crate::{adapter, directory, processes, registry, shell_word};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VERSION: u32 = 1;
const FILE: &str = "stale.json";
const QUIET: Duration = Duration::from_secs(2 * 24 * 60 * 60);
const GIT_TIMEOUT_SECS: u64 = 120;
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const REGISTRY_BUSY: &str = "registry_busy";
const UNENROLLED: &str = "its repository is no longer enrolled";
/// How many ignored names of one lane are saved and shown.
const IGNORED_SHOWN: usize = 20;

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
    /// What an unmerged lane can give back while its checkout stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_output: Option<BuildOutput>,
    /// What Git ignores and the removal of this checkout would delete. Read
    /// only for a lane whose checkout can be chosen.
    #[serde(default, skip_serializing_if = "Ignored::is_empty")]
    pub ignored: Ignored,
    /// `remove` began to change the lane and did not finish, so `load` must
    /// look at it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub touched: bool,
}

/// Ignored paths, as `git status` names them: a directory that matches a
/// pattern counts once. Owned directories, managed copies, symlinks and the
/// private overlay are left out, because nothing is lost with them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ignored {
    /// The first ones in order.
    pub names: Vec<String>,
    /// How many more there are.
    pub omitted: usize,
    /// Identifies all of them when some were omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl Ignored {
    fn new(mut names: Vec<String>) -> Self {
        names.sort();
        let omitted = names.len().saturating_sub(IGNORED_SHOWN);
        let digest = (omitted > 0)
            .then(|| adapter::digest(&serde_json::to_vec(&names).expect("names serialize")));
        names.truncate(IGNORED_SHOWN);
        Self {
            names,
            omitted,
            digest,
        }
    }

    pub fn count(&self) -> usize {
        self.names.len() + self.omitted
    }

    fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// What nobody who saw `surveyed` can know about.
    fn unseen(&self, surveyed: &Self) -> Option<String> {
        if self.digest.is_some() || surveyed.digest.is_some() {
            return (self != surveyed).then(|| {
                "its ignored files differ from the survey; they are too many to say how".into()
            });
        }
        let new: Vec<&str> = self
            .names
            .iter()
            .filter(|name| !surveyed.names.contains(name))
            .map(String::as_str)
            .collect();
        (!new.is_empty()).then(|| format!("ignored since the survey: {}", new.join(", ")))
    }
}

/// Directories a lane owns that nobody has used for a while.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildOutput {
    /// IDs of the owned directory resources.
    pub resources: Vec<String>,
    /// Allocated bytes; None when they could not be measured.
    pub bytes: Option<u64>,
}

/// What a person may choose for a lane.
#[derive(Debug, Clone, Copy)]
pub enum Offer<'a> {
    Checkout,
    BuildOutput(&'a BuildOutput),
}

impl Lane {
    pub fn offer(&self) -> Option<Offer<'_>> {
        match &self.standing {
            Standing::Ready { .. } | Standing::Recent => Some(Offer::Checkout),
            Standing::Unmerged => self.build_output.as_ref().map(Offer::BuildOutput),
            Standing::Kept { .. } => None,
        }
    }

    /// The lane after the survey lost track of it.
    fn lost(&self, reasons: Vec<String>) -> Self {
        Self {
            bytes: None,
            standing: Standing::Kept { reasons },
            build_output: None,
            ignored: Ignored::default(),
            touched: false,
            ..self.clone()
        }
    }

    /// Why a lane that offers nothing stays.
    pub fn refusal(&self) -> String {
        match &self.standing {
            Standing::Kept { reasons } => reasons.join("; "),
            _ => "it holds unmerged commits and no idle build output".into(),
        }
    }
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

/// A surveyed lane someone chose, to take what it offers.
#[derive(Debug, Clone, Copy)]
pub struct Choice<'a> {
    pub repository: &'a Repository,
    pub lane: &'a Lane,
}

impl Choice<'_> {
    /// `REPO/LANE`, as the list is addressed.
    pub fn id(&self) -> String {
        format!("{}/{}", self.repository.name, self.lane.name)
    }

    /// Surveyed size of what it offers.
    pub fn bytes(&self) -> Option<u64> {
        match self.lane.offer()? {
            Offer::Checkout => self.lane.bytes,
            Offer::BuildOutput(output) => output.bytes,
        }
    }
}

pub enum Progress<'a> {
    /// One of `total` repositories has been surveyed, the `done`th.
    Surveyed {
        repository: &'a Repository,
        done: usize,
        total: usize,
    },
    Started(&'a Choice<'a>),
    /// Another session holds the registry; the work is tried again.
    Waiting,
    Finished(&'a LaneResult),
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub lanes: Vec<LaneResult>,
    /// Surveyed sizes of what was removed. Blocks shared with other lanes
    /// count in full.
    pub gained_surveyed_bytes: u64,
}

impl Report {
    pub fn success(&self) -> bool {
        !self
            .lanes
            .iter()
            .any(|result| matches!(result.outcome, Outcome::Failed { .. }))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LaneResult {
    pub lane: String,
    pub path: PathBuf,
    pub surveyed_bytes: Option<u64>,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Removed {
        notes: Vec<String>,
    },
    /// Its build output is gone and its checkout stayed.
    Reclaimed {
        notes: Vec<String>,
    },
    Kept {
        reasons: Vec<String>,
    },
    Failed {
        error: Error,
    },
}

impl Survey {
    pub fn lanes(&self) -> impl Iterator<Item = Choice<'_>> {
        self.repositories.iter().flat_map(|repository| {
            repository
                .lanes
                .iter()
                .map(move |lane| Choice { repository, lane })
        })
    }

    /// Only the lanes that offer something. A repository stays without any
    /// when it could not be judged, because that is worth knowing.
    pub fn offered(&self) -> Self {
        let mut offered = self.clone();
        for repository in &mut offered.repositories {
            repository.lanes.retain(|lane| lane.offer().is_some());
        }
        offered
            .repositories
            .retain(|repository| repository.issue.is_some() || !repository.lanes.is_empty());
        offered
    }

    /// Identifies what a reviewer agreed to: each lane, its HEAD, its standing,
    /// the build output it offers and the ignored files that go with it. A new
    /// survey that finds the same keeps the fingerprint.
    pub fn fingerprint(&self) -> String {
        let material: Vec<_> = self
            .lanes()
            .map(|c| {
                (
                    &c.repository.common_dir,
                    &c.lane.path,
                    &c.lane.head,
                    &c.lane.standing,
                    c.lane.build_output.as_ref().map(|output| &output.resources),
                    &c.lane.ignored,
                )
            })
            .collect();
        adapter::digest(&serde_json::to_vec(&material).expect("a survey serializes"))
    }

    /// The ready lanes, or exactly those named in `only`, without those in `keep`.
    pub fn choose(&self, only: &[String], keep: &[String]) -> Result<Vec<Choice<'_>>> {
        let named = |id: &String| {
            let mut found = self.lanes().filter(|choice| choice.id() == *id);
            match (found.next(), found.next()) {
                (Some(choice), None) => Ok(choice),
                _ => Err(Error::new(
                    "unknown_lane",
                    format!(
                        "the list has no single lane {id}; `treetender stale --json` gives the id of each"
                    ),
                )),
            }
        };
        for id in keep {
            named(id)?;
        }
        let chosen = if only.is_empty() {
            self.lanes()
                .filter(|c| matches!(c.lane.standing, Standing::Ready { .. }))
                .collect()
        } else {
            only.iter().map(named).collect::<Result<Vec<_>>>()?
        };
        if let Some(refused) = chosen.iter().find(|choice| choice.lane.offer().is_none()) {
            return Err(Error::new(
                "lane_kept",
                format!(
                    "{} stays: {}; when that has changed, run `treetender stale --refresh`",
                    refused.id(),
                    refused.lane.refusal()
                ),
            ));
        }
        Ok(chosen
            .into_iter()
            .filter(|choice| !keep.contains(&choice.id()))
            .collect())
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
        let (remote, default) = Self::locate(enrollment)?;
        fetch(root, &remote, &default)
            .map_err(|e| Error::new("fetch_failed", format!("fetch failed: {}", e.message)))?;
        Self::read(root, &remote, &default)
    }

    /// The default branch as the last fetch left it.
    fn fetched(enrollment: &Enrollment) -> Result<Self> {
        let (remote, default) = Self::locate(enrollment)?;
        Self::read(&enrollment.primary_path, &remote, &default)
    }

    /// The remote and the name of its default branch.
    fn locate(enrollment: &Enrollment) -> Result<(String, String)> {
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
        Ok((remote.to_owned(), default))
    }

    fn read(root: &Path, remote: &str, default: &str) -> Result<Self> {
        let commit = format!("refs/remotes/{remote}/{default}^{{commit}}");
        let tree = format!("refs/remotes/{remote}/{default}^{{tree}}");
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
    environment: Vec<(String, String)>,
) -> Result<String> {
    String::from_utf8(run_git_up_to(1, directory, args, environment)?)
        .map(|text| text.trim_end_matches('\n').to_owned())
        .map_err(|e| Error::new("git", e.to_string()))
}

fn run_git_up_to(
    mebibytes: u64,
    directory: &Path,
    args: &[&str],
    mut environment: Vec<(String, String)>,
) -> Result<Vec<u8>> {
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
    adapter::run_up_to(
        mebibytes,
        &command,
        directory,
        &environment,
        None,
        GIT_TIMEOUT_SECS,
    )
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
pub fn refresh(engine: &Engine, progress: impl FnMut(Progress<'_>)) -> Result<Survey> {
    let progress = RefCell::new(progress);
    let mut patience = Patience::new(|| progress.borrow_mut()(Progress::Waiting));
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
            .enumerate()
            .map(|(index, e)| {
                let name = short_name(&e.primary_path, &primaries);
                let repository = survey_repository(engine, e, name, &working, &mut patience);
                progress.borrow_mut()(Progress::Surveyed {
                    repository: &repository,
                    done: index + 1,
                    total: enrollments.len(),
                });
                repository
            })
            .collect(),
    };
    save(engine, &survey)?;
    Ok(survey)
}

/// The last saved survey, corrected for the removals since. `waiting` is called
/// once if another session holds the registry.
pub fn load(engine: &Engine, waiting: impl FnMut()) -> Result<Survey> {
    let mut survey = read(engine)?;
    let mut patience = Patience::new(waiting);
    for repository in &mut survey.repositories {
        let Repository {
            common_dir, lanes, ..
        } = repository;
        lanes.retain(|lane| lane.offer().is_none() || lane.path.exists());
        for lane in lanes.iter_mut().filter(|lane| lane.touched) {
            let now = patience.retry(|| match enrollment(engine, common_dir)? {
                Some(enrollment) => look_again(engine, &enrollment, lane),
                None => Ok(lane.lost(vec![UNENROLLED.into()])),
            });
            *lane = now.unwrap_or_else(|e| lane.lost(vec![e.message]));
        }
    }
    Ok(survey)
}

fn read(engine: &Engine) -> Result<Survey> {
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
                    if let Some(output) = &mut lane.build_output {
                        let path = worktree.path.to_string_lossy();
                        let sizes = patience.retry(|| engine.usage(&path)).ok();
                        output.bytes = sizes.map(|sizes| {
                            output.resources.iter().filter_map(|id| sizes.get(id)).sum()
                        });
                    }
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

fn enrollment(engine: &Engine, common_dir: &Path) -> Result<Option<Enrollment>> {
    let enrollments = engine.enrollments()?;
    Ok(enrollments.into_iter().find(|e| e.common_dir == common_dir))
}

/// A surveyed lane as it is now, without its sizes. Like `examine`, it fails
/// when the registry is busy.
fn look_again(engine: &Engine, enrollment: &Enrollment, lane: &Lane) -> Result<Lane> {
    let worktrees = git::worktrees(&enrollment.primary_path)?;
    match worktrees.iter().skip(1).find(|w| w.path == lane.path) {
        Some(worktree) => examine(
            engine,
            enrollment,
            &Baseline::fetched(enrollment),
            worktree,
            &worktrees,
            &processes::working_directories(),
        ),
        None => Ok(lane.lost(vec!["Git no longer lists it".into()])),
    }
}

/// Everything about one lane except its sizes. An error means that the registry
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
    match judge(
        engine, enrollment, baseline, worktree, worktrees, working, &mut lane,
    ) {
        Ok(standing) => lane.standing = standing,
        Err(e) if e.code == REGISTRY_BUSY => return Err(e),
        Err(e) => lane.standing = Standing::kept(e),
    }
    Ok(lane)
}

impl Lane {
    fn unjudged(enrollment: &Enrollment, worktree: &Worktree) -> Self {
        Self {
            name: placed_name(enrollment, &worktree.path)
                .unwrap_or_else(|| worktree.path.clone())
                .to_string_lossy()
                .into_owned(),
            path: worktree.path.clone(),
            branch: worktree.branch.clone(),
            head: worktree.head.clone(),
            bytes: None,
            uncommitted: 0,
            last_activity: None,
            standing: Standing::Unmerged,
            build_output: None,
            ignored: Ignored::default(),
            touched: false,
        }
    }

    fn kept(enrollment: &Enrollment, worktree: &Worktree, error: Error) -> Self {
        Self {
            standing: Standing::kept(error),
            ..Self::unjudged(enrollment, worktree)
        }
    }
}

/// A lane's path below the placement directory, or None when it is elsewhere.
fn placed_name(enrollment: &Enrollment, path: &Path) -> Option<PathBuf> {
    let placement = enrollment.primary_path.join(&enrollment.placement_dir);
    let placement = placement.canonicalize().unwrap_or(placement);
    path.strip_prefix(&placement).ok().map(Path::to_path_buf)
}

fn judge(
    engine: &Engine,
    enrollment: &Enrollment,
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
    let quiet = last_activity.elapsed().is_ok_and(|idle| idle >= QUIET);
    let busy = match working {
        Ok(directories) if directories.iter().any(|d| d.starts_with(path)) => {
            Some("a process is working in it".into())
        }
        Ok(_) => None,
        Err(e) => Some(e.message.clone()),
    };
    let Some(merged) = baseline.proof(path, &worktree.head) else {
        if !reasons.is_empty() {
            return Ok(Standing::Kept { reasons });
        }
        if quiet && busy.is_none() {
            lane.build_output = build_output(engine, path, &found.git_dir)?;
        }
        return Ok(Standing::Unmerged);
    };
    match lane.uncommitted {
        0 => {}
        1 => reasons.push("1 uncommitted change".into()),
        n => reasons.push(format!("{n} uncommitted changes")),
    }
    reasons.extend(busy);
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
    if !enrollment.remove_command.is_empty() && placed_name(enrollment, path).is_none() {
        reasons.push(format!(
            "outside {}, where the repository's removal command looks for lanes",
            enrollment.placement_dir
        ));
    }
    if !reasons.is_empty() {
        return Ok(Standing::Kept { reasons });
    }
    lane.ignored = ignored(engine, path, &found.git_dir)?;
    Ok(if quiet {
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

fn ignored(engine: &Engine, checkout: &Path, git_dir: &Path) -> Result<Ignored> {
    // Room for hundreds of thousands of names, so that their number keeps no lane.
    const MEBIBYTES: u64 = 64;
    let mut managed = match git::identity(git_dir, false)? {
        Some(id) => engine.managed_paths(&id)?,
        None => vec![],
    };
    managed.push(".treetender.local.toml".into());
    let status = run_git_up_to(
        MEBIBYTES,
        checkout,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=normal",
            "--ignored=matching",
        ],
        vec![],
    )?;
    Ok(Ignored::new(
        status
            .split(|byte| *byte == 0)
            .filter_map(|entry| entry.strip_prefix(b"!! "))
            .map(|name| Path::new(OsStr::from_bytes(name)))
            .filter(|name| !managed.iter().any(|own| name.starts_with(own)))
            .filter(|name| !checkout.join(name).is_symlink())
            .map(|name| name.to_string_lossy().into_owned())
            .collect(),
    ))
}

/// The directories a lane owns that hold anything.
fn build_output(engine: &Engine, checkout: &Path, git_dir: &Path) -> Result<Option<BuildOutput>> {
    let Some(id) = git::identity(git_dir, false)? else {
        return Ok(None);
    };
    let resources: Vec<String> = engine
        .owned_directories(&id)?
        .into_iter()
        .filter(|(_, directory)| {
            std::fs::read_dir(checkout.join(directory))
                .is_ok_and(|mut entries| entries.next().is_some())
        })
        .map(|(resource, _)| resource)
        .collect();
    Ok((!resources.is_empty()).then_some(BuildOutput {
        resources,
        bytes: None,
    }))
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

/// Takes what each chosen lane offers, one by one, and keeps every branch. A
/// lane that changed since the survey is kept, and a failure never stops the
/// others.
pub fn remove(
    engine: &Engine,
    chosen: &[Choice<'_>],
    mut progress: impl FnMut(Progress<'_>),
) -> Report {
    let mut report = Report {
        lanes: Vec::new(),
        gained_surveyed_bytes: 0,
    };
    for choice in chosen {
        progress(Progress::Started(choice));
        let mut patience = Patience::new(|| progress(Progress::Waiting));
        let outcome = remove_lane(engine, choice, &mut patience)
            .unwrap_or_else(|error| Outcome::Failed { error });
        if let Outcome::Removed { .. } | Outcome::Reclaimed { .. } = outcome {
            report.gained_surveyed_bytes += choice.bytes().unwrap_or(0);
        }
        let result = LaneResult {
            lane: choice.id(),
            path: choice.lane.path.clone(),
            surveyed_bytes: choice.bytes(),
            outcome,
        };
        progress(Progress::Finished(&result));
        report.lanes.push(result);
    }
    report
}

fn remove_lane(
    engine: &Engine,
    choice: &Choice<'_>,
    patience: &mut Patience<impl FnMut()>,
) -> Result<Outcome> {
    let mut interrupted = None;
    let taken = patience.retry(|| take_offer(engine, choice, &mut interrupted))?;
    match (taken, interrupted) {
        (Taken::Gone(record), _) => Ok(Outcome::Removed {
            notes: record
                .and_then(|id| release_record(engine, &id, patience))
                .into_iter()
                .collect(),
        }),
        (Taken::Reclaimed { released }, _) => {
            let resources = choice.lane.build_output.iter().flat_map(|o| &o.resources);
            let resources: Vec<String> = resources.cloned().collect();
            if !released {
                patience.retry(|| clear(engine, &choice.lane.path, &resources))?;
            }
            update_survey(engine, |surveyed| {
                if surveyed.path == choice.lane.path
                    && let Some(output) = surveyed.build_output.take()
                {
                    surveyed.touched = false;
                    surveyed.bytes = surveyed
                        .bytes
                        .zip(output.bytes)
                        .map(|(all, gone)| all.saturating_sub(gone));
                }
                true
            });
            Ok(Outcome::Reclaimed {
                notes: vec![format!(
                    "before the next build, run `treetender --repo {} prepare{} --apply`, so that its build output is owned again",
                    shell_word(&choice.lane.path.to_string_lossy()),
                    resources
                        .iter()
                        .map(|id| format!(" --only {}", shell_word(id)))
                        .collect::<String>()
                )],
            })
        }
        (Taken::Kept(reasons), None) => Ok(Outcome::Kept { reasons }),
        // The failed run may have left half a lane, so this is no quiet keep.
        (Taken::Kept(reasons), Some(e)) => Err(Error::new(
            "removal_failed",
            format!("{}\nnot run again: {}", e.message, reasons.join("; ")),
        )),
    }
}

enum Taken {
    /// The checkout is gone. Carries the ID of its record.
    Gone(Option<String>),
    /// The build output is gone. Its claims are too, unless the registry was busy.
    Reclaimed {
        released: bool,
    },
    Kept(Vec<String>),
}

/// Judges the lane again and takes what it offers. `interrupted` receives the
/// failure of a removal command that met a busy registry, to be tried again.
fn take_offer(
    engine: &Engine,
    choice: &Choice<'_>,
    interrupted: &mut Option<Error>,
) -> Result<Taken> {
    let Choice { repository, lane } = choice;
    let Some(enrollment) = enrollment(engine, &repository.common_dir)? else {
        return Ok(Taken::Kept(vec![UNENROLLED.into()]));
    };
    let reasons = since_survey(lane, &look_again(engine, &enrollment, lane)?);
    if !reasons.is_empty() {
        return Ok(Taken::Kept(reasons));
    }
    if let Some(Offer::BuildOutput(output)) = lane.offer() {
        return reclaim(engine, &lane.path, &output.resources, interrupted);
    }
    let record = git::identity(&git::discover(&lane.path)?.git_dir, false)?;
    if enrollment.remove_command.is_empty() {
        let blockers = clean_lane(engine, &lane.path)?;
        if !blockers.is_empty() {
            return Ok(Taken::Kept(blockers));
        }
        touch(engine, &lane.path);
        let mut command = git::git_command();
        command
            .arg("-C")
            .arg(&enrollment.primary_path)
            .args(["worktree", "remove", "--"])
            .arg(&lane.path);
        run_to_end(engine, command)?;
    } else {
        let command = removal_command(engine, &enrollment, &lane.path)?;
        touch(engine, &lane.path);
        let run = run_to_end(engine, command);
        if let Err(e) = &run
            && e.message.contains(REGISTRY_BUSY)
            && lane.path.exists()
        {
            *interrupted = Some(e.clone());
            return Err(Error::new(REGISTRY_BUSY, e.message.clone()));
        }
        run?;
    }
    if lane.path.symlink_metadata().is_ok() {
        return Err(Error::new(
            "checkout_present",
            "the removal reported success, but the checkout is still there",
        ));
    }
    update_survey(engine, |surveyed| surveyed.path != lane.path);
    Ok(Taken::Gone(record))
}

/// What changed in a way that calls the reviewed choice into question.
fn since_survey(surveyed: &Lane, now: &Lane) -> Vec<String> {
    if now.head != surveyed.head {
        return vec!["its HEAD moved since the survey".into()];
    }
    match (&surveyed.standing, &now.standing) {
        (_, Standing::Kept { reasons }) => reasons.clone(),
        (Standing::Unmerged, Standing::Unmerged) => {
            let offered = |lane: &Lane| lane.build_output.as_ref().map(|o| o.resources.clone());
            if now.uncommitted != surveyed.uncommitted {
                vec!["its uncommitted changes differ from the survey".into()]
            } else if offered(now) != offered(surveyed) {
                vec!["its build output was used or changed since the survey".into()]
            } else {
                vec![]
            }
        }
        (Standing::Unmerged, _) => vec!["it was merged since the survey".into()],
        (_, Standing::Unmerged) => vec!["it is no longer proven merged".into()],
        (Standing::Ready { .. }, Standing::Recent) => vec!["it was used since the survey".into()],
        _ => now.ignored.unseen(&surveyed.ignored).into_iter().collect(),
    }
}

/// Clears the offered directories, and tells what a busy registry left behind.
fn reclaim(
    engine: &Engine,
    path: &Path,
    resources: &[String],
    interrupted: &mut Option<Error>,
) -> Result<Taken> {
    let id = git::identity(&git::discover(path)?.git_dir, false)?
        .ok_or_else(|| Error::new("unregistered", "the lane is no longer registered"))?;
    let mut directories = engine.owned_directories(&id)?;
    directories.retain(|resource, _| resources.contains(resource));
    let cleared = clear(engine, path, resources);
    if let Err(e) = &cleared
        && e.code == REGISTRY_BUSY
    {
        let (gone, left): (Vec<_>, Vec<_>) = directories
            .values()
            .partition(|directory| !path.join(directory).exists());
        if left.is_empty() {
            return Ok(Taken::Reclaimed { released: false });
        }
        if !gone.is_empty() {
            let message = format!("only part of its build output is gone: {}", e.message);
            *interrupted = Some(Error::new(REGISTRY_BUSY, message));
        }
    }
    cleared
}

/// Clears the named directories through a new clean plan of the lane.
fn clear(engine: &Engine, path: &Path, resources: &[String]) -> Result<Taken> {
    let selectors = Selectors {
        only: resources.to_vec(),
        retain: vec![],
    };
    let plan = engine.plan(&path.to_string_lossy(), Operation::Clean, selectors)?;
    let excluded = plan
        .exclusions
        .iter()
        .filter(|exclusion| resources.contains(&exclusion.id))
        .map(|exclusion| format!("{}: {}", exclusion.id, exclusion.reason));
    let reasons: Vec<String> = plan.blockers.iter().cloned().chain(excluded).collect();
    if !reasons.is_empty() {
        return Ok(Taken::Kept(reasons));
    }
    touch(engine, path);
    if let Some(failure) = engine.apply(&plan)?.failure {
        return Err(failure);
    }
    Ok(Taken::Reclaimed { released: true })
}

/// Cleans what the lane owns, then returns what still forbids its removal.
fn clean_lane(engine: &Engine, path: &Path) -> Result<Vec<String>> {
    match engine.workspace(&path.to_string_lossy()) {
        Ok(workspace) => {
            let plan = engine.plan(&workspace.id, Operation::Clean, Selectors::default())?;
            if !plan.blockers.is_empty() {
                return Ok(plan.blockers);
            }
            if !plan.steps.is_empty() {
                touch(engine, path);
            }
            if let Some(failure) = engine.apply(&plan)?.failure {
                return Err(failure);
            }
        }
        Err(e) if e.code == "unregistered" => {}
        Err(e) => return Err(e),
    }
    Ok(engine
        .removal_blockers(path)?
        .map(|(_, blockers)| blockers)
        .unwrap_or_default())
}

fn removal_command(engine: &Engine, enrollment: &Enrollment, path: &Path) -> Result<Command> {
    let name = placed_name(enrollment, path)
        .ok_or_else(|| Error::new("not_placed", "the lane is outside the placement directory"))?;
    let [program, arguments @ ..] = &enrollment.remove_command[..] else {
        return Err(Error::new("remove_command", "no removal command is set"));
    };
    // A bare name is looked up on PATH; a path is relative to the primary checkout.
    let mut command = Command::new(if program.contains('/') {
        enrollment.primary_path.join(program)
    } else {
        program.into()
    });
    git::clean_environment(&mut command);
    command
        .args(arguments)
        .arg(name)
        .current_dir(&enrollment.primary_path)
        // Its own TreeTender and Git calls meet this registry and its guard.
        .env("TREETENDER_STATE_DIR", engine.state_dir())
        .env_remove(git::PASSTHROUGH_ENV);
    Ok(command)
}

/// Runs a removal without a time limit, because an interrupted one leaves half a
/// lane. Its output goes to an unlinked file, so a service it leaves running
/// cannot hold the call open through a pipe.
fn run_to_end(engine: &Engine, mut command: Command) -> Result<()> {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    const SHOWN: u64 = 8 * 1024;
    let name = engine
        .state_dir()
        .join(format!(".removal-{}", uuid::Uuid::new_v4()));
    let output = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(&name)?;
    std::fs::remove_file(&name)?;
    let status = command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?)
        .status()
        .map_err(|e| {
            Error::new(
                "removal_failed",
                format!(
                    "cannot run {}: {e}",
                    command.get_program().to_string_lossy()
                ),
            )
        })?;
    if status.success() {
        return Ok(());
    }
    let length = output.metadata()?.len();
    let mut tail = vec![0; length.min(SHOWN) as usize];
    let start = length - tail.len() as u64;
    output.read_exact_at(&mut tail, start)?;
    Err(Error::new(
        "removal_failed",
        format!("{status}\n{}", String::from_utf8_lossy(&tail).trim_end()),
    ))
}

/// Unregisters a removed lane as the Git shim does. Returns what the reader must
/// still do when the record has to stay.
fn release_record(
    engine: &Engine,
    id: &str,
    patience: &mut Patience<impl FnMut()>,
) -> Option<String> {
    let why = match patience.retry(|| engine.auto_unregister_removed(id)) {
        Ok(Removal::Unregistered) => return None,
        Err(e) if e.code == "unregistered" => return None,
        Ok(Removal::Kept(holdings)) => format!(
            "still accounts for {}",
            [holdings.owned_claims, holdings.references]
                .concat()
                .join(", ")
        ),
        Err(e) => format!("could not be released: {}", e.message),
    };
    Some(format!(
        "its record {why}; review `treetender --repo {id} unregister`"
    ))
}

/// Marks a lane right before something changes it, so that a run that is cut
/// off leaves no outdated entry.
fn touch(engine: &Engine, path: &Path) {
    update_survey(engine, |surveyed| {
        surveyed.touched |= surveyed.path == path;
        true
    });
}

/// Edits the saved lanes and drops those that `keep` refuses. Best effort: an
/// outdated entry is only kept when it is chosen again.
fn update_survey(engine: &Engine, mut keep: impl FnMut(&mut Lane) -> bool) {
    if let Ok(mut survey) = read(engine) {
        for repository in &mut survey.repositories {
            repository.lanes.retain_mut(&mut keep);
        }
        let _ = save(engine, &survey);
    }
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

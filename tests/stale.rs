use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

const OWNED_TARGET: &str = "version = 1\n[[resources]]\nid = 'cargo-target'\nkind = 'file'\n[resources.adapter]\ntype = 'directory'\npath = 'target'\n";

/// The Git below any installed TreeTender shim, which would reach the real registry.
fn real_git() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("git"))
        .find(|git| {
            git.canonicalize()
                .is_ok_and(|real| real.file_name().is_some_and(|name| name != "treetender"))
        })
        .unwrap()
}

fn isolated(program: &Path) -> Command {
    let mut command = Command::new(program);
    treetender::git::clean_environment(&mut command);
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("TREETENDER_GIT", real_git());
    for (key, value) in [
        ("GIT_AUTHOR_NAME", "Fixture"),
        ("GIT_AUTHOR_EMAIL", "fixture@example.invalid"),
        ("GIT_COMMITTER_NAME", "Fixture"),
        ("GIT_COMMITTER_EMAIL", "fixture@example.invalid"),
    ] {
        command.env(key, value);
    }
    command
}

fn git(directory: &Path, args: &[&str]) -> String {
    let out = isolated(&real_git())
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn commit(directory: &Path, file: &str, content: &str) {
    fs::write(directory.join(file), content).unwrap();
    git(directory, &["add", file]);
    git(directory, &["commit", "-qm", file]);
}

/// A process that works in a directory until dropped.
struct Occupant(Child);
impl Occupant {
    fn of(directory: &Path) -> Self {
        Self(
            Command::new("sleep")
                .arg("300")
                .current_dir(directory)
                .spawn()
                .unwrap(),
        )
    }
}
impl Drop for Occupant {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        Self {
            state: root.join("state"),
            root,
            _temp: temp,
        }
    }

    /// An enrolled clone of its own bare remote.
    fn repository(&self, name: &str) -> PathBuf {
        let remote = self.root.join(format!("{name}.git"));
        let upstream = self.upstream(name);
        let primary = self.root.join(name);
        git(
            &self.root,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        git(
            &self.root,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                upstream.to_str().unwrap(),
            ],
        );
        git(&upstream, &["switch", "-qC", "main"]);
        commit(&upstream, ".gitignore", ".worktrees/\ntarget/\n");
        commit(&upstream, "shared", "one\ntwo\nthree\n");
        git(&upstream, &["push", "-q", "origin", "main"]);
        git(
            &self.root,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                primary.to_str().unwrap(),
            ],
        );
        self.ok(&primary, &["enroll"]);
        primary
    }

    /// Another clone, so that what lands there reaches the primary only by a fetch.
    fn upstream(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}-upstream"))
    }

    fn lane(&self, primary: &Path, name: &str) -> PathBuf {
        let lane = primary.join(".worktrees").join(name);
        git(
            primary,
            &["worktree", "add", "-q", "-b", name, lane.to_str().unwrap()],
        );
        lane
    }

    /// Lands a lane upstream, then runs `merge` there with the lane's commit.
    fn land(&self, lane: &Path, merge: &[&str]) {
        let primary = lane.ancestors().nth(2).unwrap();
        let name = primary.file_name().unwrap().to_str().unwrap();
        let branch = lane.file_name().unwrap().to_str().unwrap();
        git(
            lane,
            &[
                "push",
                "-qf",
                "origin",
                &format!("HEAD:refs/heads/{branch}"),
            ],
        );
        let upstream = self.upstream(name);
        git(&upstream, &["pull", "-q"]);
        let mut args = merge.to_vec();
        let commit = format!("origin/{branch}");
        args.push(&commit);
        git(&upstream, &args);
        if merge.contains(&"--squash") {
            git(&upstream, &["commit", "-qm", "squashed"]);
        }
        git(&upstream, &["push", "-q", "origin", "main"]);
    }

    /// A lane with one commit that landed upstream, untouched for three days.
    fn finished_lane(&self, primary: &Path, name: &str) -> PathBuf {
        let lane = self.lane(primary, name);
        commit(&lane, name, "work\n");
        self.land(&lane, &["merge", "-q", "--no-ff"]);
        rest(&lane);
        lane
    }

    fn tt(&self, repo: &Path, args: &[&str]) -> Output {
        isolated(Path::new(env!("CARGO_BIN_EXE_treetender")))
            .env_remove("TREETENDER_STATE_DIR")
            .current_dir(&self.root)
            .arg("--state-dir")
            .arg(&self.state)
            .arg("--repo")
            .arg(repo)
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, repo: &Path, args: &[&str]) -> Value {
        let out = self.tt(repo, &[&["--json"], args].concat());
        assert!(
            out.status.success(),
            "treetender {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    }

    fn refresh(&self) -> Value {
        self.ok(&self.root, &["stale", "--refresh"])
    }
}

/// Makes a lane look unused for three days.
fn rest(lane: &Path) {
    let git_dir = PathBuf::from(git(lane, &["rev-parse", "--absolute-git-dir"]));
    let mut written = vec![git_dir.join("HEAD"), git_dir.join("logs/HEAD")];
    if let Ok(entries) = fs::read_dir(lane.join("target")) {
        written.extend(entries.map(|entry| entry.unwrap().path()));
    }
    for path in written {
        fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60))
            .unwrap();
    }
}

fn find<'a>(survey: &'a Value, repository: &str, lane: &str) -> &'a Value {
    survey["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["name"] == repository)
        .flat_map(|r| r["lanes"].as_array().unwrap())
        .find(|l| l["name"] == lane)
        .unwrap_or_else(|| panic!("no {repository}/{lane} in {survey:#}"))
}

fn state<'a>(survey: &'a Value, repository: &str, lane: &str) -> &'a str {
    find(survey, repository, lane)["standing"]["state"]
        .as_str()
        .unwrap()
}

fn reasons(survey: &Value, repository: &str, lane: &str) -> String {
    let standing = &find(survey, repository, lane)["standing"];
    assert_eq!(standing["state"], "kept", "{standing}");
    standing["reasons"].to_string()
}

#[test]
fn a_lane_merged_upstream_and_left_alone_is_ready_with_its_size() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = f.finished_lane(&app, "done");
    fs::create_dir(lane.join("target")).unwrap();
    fs::write(lane.join("target/artifact"), vec![7u8; 3 << 20]).unwrap();

    let survey = f.refresh();
    let done = find(&survey, "app", "done");
    assert_eq!(done["standing"]["state"], "ready");
    assert_eq!(done["branch"], "done");
    assert!(done["bytes"].as_u64().unwrap() >= 3 << 20, "{done}");

    let mut saved = f.ok(&app, &["stale"]);
    // The only part that a running clock changes.
    saved["summary"]["surveyed_seconds_ago"] = survey["summary"]["surveyed_seconds_ago"].clone();
    assert_eq!(saved, survey);
    let listed = f.tt(&app, &["stale", "--list"]);
    let text = String::from_utf8(listed.stdout).unwrap();
    assert!(text.contains("1 ready to remove, 3.0 MiB"), "{text}");
    assert!(text.contains("surveyed"), "{text}");
    let lanes = survey["repositories"][0]["lanes"].as_array().unwrap();
    assert_eq!(lanes.len(), 1, "the primary checkout is never listed");
}

#[test]
fn a_squash_merged_lane_is_ready() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = f.lane(&app, "squashed");
    commit(&lane, "first", "1\n");
    commit(&lane, "second", "2\n");
    f.land(&lane, &["merge", "-q", "--squash"]);
    rest(&lane);
    let survey = f.refresh();
    assert_eq!(
        find(&survey, "app", "squashed")["standing"],
        serde_json::json!({"state":"ready","merged":"same_tree"})
    );
}

#[test]
fn a_cherry_picked_lane_is_ready_after_its_files_changed_again() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = f.lane(&app, "picked");
    commit(&lane, "shared", "one\nTWO\nthree\n");
    commit(&f.upstream("app"), "other", "moves main on\n");
    git(&f.upstream("app"), &["push", "-q", "origin", "main"]);
    f.land(&lane, &["cherry-pick"]);
    commit(&f.upstream("app"), "shared", "one\nrewritten\nthree\n");
    git(&f.upstream("app"), &["push", "-q", "origin", "main"]);
    rest(&lane);
    let survey = f.refresh();
    assert_eq!(
        find(&survey, "app", "picked")["standing"],
        serde_json::json!({"state":"ready","merged":"same_patches"})
    );
}

#[test]
fn a_merged_lane_in_use_is_kept_with_the_reason() {
    let f = Fixture::new();
    let app = f.repository("app");
    let dirty = f.finished_lane(&app, "dirty");
    fs::write(dirty.join("notes"), "unsaved").unwrap();
    git(&app, &["config", "status.showUntrackedFiles", "no"]);
    let busy = f.finished_lane(&app, "busy");
    fs::create_dir(busy.join("target")).unwrap();
    let _occupant = Occupant::of(&busy.join("target"));
    f.finished_lane(&app, "bus");
    let locked = f.finished_lane(&app, "locked");
    git(
        &app,
        &[
            "worktree",
            "lock",
            "--reason",
            "demo",
            locked.to_str().unwrap(),
        ],
    );

    let survey = f.refresh();
    assert!(reasons(&survey, "app", "dirty").contains("1 uncommitted change"));
    assert!(reasons(&survey, "app", "busy").contains("a process is working in it"));
    assert_eq!(state(&survey, "app", "bus"), "ready");
    assert!(reasons(&survey, "app", "locked").contains("locked: demo"));
}

#[test]
fn a_lane_used_or_created_within_two_days_is_recent() {
    let f = Fixture::new();
    let app = f.repository("app");
    let used = f.finished_lane(&app, "used");
    git(&used, &["switch", "-q", "--detach"]);
    git(&used, &["switch", "-q", "used"]);
    f.lane(&app, "new");
    let built = f.finished_lane(&app, "built");
    fs::write(built.join(".treetender.local.toml"), OWNED_TARGET).unwrap();
    f.ok(&built, &["register"]);
    f.ok(&built, &["prepare", "--apply"]);
    rest(&built);
    assert_eq!(state(&f.refresh(), "app", "built"), "ready");
    fs::create_dir(built.join("target/debug")).unwrap();

    let survey = f.refresh();
    for lane in ["used", "new", "built"] {
        assert_eq!(state(&survey, "app", lane), "recent", "{lane}");
    }
}

#[test]
fn a_failed_fetch_keeps_the_lanes_and_spares_other_repositories() {
    let f = Fixture::new();
    let (app, tool, bare) = (
        f.repository("app"),
        f.repository("tool"),
        f.repository("bare"),
    );
    f.finished_lane(&app, "done");
    f.finished_lane(&tool, "done");
    f.finished_lane(&bare, "done");
    assert_eq!(state(&f.refresh(), "app", "done"), "ready");
    fs::rename(f.root.join("app.git"), f.root.join("gone.git")).unwrap();
    git(&bare, &["remote", "set-head", "origin", "--delete"]);

    let survey = f.refresh();
    assert!(reasons(&survey, "app", "done").contains("fetch failed"));
    assert!(reasons(&survey, "bare", "done").contains("git remote set-head origin --auto"));
    assert_eq!(state(&survey, "tool", "done"), "ready");
}

#[test]
fn work_that_is_not_upstream_is_never_ready() {
    let f = Fixture::new();
    let app = f.repository("app");
    let unpushed = f.finished_lane(&app, "unpushed");
    commit(&unpushed, "later", "only here\n");
    rest(&unpushed);

    // `merge=ours` would merge this lane into main without its change.
    let driver = f.lane(&app, "driver");
    commit(&driver, "shared", "one\nTWO\nthree\n");
    rest(&driver);
    commit(&f.upstream("app"), "shared", "one\n2\nthree\n");
    git(&f.upstream("app"), &["pull", "-q", "--rebase"]);
    git(&f.upstream("app"), &["push", "-q", "origin", "main"]);
    fs::write(app.join(".git/info/attributes"), "shared merge=ours\n").unwrap();
    git(&app, &["config", "merge.ours.driver", "true"]);

    // `git cherry` says nothing about the merge commit that holds this change.
    let merge = f.lane(&app, "merge");
    commit(&merge, "picked", "picked\n");
    f.land(&merge, &["cherry-pick"]);
    git(&merge, &["switch", "-qc", "side", "HEAD~1"]);
    commit(&merge, "side-file", "side\n");
    f.land(&merge, &["cherry-pick"]);
    git(&merge, &["switch", "-q", "merge"]);
    git(&merge, &["merge", "-q", "--no-commit", "--no-ff", "side"]);
    commit(&merge, "only-in-the-merge", "unmerged\n");
    rest(&merge);

    let survey = f.refresh();
    for lane in ["unpushed", "driver", "merge"] {
        assert_eq!(state(&survey, "app", lane), "unmerged", "{lane}");
    }
}

#[test]
fn a_merged_lane_whose_removal_would_lose_something_is_kept() {
    let f = Fixture::new();
    let app = f.repository("app");
    let outer = f.finished_lane(&app, "outer");
    let inner = outer.join(".worktrees/inner");
    git(
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "inner",
            inner.to_str().unwrap(),
        ],
    );
    fs::write(inner.join("notes"), "unsaved").unwrap();

    let paused = f.finished_lane(&app, "paused");
    let out = isolated(&real_git())
        .env("GIT_SEQUENCE_EDITOR", "echo break >")
        .arg("-C")
        .arg(&paused)
        .args(["rebase", "-q", "-i", "HEAD~1"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    rest(&paused);

    let detached = f.lane(&app, "detached");
    git(&detached, &["switch", "-q", "--detach"]);
    commit(&detached, "loose", "work\n");
    f.land(&detached, &["merge", "-q", "--squash"]);
    git(&app, &["update-ref", "-d", "refs/remotes/origin/detached"]);
    rest(&detached);

    let survey = f.refresh();
    assert!(reasons(&survey, "app", "outer").contains("contains another checkout"));
    assert!(reasons(&survey, "app", "paused").contains("a rebase is in progress"));
    assert!(reasons(&survey, "app", "detached").contains("on no branch"));
}

#[test]
fn refresh_changes_no_checkout_branch_claim_or_build_output() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = f.finished_lane(&app, "done");
    fs::write(lane.join(".treetender.local.toml"), OWNED_TARGET).unwrap();
    f.ok(&lane, &["register"]);
    f.ok(&lane, &["prepare", "--apply"]);
    fs::write(lane.join("target/artifact"), "built").unwrap();
    rest(&lane);
    fs::write(lane.join("target/artifact"), "built").unwrap();
    let observe = || {
        (
            git(&app, &["worktree", "list", "--porcelain"]),
            git(&app, &["for-each-ref", "refs/heads", "refs/tags"]),
            git(&lane, &["status", "--porcelain", "--ignored"]),
            fs::read_to_string(lane.join("target/artifact")).unwrap(),
            f.ok(&lane, &["status"]),
        )
    };
    let before = observe();
    f.refresh();
    assert_eq!(observe(), before);
}

#[test]
fn the_survey_is_private_and_its_absence_names_the_command() {
    let f = Fixture::new();
    f.repository("app");
    let missing = f.tt(&f.root, &["stale"]);
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("treetender stale --refresh"),
        "{missing:?}"
    );
    f.refresh();
    let mode = fs::metadata(f.state.join("stale.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}
/// A command that runs while the test acts. It is stopped when dropped.
struct Running {
    child: Child,
    printed: PathBuf,
    complained: PathBuf,
}

impl Running {
    fn start(f: &Fixture, args: &[&str]) -> Self {
        let printed = f.root.join("printed");
        let complained = f.root.join("complained");
        let child = isolated(Path::new(env!("CARGO_BIN_EXE_treetender")))
            .current_dir(&f.root)
            .arg("--state-dir")
            .arg(&f.state)
            .args(args)
            .stdout(fs::File::create(&printed).unwrap())
            .stderr(fs::File::create(&complained).unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            printed,
            complained,
        }
    }

    /// Kills it with the signal that a shell sends when its time is up and no
    /// program can handle, then waits until it is gone.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// The progress kinds it wrote so far, then the code of its error if any.
    fn progress(&self) -> Vec<String> {
        progress(&fs::read(&self.complained).unwrap())
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.printed).unwrap()
    }

    /// Until `done`, or until the command ends.
    fn wait_until(&mut self, done: impl Fn(&str) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !done(&self.text()) && self.child.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "{}", self.text());
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Lets go of the registry once the command says that it waits. Returns its
    /// success and its output.
    fn finish_after_waiting(mut self, registry: fs::File) -> (bool, String) {
        self.wait_until(|text| text.contains("another session holds the registry"));
        drop(registry);
        (self.child.wait().unwrap().success(), self.text())
    }
}

/// What each stderr line says. Every line must be one JSON object.
fn progress(stderr: &[u8]) -> Vec<String> {
    let text = String::from_utf8(stderr.to_vec()).unwrap();
    text.lines()
        .map(|line| {
            let line: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
            assert_eq!(line["version"], 1, "{line}");
            line["progress"]
                .as_str()
                .or(line["error"]["code"].as_str())
                .unwrap_or_else(|| panic!("{line}"))
                .to_owned()
        })
        .collect()
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Takes the registry as another session would, until the file is dropped.
fn hold_registry(f: &Fixture) -> fs::File {
    let registry = fs::File::open(f.state.join("registry.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&registry).unwrap();
    registry
}

/// Shell that reports `started` and goes on when the test writes `go`. It ends
/// with its own script, so a failed test leaves nothing running.
fn gate(f: &Fixture) -> String {
    format!(
        "touch '{0}/started'\nwhile [ ! -e '{0}/go' ] && [ -e \"$0\" ]; do sleep 0.05; done\n",
        f.root.display()
    )
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_busy_registry_delays_a_refresh_and_hides_no_lane() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = f.finished_lane(&app, "done");
    f.ok(&lane, &["register"]);
    rest(&lane);

    // Busy from the start, when the refresh reads the enrollments.
    let registry = hold_registry(&f);
    let refresh = Running::start(&f, &["stale", "--refresh"]);
    let (success, text) = refresh.finish_after_waiting(registry);
    assert!(success, "{text}");
    assert_eq!(state(&f.ok(&app, &["stale"]), "app", "done"), "ready");

    // Busy from the fetch on, when the refresh judges the lane.
    let upload = f.root.join("upload-pack");
    script(
        &upload,
        &format!(
            "{}exec '{}' upload-pack \"$@\"",
            gate(&f),
            real_git().display()
        ),
    );
    git(
        &app,
        &[
            "config",
            "remote.origin.uploadpack",
            upload.to_str().unwrap(),
        ],
    );
    let mut refresh = Running::start(&f, &["stale", "--refresh"]);
    refresh.wait_until(|_| f.root.join("started").exists());
    let registry = hold_registry(&f);
    fs::write(f.root.join("go"), "").unwrap();
    let (success, text) = refresh.finish_after_waiting(registry);
    assert!(success, "{text}");
    assert!(
        text.contains("another session holds the registry"),
        "{text}"
    );
    assert_eq!(state(&f.ok(&app, &["stale"]), "app", "done"), "ready");
}

impl Fixture {
    /// Removes what the list proposes, as an agent that reviewed it would.
    fn apply(&self, args: &[&str]) -> (bool, Value) {
        let survey = self.ok(&self.root, &["stale"]);
        let fingerprint = survey["fingerprint"].as_str().unwrap().to_owned();
        let mut all = vec!["--json", "stale", "--apply", "--expect-fingerprint"];
        all.push(&fingerprint);
        all.extend(args);
        let out = self.tt(&self.root, &all);
        assert!(!out.stdout.is_empty(), "{out:?}");
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(envelope["ok"], out.status.success());
        (out.status.success(), envelope["result"].clone())
    }

    /// Enrolls a removal command that records each call in `removals`.
    fn removal_command(&self, primary: &Path, body: &str) {
        fs::create_dir_all(primary.join("bin")).unwrap();
        let script = primary.join("bin/remove-lane");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$PWD|$*\" >> '{}'\nfor last; do :; done\nlane=\".worktrees/$last\"\ntt='{}'\n{body}\n",
                self.root.join("removals").display(),
                env!("CARGO_BIN_EXE_treetender"),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        self.ok(
            primary,
            &[
                "enroll",
                "--remove-command",
                "bin/remove-lane",
                "--",
                "--yes",
            ],
        );
    }

    fn removals(&self) -> String {
        fs::read_to_string(self.root.join("removals")).unwrap_or_default()
    }
}

fn result<'a>(report: &'a Value, lane: &str) -> &'a Value {
    report["lanes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["lane"] == lane)
        .unwrap_or_else(|| panic!("no {lane} in {report:#}"))
}

fn branches(primary: &Path) -> String {
    git(primary, &["branch", "--format=%(refname:short)"])
}

#[test]
fn apply_removes_the_ready_lanes_except_those_kept_and_leaves_branches() {
    let f = Fixture::new();
    let (app, tool) = (f.repository("app"), f.repository("tool"));
    let owning = f.finished_lane(&app, "owning");
    fs::write(owning.join(".treetender.local.toml"), OWNED_TARGET).unwrap();
    f.ok(&owning, &["register"]);
    f.ok(&owning, &["prepare", "--apply"]);
    rest(&owning);
    let spared = f.finished_lane(&app, "spared");
    let other = f.finished_lane(&tool, "other");
    let recent = f.lane(&tool, "recent");
    let bytes = |survey: &Value, repository: &str, lane: &str| {
        find(survey, repository, lane)["bytes"].as_u64().unwrap()
    };
    let survey = f.refresh();
    let expected = bytes(&survey, "app", "owning") + bytes(&survey, "tool", "other");

    let (success, report) = f.apply(&["--keep", "app/spared"]);
    assert!(success, "{report:#}");
    assert!(!owning.exists() && !other.exists());
    assert!(spared.exists() && recent.exists());
    assert!(branches(&app).contains("owning"));
    assert!(branches(&tool).contains("other"));
    assert_eq!(report["gained_surveyed_bytes"], expected);
    assert_eq!(
        result(&report, "app/owning")["notes"],
        serde_json::json!([])
    );
    let registered = f.ok(&app, &["list"]).to_string();
    assert!(!registered.contains("owning"), "{registered}");

    let left = f.ok(&app, &["stale"]).to_string();
    assert!(
        !left.contains("owning") && left.contains("spared"),
        "{left}"
    );
}

#[test]
fn a_lane_that_changed_after_the_survey_is_kept_and_the_others_are_removed() {
    let f = Fixture::new();
    let app = f.repository("app");
    let dirty = f.finished_lane(&app, "dirty");
    let moved = f.finished_lane(&app, "moved");
    let reset = f.finished_lane(&app, "reset");
    let used = f.finished_lane(&app, "used");
    let busy = f.finished_lane(&app, "busy");
    let same = f.finished_lane(&app, "same");
    f.refresh();
    fs::write(dirty.join("notes"), "unsaved").unwrap();
    commit(&moved, "more", "work\n");
    rest(&moved);
    git(&reset, &["reset", "-q", "--hard", "HEAD~1"]);
    rest(&reset);
    git(&used, &["switch", "-q", "--detach"]);
    let _occupant = Occupant::of(&busy);

    let (success, report) = f.apply(&[]);
    assert!(success, "{report:#}");
    for (lane, path, reason) in [
        ("app/dirty", &dirty, "1 uncommitted change"),
        ("app/moved", &moved, "its HEAD moved since the survey"),
        ("app/reset", &reset, "its HEAD moved since the survey"),
        ("app/used", &used, "it was used since the survey"),
        ("app/busy", &busy, "a process is working in it"),
    ] {
        assert_eq!(result(&report, lane)["outcome"], "kept", "{lane}");
        assert_eq!(result(&report, lane)["reasons"][0], reason, "{lane}");
        assert!(path.exists(), "{lane}");
    }
    assert_eq!(result(&report, "app/same")["outcome"], "removed");
    assert!(!same.exists());
}

#[test]
fn the_removal_command_runs_once_and_may_call_treetender() {
    let f = Fixture::new();
    let app = f.repository("app");
    f.removal_command(
        &app,
        r#"if read -r line; then echo "stdin is open"; exit 1; fi
fingerprint=$("$tt" --repo "$lane" --json plan clean | sed 's/.*"fingerprint":"\([0-9a-f]*\)".*/\1/')
"$tt" --repo "$lane" clean --apply --expect-fingerprint "$fingerprint" || exit 1
"$TREETENDER_GIT" worktree remove "$lane""#,
    );
    let lane = f.finished_lane(&app, "done");
    fs::write(lane.join(".treetender.local.toml"), OWNED_TARGET).unwrap();
    f.ok(&lane, &["register"]);
    f.ok(&lane, &["prepare", "--apply"]);
    rest(&lane);
    let outside = f.root.join("outside");
    git(
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "outside",
            outside.to_str().unwrap(),
        ],
    );
    rest(&outside);

    let survey = f.refresh();
    assert!(
        reasons(&survey, "app", outside.to_str().unwrap()).contains("outside .worktrees"),
        "{survey:#}"
    );
    let (success, report) = f.apply(&[]);
    assert!(success, "{report:#}");
    assert!(!lane.exists());
    assert!(outside.exists());
    assert!(branches(&app).contains("done"));
    assert_eq!(f.removals(), format!("{}|--yes done\n", app.display()));
    assert!(!f.ok(&app, &["list"]).to_string().contains("done"));
}

#[test]
fn a_failed_removal_is_shown_with_its_output_and_the_rest_continue() {
    let f = Fixture::new();
    let app = f.repository("app");
    f.removal_command(
        &app,
        r#"case "$last" in
breaks) echo "database is in use"; echo "stopped" >&2; exit 3;;
pretends) exit 0;;
esac
"$TREETENDER_GIT" worktree remove "$lane""#,
    );
    let breaks = f.finished_lane(&app, "breaks");
    let pretends = f.finished_lane(&app, "pretends");
    let works = f.finished_lane(&app, "works");
    let survey = f.refresh();
    let fingerprint = f.ok(&app, &["stale"])["fingerprint"].clone();
    assert_eq!(survey["fingerprint"], fingerprint);

    let out = f.tt(
        &app,
        &[
            "stale",
            "--apply",
            "--expect-fingerprint",
            fingerprint.as_str().unwrap(),
        ],
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("database is in use"), "{text}");
    assert!(text.contains("stopped"), "{text}");
    assert!(text.contains("the checkout is still there"), "{text}");
    assert!(text.contains("1 removed, 0 kept, 2 failed"), "{text}");
    assert!(breaks.exists() && pretends.exists() && !works.exists());
    assert_eq!(f.removals().lines().count(), 3);
}

#[test]
fn apply_needs_the_reviewed_list_and_refuses_kept_and_unmerged_lanes() {
    let f = Fixture::new();
    let app = f.repository("app");
    let ready = f.finished_lane(&app, "ready");
    let recent = f.lane(&app, "recent");
    let unmerged = f.lane(&app, "unmerged");
    commit(&unmerged, "only-here", "work\n");
    let dirty = f.finished_lane(&app, "dirty");
    fs::write(dirty.join("notes"), "unsaved").unwrap();
    let survey = f.refresh();
    let fingerprint = survey["fingerprint"].as_str().unwrap();
    let refused = |args: &[&str]| {
        let out = f.tt(&app, &[&["--json", "stale", "--apply"], args].concat());
        assert!(!out.status.success(), "{args:?}");
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        let message = error["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("`treetender stale --"),
            "no next command: {message}"
        );
        error["error"]["code"].as_str().unwrap().to_owned()
    };
    assert_eq!(refused(&[]), "review_required");
    assert_eq!(refused(&["--expect-fingerprint", "other"]), "stale_plan");
    for (flag, lane, code) in [
        ("--only", "app/dirty", "lane_kept"),
        ("--only", "app/unmerged", "lane_kept"),
        ("--only", "app/missing", "unknown_lane"),
        ("--keep", "app/missing", "unknown_lane"),
    ] {
        let args = ["--expect-fingerprint", fingerprint, flag, lane];
        assert_eq!(refused(&args), code, "{lane}");
    }
    for lane in [&ready, &recent, &unmerged, &dirty] {
        assert!(lane.exists());
    }

    let (success, report) = f.apply(&["--only", "app/recent"]);
    assert!(success, "{report:#}");
    assert!(!recent.exists() && ready.exists());
}

#[test]
fn a_lane_treetender_cannot_clean_is_kept_whole() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = f.finished_lane(&app, "edited");
    fs::write(
        lane.join(".treetender.local.toml"),
        "version = 1\n[[resources]]\nid = 'copy'\nkind = 'file'\n[resources.adapter]\ntype = 'file'\nsource = 'shared'\ndestination = '.env.local'\nmode = 'copy'\n",
    )
    .unwrap();
    f.ok(&lane, &["register"]);
    f.ok(&lane, &["prepare", "--apply"]);
    fs::write(lane.join(".env.local"), "my own value").unwrap();
    rest(&lane);
    let survey = f.refresh();
    assert_eq!(state(&survey, "app", "edited"), "ready");

    let (success, report) = f.apply(&[]);
    assert!(success, "{report:#}");
    assert_eq!(result(&report, "app/edited")["outcome"], "kept");
    assert_eq!(
        fs::read_to_string(lane.join(".env.local")).unwrap(),
        "my own value"
    );
    assert_eq!(
        f.ok(&app, &["stale"])["repositories"],
        survey["repositories"],
        "nothing was changed, so nothing is unknown"
    );
}

#[test]
fn enrolling_again_keeps_the_settings_it_does_not_name() {
    let f = Fixture::new();
    let app = f.repository("app");
    f.removal_command(&app, "exit 0");
    let extra = f.root.join("extra");
    fs::create_dir(&extra).unwrap();
    f.ok(
        &app,
        &[
            "enroll",
            "--placement-dir",
            "lanes",
            "--allow-root",
            extra.to_str().unwrap(),
        ],
    );
    let enrolled = f.ok(&app, &["enroll"]);
    let settings = |enrollment: &Value| {
        (
            enrollment["placement_dir"].clone(),
            enrollment["allowed_roots"].clone(),
            enrollment["remove_command"].clone(),
        )
    };
    assert_eq!(
        settings(&enrolled),
        (
            "lanes".into(),
            serde_json::json!([extra]),
            serde_json::json!(["bin/remove-lane", "--yes"])
        )
    );

    let moved = f.root.join("moved");
    fs::rename(&app, &moved).unwrap();
    assert_eq!(settings(&f.ok(&moved, &["enroll"])), settings(&enrolled));

    f.ok(&moved, &["unenroll"]);
    let fresh = f.ok(&moved, &["enroll"]);
    assert_eq!(
        settings(&fresh),
        (".worktrees".into(), Value::Null, Value::Null)
    );
    let refused = f.tt(&moved, &["enroll", "--remove-command", "bin/missing"]);
    assert!(!refused.status.success());
}
/// Applies the list while another session takes the registry during the first
/// lane's removal command.
fn apply_against_a_busy_registry(f: &Fixture) -> (bool, String) {
    let survey = f.refresh();
    let fingerprint = survey["fingerprint"].as_str().unwrap();
    let args = ["stale", "--apply", "--expect-fingerprint", fingerprint];
    let mut apply = Running::start(f, &args);
    apply.wait_until(|_| f.root.join("started").exists());
    let registry = hold_registry(f);
    fs::write(f.root.join("go"), "").unwrap();
    apply.finish_after_waiting(registry)
}

#[test]
fn a_busy_registry_delays_the_record_of_a_removed_lane() {
    let f = Fixture::new();
    let app = f.repository("app");
    let remove = format!("{}\"$TREETENDER_GIT\" worktree remove \"$lane\"", gate(&f));
    f.removal_command(&app, &remove);
    let lane = f.finished_lane(&app, "done");
    f.ok(&lane, &["register"]);
    rest(&lane);

    let (success, text) = apply_against_a_busy_registry(&f);
    assert!(success, "{text}");
    assert!(
        text.contains("another session holds the registry"),
        "{text}"
    );
    assert!(text.contains("1 removed, 0 kept, 0 failed"), "{text}");
    assert!(!text.contains("its record"), "{text}");
    assert!(!lane.exists());
    assert!(!f.ok(&app, &["list"]).to_string().contains("done"));
}

#[test]
fn a_busy_registry_delays_the_next_lane_instead_of_failing_it() {
    let f = Fixture::new();
    let (app, tool) = (f.repository("app"), f.repository("tool"));
    f.removal_command(&app, &format!("{}exit 1", gate(&f)));
    f.finished_lane(&app, "breaks");
    let next = f.finished_lane(&tool, "next");

    let (success, text) = apply_against_a_busy_registry(&f);
    assert!(!success, "the first lane failed for its own reason: {text}");
    assert!(
        text.contains("another session holds the registry"),
        "{text}"
    );
    assert!(text.contains("1 removed, 0 kept, 1 failed"), "{text}");
    assert!(!next.exists());
}

#[test]
fn a_removal_command_that_met_a_busy_registry_runs_again() {
    let f = Fixture::new();
    let app = f.repository("app");
    f.removal_command(
        &app,
        r#"tried="${0%/*}/../../tried-$last"
if [ ! -e "$tried" ]; then
  touch "$tried"
  [ "$last" = half ] && touch "$lane/left-behind"
  echo "TreeTender: registry_busy: another operation holds the registry" >&2
  exit 1
fi
"$TREETENDER_GIT" worktree remove "$lane""#,
    );
    let again = f.finished_lane(&app, "again");
    let half = f.finished_lane(&app, "half");
    f.refresh();

    let (success, report) = f.apply(&[]);
    assert!(!success, "{report:#}");
    assert_eq!(result(&report, "app/again")["outcome"], "removed");
    assert!(!again.exists());
    let failure = result(&report, "app/half")["error"]["message"]
        .as_str()
        .unwrap();
    assert!(failure.contains("registry_busy"), "{failure}");
    assert!(
        failure.contains("not run again: 1 uncommitted change"),
        "{failure}"
    );
    assert!(half.join("left-behind").exists());
    assert_eq!(f.removals().matches("again").count(), 2);
    assert_eq!(f.removals().matches("half").count(), 1);
}

/// What a terminal shows after this output, as far as ratatui's output needs it.
fn render(output: &str) -> String {
    let mut lines: Vec<Vec<char>> = vec![vec![]];
    let (mut row, mut column) = (0, 0);
    let mut rest = output.chars();
    while let Some(c) = rest.next() {
        match c {
            '\x1b' => {
                let mut parameters = String::new();
                let last = loop {
                    match rest.next() {
                        Some('[') => {}
                        Some(c) if c.is_ascii_alphabetic() => break c,
                        Some(c) => parameters.push(c),
                        None => break ' ',
                    }
                };
                match last {
                    'H' => {
                        let mut at = parameters.split(';').map(|n| n.parse().unwrap_or(1));
                        row = at.next().unwrap_or(1) - 1;
                        column = at.next().unwrap_or(1) - 1;
                    }
                    'J' | 'l' if last == 'J' || parameters == "?1049" => {
                        lines = vec![vec![]];
                        (row, column) = (0, 0);
                    }
                    _ => {}
                }
            }
            '\r' => column = 0,
            '\n' => row += 1,
            c => {
                if lines.len() <= row {
                    lines.resize(row + 1, vec![]);
                }
                if lines[row].len() <= column {
                    lines[row].resize(column + 1, ' ');
                }
                lines[row][column] = c;
                column += 1;
            }
        }
    }
    let lines: Vec<String> = lines.iter().map(|line| line.iter().collect()).collect();
    lines.join("\n")
}

/// The real command in a pseudo-terminal.
struct Session {
    child: Child,
    keyboard: fs::File,
    screen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl Session {
    fn start(f: &Fixture, args: &[&str]) -> Self {
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;
        let (mut controller, mut terminal) = (0, 0);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: every pointer is valid or null, and both descriptors are owned below.
        let (controller, terminal) = unsafe {
            let opened = libc::openpty(
                &mut controller,
                &mut terminal,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::from_mut(&mut size),
            );
            assert_eq!(opened, 0);
            // A child that inherits the controller keeps its own terminal from hanging up.
            for descriptor in [controller, terminal] {
                assert_eq!(libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            }
            (
                fs::File::from_raw_fd(controller),
                fs::File::from_raw_fd(terminal),
            )
        };
        let mut command = isolated(Path::new(env!("CARGO_BIN_EXE_treetender")));
        command
            .env("TERM", "xterm-256color")
            .current_dir(&f.root)
            .arg("--state-dir")
            .arg(&f.state)
            .args(args)
            .stdin(terminal.try_clone().unwrap())
            .stdout(terminal.try_clone().unwrap())
            .stderr(terminal);
        // SAFETY: both calls are async-signal-safe; they make the pty the child's terminal.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        drop(command);
        let screen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut output, written) = (controller.try_clone().unwrap(), screen.clone());
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = output.read(&mut bytes) {
                // A terminal answers where its cursor is.
                if bytes[..count].windows(4).any(|w| w == b"\x1b[6n") {
                    output.write_all(b"\x1b[1;1R").unwrap();
                }
                written.lock().unwrap().extend(&bytes[..count]);
            }
        });
        Self {
            child,
            keyboard: controller,
            screen,
        }
    }

    fn text(&self) -> String {
        render(&String::from_utf8_lossy(&self.screen.lock().unwrap()))
    }

    fn wait_for(&self, text: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !self.text().contains(text) {
            assert!(
                std::time::Instant::now() < deadline,
                "no {text:?} in {:?}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn press(&mut self, key: &str) {
        use std::io::Write;
        self.keyboard.write_all(key.as_bytes()).unwrap();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_person_unticks_one_lane_and_confirms_the_rest_in_a_terminal() {
    let f = Fixture::new();
    let (app, tool) = (f.repository("app"), f.repository("tool"));
    let spared = f.finished_lane(&app, "spared");
    fs::create_dir(spared.join("target")).unwrap();
    fs::write(spared.join("target/artifact"), vec![7u8; 3 << 20]).unwrap();
    let done = f.finished_lane(&app, "done");
    let other = f.finished_lane(&tool, "other");
    f.refresh();

    let mut quit = Session::start(&f, &["stale"]);
    quit.wait_for("3 ticked");
    quit.press("\r");
    quit.wait_for("Go ahead?");
    quit.press("q");
    quit.wait_for("Nothing changed.");
    assert!(quit.child.wait().unwrap().success());
    assert!(spared.exists() && done.exists() && other.exists());

    let mut session = Session::start(&f, &["stale"]);
    session.wait_for("3 ticked");
    session.press(" ");
    session.wait_for("[ ]");
    session.press("\r");
    session.wait_for("Go ahead?");
    session.press("y");
    session.wait_for("by surveyed size");
    assert!(session.child.wait().unwrap().success());
    let text = session.text();
    assert!(text.contains("Removing app/done"), "{text}");
    assert!(
        text.contains("2 removed, 0 kept, 0 failed · gained"),
        "{text}"
    );
    assert!(spared.exists() && !done.exists() && !other.exists());
    assert!(branches(&app).contains("done") && branches(&tool).contains("other"));
}

/// An unmerged lane with an owned target directory, uncommitted work and no recent use.
fn idle_lane(f: &Fixture, primary: &Path, name: &str) -> PathBuf {
    let lane = f.lane(primary, name);
    commit(&lane, "only-here", "work\n");
    fs::write(lane.join(".treetender.local.toml"), OWNED_TARGET).unwrap();
    f.ok(&lane, &["register"]);
    f.ok(&lane, &["prepare", "--apply"]);
    fs::write(lane.join("target/artifact"), vec![7u8; 2 << 20]).unwrap();
    fs::write(lane.join("notes"), "unsaved").unwrap();
    rest(&lane);
    lane
}

#[test]
fn a_quiet_unmerged_lane_gives_back_its_build_output_and_keeps_its_checkout() {
    let f = Fixture::new();
    let app = f.repository("app");
    let idle = idle_lane(&f, &app, "idle");
    let other = idle_lane(&f, &app, "other");
    let unowned = f.lane(&app, "unowned");
    commit(&unowned, "only-here-too", "work\n");
    fs::create_dir(unowned.join("target")).unwrap();
    fs::write(unowned.join("target/artifact"), "mine").unwrap();
    rest(&unowned);
    let survey = f.refresh();
    let offered = &find(&survey, "app", "idle")["build_output"];
    assert_eq!(offered["resources"], serde_json::json!(["cargo-target"]));
    assert!(offered["bytes"].as_u64().unwrap() >= 2 << 20, "{offered}");
    assert_eq!(find(&survey, "app", "unowned")["build_output"], Value::Null);
    let before = (
        git(&idle, &["rev-parse", "HEAD"]),
        git(&idle, &["status", "--porcelain"]),
    );

    let (success, report) = f.apply(&[]);
    assert!(success, "{report:#}");
    assert_eq!(report["lanes"], serde_json::json!([]), "needs a choice");

    let mut session = Session::start(&f, &["stale"]);
    session.wait_for("0 ticked");
    session.press(" ");
    session.wait_for("1 ticked, 2.0 MiB");
    session.press("\r");
    session.wait_for("Go ahead?");
    session.press("y");
    session.wait_for("by surveyed size");
    assert!(session.child.wait().unwrap().success());
    let text = session.text();
    assert!(text.contains("Clearing build output of app/idle"), "{text}");
    assert!(text.contains("1 cleared, 0 kept, 0 failed"), "{text}");

    assert!(!idle.join("target").exists());
    assert_eq!(fs::read_to_string(idle.join("notes")).unwrap(), "unsaved");
    let after = (
        git(&idle, &["rev-parse", "HEAD"]),
        git(&idle, &["status", "--porcelain"]),
    );
    assert_eq!(before, after);
    assert!(other.join("target/artifact").exists());
    let left = f.ok(&app, &["stale"]);
    assert_eq!(find(&left, "app", "idle")["build_output"], Value::Null);
}

#[test]
fn build_output_in_use_is_not_offered_and_not_cleared() {
    let f = Fixture::new();
    let app = f.repository("app");
    let offers = |survey: &Value, lane: &str| !find(survey, "app", lane)["build_output"].is_null();
    let busy = idle_lane(&f, &app, "busy");
    let built = idle_lane(&f, &app, "built");
    let edited = idle_lane(&f, &app, "edited");
    let survey = f.refresh();
    for lane in ["busy", "built", "edited"] {
        assert!(offers(&survey, lane), "{lane}");
    }
    let _occupant = Occupant::of(&busy.join("target"));
    fs::write(built.join("target/new"), "fresh").unwrap();
    fs::write(edited.join("more-notes"), "unsaved").unwrap();

    let (success, report) = f.apply(&[
        "--only",
        "app/busy",
        "--only",
        "app/built",
        "--only",
        "app/edited",
    ]);
    assert!(success, "{report:#}");
    for (lane, path) in [
        ("app/busy", &busy),
        ("app/built", &built),
        ("app/edited", &edited),
    ] {
        assert_eq!(result(&report, lane)["outcome"], "kept", "{lane}");
        assert!(path.join("target/artifact").exists(), "{lane}");
    }
    let survey = f.refresh();
    assert!(!offers(&survey, "busy") && !offers(&survey, "built"));
}

#[test]
fn build_output_now_declared_as_borrowed_is_kept() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = idle_lane(&f, &app, "open");
    let borrowed = OWNED_TARGET.replace("kind = 'file'", "kind = 'file'\nownership = 'borrowed'");
    fs::write(lane.join(".treetender.local.toml"), borrowed).unwrap();
    f.refresh();

    let (success, report) = f.apply(&["--only", "app/open"]);
    assert!(success, "{report:#}");
    assert_eq!(result(&report, "app/open")["outcome"], "kept", "{report:#}");
    assert!(lane.join("target/artifact").exists());
}

#[test]
fn a_registry_that_turns_busy_while_clearing_still_ends_in_a_released_claim() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = idle_lane(&f, &app, "idle");
    // Enough files that the registry can be taken while they are deleted.
    fs::create_dir(lane.join("target/deps")).unwrap();
    for n in 0..4000 {
        fs::write(lane.join(format!("target/deps/{n}")), "").unwrap();
    }
    rest(&lane);
    let survey = f.refresh();
    let fingerprint = survey["fingerprint"].as_str().unwrap();
    let target = lane.join("target");
    let mut apply = Running::start(
        &f,
        &[
            "stale",
            "--apply",
            "--expect-fingerprint",
            fingerprint,
            "--only",
            "app/idle",
        ],
    );
    apply.wait_until(|_| !target.exists());
    let (success, text) = apply.finish_after_waiting(hold_registry(&f));
    assert!(success, "{text}");
    assert!(text.contains("1 cleared, 0 kept, 0 failed"), "{text}");
    let plan = f.ok(&lane, &["plan", "clean"]);
    assert_eq!(
        plan["steps"],
        serde_json::json!([]),
        "a claim is left: {plan:#}"
    );
    assert!(lane.join("notes").exists());
}

/// Ignores `patterns` in every checkout of the repository, without a commit.
fn ignore(primary: &Path, patterns: &str) {
    let exclude = primary.join(".git/info/exclude");
    let before = fs::read_to_string(&exclude).unwrap_or_default();
    fs::write(&exclude, format!("{before}\n{patterns}\n")).unwrap();
}

#[test]
fn ignored_files_are_named_without_what_is_owned_managed_or_linked() {
    let f = Fixture::new();
    let app = f.repository("app");
    ignore(&app, ".env\nreports/\nlinked\ncaf*");
    let lane = f.lane(&app, "done");
    commit(&lane, "done", "work\n");
    f.land(&lane, &["merge", "-q", "--no-ff"]);
    let copy = "[[resources]]\nid = 'copy'\nkind = 'file'\n[resources.adapter]\ntype = 'file'\nsource = 'shared'\ndestination = 'generated/copy'\n";
    fs::write(
        lane.join(".treetender.local.toml"),
        format!("{OWNED_TARGET}\n{copy}"),
    )
    .unwrap();
    f.ok(&lane, &["register"]);
    f.ok(&lane, &["prepare", "--apply"]);
    assert!(lane.join("generated/copy").exists());
    fs::write(lane.join("target/artifact"), "built").unwrap();
    fs::write(lane.join(".env"), "SECRET=1").unwrap();
    fs::write(lane.join("café \"1\""), "").unwrap();
    fs::create_dir(lane.join("reports")).unwrap();
    fs::write(lane.join("reports/one"), "").unwrap();
    fs::write(lane.join("reports/two"), "").unwrap();
    std::os::unix::fs::symlink(&app, lane.join("linked")).unwrap();
    rest(&lane);
    let dirty = f.finished_lane(&app, "dirty");
    fs::write(dirty.join(".env"), "SECRET=1").unwrap();
    fs::write(dirty.join("notes"), "unsaved").unwrap();

    let survey = f.refresh();
    assert_eq!(state(&survey, "app", "done"), "ready");
    assert_eq!(
        find(&survey, "app", "done")["ignored"],
        serde_json::json!({"names": [".env", "café \"1\"", "reports/"], "omitted": 0})
    );
    assert_eq!(
        reasons(&survey, "app", "dirty"),
        r#"["1 uncommitted change"]"#
    );
    assert_eq!(find(&survey, "app", "dirty")["ignored"], Value::Null);
    let list = f.tt(&app, &["stale", "--list"]);
    let text = String::from_utf8(list.stdout).unwrap();
    assert!(text.contains("3 ignored paths"), "{text}");

    let (success, report) = f.apply(&[]);
    assert!(success, "{report:#}");
    assert!(!lane.exists());
}

#[test]
fn an_ignored_file_that_nobody_reviewed_keeps_its_lane() {
    let f = Fixture::new();
    let app = f.repository("app");
    ignore(&app, "*.env");
    let gained = f.finished_lane(&app, "gained");
    let lost = f.finished_lane(&app, "lost");
    for lane in [&gained, &lost] {
        fs::write(lane.join("old.env"), "").unwrap();
    }
    f.refresh();
    fs::write(gained.join("new.env"), "SECRET=1").unwrap();
    fs::remove_file(lost.join("old.env")).unwrap();

    let (success, report) = f.apply(&[]);
    assert!(success, "{report:#}");
    assert_eq!(result(&report, "app/gained")["outcome"], "kept");
    assert_eq!(
        result(&report, "app/gained")["reasons"],
        serde_json::json!(["ignored since the survey: new.env"])
    );
    assert!(gained.join("new.env").exists());
    assert_eq!(result(&report, "app/lost")["outcome"], "removed");
    assert!(!lost.exists());

    let before = f.ok(&app, &["stale"])["fingerprint"].clone();
    let after = f.refresh();
    assert_eq!(state(&after, "app", "gained"), "ready");
    assert_ne!(
        after["fingerprint"], before,
        "only the ignored file is new, and it was not reviewed"
    );
}

#[test]
fn thousands_of_ignored_files_are_cut_short_and_still_compared() {
    let f = Fixture::new();
    let app = f.repository("app");
    ignore(&app, "*.log");
    let lane = f.finished_lane(&app, "noisy");
    // More than 1 MiB of names.
    for n in 0..5500 {
        fs::write(lane.join(format!("{n:0200}.log")), "").unwrap();
    }
    let survey = f.refresh();
    assert_eq!(state(&survey, "app", "noisy"), "ready");
    let ignored = &find(&survey, "app", "noisy")["ignored"];
    assert_eq!(ignored["names"].as_array().unwrap().len(), 20);
    assert_eq!(ignored["omitted"], 5480);
    assert!(
        fs::read(f.state.join("stale.json")).unwrap().len() < 10_000,
        "the names are not saved either"
    );

    fs::write(lane.join("zz.log"), "").unwrap();
    let (_, report) = f.apply(&[]);
    assert_eq!(result(&report, "app/noisy")["outcome"], "kept");
    fs::remove_file(lane.join("zz.log")).unwrap();
    let (_, report) = f.apply(&[]);
    assert_eq!(result(&report, "app/noisy")["outcome"], "removed");
}

#[test]
fn an_agent_gets_ids_a_summary_and_only_the_lanes_that_offer_something() {
    let f = Fixture::new();
    let (app, tool, broken) = (
        f.repository("app"),
        f.repository("tool"),
        f.repository("broken"),
    );
    f.finished_lane(&app, "done");
    f.lane(&app, "new");
    idle_lane(&f, &app, "idle");
    let dirty = f.finished_lane(&app, "dirty");
    fs::write(dirty.join("notes"), "unsaved").unwrap();
    let open = f.lane(&tool, "open");
    commit(&open, "only-here", "work\n");
    f.lane(&broken, "unknown");
    git(&broken, &["remote", "set-url", "origin", "/nowhere"]);

    let survey = f.refresh();
    for lane in ["done", "new", "idle", "dirty"] {
        assert_eq!(find(&survey, "app", lane)["id"], format!("app/{lane}"));
    }
    assert_eq!(survey["summary"]["lanes_left_out"], 0);
    let offered = f.ok(&app, &["stale", "--offered"]);
    let ids: Vec<&str> = offered["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["lanes"].as_array().unwrap())
        .map(|lane| lane["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["app/done", "app/new", "app/idle"]);
    let repositories = offered["repositories"].as_array().unwrap();
    let names: Vec<&Value> = repositories.iter().map(|r| &r["name"]).collect();
    assert_eq!(names, ["app", "broken"], "a failed fetch stays visible");
    assert_eq!(offered["fingerprint"], survey["fingerprint"]);

    let summary = &offered["summary"];
    assert_eq!(summary["lanes_left_out"], 3);
    assert!(summary["surveyed_seconds_ago"].as_u64().unwrap() < 600);
    for (kind, lane, bytes) in [
        ("ready", "done", "/bytes"),
        ("recent", "new", "/bytes"),
        ("idle_build_output", "idle", "/build_output/bytes"),
    ] {
        assert_eq!(summary[kind]["lanes"], 1, "{kind}");
        let expected = find(&survey, "app", lane).pointer(bytes).unwrap();
        assert!(expected.as_u64().unwrap() > 0);
        assert_eq!(&summary[kind]["bytes"], expected, "{kind}");
    }

    let text = f.tt(&app, &["stale", "--list", "--offered"]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("idle") && !text.contains("dirty"), "{text}");
    assert!(text.contains("3 lanes that offer nothing"), "{text}");
    assert!(
        text.contains(survey["fingerprint"].as_str().unwrap()),
        "{text}"
    );
}

#[test]
fn progress_is_json_on_stderr_and_stdout_is_one_document() {
    let f = Fixture::new();
    let (app, tool) = (f.repository("app"), f.repository("tool"));
    f.finished_lane(&app, "done");
    f.finished_lane(&tool, "other");
    let refresh = f.tt(&app, &["--json", "stale", "--refresh"]);
    assert_eq!(
        progress(&refresh.stderr),
        ["repository_surveyed", "repository_surveyed"]
    );
    let survey: Value = serde_json::from_slice(&refresh.stdout).unwrap();
    let fingerprint = survey["result"]["fingerprint"].as_str().unwrap();

    let registry = hold_registry(&f);
    let refused = [
        "--json",
        "stale",
        "--apply",
        "--expect-fingerprint",
        "other",
    ];
    let mut refused = Running::start(&f, &refused);
    while refused.progress().is_empty() {
        refused.wait_until(|_| true);
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(registry);
    assert!(!refused.child.wait().unwrap().success());
    assert_eq!(refused.progress(), ["waiting", "stale_plan"]);
    assert_eq!(refused.text(), "");

    let args = [
        "--json",
        "stale",
        "--apply",
        "--expect-fingerprint",
        fingerprint,
    ];
    let apply = f.tt(&app, &args);
    assert_eq!(
        progress(&apply.stderr),
        [
            "lane_started",
            "lane_finished",
            "lane_started",
            "lane_finished"
        ]
    );
    let report: Value = serde_json::from_slice(&apply.stdout).unwrap();
    assert_eq!(report["result"]["lanes"].as_array().unwrap().len(), 2);
    let lines = String::from_utf8(apply.stderr).unwrap();
    let finished: Value = serde_json::from_str(lines.lines().nth(1).unwrap()).unwrap();
    assert_eq!(finished["lane"], "app/done");
    assert_eq!(finished["outcome"], "removed");
}

#[test]
fn the_list_is_true_after_an_apply_was_killed_in_a_removal() {
    let f = Fixture::new();
    let (app, tool) = (f.repository("app"), f.repository("tool"));
    f.removal_command(
        &app,
        &format!(
            "rm \"$lane/shared\"\n{}\"$TREETENDER_GIT\" worktree remove --force \"$lane\"",
            gate(&f)
        ),
    );
    let half = f.finished_lane(&app, "half");
    f.ok(&half, &["register"]);
    rest(&half);
    f.finished_lane(&tool, "next");
    let survey = f.refresh();
    let fingerprint = survey["fingerprint"].as_str().unwrap();
    let args = ["stale", "--apply", "--expect-fingerprint", fingerprint];
    let mut apply = Running::start(&f, &args);
    apply.wait_until(|_| f.root.join("started").exists());
    apply.kill();

    let left = f.ok(&app, &["stale"]);
    assert_eq!(reasons(&left, "app", "half"), r#"["1 uncommitted change"]"#);
    assert_eq!(find(&left, "app", "half")["bytes"], Value::Null);
    assert_eq!(left["summary"]["ready"]["lanes"], 1);
    assert_eq!(state(&left, "tool", "next"), "ready");

    // The removal command outlives the apply and ends the lane unrecorded.
    fs::write(f.root.join("go"), "").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while half.exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = f.ok(&app, &["stale"]);
    assert!(!left.to_string().contains("app/half"), "{left:#}");
    let record = &f.ok(&app, &["reconcile"])["vanished_workspaces"][0];
    assert_eq!(record["name"], "half", "its record is left to unregister");
    let (success, report) = f.apply(&[]);
    assert!(success, "{report:#}");
    assert_eq!(result(&report, "tool/next")["outcome"], "removed");
}

#[test]
fn the_list_is_true_after_an_apply_was_killed_while_clearing() {
    let f = Fixture::new();
    let app = f.repository("app");
    let lane = idle_lane(&f, &app, "idle");
    // Enough files that the registry can be taken while they are deleted.
    fs::create_dir(lane.join("target/deps")).unwrap();
    for n in 0..4000 {
        fs::write(lane.join(format!("target/deps/{n}")), "").unwrap();
    }
    rest(&lane);
    let survey = f.refresh();
    let fingerprint = survey["fingerprint"].as_str().unwrap();
    let args = [
        "stale",
        "--apply",
        "--expect-fingerprint",
        fingerprint,
        "--only",
        "app/idle",
    ];
    let mut apply = Running::start(&f, &args);
    let target = lane.join("target");
    apply.wait_until(|_| !target.exists());
    let registry = hold_registry(&f);
    apply.wait_until(|text| text.contains("another session holds the registry"));
    apply.kill();
    drop(registry);

    let left = f.ok(&app, &["stale"]);
    assert_eq!(state(&left, "app", "idle"), "unmerged");
    assert_eq!(find(&left, "app", "idle")["build_output"], Value::Null);
    assert_eq!(left["summary"]["idle_build_output"]["lanes"], 0);
}

#[test]
fn a_cleared_lane_names_the_command_that_owns_its_next_build_output() {
    let f = Fixture::new();
    let app = f.repository("my app");
    let lane = idle_lane(&f, &app, "idle");
    f.refresh();
    let (success, report) = f.apply(&["--only", "my app/idle"]);
    assert!(success, "{report:#}");
    let cleared = result(&report, "my app/idle");
    assert_eq!(cleared["outcome"], "reclaimed");
    let note = cleared["notes"][0].as_str().unwrap();
    let command = note.split('`').nth(1).unwrap();

    let bin = f.root.join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_treetender"), bin.join("treetender")).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain([real_git().parent().unwrap().into(), "/bin".into()]),
    )
    .unwrap();
    let out = isolated(Path::new("/bin/sh"))
        .args(["-c", command])
        .env("PATH", path)
        .env("TREETENDER_STATE_DIR", &f.state)
        .current_dir(&f.root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{command}: {out:?}");
    fs::write(lane.join("target/artifact"), "built again").unwrap();
    rest(&lane);
    let survey = f.refresh();
    assert_eq!(
        find(&survey, "my app", "idle")["build_output"]["resources"],
        serde_json::json!(["cargo-target"])
    );
}

#[test]
fn json_and_list_never_open_the_checklist_in_a_terminal() {
    let f = Fixture::new();
    let app = f.repository("app");
    f.finished_lane(&app, "done");
    f.refresh();
    for (flag, shown) in [
        ("--json", "\"fingerprint\""),
        ("--list", "1 ready to remove"),
    ] {
        let mut session = Session::start(&f, &["stale", flag]);
        session.wait_for(shown);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while session.child.try_wait().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "{flag} waits for a key: {}",
                session.text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn the_agent_schema_names_only_flags_that_exist() {
    let f = Fixture::new();
    let schema = f.ok(&f.root, &["agent", "schema"]);
    let workflow = schema["stale"]["workflow"].to_string();
    let help = f.tt(&f.root, &["stale", "--help"]);
    let help = String::from_utf8(help.stdout).unwrap();
    let flags: Vec<&str> = workflow
        .split(|c: char| !c.is_ascii_lowercase() && c != '-')
        .filter(|word| word.starts_with("--"))
        .collect();
    for needed in ["--json", "--offered", "--apply", "--keep", "--only"] {
        assert!(flags.contains(&needed), "{needed} is not in {workflow}");
    }
    for flag in flags {
        assert!(help.contains(flag), "{flag} is not in {help}");
    }
}

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn treetender_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_treetender"))
}

fn real_git_path() -> PathBuf {
    let out = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(out.status.success());
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

fn run_real_git(root: &Path, args: &[&str]) {
    let mut cmd = Command::new(real_git_path());
    cmd.arg("-C").arg(root).args(args);
    treetender::git::clean_environment(&mut cmd);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

const OWNED_ENV_COPY: &str = "version = 1\n[[resources]]\nid = 'env-file'\nkind = 'file'\n[resources.adapter]\ntype = 'file'\nsource = 'env.example'\ndestination = '.env.local'\nmode = 'copy'\n";

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

struct ShimFixture {
    temp: TempDir,
    primary: PathBuf,
    state: PathBuf,
    shim_dir: PathBuf,
    shim_path_env: String,
}

impl ShimFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let primary = root.join("repo");
        let state = root.join("state");
        let shim_dir = root.join("shims");
        fs::create_dir_all(&primary).unwrap();
        run_real_git(&primary, &["init", "-b", "main"]);
        fs::write(primary.join("README.md"), "hello\n").unwrap();
        run_real_git(&primary, &["add", "README.md"]);
        run_real_git(
            &primary,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "init",
            ],
        );
        let base_path = std::env::var("PATH").unwrap_or_default();
        let shim_path_env = format!("{}:{base_path}", shim_dir.display());
        Self {
            temp,
            primary,
            state,
            shim_dir,
            shim_path_env,
        }
    }

    fn tt(&self, repo: &Path, args: &[&str]) -> Output {
        Command::new(treetender_bin())
            .env("TREETENDER_STATE_DIR", &self.state)
            .env("PATH", &self.shim_path_env)
            .arg("--json")
            .arg("--state-dir")
            .arg(&self.state)
            .arg("--repo")
            .arg(repo)
            .args(args)
            .output()
            .unwrap()
    }

    fn tt_ok(&self, repo: &Path, args: &[&str]) -> Value {
        let out = self.tt(repo, args);
        assert!(
            out.status.success(),
            "treetender {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(envelope["ok"], true);
        envelope["result"].clone()
    }

    fn install_shim(&self) -> Value {
        self.tt_ok(
            &self.primary,
            &[
                "shim",
                "install",
                "--dir",
                self.shim_dir.to_str().unwrap(),
                "--git",
                real_git_path().to_str().unwrap(),
            ],
        )
    }

    fn commit(&self, file: &str, content: &str) {
        fs::write(self.primary.join(file), content).unwrap();
        run_real_git(&self.primary, &["add", file]);
        run_real_git(
            &self.primary,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                file,
            ],
        );
    }

    /// A registered lane under `.worktrees/` that owns a prepared copy of `env.example`.
    fn owned_lane(&self, name: &str) -> PathBuf {
        let lane = self.primary.join(".worktrees").join(name);
        run_real_git(
            &self.primary,
            &["worktree", "add", "-b", name, lane.to_str().unwrap()],
        );
        fs::write(lane.join(".treetender.local.toml"), OWNED_ENV_COPY).unwrap();
        self.tt_ok(&lane, &["register"]);
        self.tt_ok(&lane, &["prepare", "--apply"]);
        lane
    }

    /// Moves the primary checkout with every lane under it, then repairs the lanes, as
    /// `mv` followed by `git worktree repair` does.
    fn move_family(&self) -> PathBuf {
        let moved = self.temp.path().canonicalize().unwrap().join("moved/repo");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(&self.primary, &moved).unwrap();
        let lanes: Vec<String> = fs::read_dir(moved.join(".worktrees"))
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().path().to_str().unwrap().to_owned())
                    .collect()
            })
            .unwrap_or_default();
        let mut args = vec!["worktree", "repair"];
        args.extend(lanes.iter().map(String::as_str));
        run_real_git(&moved, &args);
        moved
    }

    fn shim_git(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.shim_dir.join("git"));
        cmd.env("TREETENDER_STATE_DIR", &self.state)
            .env("PATH", &self.shim_path_env)
            .env_remove("TREETENDER_GIT")
            .env_remove("TREETENDER_GIT_PASSTHROUGH")
            .env_remove("TREETENDER_ALLOW_EXTERNAL_WORKTREE")
            .args(args);
        treetender::git::clean_environment(&mut cmd);
        cmd
    }
}

#[test]
fn shim_install_status_and_uninstall_restore_git_resolution() {
    let f = ShimFixture::new();
    let installed = f.install_shim();
    let shim_path = PathBuf::from(installed["shim_path"].as_str().unwrap());
    assert!(
        fs::symlink_metadata(&shim_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let cfg_mode = fs::symlink_metadata(f.state.join("shim.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(cfg_mode & 0o077, 0);

    let status = f.tt_ok(&f.primary, &["shim", "status"]);
    assert_eq!(status["installed"], true);
    assert_eq!(status["first_on_path"], true);
    assert_eq!(status["enrolled_count"], 0);

    // Ordinary non-worktree git calls pass straight through.
    let ver = f.shim_git(&["--version"]).output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains("git version"));

    let st = f
        .shim_git(&["-C", f.primary.to_str().unwrap(), "status", "--short"])
        .output()
        .unwrap();
    assert!(st.status.success());

    let removed = f.tt_ok(&f.primary, &["shim", "uninstall"]);
    assert_eq!(removed["uninstalled"], true);
    assert!(!shim_path.exists());
    assert!(!f.state.join("shim.json").exists());

    let after = f.tt_ok(&f.primary, &["shim", "status"]);
    assert_eq!(after["installed"], false);
    assert_eq!(after["first_on_path"], false);
}

#[test]
fn non_enrolled_repo_passes_through_untouched() {
    let f = ShimFixture::new();
    f.install_shim();
    let outside = f.temp.path().canonicalize().unwrap().join("outside-wt");
    let out = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "unenrolled",
            outside.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(outside.exists());

    let workspaces = f.tt_ok(&f.primary, &["list"]);
    assert_eq!(workspaces.as_array().unwrap().len(), 0);
}

#[test]
fn enrolled_repo_enforces_placement_and_registers_silently() {
    let f = ShimFixture::new();
    f.install_shim();
    let allowed_extra = f.temp.path().canonicalize().unwrap().join("allowed-extra");
    fs::create_dir_all(&allowed_extra).unwrap();

    let enrollment = f.tt_ok(
        &f.primary,
        &["enroll", "--allow-root", allowed_extra.to_str().unwrap()],
    );
    assert_eq!(enrollment["placement_dir"], ".worktrees");

    // 1. Out-of-place target rejected BEFORE Git creates anything.
    let sibling = f.temp.path().canonicalize().unwrap().join("bad-sibling");
    let rejected = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "bad-branch",
            sibling.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("placement_rejected"));
    assert!(!sibling.exists(), "git must not create rejected checkout");

    // 2. Valid .worktrees/<name> with Codex-style -c core.hooksPath=/dev/null registers silently.
    let created = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "-b",
            "lane-a",
            ".worktrees/lane-a",
        ])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&created.stdout).contains("TreeTender"),
        "wrapper must keep git stdout clean"
    );
    let lane_a = f.primary.join(".worktrees/lane-a");
    assert!(lane_a.exists());

    // 3. Detached checkout registers cleanly.
    let detached = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "--detach",
            ".worktrees/det",
            "HEAD",
        ])
        .output()
        .unwrap();
    assert!(
        detached.status.success(),
        "{}",
        String::from_utf8_lossy(&detached.stderr)
    );

    // 4. Configured --allow-root permits external root without env var.
    let in_allowed = allowed_extra.join("tool-lane");
    let allowed_out = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "tool-lane",
            in_allowed.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        allowed_out.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed_out.stderr)
    );

    // 5. Explicit env override permits an external sibling path and registers it.
    let override_out = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "override-ok",
            sibling.to_str().unwrap(),
        ])
        .env("TREETENDER_ALLOW_EXTERNAL_WORKTREE", "1")
        .output()
        .unwrap();
    assert!(
        override_out.status.success(),
        "{}",
        String::from_utf8_lossy(&override_out.stderr)
    );

    let listed = f.tt_ok(&f.primary, &["list"]);
    let workspaces = listed.as_array().unwrap();
    // Primary + 4 linked checkouts = 5 registered workspaces.
    assert_eq!(workspaces.len(), 5);
    let paths: Vec<&str> = workspaces
        .iter()
        .map(|w| w["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&lane_a.to_str().unwrap()));
    assert!(paths.contains(&f.primary.join(".worktrees/det").to_str().unwrap()));
    assert!(paths.contains(&in_allowed.to_str().unwrap()));
    assert!(paths.contains(&sibling.to_str().unwrap()));

    // Unenroll restores passthrough without removing registered workspaces.
    let unenrolled = f.tt_ok(&f.primary, &["unenroll"]);
    assert_eq!(unenrolled["unenrolled"], true);
    assert_eq!(f.tt_ok(&f.primary, &["list"]).as_array().unwrap().len(), 5);
}

#[test]
fn concurrent_worktree_adds_register_distinct_workspaces() {
    let f = ShimFixture::new();
    f.install_shim();
    f.tt_ok(&f.primary, &["enroll"]);

    let mut c1 = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "conc-1",
            ".worktrees/conc-1",
        ])
        .spawn()
        .unwrap();
    let mut c2 = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "conc-2",
            ".worktrees/conc-2",
        ])
        .spawn()
        .unwrap();

    assert!(c1.wait().unwrap().success());
    assert!(c2.wait().unwrap().success());

    let listed = f.tt_ok(&f.primary, &["list"]);
    let workspaces = listed.as_array().unwrap();
    assert_eq!(workspaces.len(), 3);
    assert!(workspaces.iter().any(|w| w["name"] == "conc-1"));
    assert!(workspaces.iter().any(|w| w["name"] == "conc-2"));
}

#[test]
fn post_create_registration_failure_is_recoverable_and_idempotent() {
    let f = ShimFixture::new();
    f.install_shim();
    f.tt_ok(&f.primary, &["enroll"]);

    // Create a branch with a malformed treetender.toml so Git succeeds but register fails.
    run_real_git(&f.primary, &["checkout", "-b", "broken-manifest"]);
    fs::write(f.primary.join("treetender.toml"), "version = 999\n").unwrap();
    run_real_git(&f.primary, &["add", "treetender.toml"]);
    run_real_git(
        &f.primary,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "broken manifest",
        ],
    );
    run_real_git(&f.primary, &["checkout", "main"]);

    let broken_path = f.primary.join(".worktrees/broken");
    let out = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            ".worktrees/broken",
            "broken-manifest",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(broken_path.exists(), "git checkout should remain on disk");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(broken_path.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("register"), "{stderr}");

    // Repair manifest and retry registration twice: must converge on one workspace ID.
    fs::write(broken_path.join("treetender.toml"), "version = 1\n").unwrap();
    let first = f.tt_ok(&broken_path, &["register"]);
    let second = f.tt_ok(&broken_path, &["register"]);
    assert_eq!(first["id"], second["id"]);
    assert_eq!(f.tt_ok(&f.primary, &["list"]).as_array().unwrap().len(), 2);
}

#[test]
fn managed_symlinks_and_plumbing_stay_clean_in_git_and_preserve_user_excludes() {
    let f = ShimFixture::new();
    f.install_shim();

    // Pre-existing user entry in .git/info/exclude must be preserved.
    let exclude_path = f.primary.join(".git/info/exclude");
    fs::write(&exclude_path, "# user comment\nmy-local-scratch\n").unwrap();

    // Primary has an untracked agent folder that lanes symlink into place.
    fs::create_dir_all(f.primary.join(".claude")).unwrap();
    fs::write(f.primary.join(".claude/rules.md"), "primary rules\n").unwrap();
    fs::write(
        f.primary.join(".treetender.local.toml"),
        "version = 1\n[[resources]]\nid = 'claude-dir'\nkind = 'file'\nscope = 'linked'\n[resources.adapter]\ntype = 'file'\nsource_root = 'primary'\nsource = '.claude'\ndestination = '.claude'\nmode = 'link'\n",
    )
    .unwrap();

    f.tt_ok(&f.primary, &["enroll"]);

    let add = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "symlink-lane",
            ".worktrees/symlink-lane",
        ])
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let lane = f.primary.join(".worktrees/symlink-lane");

    // Prepare the managed symlink.
    f.tt_ok(&lane, &["prepare", "--apply"]);
    assert!(
        fs::symlink_metadata(lane.join(".claude"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        !f.primary.join(".gitignore").exists(),
        "tracked .gitignore must not be touched"
    );

    // Verify user exclude preserved and managed entries added.
    let exclude_text = fs::read_to_string(&exclude_path).unwrap();
    assert!(exclude_text.contains("my-local-scratch"));
    assert!(exclude_text.contains("/.treetender.local.toml"));
    assert!(exclude_text.contains("/.claude"));

    // Lane with managed symlink + local overlay reports clean git status.
    let status = f
        .shim_git(&["-C", lane.to_str().unwrap(), "status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert_eq!(String::from_utf8_lossy(&status.stdout).trim(), "");

    // An unmanaged untracked file still counts as dirty.
    fs::write(lane.join("real-work.txt"), "uncommitted\n").unwrap();
    let dirty = f
        .shim_git(&["-C", lane.to_str().unwrap(), "status", "--porcelain"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&dirty.stdout).contains("real-work.txt"));
    fs::remove_file(lane.join("real-work.txt")).unwrap();

    // Clean managed symlink via reviewed clean, then remove worktree WITHOUT --force.
    let clean_plan = f.tt_ok(&lane, &["clean"]);
    let fp = clean_plan["fingerprint"].as_str().unwrap().to_owned();
    f.tt_ok(&lane, &["clean", "--apply", "--expect-fingerprint", &fp]);

    // Primary target must remain untouched.
    assert_eq!(
        fs::read_to_string(f.primary.join(".claude/rules.md")).unwrap(),
        "primary rules\n"
    );

    let removed = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "remove",
            ".worktrees/symlink-lane",
        ])
        .output()
        .unwrap();
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(!lane.exists());

    // Workspace record was auto-unregistered cleanly (only primary remains).
    assert_eq!(f.tt_ok(&f.primary, &["list"]).as_array().unwrap().len(), 1);
}

#[test]
fn remove_guard_blocks_owned_claims_and_edited_copies_even_with_force() {
    let f = ShimFixture::new();
    f.install_shim();
    fs::write(f.primary.join("env.example"), "PORT=3000\n").unwrap();
    run_real_git(&f.primary, &["add", "env.example"]);
    run_real_git(
        &f.primary,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "add env template",
        ],
    );
    f.tt_ok(&f.primary, &["enroll"]);

    // 1. Owned file copy claim + user edits block even `git worktree remove --force`.
    let add_owned = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "owned-lane",
            ".worktrees/owned-lane",
        ])
        .output()
        .unwrap();
    assert!(add_owned.status.success());
    let owned_lane = f.primary.join(".worktrees/owned-lane");
    fs::write(
        owned_lane.join(".treetender.local.toml"),
        "version = 1\n[[resources]]\nid = 'env-file'\nkind = 'file'\n[resources.adapter]\ntype = 'file'\nsource = 'env.example'\ndestination = '.env.local'\nmode = 'copy'\n",
    )
    .unwrap();
    f.tt_ok(&owned_lane, &["register"]);
    f.tt_ok(&owned_lane, &["prepare", "--apply"]);

    let blocked_force = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "remove",
            "--force",
            ".worktrees/owned-lane",
        ])
        .output()
        .unwrap();
    assert!(!blocked_force.status.success());
    assert!(owned_lane.exists(), "checkout must survive refused remove");
    assert!(
        String::from_utf8_lossy(&blocked_force.stderr).contains("env-file"),
        "{}",
        String::from_utf8_lossy(&blocked_force.stderr)
    );

    // Edit the copied file: guard specifically warns about user edits.
    fs::write(owned_lane.join(".env.local"), "PORT=9999\nCUSTOM=1\n").unwrap();
    let blocked_edit = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "remove",
            ".worktrees/owned-lane",
        ])
        .output()
        .unwrap();
    assert!(!blocked_edit.status.success());
    assert!(
        String::from_utf8_lossy(&blocked_edit.stderr).contains("user edits"),
        "{}",
        String::from_utf8_lossy(&blocked_edit.stderr)
    );

    // Explicitly forget the edited copy, remove the local file, then remove succeeds & auto-unregisters.
    let forget_plan = f.tt_ok(&owned_lane, &["forget", "--only", "env-file"]);
    let fp = forget_plan["fingerprint"].as_str().unwrap().to_owned();
    f.tt_ok(
        &owned_lane,
        &[
            "forget",
            "--only",
            "env-file",
            "--apply",
            "--expect-fingerprint",
            &fp,
        ],
    );
    fs::remove_file(owned_lane.join(".env.local")).unwrap();
    fs::remove_file(owned_lane.join(".treetender.local.toml")).unwrap();

    let removed = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "remove",
            ".worktrees/owned-lane",
        ])
        .output()
        .unwrap();
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(!owned_lane.exists());

    // Recreating at the same path gets the freed name `owned-lane`, NOT `owned-lane-2`.
    let recreated = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            ".worktrees/owned-lane",
            "owned-lane",
        ])
        .output()
        .unwrap();
    assert!(recreated.status.success());
    let listed = f.tt_ok(&f.primary, &["list"]);
    let names: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"owned-lane"), "{names:?}");
    assert!(!names.contains(&"owned-lane-2"), "{names:?}");
}

const INHERITED_REFERENCES: &str = "version = 1\n[[resources]]\nid = 'db-server'\nkind = 'service'\nownership = 'shared'\ntarget = 'mysql:db.internal:3306'\n[[resources]]\nid = 'lane-db'\nkind = 'data'\nscope = 'linked'\nownership = 'borrowed'\ntarget = 'mysql:app_{workspace_ident}'\nmanager = 'worktree-setup'\n";

fn workspace_names(f: &ShimFixture) -> Vec<String> {
    f.tt_ok(&f.primary, &["list"])
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap().to_owned())
        .collect()
}

fn workspace_id(f: &ShimFixture, name: &str) -> String {
    f.tt_ok(&f.primary, &["list"])
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .unwrap_or_else(|| panic!("no workspace named {name}"))["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn removing_a_lane_keeps_the_references_it_inherits_until_a_reviewed_unregister() {
    let f = ShimFixture::new();
    f.install_shim();
    f.tt_ok(&f.primary, &["enroll"]);
    fs::write(
        f.primary.join(".treetender.local.toml"),
        INHERITED_REFERENCES,
    )
    .unwrap();
    let primary = f.primary.to_str().unwrap();
    let lane = f.primary.join(".worktrees/lane");
    let added = f
        .shim_git(&[
            "-C",
            primary,
            "worktree",
            "add",
            "-b",
            "lane",
            ".worktrees/lane",
        ])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", stderr(&added));
    let id = workspace_id(&f, "lane");

    let removed = f
        .shim_git(&["-C", primary, "worktree", "remove", ".worktrees/lane"])
        .output()
        .unwrap();
    let notice = stderr(&removed);
    assert!(removed.status.success(), "{notice}");
    assert!(!lane.exists());
    for line in [
        "db-server (mysql:db.internal:3306)".to_owned(),
        "lane-db (mysql:app_lane)".to_owned(),
        format!("treetender --repo {id} unregister"),
    ] {
        assert!(notice.contains(&line), "{notice}");
    }
    assert!(workspace_names(&f).contains(&"lane".to_owned()));

    let report = f.tt_ok(&f.primary, &["reconcile"]);
    let vanished = report["vanished_workspaces"].as_array().unwrap();
    assert_eq!(vanished.len(), 1, "{vanished:?}");
    assert_eq!(
        vanished[0]["next_command"],
        format!("treetender --repo {id} unregister")
    );

    let by_id = Path::new(&id);
    let plan = f.tt_ok(by_id, &["plan", "unregister"]);
    assert_eq!(plan["blockers"].as_array().unwrap().len(), 0, "{plan}");
    f.tt_ok(
        by_id,
        &[
            "unregister",
            "--apply",
            "--expect-fingerprint",
            plan["fingerprint"].as_str().unwrap(),
        ],
    );
    assert!(!workspace_names(&f).contains(&"lane".to_owned()));

    let recreated = f
        .shim_git(&["-C", primary, "worktree", "add", ".worktrees/lane", "lane"])
        .output()
        .unwrap();
    assert!(recreated.status.success(), "{}", stderr(&recreated));
    assert!(workspace_names(&f).contains(&"lane".to_owned()));
}

#[test]
fn remove_guard_reads_the_live_lane_behind_a_kept_record_at_its_path() {
    let f = ShimFixture::new();
    f.install_shim();
    f.commit("env.example", "PORT=3000\n");
    f.tt_ok(&f.primary, &["enroll"]);
    fs::write(
        f.primary.join(".treetender.local.toml"),
        INHERITED_REFERENCES,
    )
    .unwrap();
    let primary = f.primary.to_str().unwrap();
    let lane = f.primary.join(".worktrees/lane");
    run_real_git(
        &f.primary,
        &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
    );
    // The kept record must come first in the registry's ID order, where a
    // lookup by path alone takes it for the live lane.
    fs::write(
        f.primary.join(".git/worktrees/lane/treetender-id"),
        "00000000-0000-4000-8000-000000000000",
    )
    .unwrap();
    f.tt_ok(&lane, &["register"]);
    let removed = f
        .shim_git(&["-C", primary, "worktree", "remove", ".worktrees/lane"])
        .output()
        .unwrap();
    assert!(removed.status.success(), "{}", stderr(&removed));

    let recreated = f
        .shim_git(&["-C", primary, "worktree", "add", ".worktrees/lane", "lane"])
        .output()
        .unwrap();
    assert!(recreated.status.success(), "{}", stderr(&recreated));
    fs::write(lane.join(".treetender.local.toml"), OWNED_ENV_COPY).unwrap();
    f.tt_ok(&lane, &["register"]);
    f.tt_ok(&lane, &["prepare", "--apply"]);
    assert!(workspace_names(&f).contains(&"lane-2".to_owned()));

    let refused = f
        .shim_git(&[
            "-C",
            primary,
            "worktree",
            "remove",
            "--force",
            ".worktrees/lane",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(lane.exists(), "checkout must survive refused remove");
    assert!(
        stderr(&refused).contains("env-file"),
        "{}",
        stderr(&refused)
    );
}

#[test]
fn worktree_move_enforces_placement_and_preserves_workspace_identity() {
    let f = ShimFixture::new();
    f.install_shim();
    f.tt_ok(&f.primary, &["enroll"]);

    let add = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "movable",
            ".worktrees/before",
        ])
        .output()
        .unwrap();
    assert!(add.status.success());
    let before = f.primary.join(".worktrees/before");
    let before_id = f.tt_ok(&before, &["inspect"])["workspace"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Moving outside enrolled placement root is rejected pre-Git.
    let outside = f.temp.path().canonicalize().unwrap().join("escaped-move");
    let bad_move = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "move",
            ".worktrees/before",
            outside.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_move.status.success());
    assert!(before.exists());
    assert!(!outside.exists());

    // Moving inside .worktrees/ succeeds and preserves the workspace UUID.
    let ok_move = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "move",
            ".worktrees/before",
            ".worktrees/after",
        ])
        .output()
        .unwrap();
    assert!(
        ok_move.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_move.stderr)
    );
    let after = f.primary.join(".worktrees/after");
    assert!(after.exists());
    let inspected = f.tt_ok(&after, &["inspect"]);
    assert_eq!(inspected["workspace"]["id"], before_id);
    assert_eq!(inspected["workspace"]["name"], "before");
    assert_eq!(inspected["workspace"]["path"], after.to_str().unwrap());
}

#[test]
fn worktree_prune_guards_active_claims_and_reconcile_reports_drift() {
    let f = ShimFixture::new();
    f.install_shim();
    fs::write(f.primary.join("env.example"), "A=1\n").unwrap();
    run_real_git(&f.primary, &["add", "env.example"]);
    run_real_git(
        &f.primary,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "add env",
        ],
    );
    f.tt_ok(&f.primary, &["enroll"]);

    // Create a managed lane with an owned claim, then delete its directory directly (rm -rf).
    assert!(
        f.shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "vanished",
            ".worktrees/vanished",
        ])
        .output()
        .unwrap()
        .status
        .success()
    );
    let vanished = f.primary.join(".worktrees/vanished");
    fs::write(
        vanished.join(".treetender.local.toml"),
        "version = 1\n[[resources]]\nid = 'env-copy'\nkind = 'file'\n[resources.adapter]\ntype = 'file'\nsource = 'env.example'\ndestination = '.env.local'\nmode = 'copy'\n",
    )
    .unwrap();
    let vanished_id = f.tt_ok(&vanished, &["register"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.tt_ok(&vanished, &["prepare", "--apply"]);
    fs::remove_dir_all(&vanished).unwrap();

    // Create an untracked checkout directly with real git (bypassing shim).
    let untracked = f.primary.join(".worktrees/bypassed");
    run_real_git(
        &f.primary,
        &[
            "worktree",
            "add",
            "-b",
            "bypassed",
            untracked.to_str().unwrap(),
        ],
    );

    // Reconcile surfaces both drift conditions without mutating anything.
    let report = f.tt_ok(&f.primary, &["reconcile"]);
    assert_eq!(report["untracked_checkouts"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["untracked_checkouts"][0]["path"],
        untracked.to_str().unwrap()
    );
    assert_eq!(report["vanished_workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["vanished_workspaces"][0]["workspace_id"],
        vanished_id
    );
    assert_eq!(
        report["vanished_workspaces"][0]["owned_claims"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Dry-run prune passes through cleanly.
    let dry_prune = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "prune",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(dry_prune.status.success());

    // Real prune asserts deletion to Git, warns about active claims, and preserves
    // the workspace + claim in SQLite so reviewed forget/clean by ID is now unblocked.
    let warned_prune = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "prune",
            "--expire",
            "now",
        ])
        .output()
        .unwrap();
    assert!(
        warned_prune.status.success(),
        "{}",
        String::from_utf8_lossy(&warned_prune.stderr)
    );
    assert!(
        String::from_utf8_lossy(&warned_prune.stderr).contains(&vanished_id),
        "{}",
        String::from_utf8_lossy(&warned_prune.stderr)
    );

    // Claim and workspace record are preserved after prune.
    let after_first_prune = f.tt_ok(&f.primary, &["reconcile"]);
    assert_eq!(
        after_first_prune["vanished_workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Now forget the claim by workspace ID (unblocked because prune asserted deletion),
    // then a subsequent prune auto-unregisters the clean vanished record.
    let by_id = Path::new(&vanished_id);
    let forget_plan = f.tt_ok(by_id, &["forget", "--only", "env-copy"]);
    let fp = forget_plan["fingerprint"].as_str().unwrap().to_owned();
    f.tt_ok(
        by_id,
        &[
            "forget",
            "--only",
            "env-copy",
            "--apply",
            "--expect-fingerprint",
            &fp,
        ],
    );

    let ok_prune = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "prune",
            "--expire",
            "now",
        ])
        .output()
        .unwrap();
    assert!(
        ok_prune.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_prune.stderr)
    );
    let after = f.tt_ok(&f.primary, &["reconcile"]);
    assert_eq!(after["vanished_workspaces"].as_array().unwrap().len(), 0);
}

#[test]
fn shim_install_preserves_stable_symlinks_across_package_upgrades() {
    use std::os::unix::fs::symlink;

    let f = ShimFixture::new();
    let root = f.temp.path().canonicalize().unwrap();
    let stable_bin = root.join("opt/bin");
    fs::create_dir_all(&stable_bin).unwrap();

    // Simulate Homebrew-style stable symlinks pointing into versioned Cellar binaries.
    let stable_git = stable_bin.join("git");
    let stable_tt = stable_bin.join("treetender");
    symlink(real_git_path().canonicalize().unwrap(), &stable_git).unwrap();
    symlink(treetender_bin().canonicalize().unwrap(), &stable_tt).unwrap();

    let path_env = format!(
        "{}:{}",
        stable_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(&stable_tt)
        .env("TREETENDER_STATE_DIR", &f.state)
        .env("PATH", &path_env)
        .arg("--json")
        .arg("--state-dir")
        .arg(&f.state)
        .args(["shim", "install", "--dir", f.shim_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        envelope["result"]["real_git"].as_str().unwrap(),
        stable_git.to_str().unwrap(),
        "real_git should keep stable PATH symlink instead of Cellar path"
    );
    let link_target = fs::read_link(f.shim_dir.join("git")).unwrap();
    assert_eq!(
        link_target, stable_tt,
        "shim symlink should point at stable treetender path instead of Cellar path"
    );

    // If shim.json ever contains a stale real_git path (e.g. removed Cellar version),
    // the shim must fall back cleanly to PATH discovery.
    let stale_cfg = serde_json::json!({
        "real_git": root.join("deleted/Cellar/git/1.0/bin/git"),
        "shim_path": f.shim_dir.join("git"),
    });
    fs::write(
        f.state.join("shim.json"),
        serde_json::to_vec(&stale_cfg).unwrap(),
    )
    .unwrap();
    fs::set_permissions(f.state.join("shim.json"), fs::Permissions::from_mode(0o600)).unwrap();

    let ver = Command::new(f.shim_dir.join("git"))
        .env("TREETENDER_STATE_DIR", &f.state)
        .env("PATH", format!("{}:{}", f.shim_dir.display(), path_env))
        .env_remove("TREETENDER_GIT")
        .env_remove("TREETENDER_GIT_PASSTHROUGH")
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        ver.status.success(),
        "{}",
        String::from_utf8_lossy(&ver.stderr)
    );
    assert!(String::from_utf8_lossy(&ver.stdout).contains("git version"));
}

#[test]
fn family_move_keeps_enforcement_and_guards_lanes_not_registered_again() {
    let f = ShimFixture::new();
    f.install_shim();
    f.commit("env.example", "PORT=3000\n");
    f.tt_ok(&f.primary, &["enroll"]);
    f.owned_lane("owned");
    let clean = f.primary.join(".worktrees/clean");
    run_real_git(
        &f.primary,
        &["worktree", "add", "-b", "clean", clean.to_str().unwrap()],
    );
    f.tt_ok(&clean, &["register"]);
    let moved = f.move_family();
    let owned = moved.join(".worktrees/owned");
    let clean = moved.join(".worktrees/clean");
    let remove = |lane: &str| {
        f.shim_git(&[
            "-C",
            moved.to_str().unwrap(),
            "worktree",
            "remove",
            "--force",
            lane,
        ])
        .output()
        .unwrap()
    };

    let refused = remove(".worktrees/owned");
    assert!(!refused.status.success(), "{}", stderr(&refused));
    assert!(owned.exists(), "checkout must survive refused remove");
    assert!(
        stderr(&refused).contains("env-file"),
        "{}",
        stderr(&refused)
    );
    let register_owned = format!("treetender --repo {} register", owned.display());
    assert!(
        stderr(&refused).contains(&register_owned),
        "{}",
        stderr(&refused)
    );

    let refused_clean = remove(".worktrees/clean");
    assert!(!refused_clean.status.success());
    assert!(clean.exists());
    let register_clean = format!("treetender --repo {} register", clean.display());
    assert!(
        stderr(&refused_clean).contains(&register_clean),
        "{}",
        stderr(&refused_clean)
    );

    let outside = f.temp.path().canonicalize().unwrap().join("escaped");
    let escaped = f
        .shim_git(&[
            "-C",
            moved.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "escaped",
            outside.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!escaped.status.success(), "{}", stderr(&escaped));
    assert!(!outside.exists(), "git must not create rejected checkout");
    let enroll_again = format!("treetender --repo {} enroll", moved.display());
    assert!(
        stderr(&escaped).contains(&enroll_again),
        "{}",
        stderr(&escaped)
    );

    f.tt_ok(&clean, &["register"]);
    let removed = remove(".worktrees/clean");
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!clean.exists());
    let names: Vec<String> = f
        .tt_ok(&moved, &["list"])
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(!names.contains(&"clean".to_owned()), "{names:?}");

    f.tt_ok(&moved, &["enroll"]);
    assert_eq!(f.tt_ok(&moved, &["shim", "status"])["enrolled_count"], 1);
    let added = f
        .shim_git(&[
            "-C",
            moved.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "fresh",
            ".worktrees/fresh",
        ])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(!stderr(&added).contains("enroll"), "{}", stderr(&added));
}

#[test]
fn unenroll_after_a_family_move_turns_enforcement_off() {
    let f = ShimFixture::new();
    f.install_shim();
    f.tt_ok(&f.primary, &["enroll"]);
    let moved = f.move_family();
    assert_eq!(f.tt_ok(&moved, &["unenroll"])["unenrolled"], true);
    assert_eq!(f.tt_ok(&moved, &["shim", "status"])["enrolled_count"], 0);
    let outside = f.temp.path().canonicalize().unwrap().join("outside");
    let added = f
        .shim_git(&[
            "-C",
            moved.to_str().unwrap(),
            "worktree",
            "add",
            "-b",
            "outside",
            outside.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(!stderr(&added).contains("TreeTender"), "{}", stderr(&added));
}

#[test]
fn reconcile_reports_a_moved_family_with_commands_that_work() {
    let f = ShimFixture::new();
    f.commit("env.example", "PORT=3000\n");
    f.tt_ok(&f.primary, &["register"]);
    let owned_id = f.tt_ok(&f.owned_lane("owned"), &["inspect"])["workspace"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let gone = f.primary.join(".worktrees/gone");
    run_real_git(
        &f.primary,
        &["worktree", "add", "-b", "gone", gone.to_str().unwrap()],
    );
    let gone_id = f.tt_ok(&gone, &["register"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    run_real_git(&f.primary, &["worktree", "remove", gone.to_str().unwrap()]);
    let moved = f.move_family();
    let owned = moved.join(".worktrees/owned");

    let report = f.tt_ok(&moved, &["reconcile"]);
    assert_eq!(report["untracked_checkouts"], serde_json::json!([]));
    let relocated = report["relocated_workspaces"].as_array().unwrap();
    let commands: Vec<&str> = relocated
        .iter()
        .map(|r| r["register_command"].as_str().unwrap())
        .collect();
    assert_eq!(
        commands,
        [
            format!("treetender --repo {} register", moved.display()),
            format!("treetender --repo {} register", owned.display()),
        ]
    );
    assert_eq!(relocated[1]["workspace_id"], owned_id.as_str());
    let vanished = report["vanished_workspaces"].as_array().unwrap();
    assert_eq!(vanished.len(), 1, "{vanished:?}");
    assert_eq!(vanished[0]["workspace_id"], gone_id.as_str());
    assert_eq!(
        vanished[0]["next_command"],
        "treetender --repo <new-path> register"
    );
    assert!(
        vanished[0]["issue"]
            .as_str()
            .unwrap()
            .contains("may have moved")
    );

    for path in [&moved, &owned] {
        f.tt_ok(path, &["register"]);
    }
    let report = f.tt_ok(&moved, &["reconcile"]);
    assert_eq!(report["relocated_workspaces"], serde_json::json!([]));
    let vanished = report["vanished_workspaces"].as_array().unwrap();
    assert_eq!(vanished.len(), 1, "{vanished:?}");
    assert_eq!(
        vanished[0]["next_command"],
        format!("treetender --repo {gone_id} unregister")
    );
    assert_eq!(vanished[0]["issue"], Value::Null);

    let by_id = Path::new(&gone_id);
    let plan = f.tt_ok(by_id, &["unregister"]);
    assert_eq!(plan["blockers"], serde_json::json!([]));
    let fingerprint = plan["fingerprint"].as_str().unwrap().to_owned();
    f.tt_ok(
        by_id,
        &[
            "unregister",
            "--apply",
            "--expect-fingerprint",
            &fingerprint,
        ],
    );
    let report = f.tt_ok(&moved, &["reconcile"]);
    assert_eq!(report["vanished_workspaces"], serde_json::json!([]));
}

#[test]
fn prune_points_a_lane_moved_by_hand_at_register_instead_of_clean() {
    let f = ShimFixture::new();
    f.install_shim();
    f.commit("env.example", "PORT=3000\n");
    f.tt_ok(&f.primary, &["enroll"]);
    let lane = f.owned_lane("wandered");
    let moved = f.primary.join(".worktrees/elsewhere");
    fs::rename(&lane, &moved).unwrap();
    run_real_git(&f.primary, &["worktree", "repair", moved.to_str().unwrap()]);

    let pruned = f
        .shim_git(&[
            "-C",
            f.primary.to_str().unwrap(),
            "worktree",
            "prune",
            "--expire",
            "now",
        ])
        .output()
        .unwrap();
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    assert!(
        stderr(&pruned).contains("treetender --repo <new-path> register"),
        "{}",
        stderr(&pruned)
    );
    assert!(!stderr(&pruned).contains(" clean"), "{}", stderr(&pruned));
    let registered = f.tt_ok(&moved, &["register"]);
    assert_eq!(registered["path"], moved.to_str().unwrap());
    assert_eq!(
        f.tt_ok(&moved, &["status"])["resources"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn reconcile_reads_a_family_moved_behind_an_alias_once() {
    let f = ShimFixture::new();
    f.tt_ok(&f.primary, &["enroll"]);
    let kept = f.primary.join(".worktrees/kept");
    run_real_git(
        &f.primary,
        &["worktree", "add", "-b", "kept", kept.to_str().unwrap()],
    );
    f.tt_ok(&kept, &["register"]);
    let gone = f.primary.join(".worktrees/gone");
    run_real_git(
        &f.primary,
        &["worktree", "add", "-b", "gone", gone.to_str().unwrap()],
    );
    let gone_id = f.tt_ok(&gone, &["register"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    run_real_git(&f.primary, &["worktree", "remove", gone.to_str().unwrap()]);
    let moved = f.move_family();
    std::os::unix::fs::symlink(&moved, &f.primary).unwrap();

    let report = f.tt_ok(&f.primary, &["reconcile"]);
    assert_eq!(report["untracked_checkouts"], serde_json::json!([]));
    assert_eq!(
        report["relocated_workspaces"].as_array().unwrap().len(),
        2,
        "{report}"
    );
    let vanished = report["vanished_workspaces"].as_array().unwrap();
    assert_eq!(vanished.len(), 1, "{vanished:?}");
    assert_eq!(vanished[0]["workspace_id"], gone_id.as_str());
    assert!(
        vanished[0]["issue"]
            .as_str()
            .unwrap()
            .starts_with("unsafe_path")
    );

    f.tt_ok(&moved, &["register"]);
    let report = f.tt_ok(&moved, &["reconcile"]);
    assert_eq!(
        report["relocated_workspaces"][0]["register_command"],
        format!(
            "treetender --repo {} register",
            moved.join(".worktrees/kept").display()
        )
    );

    fs::remove_file(&f.primary).unwrap();
    let plan = f.tt_ok(Path::new(&gone_id), &["unregister"]);
    assert_eq!(plan["blockers"], serde_json::json!([]), "{plan}");
}

/// Lanes that each own a `target` directory, and a Git that logs its calls.
struct CountedLanes {
    f: ShimFixture,
    log: PathBuf,
    git: PathBuf,
}

impl CountedLanes {
    fn new() -> Self {
        let f = ShimFixture::new();
        f.install_shim();
        fs::write(f.primary.join(".gitignore"), "/target\n/.worktrees\n").unwrap();
        run_real_git(&f.primary, &["add", ".gitignore"]);
        run_real_git(
            &f.primary,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "ignore build output",
            ],
        );
        fs::write(
            f.primary.join(".treetender.local.toml"),
            "version = 1\n[[resources]]\nid = 'build-output'\nkind = 'file'\nscope = 'linked'\n[resources.adapter]\ntype = 'directory'\npath = 'target'\n",
        )
        .unwrap();
        f.tt_ok(&f.primary, &["enroll"]);
        let log = f.temp.path().join("git.log");
        let git = f.temp.path().join("logging-git");
        fs::write(
            &git,
            format!(
                "#!/bin/sh\necho \"$*\" >> {log:?}\nexec {:?} \"$@\"\n",
                real_git_path()
            ),
        )
        .unwrap();
        fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
        Self { f, log, git }
    }

    fn add(&self, name: &str) -> PathBuf {
        let lane = self.f.primary.join(".worktrees").join(name);
        run_real_git(
            &self.f.primary,
            &["worktree", "add", "-b", name, lane.to_str().unwrap()],
        );
        self.f.tt_ok(&lane, &["register"]);
        self.f.tt_ok(&lane, &["prepare", "--apply"]);
        lane
    }

    fn git_calls(&self, lane: &Path, args: &[&str]) -> usize {
        fs::write(&self.log, "").unwrap();
        let out = Command::new(treetender_bin())
            .env("TREETENDER_GIT", &self.git)
            .args(["--json", "--state-dir"])
            .arg(&self.f.state)
            .arg("--repo")
            .arg(lane)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        fs::read_to_string(&self.log).unwrap().lines().count()
    }
}

#[test]
fn registering_and_planning_start_no_more_git_processes_when_other_lanes_exist() {
    let lanes = CountedLanes::new();
    let first = lanes.add("one");
    let register = lanes.git_calls(&first, &["register"]);
    let plan = lanes.git_calls(&first, &["plan", "clean"]);
    for name in ["two", "three", "four", "five"] {
        lanes.add(name);
    }
    assert_eq!(lanes.git_calls(&first, &["register"]), register);
    assert_eq!(lanes.git_calls(&first, &["plan", "clean"]), plan);
}

#[test]
fn a_lane_that_tracks_a_managed_path_stops_excluding_it() {
    let f = ShimFixture::new();
    f.install_shim();
    fs::write(
        f.primary.join(".treetender.local.toml"),
        "version = 1\n[[resources]]\nid = 'env-file'\nkind = 'file'\nscope = 'linked'\n[resources.adapter]\ntype = 'file'\nsource = 'README.md'\ndestination = '.env.local'\nmode = 'copy'\n",
    )
    .unwrap();
    f.tt_ok(&f.primary, &["enroll"]);
    let lane = f.primary.join(".worktrees/lane");
    run_real_git(
        &f.primary,
        &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
    );
    f.tt_ok(&lane, &["register"]);
    f.tt_ok(&lane, &["prepare", "--apply"]);
    let exclude = f.primary.join(".git/info/exclude");
    assert!(
        fs::read_to_string(&exclude)
            .unwrap()
            .contains("/.env.local\n")
    );

    run_real_git(&lane, &["add", "--force", ".env.local"]);
    f.tt_ok(&lane, &["register"]);
    let text = fs::read_to_string(&exclude).unwrap();
    assert!(!text.contains("/.env.local"), "{text}");
    assert!(text.contains("/.treetender.local.toml"), "{text}");
}

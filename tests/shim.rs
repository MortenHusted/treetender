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

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_treetender"))
}

struct Fixture {
    _temp: TempDir,
    primary: PathBuf,
    lane: PathBuf,
    state: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("primary");
        let lane = temp.path().join("lane");
        let state = temp.path().join("registry");
        fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "-b", "main"]);
        git(
            &primary,
            &["config", "user.email", "fixture@example.invalid"],
        );
        git(&primary, &["config", "user.name", "TreeTender fixture"]);
        fs::write(primary.join("README.md"), "private fixture input\n").unwrap();
        fs::write(
            primary.join("treetender.toml"),
            r#"version = 1
[[resources]]
id = "context"
kind = "agent"
[resources.adapter]
type = "file"
source = "README.md"
destination = "generated/AGENTS.md"
mode = "copy"

[[tasks]]
id = "compile"
kind = "build"
command = ["sh", "-c", "mkdir -p artifacts && printf built > artifacts/app"]
inputs = ["README.md"]
outputs = ["artifacts/app"]
"#,
        )
        .unwrap();
        git(&primary, &["add", "README.md", "treetender.toml"]);
        git(
            &primary,
            &["-c", "core.hooksPath=/dev/null", "commit", "-m", "fixture"],
        );
        // Disposable Git fixture, deliberately unrelated to the user's managed lanes.
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-b",
                "fixture-lane",
                lane.to_str().unwrap(),
            ],
        );
        Self {
            _temp: temp,
            primary,
            lane,
            state,
        }
    }
    fn call(&self, path: &Path, args: &[&str]) -> Output {
        binary()
            .arg("--state-dir")
            .arg(&self.state)
            .arg("--repo")
            .arg(path)
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    }
    fn ok(&self, path: &Path, args: &[&str]) -> Value {
        let output = self.call(path, args);
        assert!(
            output.status.success(),
            "{:?}: {} {}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"].clone()
    }
    fn reviewed_call(&self, path: &Path, args: &[&str]) -> Output {
        let plan = self.ok(path, args);
        let mut command = args.to_vec();
        command.extend([
            "--apply",
            "--expect-fingerprint",
            plan["fingerprint"].as_str().unwrap(),
        ]);
        self.call(path, &command)
    }
    fn reviewed(&self, path: &Path, args: &[&str]) -> Value {
        let output = self.reviewed_call(path, args);
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"].clone()
    }
}

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn agent_discovery_is_structured_and_does_not_open_registry() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("uncreated");
    let output = binary()
        .arg("--state-dir")
        .arg(&state)
        .args(["--json", "agent", "schema"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["result"]["protocol"], "treetender-cli/v1");
    assert!(!state.exists());
    let output = binary()
        .args(["--json", "agent", "read", "treetender://adapter"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        json["result"]["text"]
            .as_str()
            .unwrap()
            .contains("ownership")
    );
}

#[test]
fn invalid_agent_arguments_return_json_and_nonzero_status() {
    let output = binary()
        .args(["--json", "unknown-command"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let json: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(json["ok"], false);
    assert_eq!(json["error"]["code"], "invalid_arguments");
}

#[test]
fn init_preserves_existing_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("treetender.toml");
    fs::write(&path, "valuable existing config").unwrap();
    let output = binary()
        .arg("--repo")
        .arg(temp.path())
        .args(["--json", "init"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "valuable existing config"
    );
}

#[test]
fn full_cli_flow_retains_on_stop_and_protects_primary_on_clean() {
    let fixture = Fixture::new();
    let primary = fixture.ok(&fixture.primary, &["register"]);
    assert_eq!(primary["primary"], true);
    fixture.ok(&fixture.primary, &["prepare", "--apply"]);
    let lane = fixture.ok(&fixture.lane, &["register"]);
    assert_eq!(lane["primary"], false);
    let plan = fixture.ok(&fixture.lane, &["prepare"]);
    assert_eq!(plan["operation"], "prepare");
    assert!(!fixture.lane.join("generated/AGENTS.md").exists());
    fixture.ok(&fixture.lane, &["prepare", "--apply"]);
    assert!(fixture.lane.join("generated/AGENTS.md").exists());
    fixture.ok(&fixture.lane, &["build", "--apply"]);
    let status = fixture.ok(&fixture.lane, &["status"]);
    assert_eq!(status["builds"][0]["state"], "fresh");
    assert_eq!(
        fs::read_to_string(fixture.lane.join("artifacts/app")).unwrap(),
        "built"
    );
    fs::write(
        fixture.lane.join("README.md"),
        "updated source after build\n",
    )
    .unwrap();
    let status = fixture.ok(&fixture.lane, &["status"]);
    assert_eq!(status["builds"][0]["state"], "stale");
    fixture.ok(&fixture.lane, &["stop", "--apply"]);
    assert!(fixture.lane.join("generated/AGENTS.md").exists());
    fixture.reviewed(&fixture.lane, &["clean", "--keep", "context"]);
    assert!(fixture.lane.join("generated/AGENTS.md").exists());
    let unreviewed = fixture.call(&fixture.lane, &["clean", "--apply"]);
    assert!(!unreviewed.status.success());
    assert!(fixture.lane.join("generated/AGENTS.md").exists());
    fixture.reviewed(&fixture.lane, &["clean"]);
    assert!(!fixture.lane.join("generated/AGENTS.md").exists());
    fixture.reviewed(&fixture.primary, &["clean"]);
    assert!(fixture.primary.join("generated/AGENTS.md").exists());
    assert_eq!(
        fs::read_to_string(fixture.primary.join("README.md")).unwrap(),
        "private fixture input\n"
    );
    let history = fixture.ok(&fixture.lane, &["history"]);
    assert!(!history.as_array().unwrap().is_empty());
}

#[test]
fn saved_plan_refuses_changed_inputs_and_preserves_edited_output() {
    let fixture = Fixture::new();
    fixture.ok(&fixture.lane, &["register"]);
    let saved = fixture._temp.path().join("prepare.json");
    fixture.ok(
        &fixture.lane,
        &["plan", "prepare", "--out", saved.to_str().unwrap()],
    );
    fs::write(fixture.lane.join("README.md"), "changed after review").unwrap();
    let result = fixture.call(&fixture.lane, &["apply", saved.to_str().unwrap()]);
    assert!(!result.status.success());
    assert!(!fixture.lane.join("generated/AGENTS.md").exists());
    fixture.ok(&fixture.lane, &["prepare", "--apply"]);
    fs::write(fixture.lane.join("generated/AGENTS.md"), "user edits").unwrap();
    let _ = fixture.reviewed_call(&fixture.lane, &["clean"]);
    assert_eq!(
        fs::read_to_string(fixture.lane.join("generated/AGENTS.md")).unwrap(),
        "user edits"
    );
}

#[test]
fn tui_refuses_nonterminal_and_returns_structured_error() {
    let fixture = Fixture::new();
    let output = fixture.call(&fixture.primary, &["tui"]);
    assert!(!output.status.success());
    let json: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(json["ok"], false);
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("terminal")
    );
}

#[test]
fn failed_build_returns_nonzero_with_durable_structured_outcome() {
    let fixture = Fixture::new();
    let path = fixture.lane.join("treetender.toml");
    let mut manifest = fs::read_to_string(&path).unwrap();
    manifest
        .push_str("\n[[tasks]]\nid='failed-check'\nkind='check'\ncommand=['sh','-c','exit 17']\n");
    fs::write(path, manifest).unwrap();
    fixture.ok(&fixture.lane, &["register"]);
    let output = fixture.call(&fixture.lane, &["check", "--apply"]);
    assert!(!output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["ok"], false);
    assert_eq!(json["result"]["success"], false);
    assert_eq!(json["result"]["failure"]["code"], "command_failed");
    let history = fixture.ok(&fixture.lane, &["history"]);
    assert_eq!(
        history.as_array().unwrap().last().unwrap()["state"],
        "failed"
    );
    assert!(!fixture.lane.join("generated/AGENTS.md").exists());
}

#[test]
fn saved_build_plan_rejects_a_different_executable_on_path() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    fs::write(
        fixture.lane.join("treetender.toml"),
        "version=1\n[[tasks]]\nid='build'\nkind='build'\ncommand=['fixture-builder']\n",
    )
    .unwrap();
    fixture.ok(&fixture.lane, &["register"]);
    let first = fixture._temp.path().join("first");
    let second = fixture._temp.path().join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    for (dir, text) in [(&first, "first"), (&second, "second")] {
        let path = dir.join("fixture-builder");
        fs::write(&path, format!("#!/bin/sh\nprintf {text} > ran-builder\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let saved = fixture._temp.path().join("build-plan.json");
    let invoke = |directory: &Path, args: &[&str]| {
        let path = std::env::join_paths(
            std::iter::once(directory.to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        binary()
            .arg("--state-dir")
            .arg(&fixture.state)
            .arg("--repo")
            .arg(&fixture.lane)
            .arg("--json")
            .args(args)
            .env("PATH", path)
            .output()
            .unwrap()
    };
    let plan = invoke(&first, &["plan", "build", "--out", saved.to_str().unwrap()]);
    assert!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let output = invoke(&second, &["apply", saved.to_str().unwrap()]);
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "stale_plan");
    assert!(!fixture.lane.join("ran-builder").exists());
}

#[test]
fn passive_inventory_is_registered_visible_and_detached_without_backends() {
    let f = Fixture::new();
    fs::write(
        f.lane.join("treetender.toml"),
        include_str!("../examples/inventory.toml"),
    )
    .unwrap();
    f.ok(&f.lane, &["register"]);
    let status = f.ok(&f.lane, &["status"]);
    assert_eq!(status["resources"], serde_json::json!([]));
    assert_eq!(status["observations"], serde_json::json!({}));
    assert_eq!(status["issues"], serde_json::json!([]));
    let records = status["declarations"]["resources"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|r| r.get("adapter").is_none()));
    let schema = f.ok(&f.lane, &["agent", "schema"]);
    assert_eq!(
        schema["resource_registration"]["passive"]["lifecycle_authority"],
        false
    );
    let output = binary()
        .arg("--repo")
        .arg(&f.lane)
        .arg("--state-dir")
        .arg(&f.state)
        .arg("status")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("passive"));
    assert!(text.contains("manager: Docker Compose"));
    assert!(text.contains("purpose: Test data dedicated to this lane"));
    let clean = f.ok(&f.lane, &["plan", "clean"]);
    assert_eq!(clean["steps"], serde_json::json!([]));
    fs::write(f.lane.join("treetender.toml"), "version=1\n").unwrap();
    f.ok(&f.lane, &["register"]);
    assert_eq!(
        f.ok(&f.lane, &["status"])["declarations"]["resources"],
        serde_json::json!([])
    );
}

#[test]
fn on_request_flag_shows_in_inspect_plans_and_status() {
    let f = Fixture::new();
    fs::write(
        f.lane.join("treetender.toml"),
        r#"version = 1
[[resources]]
id = "context"
kind = "agent"
on_request = true
[resources.adapter]
type = "file"
source = "README.md"
destination = "generated/AGENTS.md"
"#,
    )
    .unwrap();
    let status_text = || {
        let output = binary()
            .arg("--repo")
            .arg(&f.lane)
            .arg("--state-dir")
            .arg(&f.state)
            .arg("status")
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(
        f.ok(&f.lane, &["inspect"])["manifest"]["resources"][0]["on_request"],
        true
    );
    f.ok(&f.lane, &["register"]);
    let plan = f.ok(&f.lane, &["plan", "prepare"]);
    assert_eq!(plan["steps"], serde_json::json!([]));
    assert_eq!(plan["manifest"]["resources"][0]["on_request"], true);
    assert!(
        plan["exclusions"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("--only context")
    );
    assert_eq!(
        f.ok(&f.lane, &["status"])["declarations"]["resources"][0]["on_request"],
        true
    );
    assert!(status_text().contains("context · on request · not prepared"));

    f.ok(&f.lane, &["prepare", "--only", "context", "--apply"]);
    assert!(f.lane.join("generated/AGENTS.md").exists());
    let text = status_text();
    assert!(text.contains("context · prepared · Owned"), "{text}");
    assert!(text.contains(" · on request"), "{text}");
    assert!(!text.contains("not prepared"), "{text}");
}

#[test]
fn reviewed_adopt_lets_clean_reclaim_existing_build_output() {
    let f = Fixture::new();
    fs::write(
        f.lane.join(".treetender.local.toml"),
        "version = 1\n[[resources]]\nid = \"cargo-target\"\nkind = \"file\"\n[resources.adapter]\ntype = \"directory\"\npath = \"target\"\n",
    )
    .unwrap();
    fs::write(f.lane.join(".gitignore"), "/target\n").unwrap();
    fs::create_dir_all(f.lane.join("target/release")).unwrap();
    fs::write(f.lane.join("target/release/app"), vec![7u8; 64 * 1024]).unwrap();
    f.ok(&f.lane, &["register"]);
    let unreviewed = f.call(&f.lane, &["adopt", "--only", "cargo-target", "--apply"]);
    assert!(!unreviewed.status.success());
    assert!(!f.lane.join("target/.treetender-owner.json").exists());
    f.reviewed(&f.lane, &["adopt", "--only", "cargo-target"]);
    assert!(f.lane.join("target/.treetender-owner.json").exists());
    let status = f.ok(&f.lane, &["status", "--usage"]);
    assert!(status["usage"]["cargo-target"].as_u64().unwrap() >= 64 * 1024);
    assert_eq!(status["resources"][0]["state"], "prepared");
    assert!(f.ok(&f.lane, &["status"]).get("usage").is_none());
    f.reviewed(&f.lane, &["clean", "--only", "cargo-target"]);
    assert!(!f.lane.join("target").exists());
    assert!(f.lane.join("README.md").exists());
}

#[test]
fn env_prints_named_lane_values_for_other_tools() {
    let f = Fixture::new();
    let registered = f.ok(&f.lane, &["register", "--name", "feature-x"]);
    assert_eq!(registered["name"], "feature-x");
    let values = f.ok(&f.lane, &["env"]);
    assert_eq!(values["TREETENDER_WORKSPACE_NAME"], "feature-x");
    assert_eq!(values["TREETENDER_WORKSPACE_IDENT"], "feature_x");
    assert_eq!(values["TREETENDER_WORKSPACE_ID"], registered["id"]);
    let renamed = f.call(&f.lane, &["register", "--name", "other"]);
    assert!(!renamed.status.success());
    let dotenv = binary()
        .arg("--state-dir")
        .arg(&f.state)
        .arg("--repo")
        .arg(&f.lane)
        .arg("env")
        .output()
        .unwrap();
    assert!(dotenv.status.success());
    let text = String::from_utf8(dotenv.stdout).unwrap();
    assert!(
        text.lines()
            .any(|line| line == "TREETENDER_WORKSPACE_NAME=feature-x")
    );
    assert!(
        text.lines()
            .any(|line| line.starts_with("TREETENDER_WORKSPACE_PATH="))
    );
}

#[test]
fn removed_lane_unregisters_by_id_after_review_and_keeps_its_history() {
    let f = Fixture::new();
    let id = f.ok(&f.lane, &["register"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    git(
        &f.primary,
        &["worktree", "remove", "--force", f.lane.to_str().unwrap()],
    );
    let by_id = Path::new(&id);
    let unreviewed = f.call(by_id, &["unregister", "--apply"]);
    assert!(!unreviewed.status.success());
    assert!(String::from_utf8_lossy(&unreviewed.stderr).contains("review_required"));
    f.reviewed(by_id, &["unregister"]);
    let listed = f.ok(&f.primary, &["list"]);
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .all(|workspace| workspace["id"] != id.as_str())
    );
    let history = f.ok(by_id, &["history"]);
    assert_eq!(
        history.as_array().unwrap().last().unwrap()["operation"],
        "unregister"
    );

    for (repo, code) in [
        (by_id, "unregistered"),
        (f.lane.as_path(), "checkout_not_found"),
    ] {
        let refused = f.call(repo, &["plan", "unregister"]);
        assert!(!refused.status.success());
        let error: Value = serde_json::from_slice(&refused.stderr).unwrap();
        assert_eq!(error["error"]["code"], code, "{error}");
        assert!(
            !error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("fatal"),
            "{error}"
        );
    }
}

#[test]
fn treetender_git_override_is_honored_and_sets_passthrough() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let log = f._temp.path().join("git-wrapper.log");
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let wrapper = f._temp.path().join("fake-git");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$TREETENDER_GIT_PASSTHROUGH\" != \"1\" ]; then\n  echo \"missing passthrough\" >&2\n  exit 42\nfi\necho \"$*\" >> {:?}\nexec {:?} \"$@\"\n",
            log.to_str().unwrap(),
            real_git
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let output = binary()
        .env("TREETENDER_GIT", &wrapper)
        .arg("--json")
        .arg("--state-dir")
        .arg(&f.state)
        .arg("--repo")
        .arg(&f.lane)
        .arg("register")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let logged = fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("rev-parse"),
        "expected git log, got: {logged}"
    );
}

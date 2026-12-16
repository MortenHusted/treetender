# Changelog

## 0.7.0 - 2026-12-16

- `register`, `prepare`, `clean` and the other commands that refresh the managed excludes no longer start one Git process per managed path in every lane while they hold the registry lock. A path that is already excluded is checked only in the primary and the checkout that changed. Before, a repository with 55 lanes on a machine where starting Git takes 0.26 s held the lock for minutes, and every other caller failed with `registry_busy`.
- Planning no longer starts about ten Git processes for every registered workspace to read its declarations. A checkout whose identity markers and `.git` entry match its record is read directly. Git is still asked when they do not match, and before any effect. With 405 registered workspaces, one `plan clean` took 53 seconds under the registry lock.
- `treetender stale` lists the linked worktrees of every enrolled repository as ready, recent, unmerged or kept, with their size and the reason. Ready means merged, clean, without a process in it and unused for two days; a squash-merged lane counts as merged. `stale --refresh` fetches each default branch, judges and measures the lanes and saves the survey, so a scheduled job keeps the list current. It changes no checkout, branch, claim or build output.
- In a terminal, `treetender stale` opens the list as a checklist with the ready lanes ticked and a running total of their size. Enter reviews the choice and `y` confirms it; `q` quits with nothing changed. `--list` prints it as text.
- `treetender stale --apply --expect-fingerprint FINGERPRINT` removes the checkouts of the ready lanes in the reviewed list and keeps their branches. `--keep REPO/LANE` leaves a lane out and `--only REPO/LANE` names the lanes to remove, which can include recent ones. Each lane is judged again right before its removal and kept when it changed. While another session holds the registry, it waits up to five minutes per lane. This is the first time TreeTender removes a checkout.
- The list counts the ignored files that go with a removed checkout, and the review step and `--json` name them. They do not block a removal, but a lane where a new one appeared after the survey is kept.
- An unmerged lane unused for two days offers the build output it owns in the same list, unticked. Choosing it, or naming it with `--only`, clears those directories and leaves the checkout, its commits and its uncommitted files alone.
- `treetender stale --json` serves agents: each lane has the `id` that `--only` and `--keep` take, a summary gives the age of the survey and what is on offer, and progress goes to stderr as one JSON object per line. `--offered` leaves out the lanes that offer nothing, in the text and the JSON, with the same fingerprint. Errors name the next command, and `agent schema` describes the steps, with the person's yes before `--apply`.
- After an apply that was cut off, the list leaves out lanes whose checkout is gone and judges the lane it was working on again.
- `treetender enroll --remove-command PROGRAM [-- ARGS]` stores the command that removes one lane of the repository, so its services and databases go with it. Without one, TreeTender cleans what the lane owns and runs `git worktree remove` without `--force`.
- Enrolling a repository again keeps the placement directory, allowed roots and removal command that are not passed. Before, leaving out `--placement-dir` or `--allow-root` reset them. `unenroll` followed by `enroll` still does.

## 0.6.0 - 2026-12-08

- A resource takes `on_request = true` to stay out of a `prepare` without `--only`. The plan lists it under exclusions with the `--only` that prepares it, and inspects neither the resource nor its dependencies. A lane can then declare an image built from the lane without building it, or needing Docker, every time a lane is created. `--only ID` or `--only kind:KIND` prepares it with its dependencies. Every other operation treats it like any other resource, and a `clean` without `--only` removes it once it is prepared.
- A resource without `on_request` cannot depend on one with it. Manifest validation refuses that with error code `dependency`, naming both resources.
- `start` leaves out a resource without a receipt before inspecting it, as `stop` and `clean` already did. A lane that declares a resource it never prepared now starts while that resource's provider is down. Before, the failed inspection blocked the start.
- `status` prints an on-request resource that was never prepared as `on request · not prepared`, and marks its receipt `on request` once it is prepared. The agent schema names the field.

## 0.5.0 - 2026-12-06

- An enrolled repository stays under Git worktree enforcement after `mv` of its primary checkout and `git worktree repair` of its lanes. The shim finds the enrollment by the repository's identity marker, enforces placement at the new location, and prints the `enroll` command that records the move; `enroll` and `unenroll` act on the moved enrollment. Before, the moved repository dropped out of enforcement and `git worktree remove --force` removed lanes that still owned claims.
- The `git worktree remove` guard finds a lane registered at another path by its Git-dir marker and refuses until `treetender --repo PATH register` records its new location.
- Registering a checkout of a moved repository points its linked records at the live common directory, so a lane removed before the move can be cleaned and unregistered instead of staying blocked by `checkout_location_unknown`. A lane that moved with the repository stays blocked until it is registered at its new path. Records left behind when 0.4.1 or earlier registered the moved repository follow it the next time the repository is registered, and `reconcile` prints that exact `register` command for them.
- `reconcile` reports moved checkouts under `relocated_workspaces` with the exact `register` command for each. A vanished record that cannot be proven gone carries the reason as `issue`, and one that may have moved points at `register` instead of `clean`, `forget` or `unregister`. The `git worktree prune` warning does the same, read after Git prunes.
- Registering a repository moved behind a symlink at its old path no longer fails with `identity_conflict`.
- `git worktree remove` no longer refuses a lane for its passive, shared or borrowed references, including those it inherits from the primary checkout's `.treetender.local.toml`. Git removes the checkout, the record keeps the references, and the shim lists them with the `treetender --repo ID unregister` that releases them after review. Before, such a lane could only be removed by editing the overlay every lane inherits or by bypassing the whole guard. Owned claims and user-edited managed copies still refuse removal, and a record that holds nothing is still unregistered automatically.
- The `git worktree remove` guard reads the record of the checkout being removed by its Git identity, so a kept record at the same path cannot stand in for a newer lane that owns claims.
- `--repo` naming a workspace ID that is not registered fails with `unregistered`, and a path that does not exist with `checkout_not_found`, instead of a Git error.
- `reconcile` and the `git worktree prune` warning point a vanished record that holds only references at `unregister` instead of `forget --only <resource>`.

## 0.4.1 - 2026-12-03

- Preserve stable `PATH` symlink targets (such as `/opt/homebrew/bin/git` and `/opt/homebrew/bin/treetender`) when `treetender shim install` records `real_git` and creates the `git` shim symlink, using `canonicalize()` only for self-recursion checks so the shim survives Homebrew or package-manager upgrades.
- Fall back gracefully to `PATH` discovery if a previously recorded `real_git` path in `shim.json` is no longer executable.

## 0.4.0 - 2026-12-03

- Add host-reproducible local Git worktree enforcement via a compiled multicall `git` shim (`treetender shim install`, `uninstall`, `status`) and per-repository enrollment (`treetender enroll`, `unenroll`) keyed by canonical Git common directory without adding tracked files to team repositories. Non-`worktree` Git commands fast-path straight into `exec` of the recorded real Git executable with zero extra subprocesses.
- Enforce consistent `<primary>/.worktrees/<name>` placement pre-Git on enrolled repositories (configurable via `--placement-dir` and machine-local `--allow-root`, or bypassed once with `TREETENDER_ALLOW_EXTERNAL_WORKTREE=1`), register created checkouts silently on success, and return recoverable retry guidance if registration fails after Git creates the checkout.
- Guard `git worktree remove` pre-Git against owned resource claims, hash-detected user edits to managed file copies, and declared passive/borrowed references (even with `--force` unless `TREETENDER_SKIP_REMOVE_GUARD=1`), and automatically unregister clean removed lanes so names and port leases are freed immediately.
- Enforce placement and preserve workspace UUID across `git worktree move`, preserve records/claims with recovery guidance on `git worktree prune` (auto-unregistering only clean pruned records), and add `treetender reconcile` (CLI + `--json`) to surface untracked checkouts and vanished workspaces.
- Maintain a delimited `# >>> treetender managed` block in `$GIT_COMMON_DIR/info/exclude` for `.treetender.local.toml` and actively claimed untracked file, symlink and directory destinations without touching tracked `.gitignore`, so managed lane plumbing does not count as dirty.
- Route TreeTender's internal Git calls through explicit downstream Git resolution (`TREETENDER_GIT`, private `shim.json`, `TREETENDER_GIT_PASSTHROUGH=1`) to prevent shim recursion, and split `apply.lock` from `registry.lock` so concurrent `register`, `list` and `history` calls succeed while long `apply` runs execute.

## 0.3.0 - 2026-10-28

- Add `unregister`, which drops the record of a linked checkout already removed through Git after a reviewed plan. It releases the workspace's port leases and references, so a checkout created later at the same path takes the name back instead of registering as `NAME-2`. It refuses while the checkout exists or still owns a claim; history stays readable by ID.

- Clean retires the receipt of an owned directory that a tool such as `cargo clean` recreated without its marker, and keeps the directory. It previously blocked prepare and clean until a reviewed forget.

- `status --usage` counts a hard-linked file once, as `du` does. The docs now state that blocks a tree shares with other lanes through copy-on-write clones or hard links count in full, so the figure can exceed what a clean frees.

- Add Portman lane roots: a lane-owned config directory whose services TreeTender starts with `portman up` in that root, stops by explicit name, and forgets with `down --forget --root` before removing the directory.

- Add PostgreSQL database resources managed through `psql`, with an ownership marker in the database comment, a same-session recheck before `DROP DATABASE`, and reviewed adoption of existing lane-named databases. CI exercises them against a disposable cluster.

- File resources gain `mode = "template"`, which renders workspace placeholders and port leases into a private copy, link to directories as well as files, and take `optional = true` to skip an absent source.

- Lease named host ports to each workspace from a declared `[ports.NAME] range`. Leases are stable per lane, skip ports held by other workspaces or occupied by listeners, survive stop and clean, and are released by removing the declaration or `forget --only port:NAME`. Use them as `{port:NAME}` and `TREETENDER_PORT_NAME`.

- Linked checkouts inherit the primary checkout's private `.treetender.local.toml`, between their own two manifests. Declarations and tasks take `scope = "linked" | "primary"` to apply to one side only.
- Workspaces get a name at first registration (`register --name`, or derived from the directory), unique per repository and fixed afterwards. Targets accept `{workspace_name}` and `{workspace_ident}`.
- Tasks and adapter commands receive `TREETENDER_WORKSPACE_*` and `TREETENDER_REPOSITORY_ID` environment variables; `treetender env` prints them as dotenv lines.

- Add owned directory resources for per-lane build and dependency output, proven by an ownership marker and removed descriptor-relatively on clean. A reviewed `adopt --only RESOURCE` claims existing ignored, untracked output; `status --usage` reports allocated bytes.

## 0.2.0 - 2026-10-25

- Add adapter-free passive resource declarations with purpose/manager notes, CLI/TUI accounting and agent discovery. Passive references never allocate, observe or mutate backend resources and remain protective during cleanup.

## 0.1.0 - 2026-10-25

- Initial Rust CLI, TUI and structured agent interface.
- Central registry for Git identities, resource ownership, protected references and operation history.
- Explicit file copy/link resources and versioned JSON adapters for user-provided backends.
- Prepare, build, check, start and stop lifecycles, with declared artifact freshness and retain-by-default stop behavior.
- Reviewed cleanup and non-destructive forget, with primary/shared safeguards and interrupted-effect recovery.
- Read-only Portman service observation and disposable database/storage namespace examples.
- MIT license, public contribution and security guidance, and Linux/macOS CI.

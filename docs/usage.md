# Working with TreeTender

TreeTender keeps a local registry of Git workspaces, their resource ownership and lifecycle operations. Git owns checkout metadata. External tools own supervision and backend operations.

## Register existing relationships

Start by declaring which resources the lane uses and calling `register`. It records associations without executing adapter commands, creating databases or adopting existing objects. Use shared/borrowed declarations when another tool manages the lifecycle. `list` and `status` expose the recorded relationships; live observations are separate evidence and may be unavailable.

For accounting only, omit `adapter` and provide `id`, `kind` and `target`. Optional `description` records purpose and `manager` identifies the responsible tool/person. `target` supports stable workspace/repository placeholders; ports on passive declarations are informational. Use [the inventory example](../examples/inventory.toml) as a starting point. `register` updates the snapshot; it never invokes a passive resource. CLI/TUI label these entries passive and JSON lists them in `declarations`, without allocation receipts or observations.

Passive resources are excluded from prepare/start/stop/cleanup regardless of ownership mode. Passive-only dependency graphs are accounting relationships; operations requiring an actually ready prerequisite need an observer and block without one. A retained passive dependent can block deletion of its parent. Update live associations by editing the manifest and registering again; registered associations survive checkout disappearance until explicitly forgotten. Existing managed receipts survive removing an adapter and require deliberate reconciliation. External receipt import remains unavailable.

## Lane names, private overlays and lane values

Each workspace gets a name at its first registration, derived from the checkout directory (`feature/Login` becomes `feature-login`) or chosen with `register --name NAME`. Names are unique within a repository and fixed afterwards, so `{workspace_name}` and `{workspace_ident}` targets survive moves.

Private declarations for a repository whose team does not track `treetender.toml` go in the primary checkout's ignored `.treetender.local.toml`. Linked checkouts inherit it between their own `treetender.toml` and `.treetender.local.toml`; a later file replaces an earlier declaration with the same ID. Use `scope = "linked"` for declarations only lanes should get, such as an isolated database, and `scope = "primary"` for the primary's own:

```toml
# primary checkout: .treetender.local.toml
version = 1
[[resources]]
id = "cargo-target"
kind = "file"
scope = "linked"
[resources.adapter]
type = "directory"
path = "target"
```

### Port leases

Declare named ports and the range to lease them from:

```toml
[ports.web]
range = [3900, 4099]
```

`register` leases each name to the workspace: the same lane starts from the same position in the range, skips ports that another workspace holds or a local listener occupies, and keeps its lease across restarts, stop and clean. Two lanes never share a leased port, even while one is stopped. A lease moves only when its range changes, and is released when its name leaves the declarations or by `forget --only port:web`. Use the lease as `{port:web}` in targets and as `TREETENDER_PORT_WEB` in commands.

Tasks and adapter commands receive the lane values as `TREETENDER_*` environment variables. `treetender env` prints them as dotenv lines for direnv, mise or a process manager's env file; `--json env` returns an object.

## Review and execute

```sh
treetender --repo . init
treetender --repo . inspect
treetender --repo . register
treetender --repo . prepare
treetender --repo . prepare --apply
treetender --repo . build --apply
treetender --repo . check --apply
treetender --repo . start --apply
treetender --repo . stop --apply
treetender --repo . clean --keep database
```

Lifecycle commands produce a plan until `--apply` is supplied. Preparation never starts services. Stop retains persistent data and the checkout. Cleanup is explicit and can retain any named resource, including a database, storage prefix, volume or file. Primary, shared and borrowed resources are excluded from destruction. `clean --apply`, `forget --apply`, `adopt --apply` and `unregister --apply` require `--expect-fingerprint FINGERPRINT` from an earlier reviewed plan; applying a saved plan is equivalent.

For a separately reviewed operation, save and apply the exact plan:

```sh
treetender plan clean --only scratch-storage --out cleanup.json
treetender apply cleanup.json
```

Changed manifests, ownership or registry state can invalidate a saved plan. Generate a new plan and review its effects. Never edit a plan to bypass a blocker.

Unrelated operation history does not invalidate a plan. Conflicting claims, ownership, relevant references, executable resolution or material inputs do. A busy registry returns `registry_busy` after a bounded wait; retry after the other operation completes.

## Prepare a resource only on request

Set `on_request = true` on a resource that is slow to prepare or needs a service that is not always running, such as an image built from the lane. A prepare without `--only` leaves it out. The plan lists it under exclusions with the `--only` that prepares it, and does not inspect the resource or its dependencies.

```toml
[[resources]]
id = "image"
kind = "custom"
target = "image:app-{workspace_name}"
on_request = true
[resources.adapter]
type = "script"
command = ["my-image-adapter"]
capabilities = ["inspect", "prepare", "destroy"]
```

To prepare the resource, select it by ID or kind, as in `prepare --only image --apply` or `prepare --only kind:custom --apply`. The plan also prepares its dependencies, as for any selected resource. After that, every other operation treats it like any other resource, and a `clean` without `--only` removes it.

Before it is prepared, `start`, `stop` and `clean` leave it out without inspecting it, because it has no receipt, so a lane that never prepared it starts while its provider is down. `status` still inspects it, and reports an issue if its provider cannot answer. Once it is prepared, `start`, `stop` and `clean` inspect it like any other resource and block while its provider cannot answer.

The field applies to every resource, with or without an adapter. A resource without `on_request` cannot depend on one with it, because a prepare without `--only` would then have to prepare that dependency. Validation refuses such a manifest with error code `dependency`. An on-request resource can depend on any resource. `status` reads the declarations that `register` stored, so register again after you change the field.

## Retain data while releasing ownership

When a generated file is edited, a provider reports a recorded resource missing, or an uncertain instance cannot be reconciled, explicitly forget its claim without deleting the instance:

```sh
treetender plan forget --only storage --out forget.json
# Review the released claims/ports and retained instance.
treetender apply forget.json
```

Forget requires an explicit resource selection, preserves the complete receipt in operation history, and does not grant ownership of an existing object to a later prepare. Primary workspace records remain protected. For an absent/replaced linked checkout, select its stable ID with `--repo ID`; forget can also release its stale borrowed references. Live references are changed in the declaration and refreshed through register.

## Unregister a removed checkout

A removed linked checkout keeps its record, and with it its name, port leases and registered references. A new checkout at the same path gets a new identity, so it would register as `NAME-2`. Once the checkout is gone, drop the old record by its ID:

```sh
treetender --repo WORKSPACE_ID unregister
treetender --repo WORKSPACE_ID unregister --apply --expect-fingerprint FINGERPRINT
```

The plan releases the workspace's port leases and references, then drops its record; a checkout registered later can take the name. It is blocked while the checkout still exists or its location is unknown, for the primary workspace, and while the workspace still owns a claim: clean or forget those first, since unregister never deletes or releases an allocation. Operation history stays readable with `treetender --repo WORKSPACE_ID history`.

## Local Git worktree enforcement

To track worktrees automatically across shell commands, scripts and agent tools—and prevent silent resource leaks on removal—install TreeTender's removable Git shim and enroll individual repositories:

```sh
treetender shim install
export PATH="$HOME/.local/share/treetender/shims:$PATH"
treetender shim status
treetender --repo /path/to/repo enroll
```

`shim install` records this host's real Git executable in private `shim.json` (override anytime with `TREETENDER_GIT`) and creates a `git` symlink pointing at `treetender`. Non-`worktree` Git commands fast-path straight into `exec` of real Git with zero extra subprocesses, and non-enrolled repositories pass through untouched. `treetender shim uninstall` removes the symlink and restores prior Git resolution.

In an enrolled repository (keyed by canonical Git common directory, with no tracked repository files; after the repository moves, the enrollment follows its identity marker to the new location, and the shim prints the `enroll` command that records the move):

- **`git worktree add`**: enforces placement under `<primary>/.worktrees/<name>` (configurable via `--placement-dir` or machine-local `--allow-root`, or bypassed once with `TREETENDER_ALLOW_EXTERNAL_WORKTREE=1`) before Git runs, then registers the new checkout silently on success. If Git succeeds and registration fails, the error prints the checkout path and an idempotent `treetender --repo PATH register` retry.
- **Managed excludes**: TreeTender maintains a delimited `# >>> treetender managed` block in `$GIT_COMMON_DIR/info/exclude` for `.treetender.local.toml` and actively claimed untracked file, symlink and directory destinations without touching tracked `.gitignore`, so lane plumbing does not make worktrees look dirty.
- **`git worktree remove`**: refuses before Git deletes the checkout (including with `--force`, unless `TREETENDER_SKIP_REMOVE_GUARD=1`) while owned claims or user-edited managed copies remain, and while the checkout is registered at another path, until `treetender --repo PATH register` records where it moved. The guard reads the checkout's own record by its Git identity, so a kept record at the same path does not stand in for it. Passive, shared and borrowed references, including those inherited from the primary checkout's `.treetender.local.toml`, do not refuse removal. Git removes the checkout, the record keeps them, and the shim lists them with the `treetender --repo WORKSPACE_ID unregister` that releases them after review. A record that holds nothing is unregistered automatically, so its name and port leases are freed.
- **`git worktree move` / `prune`**: `move` enforces placement on the destination and updates the registered path while keeping the workspace UUID; `prune` passes `--dry-run` through, warns and preserves registry records/claims for missing checkouts with attached resources, and auto-unregisters clean pruned records. Its warning, read after Git prunes, points a checkout that may have moved at `register` instead of `clean`.
- **`treetender reconcile`**: diffs `git worktree list` against the registry to report untracked checkouts (such as callers invoking `/usr/bin/git` by absolute path), relocated checkouts whose Git identity matches a record at another path, and vanished checkouts that still hold claims, without auto-adopting or auto-dropping external resources. A vanished checkout that cannot be proven gone carries the reason as `issue`, and one that may have moved points at `register` at its new location.

`treetender --repo PATH unenroll` disables enforcement without touching registered workspaces or resources.

Enrolling again changes only the settings you pass. `--placement-dir`, `--allow-root` and `--remove-command` keep their stored values when left out, also after the repository moved. To reset them, unenroll and enroll again.

## Find finished lanes

`treetender stale` lists the linked worktrees of every enrolled repository, with their size and what keeps each one. It shows the last saved survey at once and says how old it is. In a terminal it opens as a checklist; `--list`, or output that is not a terminal, prints it as text. `treetender stale --refresh` makes a new survey first: it fetches each repository's default branch, judges and measures every lane, and saves the result in the state directory. That can take minutes, so run it on a schedule, for example from cron:

```sh
0 7 * * * /opt/homebrew/bin/treetender stale --refresh >/dev/null
```

A refresh changes no checkout, branch, claim or build output. Besides the survey file it updates only the remote-tracking ref of the default branch.

| Standing | Meaning |
|---|---|
| `ready` | Merged and clean, no process works in it, and nothing used it for two days |
| `recent` | Like `ready`, but used within two days; a new lane without commits of its own is recent too |
| `unmerged` | Holds commits that are not proven to be in the default branch |
| `kept` | Cannot be proposed, with the reasons |

- **Merged** is proven locally against the freshly fetched default branch of `origin`, or of the only remote. The lane's HEAD is in that branch, merging it there changes nothing, or that branch has an equal patch for every commit. The last two cover squash merges and cherry-picks. A configured merge driver counts as a conflict, because one such as `merge=ours` can hide a change.
- **Used** is the latest change to the lane's HEAD, its reflog or the top level of a directory it owns. `git gc` rewrites reflogs, so after one lanes can show as recent for two days.
- **Kept** covers uncommitted changes, a process whose working directory is in the lane, a lock, another checkout inside the lane, an unfinished rebase, merge or bisect, and detached commits that are on no branch. An error keeps a lane too: a process list that cannot be read, a failed fetch, or a remote whose default branch is unknown. The other repositories are still surveyed.

When another session holds the registry, a refresh says that it is waiting and tries again, for up to five minutes in all. After that, the lanes it could not judge are kept with that reason.

The fetch never asks for a password or passphrase and gives up after two minutes. A scheduled job that has no SSH agent or credential helper therefore shows its lanes as kept with the fetch error.

In a survey, a lane's size counts blocks it shares with other lanes in full, as `status --usage` does. `--offered` leaves out the lanes that offer nothing and says how many. A repository that could not be judged stays visible with its error. `--json` returns the survey, with each lane's id, path, branch, HEAD, size in bytes and standing, and a summary of what is on offer.

**Ignored files** go with a removed checkout, and Git does not warn about them. A ready or recent lane therefore shows how many ignored paths it holds. The review step and `--json` name them, such as a local `.env`. They never change a lane's standing. Directories the lane owns, managed copies, symlinks and `.treetender.local.toml` are left out. A directory that matches an ignore pattern counts as one path, so a new file inside it is not noticed. A survey saves the first 20 names of a lane and how many more there are.

### Remove finished lanes

Nothing is removed until you confirm the list you reviewed. In a terminal, `treetender stale` opens it grouped by repository, with the ready lanes ticked and the space they hold in the title. Space ticks or unticks a lane. A recent lane starts unticked. An unmerged lane has a box only when it offers [idle build output](#clear-idle-build-output), and a kept lane has none. Enter shows what will happen to each ticked lane, in a list the arrow keys scroll, `y` confirms, Escape goes back, and `q` quits with nothing changed. The removals then run one by one in the ordinary terminal, where Ctrl-C interrupts the current one and skips the rest.

Agents and scripts confirm with the fingerprint that the printed list ends with:

```sh
treetender stale --list
treetender stale --apply --expect-fingerprint FINGERPRINT --keep app/spare
```

`--apply` removes the checkouts of the ready lanes and keeps their branches. `--keep REPO/LANE` leaves one out. `--only REPO/LANE` removes exactly the named lanes, and is the way to remove a recent one. The checkout of an unmerged lane is never removed here, and kept lanes are refused. The fingerprint covers each lane, its HEAD, its standing, the build output it offers and its ignored paths, so a new survey that finds the same keeps it valid.

Right before each removal TreeTender reads the lane again. If its HEAD, merge proof, uncommitted changes, processes or recent use differ from the survey, the lane is kept with the reason. A new ignored path keeps it too, and one that is gone does not. When the saved names were cut short, any difference keeps it. TreeTender compares with the default branch as the last refresh fetched it, and does not fetch again. A removal that fails is shown with its output, the remaining lanes continue, and the exit status is nonzero. When another session holds the registry, TreeTender says that it is waiting and tries the lane again for up to five minutes before it fails. The space gained is the sum of the surveyed sizes of the removed lanes, so blocks shared with other lanes make it an upper bound.

How a lane is removed belongs to its repository. If the repository has its own command that also drops services and databases, enroll it:

```sh
treetender --repo . enroll --remove-command scripts/worktrees/remove
treetender --repo . enroll --remove-command bin/lanes -- remove --quiet
```

TreeTender runs the program directly, without a shell, in the primary checkout. The last argument is the lane's path below the placement directory, such as `feature/login`. Arguments of your own go after `--`. A program with a `/` is relative to the primary checkout, and a bare name is looked up on `PATH`. Standard input is closed, there is no time limit, and `TREETENDER_STATE_DIR` names the registry in use, so the command can call `treetender` itself. TreeTender holds no lock while it runs. If the command fails while its output names `registry_busy` and the checkout is still there, TreeTender judges the lane again and repeats the command within those five minutes, so it must tolerate another run. A lane that the failed run left changed is reported as failed instead. When it exits with 0, TreeTender checks that the checkout is gone. A lane outside the placement directory is kept, because the command could not name it.

Without a removal command, TreeTender applies the lane's verified `clean` and then runs `git worktree remove` without `--force`. A lane that clean refuses, for example because a managed copy was edited, is kept. Either way the lane's record is then unregistered, unless it still holds claims or references. In that case the result names the `unregister` command to review.

If an apply is cut off, read the list again. It leaves out lanes whose checkout is gone. A lane that the run had begun to change is judged again, with an unknown size until the next refresh. Lanes it had not reached are unchanged. A removal command that was already running may still finish. `treetender reconcile` names a record that was left behind.

### Let an agent do it

Agents use the same list with `--json`. An agent shows you the ready lanes with their sizes and ignored files, and applies only after your yes to that list. `treetender --json agent schema` tells it the steps.

```sh
treetender stale --json --offered
treetender stale --json --apply --expect-fingerprint FINGERPRINT --keep app/spare
```

Each lane has an `id` for `--keep` and `--only`. `summary` holds the age of the survey, the number and bytes of the ready lanes, the recent lanes and the idle build output, and how many lanes `--offered` left out. The fingerprint is the same with and without `--offered`.

A refresh or a large apply can take minutes, so an agent runs it in the background. With `--json`, progress goes to stderr as one JSON object per line. Its `progress` is `repository_surveyed`, `lane_started`, `waiting` or `lane_finished`. Standard output holds exactly one document, at the end, and an error is the last line on stderr. `--json` and `--list` never open the checklist, also when the agent's shell is a terminal.

### Clear idle build output

An unmerged lane that nobody has used for two days can still give back its build output. The list offers the directories the lane owns, such as a registered or adopted `target`, with their size. Tick the lane in the checklist, or name it:

```sh
treetender stale --apply --expect-fingerprint FINGERPRINT --only app/long-running
```

TreeTender reads the lane again and then clears exactly those directories through its ordinary `clean`. The checkout, its HEAD, its uncommitted files and its other resources stay. A lane with a process in it, or whose build output or uncommitted changes differ from the survey, is kept. Build output that the lane does not own is not offered; [adopt it](#adopt-existing-build-output) first. Clearing also releases the claim. The result shows the `treetender prepare` command to run before the next build, so the new directory is owned and can be offered again.

## Adopt existing build output

Directory resources own per-lane build or dependency trees. A directory created before its declaration, or recreated by its tool, carries no ownership marker, and prepare refuses to claim it. Adopt it explicitly after review:

```sh
treetender plan adopt --only cargo-target --out adopt.json
treetender apply adopt.json
treetender status --usage
treetender plan clean --only cargo-target --out clean.json
treetender apply clean.json
```

Adopt only accepts an ignored, untracked real directory in a linked workspace, or a [PostgreSQL database](adapters.md#postgresql-databases) whose name contains the workspace's `{workspace_ident}`. `adopt --apply` requires `--expect-fingerprint`, like clean and forget. See [owned directories](adapters.md#owned-directories).

## Builds and checks

Task outcomes record their declared input fingerprints, task definition and output artifacts. Status reports fresh, stale, failed, interrupted or never-built outcomes. Freshness covers declared inputs and outputs; declare dependency artifacts as inputs to checks when they should invalidate prior results. It is not a guarantee about undeclared environment variables or external mutable data. Builds always run when explicitly applied; TreeTender does not silently skip them based on freshness.

## Central discovery

`list` shows registered workspaces. `status` shows recorded resources and read-only provider observations; `history` exposes operation outcomes and incomplete work. Provider observations execute declared inspection commands. Use `--state-dir` or `TREETENDER_STATE_DIR` to choose a separate registry. On macOS the default lives below `~/Library/Application Support/treetender`; on Linux below `$XDG_STATE_HOME/treetender` or `~/.local/state/treetender`.

Register explicitly before applying operations. Registration records identity without adopting existing databases or starting services. Primary protection follows Git checkout identity rather than the branch named `main`. Sharing a resource gives a worktree permission to use it, never to destroy it.

## Agents and other callers

```sh
treetender --json agent schema
treetender --json agent resources
treetender --json agent read treetender://adapter
treetender --json plan prepare
```

The CLI emits a versioned JSON envelope. Saved plans contain the core plan directly, so they can be passed back to `apply` without scraping output. Command errors return a nonzero status. A partially failed apply retains completed receipts and returns a nonzero status; inspect its result and history before retrying.

The TUI uses the same core for plans and execution. Open it with `treetender tui`; use `[` and `]` to switch registered workspaces, arrow keys to select a resource, and space to retain it. Keys `1`–`6` generate lifecycle plans; `7` plans forgetting the selected resource, `8` plans adopting it and `9` plans unregistering a removed workspace. `a` applies the reviewed plan, and Escape cancels it. Agent instruction files, skills and tool configuration are explicit file resources, without requiring any particular agent provider.

## Configuration and trust

Portable configuration lives in `treetender.toml`. Machine-local overrides live in `.treetender.local.toml` and should be ignored by Git. Keep credentials in existing credential tooling; command declarations and registry records are not a secret store. Start with explicit resource lists rather than copying every ignored file.

External adapters and build commands are trusted executable code. TreeTender checks declarations, receipts and ownership, but arbitrary scripts retain their normal operating-system permissions. Review repository commands before applying a plan from an unfamiliar project. Inspection through an adapter can execute that adapter's inspection command; the built-in Git/config inspection does not provision resources.

No existing live workspace is automatically migrated. Use an isolated state directory and disposable fixtures while evaluating the initial release.

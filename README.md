# TreeTender

Resource accounting and optional lifecycles for Git workspaces.

## How this was made

TreeTender's initial implementation was entirely written by AI agents, driven and directed by [Morten Husted Lochmann](https://github.com/MortenHusted). I set the direction, define the requirements and make the product decisions. Agents write the implementation, tests and documentation, and perform reviews.

That is an account of how the project was built. Judge it by the code, reproducible tests and documented behavior. TreeTender is experimental, and its adapters run with your permissions.

TreeTender records which resources belong to or are used by each Git checkout or lane: databases, storage, files, ports and services. Repository-local declarations describe those relationships; a central registry records stable identity, ownership/use, retained state and operation history. CLI, TUI and structured agent access share that accounting.

Existing tools can continue to create and operate the resources. Registering a database with a lane does not make TreeTender its database manager. Optional lifecycle integrations let TreeTender invoke existing setup/teardown commands when requested; a dedicated MySQL or PostgreSQL driver is not a prerequisite for recording an association.

Git remains responsible for repositories and worktrees. Portman or another supervisor remains responsible for processes. Editors, agents and tools such as Orca use the same registry and lifecycle commands.

## Register and account first

`register` records checkout identity and declared resource relationships without invoking adapters, creating resources or taking over their lifecycle. Use `borrowed` or `shared` declarations for resources managed elsewhere. `list` discovers workspaces; `status` distinguishes declarations and managed receipts from live observations. A recorded association alone does not prove backend existence, health or cleanup authority.

Omit `adapter` for a passive resource. It records a relationship without connecting to a backend, claiming an allocation or reserving ports. Add optional `description` and `manager` notes to record its purpose and lifecycle responsibility:

```toml
version = 1
[[resources]]
id = "test-database"
kind = "data"
target = "postgres:development/lane_{workspace_id}"
description = "Test data for this lane"
manager = "Existing workspace scripts"
```

After saving this in `treetender.toml` (or the ignored local overlay), run `treetender register`, then `treetender status` or `treetender tui`. See the [inventory example](examples/inventory.toml) for a database associated with a shared Docker host. Passive declarations remain protected even with `ownership = "owned"`; that field records affiliation, not execution authority. Direct import of externally issued allocation receipts is not implemented.

## Use

```sh
cargo build --release --locked
target/release/treetender --repo /path/to/checkout init
target/release/treetender --repo /path/to/checkout inspect
target/release/treetender --repo /path/to/checkout register
target/release/treetender --repo /path/to/checkout prepare
target/release/treetender --repo /path/to/checkout prepare --apply
```

Lifecycle commands show a plan until `--apply` is supplied. Cleanup, forgetting, adoption and unregistering additionally require the reviewed fingerprint, or a saved plan: use `plan clean --keep database --out cleanup.json`, review it, then `apply cleanup.json`. The named resource is retained regardless of backend. `stop --apply` retains data and checkout.

```sh
treetender tui
treetender --json agent schema
treetender --json agent resources
treetender --json status
```

### Clear finished worktrees

In repositories [enrolled](docs/usage.md#local-git-worktree-enforcement) with TreeTender, `treetender stale` lists which linked worktrees are finished, how much disk each holds, and why every other one is kept. Schedule `treetender stale --refresh` to keep [that list](docs/usage.md#find-finished-lanes) current; it removes nothing.

```sh
treetender stale
```

In a terminal the list opens with the finished lanes ticked. Press Enter to review, then `y` to [remove their checkouts](docs/usage.md#remove-finished-lanes), each through its repository's own removal command when it has one. Branches stay. An unmerged lane that has gone quiet keeps its checkout and [offers only its build output](docs/usage.md#clear-idle-build-output). [Agents](docs/usage.md#let-an-agent-do-it) use the same list with `--json`, and apply it only after your yes.

See [usage](docs/usage.md), the [adapter contract](docs/adapters.md) and [examples](examples/). Put machine-specific declarations in ignored `.treetender.local.toml`; linked checkouts also inherit the primary checkout's, so one private file covers every lane. Existing live workspaces are never automatically adopted or migrated.

For bugs and questions, see [support](SUPPORT.md). Read [contributing](CONTRIBUTING.md) before proposing changes and [the security policy](SECURITY.md) before reporting a vulnerability.

## Safeguards

- Primary checkout resources are protected by identity, including after a branch rename.
- Shared and borrowed references never grant destruction rights; other registered users of a resource protect it too.
- Cleanup requires an exact recorded instance and provider ownership proof. Unknown state blocks cleanup.
- Saved plans are revalidated under a process lock. Partial effects retain provisional claims and recovery history.
- An external provider unexpectedly reporting a prepared instance missing does not erase its allocation. Explicit `forget --only RESOURCE` plans release claims while retaining instances and audit receipts.
- Generated files are explicit, edits are preserved, and symlink escapes are refused.
- Existing state becomes owned only through an explicit, reviewed `adopt`; owned directories carry an ownership marker that cleanup verifies before removal.
- Build/check commands are separate from service startup; stop retains resource and port claims.

Adapters and tasks are trusted executable code, with the user's normal permissions. Provider correctness is part of the ownership boundary; TreeTender cannot sandbox a script that ignores its contract.

## Integrations and scope

The initial implementation includes explicit file copy/link operations, owned directories for per-lane build output, generic JSON command adapters, dependency ordering, build/check artifacts, PostgreSQL databases, Portman lane roots and a read-only Portman service observer. Managed service effects use adapters with real instance/ownership proof. The Portman observer does not synchronize config, start/stop services or adopt registrations; a Portman lane root starts, stops and forgets only the services registered under its own directory.

The namespace example models database and storage lanes in disposable files. It demonstrates optional managed effects and is not a database driver. Integrations that actually create or destroy resources must implement the ownership contract; associations with externally managed resources do not grant those capabilities. Build artifacts are observed and retained; destructive artifact cleanup requires an explicitly managed resource, such as a directory resource for a lane's `target/` or `node_modules/`.

TreeTender is available under the [MIT License](LICENSE). There is no published binary release yet. [Product direction](docs/brief.md), [implementation contract](docs/plans/2026-10-25-implementation.md) and [research](docs/research.md) explain the design.

If you use TreeTender downstream, I would appreciate a short note in an issue or a link to what you built. This is an optional courtesy, not an additional license condition.

## Install

```sh
brew install mortenhusted/tap/treetender
treetender --version
```

The initial Homebrew formula builds a pinned source revision with locked dependencies. It installs the CLI/TUI and bundled documentation/examples; it does not start services or adopt existing workspaces. Agent callers can discover the interface with `treetender --json agent schema`.

## Build and verify

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --release --locked
cargo package --locked --allow-dirty
```

Tests use temporary Git repositories and disposable provider fixtures. They require Git and Python 3; runtime does not require Python. macOS and Linux are the initial supported hosts.

## Boundaries

TreeTender reuses Git and existing service tooling. It does not replace a supervisor, secret manager, editor or agent orchestrator. Checkout creation stays with Git callers and existing worktree tools, and resource cleanup never implicitly removes a checkout. TreeTender removes a checkout only when someone confirms the reviewed `stale` list, and then through the repository's own removal command or `git worktree remove` without `--force`. It never deletes a branch.

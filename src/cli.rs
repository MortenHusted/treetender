use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Tend development workspaces without losing their roots"
)]
pub struct Cli {
    /// Workspace checkout (defaults to the current directory).
    #[arg(long, global = true, default_value = ".")]
    pub repo: PathBuf,
    /// Private registry directory. Never commit its contents.
    #[arg(long, global = true, env = "TREETENDER_STATE_DIR")]
    pub state_dir: Option<PathBuf>,
    /// Emit one versioned JSON document; errors go to stderr as JSON, and so does the progress of `stale`.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Write an explicit repository manifest without replacing existing files.
    Init,
    /// Discover Git identity and configuration without registering resources.
    Inspect,
    /// Register this checkout; never claim existing external resources.
    Register {
        /// Name a newly registered workspace (default: from its directory). Fixed afterwards.
        #[arg(long)]
        name: Option<String>,
    },
    /// Print lane values (workspace ID, name, path) as dotenv lines for tools.
    Env,
    /// Inspect the selected workspace and its recorded resources.
    Status {
        /// Also report allocated bytes of directory resources (walks their trees).
        #[arg(long)]
        usage: bool,
    },
    /// List centrally registered workspaces, including retained state.
    List,
    /// Inspect durable operation outcomes and incomplete work.
    History,
    /// Produce a side-effect-free lifecycle plan.
    Plan {
        #[arg(value_enum)]
        operation: Lifecycle,
        #[command(flatten)]
        selection: Selection,
        /// Save the full reviewed plan for a later apply.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Revalidate and execute a saved plan.
    Apply { plan: PathBuf },
    /// Plan preparation; --apply creates declared resources without starting services.
    Prepare(Action),
    /// Plan build/check tasks; --apply executes them without starting services.
    Build(Action),
    /// Plan declared verification tasks; --apply runs them.
    Check(Action),
    /// Plan explicit service startup; --apply starts only declared owned services.
    Start(Action),
    /// Plan service stop; --apply stops and retains data and checkout.
    Stop(Action),
    /// Plan resource cleanup; --apply removes only verified owned selections.
    Clean(Action),
    /// Plan non-destructive release of explicit claims/ports; instances remain.
    Forget(Action),
    /// Plan claiming explicit existing unmarked state, such as ignored build output.
    Adopt(Action),
    /// Plan dropping the record of a checkout removed through Git; --apply releases its leases and references and frees its name.
    Unregister(Action),
    /// Enroll a repository in local Git worktree enforcement. Enrolling again changes only the settings given; unenroll first to reset them.
    Enroll {
        /// Repository-relative directory where linked worktrees must live (default: .worktrees).
        #[arg(long)]
        placement_dir: Option<String>,
        /// Additional absolute root directory allowed for worktrees on this machine (repeatable).
        #[arg(long = "allow-root")]
        allow_root: Vec<PathBuf>,
        /// Program that `stale` runs in the primary checkout to remove a lane, with the lane's name as its last argument.
        #[arg(long, value_name = "PROGRAM")]
        remove_command: Option<String>,
        /// Arguments for the removal command, before the lane's name.
        #[arg(last = true, requires = "remove_command", value_name = "ARGS")]
        remove_args: Vec<String>,
    },
    /// Remove a repository from local Git worktree enforcement without touching workspaces.
    Unenroll,
    /// Compare Git's worktree list against the registry to report untracked or vanished checkouts.
    Reconcile,
    /// List finished lanes across every enrolled repository from the last survey, and remove the ones you confirm. An unmerged lane offers only its idle build output.
    Stale {
        /// Fetch, judge and measure every lane first; run this on a schedule.
        #[arg(long)]
        refresh: bool,
        /// Print the list as text instead of opening it as a checklist in a terminal.
        #[arg(long)]
        list: bool,
        /// Leave out the lanes that offer nothing. The fingerprint stays the same.
        #[arg(long)]
        offered: bool,
        /// Remove the ready lanes, or only the lanes named with --only. Branches stay.
        #[arg(long, conflicts_with_all = ["refresh", "list", "offered"])]
        apply: bool,
        /// Required for --apply: fingerprint of the list you reviewed.
        #[arg(long, requires = "apply")]
        expect_fingerprint: Option<String>,
        /// Take only the named lanes: remove a ready or recent checkout, or clear an unmerged lane's idle build output (repeatable).
        #[arg(long, requires = "apply", value_name = "REPO/LANE")]
        only: Vec<String>,
        /// Leave this lane alone (repeatable).
        #[arg(long, requires = "apply", value_name = "REPO/LANE")]
        keep: Vec<String>,
    },
    /// Install, remove or inspect the host-level removable Git shim.
    Shim {
        #[command(subcommand)]
        command: ShimCommand,
    },
    /// Browse workspaces, review plans and apply them through the same policy.
    Tui,
    /// Discover machine interfaces and agent-readable resources.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Lifecycle {
    Prepare,
    Build,
    Check,
    Start,
    Stop,
    Clean,
    Forget,
    Adopt,
    Unregister,
}

impl Lifecycle {
    pub fn name(self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::Build => "build",
            Self::Check => "check",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Clean => "clean",
            Self::Forget => "forget",
            Self::Adopt => "adopt",
            Self::Unregister => "unregister",
        }
    }
}

#[derive(Debug, Clone, Default, Args)]
pub struct Selection {
    /// Select a resource/task by name (repeat to select several).
    #[arg(long = "only")]
    pub only: Vec<String>,
    /// Preserve a resource by name, regardless of kind (repeat as needed).
    #[arg(long = "keep")]
    pub keep: Vec<String>,
}

#[derive(Debug, Args)]
pub struct Action {
    #[command(flatten)]
    pub selection: Selection,
    /// Execute the displayed operation. Without this flag, only plan.
    #[arg(long)]
    pub apply: bool,
    /// Required for clean/forget/adopt/unregister --apply: fingerprint of the plan you reviewed.
    #[arg(long)]
    pub expect_fingerprint: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Machine-readable command, plan and adapter contracts.
    Schema,
    /// Discover documentation resources using stable treetender:// URIs.
    Resources,
    /// Read one of the advertised resources.
    Read { uri: String },
}

#[derive(Debug, Subcommand)]
pub enum ShimCommand {
    /// Install a removable git shim ahead of real git on PATH and record this host's git path.
    Install {
        /// Directory where the git symlink is placed (default: ~/.local/share/treetender/shims).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Explicit absolute path to the downstream real git binary.
        #[arg(long)]
        git: Option<PathBuf>,
    },
    /// Remove the installed git shim and restore prior git resolution.
    Uninstall,
    /// Report shim installation, PATH resolution and enrolled repository count.
    Status,
}

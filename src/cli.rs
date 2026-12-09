use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "cargo-flux", bin_name = "cargo-flux")]
#[command(about = "Resolve workspace topology and task order across Rust, Node, and uv projects.")]
pub struct Cli {
    #[arg(long, short, default_value = ".", global = true)]
    pub root: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Transfer explicit artifacts or compiler snapshots without skipping tasks.
    Storage {
        #[command(subcommand)]
        command: StorageCommand,
    },
    /// Print discovered packages and their internal dependencies.
    Graph,
    /// Print packages in topological order.
    Topo,
    /// Print the planned task execution tree for a logical task.
    Plan {
        /// Logical task name to plan.
        task: String,
        /// Limit execution to affected packages and root tasks.
        #[arg(long, visible_alias = "affected-from", value_name = "BASE")]
        affected: Option<String>,
        /// Use a named package selection from flux.toml.
        #[arg(long)]
        selection: Option<String>,
        /// Print the planned execution order instead of the dependency tree.
        #[arg(long, conflicts_with = "stamp_args")]
        ordered: bool,
        /// Print repeatable stamp package arguments for every package in the plan.
        #[arg(long, conflicts_with = "ordered")]
        stamp_args: bool,
    },
    /// Execute a logical task in planned order.
    Run {
        /// Execute tasks without reading or writing task-output caches.
        #[arg(long, conflicts_with_all = ["cache_required", "cache_hit_required"])]
        no_cache: bool,
        /// Fail on errors in configured caches instead of falling back.
        #[arg(long)]
        cache_required: bool,
        /// Require configured intermediate-cache hits before executing tasks.
        #[arg(long)]
        cache_hit_required: bool,
        /// Logical task name to execute.
        task: String,
        /// Limit execution to affected packages and root tasks.
        #[arg(long, visible_alias = "affected-from", value_name = "BASE")]
        affected: Option<String>,
        /// Write a machine-readable execution report to this path.
        #[arg(long, value_name = "PATH")]
        report: Option<std::path::PathBuf>,
        /// Override the task's named package selection.
        #[arg(long)]
        selection: Option<String>,
    },
    /// Adapt a machine-readable execution report for another system.
    Report {
        #[command(subcommand)]
        command: ReportCommand,
    },
    /// Print packages affected since the merge base with a base ref.
    Affected {
        /// Branch, tag, or commit the current branch will merge into.
        #[arg(long, value_name = "BASE")]
        base: String,
    },
    /// Print a named package selection, optionally intersected with affected packages.
    Select {
        selection: String,
        #[arg(long, value_name = "BASE")]
        affected: Option<String>,
        /// Print repeatable --package=NAME arguments instead of scoped IDs.
        #[arg(long)]
        stamp_args: bool,
    },
    /// Print the next calculated semantic version.
    Version {
        /// Override the release channel instead of auto-detecting from branch.
        #[arg(long)]
        channel: Option<String>,
    },
    /// Stamp a version into selected workspace manifests.
    Stamp {
        /// Version to stamp. If omitted, calculates the next version automatically.
        version: Option<String>,
        /// Stamp only packages with this name. May be repeated.
        #[arg(long = "package", short = 'p')]
        packages: Vec<String>,
        /// Do not stamp packages with this name. May be repeated.
        #[arg(long)]
        exclude: Vec<String>,
        /// Do not stamp packages whose current version equals this value. May be repeated.
        #[arg(long = "exclude-version")]
        exclude_versions: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReportCommand {
    /// Append report fields to a GitHub Actions output file.
    GithubOutput {
        /// Cargo Flux execution report JSON.
        #[arg(long, value_name = "PATH")]
        input: PathBuf,
        /// GitHub Actions output file, normally `$GITHUB_OUTPUT`.
        #[arg(long, value_name = "PATH")]
        output_file: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum StorageCommand {
    /// Print an ecosystem plugin's build-cache compatibility key.
    Key {
        #[arg(long)]
        plugin: String,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        selection: Option<String>,
        #[arg(long, requires = "selection")]
        affected: Option<String>,
    },
    /// Compatibility alias for `storage key --plugin cargo`.
    CargoKey {
        #[arg(long)]
        scope: String,
        #[arg(long)]
        selection: Option<String>,
        #[arg(long, requires = "selection")]
        affected: Option<String>,
    },
    /// Delete snapshot manifests older than --max-age-days, then packs that no
    /// remaining manifest references and that have been unreferenced for
    /// --grace-hours. Run it on a schedule; nothing else bounds pack growth.
    /// Archives saved by earlier releases under objects/v2/ are left alone.
    Gc {
        #[arg(long)]
        max_age_days: Option<u64>,
        #[arg(long, default_value_t = 24)]
        grace_hours: u64,
        /// Report what would be deleted without deleting it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Record or restore unchanged source timestamps alongside a Cargo snapshot.
    Sources {
        #[arg(long, default_value = "target")]
        path: PathBuf,
        #[arg(long)]
        restore: bool,
        #[arg(long = "include")]
        include: Vec<PathBuf>,
    },
    /// Save declared paths as a verified compressed archive.
    Save {
        /// Named snapshot contract from flux.toml, including its plugin and options.
        #[arg(long, conflicts_with_all = ["paths", "artifact", "plugin", "plugin_options"])]
        snapshot: Option<String>,
        /// Ecosystem plugin selecting reusable files for this snapshot.
        #[arg(long)]
        plugin: Option<String>,
        /// Repeatable plugin-specific KEY=VALUE option.
        #[arg(long = "plugin-option", requires = "plugin")]
        plugin_options: Vec<String>,
        #[arg(long, required_unless_present = "nearest", conflicts_with = "nearest")]
        key: Option<String>,
        /// Save under `<PREFIX>/tree/<git tree of HEAD>`, unless `restore
        /// --nearest` restored that exact snapshot already.
        #[arg(long, value_name = "PREFIX")]
        nearest: Option<String>,
        /// Branch or pull request to point at the saved tree, so its next run
        /// tries it even when it is no longer an ancestor.
        #[arg(long, requires = "nearest")]
        lane: Option<String>,
        #[arg(
            long = "path",
            required_unless_present_any = ["artifact", "snapshot"],
            conflicts_with = "artifact"
        )]
        paths: Vec<PathBuf>,
        #[arg(long)]
        artifact: Option<String>,
    },
    /// Restore the first existing key; validation commands must still run.
    Restore {
        /// Use the paths from a named snapshot contract in flux.toml.
        #[arg(long, conflicts_with_all = ["paths", "artifact"])]
        snapshot: Option<String>,
        /// Leave this many free bytes after downloading and extracting the snapshot.
        #[arg(long, default_value_t = 0)]
        reserve_bytes: u64,
        /// Keys to try in order; with `--nearest`, tried after its candidates.
        #[arg(long = "key", required_unless_present = "nearest")]
        keys: Vec<String>,
        /// Try `<PREFIX>/tree/<tree>` for HEAD's tree, then the lane's last
        /// saved tree, then the trees of HEAD's ancestors, nearest first.
        #[arg(long, value_name = "PREFIX", conflicts_with = "destination")]
        nearest: Option<String>,
        /// Branch or pull request whose last saved tree to try second.
        #[arg(long, requires = "nearest")]
        lane: Option<String>,
        /// How many ancestor commits to search.
        #[arg(long, default_value_t = 30, requires = "nearest")]
        depth: usize,
        #[arg(
            long = "path",
            required_unless_present_any = ["artifact", "snapshot"],
            conflicts_with = "artifact"
        )]
        paths: Vec<PathBuf>,
        #[arg(long)]
        artifact: Option<String>,
        #[arg(long, default_value = ".")]
        destination: PathBuf,
        #[arg(long)]
        required: bool,
    },
}

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::config::{GitEvent, Trigger};
use crate::env::EnvFormat;
use crate::service::ServiceAction;

/// Place files from other sources into a project without its git seeing them
#[derive(Parser)]
#[command(
    version,
    arg_required_else_help = true,
    after_long_help = "Examples:
  folay clone ~/overlays --dir '{{ owner }}/{{ project }}'
  folay add NOTES.md notes
  folay status notes
  folay --dry-run push
  folay push

A new layer goes below your top layer. Use --top to make it the default for edits.
Review settings from other sources with 'folay accept'."
)]
pub struct Cli {
    /// Work in the project of this folder
    #[arg(short = 'C', value_name = "FOLDER", default_value = ".")]
    pub folder: PathBuf,

    /// Say what would happen and change nothing
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// Set a value for this run
    #[arg(short = 'c', value_name = "KEY=VALUE")]
    pub set: Vec<String>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(flatten)]
    Overlay(Overlay),

    /// Use this folder as an overlay target without creating a .git directory
    Init,

    /// List cleanup jobs, or run the selected jobs once
    ///
    /// Configure [cleanup.NAME] with one action. With no "on" list the job runs by
    /// name only. Conditions (idle, present, absent and check) still apply by hand.
    /// Set watch="path" for idle time on another path or with a command.
    /// Watch for startup, commit, checkout, intervals, idle, change:PATH, present:PATH,
    /// absent:PATH and Unix signal:usr1 or signal:usr2. Use event:NAME for other tools.
    /// A check exits 0 to proceed, 1 to skip. Commands are argument lists run in the project.
    #[command(after_long_help = r#"Examples:
  folay config --to local cleanup.scratch '{remove="scratch", idle="7d", on=["idle"]}'
  folay --dry-run clean scratch
  folay clean --on event:finished
  folay --dry-run watch .

  [cleanup.cache]
  remove = "output"
  present = ".allow-clean"
  on = ["present:.allow-clean", "signal:usr1"]

  [cleanup.rotate]
  run = ["my-tool", "rotate"]
  check = ["my-tool", "ready"]
  on = ["event:finished", "1d"]

  [cleanup.compact]
  history = {layer="mine", branch="main", older="30d", push=["origin","backup"], gc=true}
  on = ["1d"]

History affects the whole branch, including other directories. For the project's own
repository use project=true instead of layer. Keep the newest N commits with keep=N,
or reset to one snapshot with keep=0. Combine older and keep to retain both minima.
List every participating remote in push. Rewrites require matching tips and use explicit
force-with-lease. For local Git maintenance alone use history={layer="mine", gc=true}."#)]
    Clean {
        /// Jobs to run (no names lists them)
        names: Vec<String>,
        /// Fire one configured event, for example event:finished
        #[arg(long)]
        on: Option<String>,
        /// Explicitly run every job, including manual jobs
        #[arg(long, conflicts_with_all = ["names", "on"])]
        all: bool,
    },

    /// Started by git, for paths in .git/info/attributes
    #[command(hide = true)]
    Filter { side: Side, path: String },

    /// Started by a git hook for automatic pull and push
    #[command(hide = true)]
    Hook {
        event: GitEvent,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Pull and push once without asking anything. A clash holds back its own file only
    ///
    /// The first Ctrl-C lets a running push finish, and the second one ends at once.
    #[command(after_long_help = "Examples:
  folay sync
  folay sync ~/app ~/work
  folay sync --on change --on 15m")]
    Sync {
        /// Projects, or folders to search for them. Defaults to the current project, or `projects` in user config
        paths: Vec<PathBuf>,

        /// Only layers with this trigger: checkout, commit, change or an interval. Without a value only save edits
        #[arg(long, value_name = "TRIGGER", num_args = 0..=1, value_parser = Trigger::parse)]
        on: Option<Vec<Trigger>>,

        /// Only with this remote of the layers
        #[arg(long, value_name = "NAME")]
        remote: Option<String>,
    },

    /// Watch projects, save edits and run the `pull` and `push` triggers of their layers
    ///
    /// What failed is repeated until it succeeds. With `isolate = true` in user config each
    /// attempt runs in a process of its own. A project gets watched once it has an overlay.
    /// The first Ctrl-C lets running pushes finish, and the second one ends at once.
    Watch {
        /// Projects, or folders to search for them. Defaults to `projects` in user config, or the current project
        paths: Vec<PathBuf>,

        /// Wait time after a file change before saving, in milliseconds
        #[arg(long, hide = true, default_value_t = 1000)]
        debounce_ms: u64,
    },

    /// Run `folay watch` from login on, for the `projects` in user config
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },

    /// Docker Compose provider protocol (`provider: { type: folay }`)
    #[command(hide = true)]
    Compose {
        #[arg(long = "project-name", global = true)]
        project_name: Option<String>,

        #[command(subcommand)]
        action: ComposeAction,
    },

    /// `SecretSpec` `secretspec.provider/1` stdio JSON-RPC protocol
    #[command(hide = true)]
    Secretspec,
}

#[derive(Subcommand)]
pub enum ComposeAction {
    Metadata,
    Up {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    Down {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
}

/// Commands that work with the layers.
#[derive(Subcommand)]
pub enum Overlay {
    /// Show layers and changes, or explain how specific paths are placed
    Status {
        /// Limit the report to these files or folders and show their edit destinations
        paths: Vec<PathBuf>,

        /// Show every path, including unchanged ones
        #[arg(short, long)]
        verbose: bool,

        /// Print JSON
        #[arg(long)]
        json: bool,
    },

    /// Use a Git repository, existing checkout or plain folder in this project
    Clone(CloneArgs),

    /// Make files or folders part of the overlay
    ///
    /// A directory link keeps edits and new files in this worktree's private storage, even
    /// when Git replaces the folder. For a single backed file, point editors that replace
    /// links at the path from 'folay path'. Sparse placement also preserves atomic saves
    /// at the project name during ordinary branch switches. Keep folay's sparse checkout
    /// and local post-checkout, post-merge and post-commit hooks active in this worktree.
    /// Protected files are visible to Git as untracked.
    /// Git refuses ordinary switches that would overwrite them and folay blocks staging.
    /// Forced checkout, explicit path restores, hard reset and clean can still discard edits.
    #[command(after_long_help = r#"Examples:
  folay add --place directory notes
  folay add --place sparse NOTES.md
  folay add --place backed NOTES.md
  "$EDITOR" "$(folay path NOTES.md)"
  folay add --place protected local.conf
  folay add --place copy notes"#)]
    Add {
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// The layer to put them in. The top one if not named
        #[arg(long, value_name = "LAYER")]
        to: Option<String>,

        /// Generate or fetch these paths through a configured provider
        #[arg(long, value_name = "PROVIDER")]
        from: Option<String>,

        /// How to place each path. Use directory for a single folder link, backed for individual
        /// file links, sparse to protect replacement saves on switch, or protected for visible files.
        #[arg(long, value_enum, conflicts_with = "from")]
        place: Option<crate::config::Place>,
    },

    /// Take paths, or a layer, out of the overlay
    ///
    /// Text that was not pushed is kept, and folay says where.
    Rm {
        #[arg(required_unless_present = "layer")]
        paths: Vec<PathBuf>,

        /// Leave the files as ordinary ones, or in a linked folder as local ones
        #[arg(long)]
        keep: bool,

        /// Stop using this layer
        #[arg(long, conflicts_with_all = ["paths", "keep"])]
        layer: Option<String>,
    },

    /// Update the layers, then the project folder
    Pull {
        /// Only these layers
        layers: Vec<String>,

        /// Only from this remote
        #[arg(long, value_name = "NAME")]
        remote: Option<String>,
    },

    /// Send edits to their layers
    Push {
        /// Only these layers
        layers: Vec<String>,

        /// The message of the commit
        #[arg(short, long)]
        message: Option<String>,

        /// Only to this remote
        #[arg(long, value_name = "NAME")]
        remote: Option<String>,
    },

    /// Run git on a layer
    Git {
        /// The top layer if not named
        #[arg(short, long)]
        layer: Option<String>,

        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<OsString>,
    },

    /// Print the private working path of a backed file or directory
    ///
    /// Open this path directly when your editor replaces a standalone symlink on save.
    Path { path: PathBuf },

    /// Print a path's content without placing it
    Get {
        path: PathBuf,

        /// Read directly from a layer, even if another layer hides the file
        #[arg(short, long)]
        layer: Option<String>,

        /// Print JSON
        #[arg(long)]
        json: bool,
    },

    /// Print the resolved `[env]` values
    Env {
        /// Output format: sh, fish, pwsh, dotenv or json
        #[arg(long = "as", value_enum, default_value_t = EnvFormat::Sh)]
        format: EnvFormat,

        /// Same as `--as json`
        #[arg(long)]
        json: bool,
    },

    /// Review settings that came from elsewhere and put them into effect
    Accept {
        /// Only those of this layer
        layer: Option<String>,

        /// Accept without asking
        #[arg(long)]
        yes: bool,
    },

    /// Show or change settings
    ///
    /// Changes go to the top layer by default. Use --to local to keep them in this project.
    /// Run with --origin to see where each setting comes from.
    #[command(after_long_help = r#"Examples:
  folay config --origin
  folay config --to local 'paths."notes/"' '["team"]'
  folay config --to local --unset 'paths."notes/"'
  folay config --to local layer.mine.pull '["checkout", "15m"]'

Additional symlinks to a managed file or directory. Relative names start at the project root.
Review external destinations before accepting shared settings. Preview with folay --dry-run pull.
  folay config --to local 'links."prefs.json"' '~/editor/settings.json'
  folay config 'links."notes"' '["docs/local", "{{ config_dir }}/editor/notes"]'
  folay config --to local 'links."notes"' '[]'
  folay status -v

Templates can use hostname, os, arch, home, config_dir, data_dir, cache_dir and env.NAME.
Within a project, root is its full path and folder its local name. An empty destination skips a link.

More remotes of a layer, which folay keeps equal. One is enough to go on:
  folay config layer.mine.remotes.backup.from git@host:me/overlays.git
  folay config --to local layer.mine.remotes.github {}      (as the checkout's git config has it)

They have the settings of the layer unless they get their own:
  folay config layer.mine.remotes.backup.ref main           (the branch there)
  folay config layer.mine.remotes.backup.push '["1h"]'      (pull and push: triggers, or false for never)
  folay config layer.mine.remotes.backup.fallback true      (only while no other can be reached)"#)]
    Config(ConfigArgs),
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Side {
    /// From the project folder to git
    Clean,
    /// From git to the project folder
    Smudge,
}

#[derive(Args)]
pub struct CloneArgs {
    /// A Git address or local path. Templates such as "{{ root }}/../assets" are evaluated in each project.
    pub source: String,

    /// Store local paths (including extra remotes) relative to the project root. Leave URLs and templates intact.
    #[arg(long)]
    pub relative: bool,

    /// What to call the layer. The last part of the source if not given
    #[arg(long)]
    pub name: Option<String>,

    /// Branch, tag or commit
    #[arg(long)]
    pub r#ref: Option<String>,

    /// The folder in the source that belongs to this project, for example "{{ owner }}/{{ project }}"
    #[arg(long)]
    pub dir: Option<String>,

    /// Default placement for the layer. A directory layer backs standalone files individually.
    /// Sparse requires control of this worktree's sparse checkout and local Git hooks.
    #[arg(long, value_enum)]
    pub place: Option<crate::config::Place>,

    /// ask or auto: what to do with settings the layer brings along
    #[arg(long)]
    pub accept: Option<String>,

    /// Put it above the other layers, so that edits go to it
    #[arg(long)]
    pub top: bool,

    /// Where to write this: local, user or a layer
    #[arg(long, value_name = "PLACE")]
    pub to: Option<String>,

    /// Another remote with the same history, kept equal to the source. Without an address, one the checkout has
    #[arg(long, value_name = "NAME=ADDRESS")]
    pub remote: Vec<String>,
}

#[derive(Args)]
pub struct ConfigArgs {
    /// For example `layer.mine.place` or `paths."NOTES.md"`
    pub key: Option<String>,

    /// The new value, in TOML or as plain text
    #[arg(requires = "key", group = "change")]
    pub value: Option<String>,

    /// Remove this setting from one place, revealing any inherited value
    #[arg(long, requires = "key", group = "change")]
    pub unset: bool,

    /// Where to write it: local, user or a layer. The top layer if not named
    #[arg(long, value_name = "PLACE", requires = "change")]
    pub to: Option<String>,

    /// Show where each value comes from
    #[arg(long, conflicts_with = "change")]
    pub origin: bool,

    /// Print the merged configuration as JSON
    #[arg(long, conflicts_with_all = ["key", "origin"])]
    pub json: bool,
}

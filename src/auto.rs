use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use clap::ValueEnum;
#[cfg(target_os = "linux")]
use etcetera::BaseStrategy as _;
use globset::GlobBuilder;
use notify::event::{MetadataKind, ModifyKind};
use notify::{Event, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};

use crate::cli::Cli;
use crate::config::{self, LayerName, Loaded, Places, Trigger, write_text};
use crate::files;
use crate::git::Git;
use crate::project::Project;
use crate::session::Session;
use crate::source::PullMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HookEvent {
    Checkout,
    Commit,
    Merge,
}

impl HookEvent {
    fn trigger(self) -> Option<Trigger> {
        match self {
            Self::Checkout => Some(Trigger::Checkout),
            Self::Commit => Some(Trigger::Commit),
            Self::Merge => None,
        }
    }

    fn git_event(self) -> &'static str {
        match self {
            Self::Checkout => "post-checkout",
            Self::Commit => "post-commit",
            Self::Merge => "post-merge",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Checkout => "checkout",
            Self::Commit => "commit",
            Self::Merge => "merge",
        }
    }
}

#[derive(Debug, clap::Subcommand)]
pub enum ServiceAction {
    /// Start watching at login, using the same project selection as `folay watch`
    Install {
        /// Projects or folders to watch. Defaults to `projects` in user config, or the current project
        paths: Vec<PathBuf>,
    },
    /// Stop watching at login
    Remove,
    /// Show whether the watcher is installed
    Status,
}

const HOOK_START: &str = "# folay start";
const HOOK_END: &str = "# folay end";
const HOOKS: [HookEvent; 3] = [HookEvent::Checkout, HookEvent::Commit, HookEvent::Merge];

fn needs_hook(loaded: &Loaded, event: HookEvent) -> bool {
    let Some(trigger) = event.trigger() else { return false };
    loaded.order.iter().any(|name| {
        loaded
            .config
            .layer
            .get(name)
            .is_some_and(|layer| layer.pull.contains(&trigger) || layer.push.contains(&trigger))
    })
}

/// Keeps the project's git hooks aligned with the `pull`/`push` triggers in `loaded`.
/// Uses git 2.54+ config-based hooks when available, falling back to marked lines in `.git/hooks/`.
pub fn sync_hooks(git: &Git, project: &Project, loaded: &Loaded, sparse: bool) -> Result<()> {
    if sparse || sparse_elsewhere(project)? {
        return Ok(());
    }
    let program = files::current_exe_quoted()?;
    let hooks = hooks_dir(git, project)?;
    for event in HOOKS {
        let want = needs_hook(loaded, event);
        let command = format!("{program} hook {}", event.name());
        if git.has_config_hooks() && event != HookEvent::Merge {
            sync_config_hook(git, project, event, want.then_some(&command))?;
            if let Some(hooks) = &hooks
                && let Err(err) = file_hook(hooks, event, None, false).and_then(HookEdit::apply)
            {
                eprintln!("folay: could not clean legacy hook: {err:#}");
            }
        } else if let Some(hooks) = &hooks {
            file_hook(hooks, event, want.then_some(&command), false)?.apply()?;
        }
    }
    Ok(())
}

/// Editors may use a different Git from the terminal. Every supported version runs file hooks.
/// Check all three before installing any, so an incompatible hook leaves the others untouched.
pub fn require_checkout(git: &Git, project: &Project) -> Result<()> {
    let hooks = hooks_dir(git, project)?
        .context("sparse placement requires local hooks. Check core.hooksPath and .git/hooks")?;
    let program = files::current_exe_quoted()?;
    let mut edits = Vec::new();
    for event in HOOKS {
        let command = format!("{program} hook {}", event.name());
        edits.push(file_hook(&hooks, event, Some(&command), true)?);
    }
    for edit in edits {
        edit.apply()?;
    }
    if git.has_config_hooks() {
        let mut repo = project.repo();
        repo.env.insert("LC_ALL".to_owned(), "C".to_owned());
        for event in HOOKS {
            let hook = event.git_event();
            let hooks = git.ask(&repo, &["hook", "list", "-z", hook])?;
            anyhow::ensure!(
                hooks.is_some_and(|names| names.split('\0').any(|name| name == "hook from hookdir")),
                "sparse placement requires an active local {hook} hook"
            );
        }
    }
    // A previous trigger may already have registered a config hook.
    for event in [HookEvent::Checkout, HookEvent::Commit] {
        sync_config_hook(git, project, event, None)?;
    }
    Ok(())
}

fn sync_config_hook(git: &Git, project: &Project, event: HookEvent, command: Option<&str>) -> Result<()> {
    let repo = project.repo();
    let section = format!("hook.folay-{}", event.name());
    let cmd_key = format!("{section}.command");
    let event_key = format!("{section}.event");
    let existing = git.ask(&repo, &["config", "--local", "--get", &cmd_key])?;
    if let Some(command) = command {
        if existing.as_deref() != Some(command)
            || git.ask(&repo, &["config", "--local", "--get", &event_key])?.as_deref() != Some(event.git_event())
        {
            git.run(&repo, &["config", "--local", &event_key, event.git_event()])?;
            git.run(&repo, &["config", "--local", &cmd_key, command])?;
        }
    } else if existing.is_some() {
        git.run(&repo, &["config", "--local", "--remove-section", &section])?;
    }
    Ok(())
}

enum HookEdit {
    Keep,
    Remove(PathBuf),
    Write(PathBuf, String, bool),
}

impl HookEdit {
    fn apply(self) -> Result<()> {
        match self {
            Self::Keep => Ok(()),
            Self::Remove(file) => fs::remove_file(&file).with_context(|| format!("cannot remove {}", file.display())),
            Self::Write(file, body, enable) => {
                write_text(&file, &body)?;
                if enable {
                    make_executable(&file)?;
                }
                Ok(())
            }
        }
    }
}

/// If another tool owns the hooks folder, leave it alone.
fn hooks_dir(git: &Git, project: &Project) -> Result<Option<PathBuf>> {
    let hooks = project.common_dir.join("hooks");
    if hooks.is_symlink() || git.ask(&project.repo(), &["config", "--get", "core.hooksPath"])?.is_some() {
        return Ok(None);
    }
    Ok(Some(hooks))
}

fn file_hook(hooks: &Path, event: HookEvent, command: Option<&str>, required: bool) -> Result<HookEdit> {
    let want = command.is_some();
    let file = hooks.join(event.git_event());
    let cannot_take = |reason: &str| -> Result<HookEdit> {
        if required {
            anyhow::bail!("sparse placement requires the hook at {}: {reason}", file.display());
        }
        if want {
            eprintln!(
                "folay: leaving existing hook {} untouched. Run `folay watch` for automatic triggers",
                file.display()
            );
        }
        Ok(HookEdit::Keep)
    };
    let existing_meta = file.symlink_metadata().ok();
    if existing_meta.as_ref().is_some_and(|meta| !meta.is_file()) {
        return cannot_take("the path is not a regular file");
    }
    #[cfg(unix)]
    if want && existing_meta.as_ref().is_some_and(|meta| !is_executable(&meta.permissions())) {
        return cannot_take("the existing hook is not executable");
    }
    let raw = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", file.display())),
    };
    if !want && !raw.windows(HOOK_START.len()).any(|window| window == HOOK_START.as_bytes()) {
        return Ok(HookEdit::Keep);
    }
    let Ok(old) = String::from_utf8(raw) else {
        return cannot_take("the existing hook is not text");
    };
    if want && !old.is_empty() && !is_shell_hook(&old) {
        return cannot_take("the existing hook is not a shell script");
    }
    if !want && !old.lines().any(|line| line == HOOK_START) {
        return Ok(HookEdit::Keep);
    }
    let mut body = String::new();
    let mut inside = false;
    for line in old.split_inclusive('\n') {
        match line.trim_end_matches(['\r', '\n']) {
            HOOK_START if !inside => inside = true,
            HOOK_END if inside => inside = false,
            HOOK_START | HOOK_END => return cannot_take("the existing folay hook block is malformed"),
            _ if !inside => body.push_str(line),
            _ => {}
        }
    }
    if inside {
        return cannot_take("the existing folay hook block is incomplete");
    }
    if let Some(command) = command {
        if body.is_empty() {
            body.push_str("#!/bin/sh\n");
        }
        // A hook may exit or exec another program. Its own arguments, body and exit status stay intact.
        let at = if body.starts_with("#!") {
            if !body.contains('\n') {
                body.push('\n');
            }
            body.find('\n').map_or(body.len(), |n| n + 1)
        } else {
            0
        };
        body.insert_str(at, &format!("{HOOK_START}\n{command} \"$@\" || :\n{HOOK_END}\n"));
    } else if body.is_empty() || body == "#!/bin/sh\n" {
        return Ok(HookEdit::Remove(file));
    }
    Ok(if body == old { HookEdit::Keep } else { HookEdit::Write(file, body, want) })
}

/// Hook definitions are shared even when sparse placement is active in just one worktree.
fn sparse_elsewhere(project: &Project) -> Result<bool> {
    if project.git_dir != project.common_dir && crate::sparse::active(&project.common_dir)? {
        return Ok(true);
    }
    let dirs = match fs::read_dir(project.common_dir.join("worktrees")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for dir in dirs {
        let dir = dir?;
        if dir.file_type()?.is_dir() && dir.path() != project.git_dir && crate::sparse::active(&dir.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_shell_hook(content: &str) -> bool {
    let Some(shebang) = content.lines().next().and_then(|line| line.strip_prefix("#!")) else {
        return true;
    };
    let mut parts = shebang.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let cmd = first.rsplit(['/', '\\']).next().unwrap_or(first);
    let interp = if cmd == "env" {
        parts
            .find(|arg| !arg.starts_with('-') && !arg.contains('='))
            .map_or("", |arg| arg.rsplit(['/', '\\']).next().unwrap_or(arg))
    } else {
        cmd
    };
    matches!(interp, "sh" | "bash" | "dash" | "ash" | "zsh")
}

#[cfg(unix)]
fn is_executable(perms: &fs::Permissions) -> bool {
    use std::os::unix::fs::PermissionsExt;
    perms.mode() & 0o111 != 0
}

#[cfg(unix)]
fn make_executable(file: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(file)?.permissions();
    let mode = perms.mode();
    let exec = if mode & 0o111 != 0 { mode } else { mode | ((mode & 0o444) >> 2) | 0o100 };
    if exec != mode {
        perms.set_mode(exec);
        fs::set_permissions(file, perms)?;
    }
    Ok(())
}

#[cfg(windows)]
#[expect(clippy::unnecessary_wraps, reason = "the signature is the one of Unix")]
fn make_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// Runs when a git hook fires (`folay hook checkout|commit|merge [git args...]`).
#[allow(clippy::unnecessary_wraps)]
pub fn run_hook(cli: &Cli, event: HookEvent, args: &[String]) -> Result<()> {
    if cli.dry_run {
        println!("Would run {} hook", event.name());
    } else {
        run_hook_at(&cli.folder, &cli.set, event, args);
    }
    Ok(())
}

fn run_hook_at(folder: &Path, set: &[String], event: HookEvent, args: &[String]) {
    // post-checkout receives `<prev> <new> <flag>`; flag "0" is a single-file checkout, not a branch switch.
    if event == HookEvent::Checkout && args.get(2).map(String::as_str) == Some("0") {
        return;
    }
    if let Err(error) = run_hook_inner(folder, set, event) {
        eprintln!("folay: {error:#}");
    }
}

fn run_hook_inner(folder: &Path, set: &[String], event: HookEvent) -> Result<()> {
    if event == HookEvent::Merge && !crate::sparse::active(&Project::find(&Git::find()?, folder)?.git_dir)? {
        return Ok(());
    }
    let mut session = Session::open_at(folder, set, false)?;
    let trigger = event.trigger();
    let pull_layers = layers_with(&session.config, |l| trigger.as_ref().is_some_and(|t| l.pull.contains(t)));
    let push_layers = layers_with(&session.config, |l| trigger.as_ref().is_some_and(|t| l.push.contains(t)));
    if !pull_layers.is_empty() {
        session.pull_with_mode(&pull_layers, PullMode::Auto)?;
    }
    if !push_layers.is_empty() {
        session.push_with_mode(&push_layers, None, PullMode::Auto)?;
    }
    if pull_layers.is_empty() && push_layers.is_empty() {
        // After a branch gives up a tracked path, put back the saved overlay without running providers.
        session.settle_layers_only()?;
    } else {
        session.settle()?;
    }
    for trouble in session.troubles() {
        eprintln!("folay: {trouble}");
    }
    Ok(())
}

fn layers_with(loaded: &Loaded, predicate: impl Fn(&config::Layer) -> bool) -> Vec<LayerName> {
    loaded.order.iter().filter(|name| loaded.config.layer.get(name).is_some_and(&predicate)).cloned().collect()
}

struct WatchScope {
    base: PathBuf,
    patterns: Vec<String>,
    explicit: bool,
}

impl WatchScope {
    fn new(git: &Git, cli: &Cli, paths: &[PathBuf]) -> Result<Self> {
        let (patterns, explicit) = if paths.is_empty() {
            Places::user_projects(&cli.set)?
        } else {
            (paths.iter().map(|p| p.display().to_string()).collect(), true)
        };
        let base = if patterns.is_empty() {
            Project::find(git, &cli.folder)
                .context("pass a folder, configure `projects`, or run inside a git project")?
                .root
        } else {
            files::strip_verbatim(&std::path::absolute(&cli.folder)?)
        };
        Ok(Self { base, patterns, explicit })
    }
}

/// Watches projects for edits, branch/commit changes (when hooks cannot run), and scheduled intervals.
pub fn watch(cli: &Cli, paths: &[PathBuf], debounce_ms: u64) -> Result<()> {
    let git = Git::find()?;
    let scope = WatchScope::new(&git, cli, paths)?;
    if cli.dry_run {
        watch_dry_run(&git, &scope, &cli.set, debounce_ms);
        return Ok(());
    }
    let debounce = Duration::from_millis(debounce_ms);
    let running = Arc::new(AtomicBool::new(true));
    let signal = running.clone();
    if let Err(err) = ctrlc::set_handler(move || signal.store(false, Ordering::SeqCst)) {
        eprintln!("folay watch: signal handler unavailable: {err}");
    }

    let mut projects: BTreeMap<PathBuf, WatchedProject> = BTreeMap::new();
    let (tx, rx) = mpsc::channel::<(PathBuf, notify::Result<Event>)>();
    refresh_projects(&git, &scope, &cli.set, &tx, &mut projects);
    let mut last_scan = Instant::now();

    while running.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((root, Ok(event))) => {
                handle_watch_event(&git, &cli.set, &mut projects, &root, &event);
                // A continuous stream of writes must still leave time to save edits.
                for (root, result) in rx.try_iter().take(1024) {
                    match result {
                        Ok(event) => handle_watch_event(&git, &cli.set, &mut projects, &root, &event),
                        Err(err) => eprintln!("folay watch ({}): watcher error: {err}", root.display()),
                    }
                }
            }
            Ok((root, Err(err))) => eprintln!("folay watch ({}): watcher error: {err}", root.display()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        if now.saturating_duration_since(last_scan) >= Duration::from_secs(30) {
            refresh_projects(&git, &scope, &cli.set, &tx, &mut projects);
            last_scan = now;
        }

        for (root, proj) in &mut projects {
            if !running.load(Ordering::SeqCst) {
                break;
            }
            if proj.was_pulling && !proj.syncing.load(Ordering::SeqCst) {
                proj.was_pulling = false;
                proj.ignore_source_until = Some(Instant::now() + Duration::from_millis(500));
                proj.refresh_schedule(&git, root, &cli.set);
            }
            if proj.source_pending
                && !proj.syncing.load(Ordering::SeqCst)
                && proj.ignore_source_until.is_none_or(|until| now >= until)
            {
                proj.source_pending = false;
                proj.source_dirty_since = Some(now);
            }
            if proj.head_pending && !proj.syncing.load(Ordering::SeqCst) {
                proj.head_pending = false;
                handle_head_change(&git, &cli.set, root, proj);
            }
            if !proj.syncing.load(Ordering::SeqCst)
                && proj.dirty_due(now, debounce)
                && save_and_maybe_push(&cli.set, root, proj)
            {
                proj.clear_dirty();
                proj.refresh_schedule(&git, root, &cli.set);
            }
            if !proj.syncing.load(Ordering::SeqCst)
                && let Some(since) = proj.source_dirty_since
                && now.saturating_duration_since(since) >= debounce
            {
                proj.source_dirty_since = None;
                if pull_on_source_change(&git, &cli.set, root, proj) {
                    proj.was_pulling = true;
                    proj.ignore_source_until = Some(Instant::now() + Duration::from_millis(500));
                }
            }
            run_due_intervals(&cli.set, root, proj, now);
        }
    }
    Ok(())
}

fn watch_dry_run(git: &Git, scope: &WatchScope, set: &[String], debounce_ms: u64) {
    let found = discover_projects(git, scope);
    if found.is_empty() {
        println!("Would watch no projects");
        return;
    }
    for root in found {
        println!("Would watch {} (debounce {debounce_ms}ms)", root.display());
        if let Ok(project) = Project::find(git, &root)
            && let Ok(places) = Places::of(&project)
            && let Ok(loaded) = Loaded::new(&places, set)
        {
            for name in &loaded.order {
                let Some(layer) = loaded.config.layer.get(name) else { continue };
                if !layer.pull.is_empty() || !layer.push.is_empty() {
                    println!("  layer {name}: pull={:?} push={:?}", layer.pull, layer.push);
                }
            }
        }
    }
}

struct SyncGuard(Arc<AtomicBool>);

impl Drop for SyncGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

struct WatchedProject {
    watcher: Box<dyn Watcher>,
    git_dir: PathBuf,
    common_dir: PathBuf,
    shared_dir: PathBuf,
    own: PathBuf,
    hooks: Vec<HookEvent>,
    head_pending: bool,
    head: Head,
    first_dirty: Option<Instant>,
    dirty_since: Option<Instant>,
    source_dirty_since: Option<Instant>,
    source_pending: bool,
    ignore_source_until: Option<Instant>,
    was_pulling: bool,
    pulling_source: Arc<AtomicBool>,
    syncing: Arc<AtomicBool>,
    pull_intervals: Vec<(LayerName, Duration)>,
    push_intervals: Vec<(LayerName, Duration)>,
    last_pull: BTreeMap<LayerName, Instant>,
    last_push: BTreeMap<LayerName, Instant>,
    pull_sources: BTreeMap<PathBuf, bool>,
    push_sources: BTreeSet<PathBuf>,
    watched_sources: BTreeSet<PathBuf>,
}

impl WatchedProject {
    fn mark_dirty(&mut self, now: Instant) {
        self.first_dirty.get_or_insert(now);
        self.dirty_since = Some(now);
    }

    fn dirty_due(&self, now: Instant, debounce: Duration) -> bool {
        let max_wait = debounce.saturating_mul(5);
        self.dirty_since.is_some_and(|since| now.saturating_duration_since(since) >= debounce)
            || self.first_dirty.is_some_and(|first| now.saturating_duration_since(first) >= max_wait)
    }

    fn clear_dirty(&mut self) {
        self.dirty_since = None;
        self.first_dirty = None;
    }

    fn refresh_schedule(&mut self, git: &Git, root: &Path, set: &[String]) {
        let Ok(project) = Project::find(git, root) else { return };
        let Ok(places) = Places::of(&project) else { return };
        let Ok(loaded) = Loaded::new(&places, set) else { return };
        let engine = crate::template::Engine::new(&project.names(git).unwrap_or_default(), &loaded.config.env);
        self.hooks = HOOKS.into_iter().filter(|event| needs_hook(&loaded, *event)).collect();
        self.pull_intervals.clear();
        self.push_intervals.clear();
        let mut pull_sources: BTreeMap<PathBuf, bool> = BTreeMap::new();
        let mut push_sources = BTreeSet::new();
        for name in &loaded.order {
            let Some(layer) = loaded.config.layer.get(name) else { continue };
            for (triggers, intervals) in
                [(&layer.pull, &mut self.pull_intervals), (&layer.push, &mut self.push_intervals)]
            {
                for trigger in triggers {
                    if let Trigger::Every(interval) = trigger {
                        intervals.push((name.clone(), *interval));
                    }
                }
            }
            let pull = layer.pull.contains(&Trigger::Change);
            let push = layer.push.contains(&Trigger::Change);
            if (pull || push)
                && let Some((path, is_git)) = resolve_local_source(&project, &engine, layer)
            {
                if push {
                    push_sources.insert(path.clone());
                }
                if pull {
                    pull_sources.entry(path).and_modify(|v| *v |= is_git).or_insert(is_git);
                }
            }
        }
        let mut new_watched: BTreeSet<PathBuf> =
            pull_sources.keys().chain(push_sources.iter()).filter(|p| !p.starts_with(root)).cloned().collect();
        // Watching the linked worktree's Git directory also covers its private working files.
        if !project.git_dir.starts_with(root) {
            for dir in [project.git_dir, project.common_dir.join("refs"), project.shared] {
                if dir.is_dir() {
                    new_watched.insert(dir);
                }
            }
        }
        for old in self.watched_sources.difference(&new_watched) {
            let _ = self.watcher.unwatch(old);
        }
        new_watched.retain(|src| {
            if !self.watched_sources.contains(src)
                && let Err(error) = self.watcher.watch(src, RecursiveMode::Recursive)
            {
                eprintln!("folay watch ({}): {error}", src.display());
                return false;
            }
            true
        });
        self.pull_sources = pull_sources;
        self.push_sources = push_sources;
        self.watched_sources = new_watched;
    }
}

fn resolve_local_source(
    project: &Project,
    engine: &crate::template::Engine,
    layer: &config::Layer,
) -> Option<(PathBuf, bool)> {
    let (from, dir) = crate::source::location(engine, layer).ok()?;
    if crate::source::is_url(&from) {
        return None;
    }
    let mut path = files::expand_tilde(&project.root, &from).ok()?;
    let is_git = path.join(".git").exists();
    if !is_git && path.join("objects").is_dir() && path.join("HEAD").is_file() {
        return None;
    }
    if let Some(dir) = dir {
        path = dir.join_to(&path);
    }
    let path = files::strip_verbatim(&fs::canonicalize(path).ok()?);
    path.is_dir().then_some((path, is_git))
}

fn refresh_projects(
    git: &Git,
    scope: &WatchScope,
    set: &[String],
    tx: &mpsc::Sender<(PathBuf, notify::Result<Event>)>,
    projects: &mut BTreeMap<PathBuf, WatchedProject>,
) {
    let found = discover_projects(git, scope);
    projects.retain(|root, _| found.contains(root));
    for root in found {
        if let Some(existing) = projects.get_mut(&root) {
            existing.refresh_schedule(git, &root, set);
            continue;
        }
        let Ok(project) = Project::find(git, &root) else { continue };
        let head = read_head(git, &root, &project.git_dir);
        let tx_clone = tx.clone();
        let root_clone = root.clone();
        let forward = move |event| {
            let _ = tx_clone.send((root_clone.clone(), event));
        };
        let options = notify::Config::default().with_follow_symlinks(false).with_poll_interval(Duration::from_secs(5));
        let start = |mut watcher: Box<dyn Watcher>| -> notify::Result<_> {
            watcher.watch(&root, RecursiveMode::Recursive)?;
            Ok(watcher)
        };
        let watcher =
            RecommendedWatcher::new(forward.clone(), options).and_then(|w| start(Box::new(w))).or_else(|error| {
                eprintln!("folay watch: falling back to polling for {}: {error}", root.display());
                start(Box::new(PollWatcher::new(forward, options)?))
            });
        let watcher = match watcher {
            Ok(watcher) => watcher,
            Err(error) => {
                eprintln!("folay watch ({}): {error}", root.display());
                continue;
            }
        };
        let mut entry = WatchedProject {
            watcher,
            git_dir: project.git_dir,
            common_dir: project.common_dir,
            shared_dir: project.shared,
            own: project.own,
            hooks: Vec::new(),
            head_pending: false,
            head,
            first_dirty: None,
            dirty_since: None,
            source_dirty_since: None,
            source_pending: false,
            ignore_source_until: None,
            was_pulling: false,
            pulling_source: Arc::new(AtomicBool::new(false)),
            syncing: Arc::new(AtomicBool::new(false)),
            pull_intervals: Vec::new(),
            push_intervals: Vec::new(),
            last_pull: BTreeMap::new(),
            last_push: BTreeMap::new(),
            pull_sources: BTreeMap::new(),
            push_sources: BTreeSet::new(),
            watched_sources: BTreeSet::new(),
        };
        entry.refresh_schedule(git, &root, set);
        projects.insert(root, entry);
    }
}

fn handle_watch_event(
    git: &Git,
    set: &[String],
    projects: &mut BTreeMap<PathBuf, WatchedProject>,
    root: &Path,
    event: &Event,
) {
    let Some(proj) = projects.get_mut(root) else { return };
    if event.need_rescan() {
        proj.mark_dirty(Instant::now());
        proj.head_pending = true;
        proj.source_pending = !proj.pull_sources.is_empty();
        return;
    }
    // PollWatcher identifies file writes by mtime. Pure permission changes include our own access updates.
    if matches!(event.kind, EventKind::Modify(ModifyKind::Metadata(kind)) if kind != MetadataKind::WriteTime)
        || !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_))
    {
        return;
    }
    if touches_shared_config(&proj.shared_dir, &event.paths) {
        proj.refresh_schedule(git, root, set);
    }
    let now = Instant::now();
    let mut handled_external = false;
    if proj.pull_sources.keys().any(|src| touches_project_worktree(src, &event.paths)) {
        handled_external = true;
        // Plain folder sources are never written by `folay pull`, so events during a pull are always real user edits.
        let is_git_checkout =
            event.paths.iter().any(|p| proj.pull_sources.iter().any(|(src, is_git)| *is_git && p.starts_with(src)));
        if !(is_git_checkout && proj.pulling_source.load(Ordering::SeqCst)) {
            if proj.syncing.load(Ordering::SeqCst)
                || proj.pulling_source.load(Ordering::SeqCst)
                || proj.ignore_source_until.is_some_and(|until| now < until)
            {
                proj.source_pending = true;
            } else {
                proj.source_dirty_since = Some(now);
            }
        }
    }
    if proj.push_sources.iter().any(|src| touches_project_worktree(src, &event.paths)) {
        handled_external = true;
        proj.mark_dirty(now);
    }
    if handled_external {
        return;
    }
    if touches_project_worktree(root, &event.paths) || touches_private_files(&proj.own, &event.paths) {
        proj.mark_dirty(now);
    } else if touches_git_refs(root, &proj.git_dir, &proj.common_dir, &event.paths) {
        proj.head_pending = true;
    }
}

fn spawn_sync(
    root: &Path,
    set: &[String],
    proj: &WatchedProject,
    session: Option<Session>,
    pull_layers: Vec<LayerName>,
    push_layers: Vec<LayerName>,
) {
    if pull_layers.is_empty() && push_layers.is_empty() {
        return;
    }
    if proj.syncing.swap(true, Ordering::SeqCst) {
        return;
    }
    let guard = SyncGuard(Arc::clone(&proj.syncing));
    let pull_guard = (!pull_layers.is_empty()).then(|| {
        proj.pulling_source.store(true, Ordering::SeqCst);
        SyncGuard(Arc::clone(&proj.pulling_source))
    });
    let root = root.to_owned();
    let set = set.to_vec();
    std::thread::spawn(move || {
        let _guard = guard;
        let pull_guard = pull_guard;
        match session.map_or_else(|| Session::open_at(&root, &set, false), Ok) {
            Ok(mut session) => {
                if !pull_layers.is_empty()
                    && let Err(error) = session.pull_with_mode(&pull_layers, PullMode::Auto)
                {
                    eprintln!("folay watch ({}): {error:#}", root.display());
                }
                drop(pull_guard);
                if !push_layers.is_empty()
                    && let Err(error) = session.push_with_mode(&push_layers, None, PullMode::Auto)
                {
                    eprintln!("folay watch ({}): {error:#}", root.display());
                }
                if let Err(error) = session.settle() {
                    eprintln!("folay watch ({}): {error:#}", root.display());
                }
                for trouble in session.troubles() {
                    eprintln!("folay watch ({}): {trouble}", root.display());
                }
            }
            Err(error) => eprintln!("folay watch ({}): {error:#}", root.display()),
        }
    });
}

/// Returns `false` if the project lock is currently held so the caller retries on the next tick.
fn save_and_maybe_push(set: &[String], root: &Path, proj: &WatchedProject) -> bool {
    let session = match Session::try_open_at(root, set, false) {
        Ok(Some(session)) => session,
        Ok(None) => return false,
        Err(error) => {
            eprintln!("folay watch ({}): {error:#}", root.display());
            return true;
        }
    };
    let push_layers = layers_with(&session.config, |l| l.push.contains(&Trigger::Change));
    spawn_sync(root, set, proj, Some(session), Vec::new(), push_layers);
    true
}

fn pull_on_source_change(git: &Git, set: &[String], root: &Path, proj: &WatchedProject) -> bool {
    let Ok(project) = Project::find(git, root) else { return false };
    let Ok(places) = Places::of(&project) else { return false };
    let Ok(loaded) = Loaded::new(&places, set) else { return false };
    let pull_layers = layers_with(&loaded, |l| l.pull.contains(&Trigger::Change));
    if pull_layers.is_empty() {
        return false;
    }
    spawn_sync(root, set, proj, None, pull_layers, Vec::new());
    true
}

fn handle_head_change(git: &Git, set: &[String], root: &Path, proj: &mut WatchedProject) {
    let now_head = read_head(git, root, &proj.git_dir);
    if now_head == proj.head {
        return;
    }
    let event =
        if now_head.branch.is_some() && now_head.branch == proj.head.branch && now_head.commit != proj.head.commit {
            HookEvent::Commit
        } else {
            HookEvent::Checkout
        };
    proj.head = now_head;
    // Source paths can depend on the branch even when git runs the hook itself.
    proj.refresh_schedule(git, root, set);
    if proj.hooks.contains(&event) {
        if hook_installed(git, root, &proj.common_dir, event) {
            return;
        }
    } else if event != HookEvent::Checkout || !proj.shared_dir.is_dir() {
        return;
    }
    if !proj.syncing.swap(true, Ordering::SeqCst) {
        let guard = SyncGuard(Arc::clone(&proj.syncing));
        let root = root.to_owned();
        let set = set.to_vec();
        std::thread::spawn(move || {
            let _guard = guard;
            run_hook_at(&root, &set, event, &[]);
        });
    }
}

fn hook_installed(git: &Git, root: &Path, common_dir: &Path, event: HookEvent) -> bool {
    let repo = crate::git::Repo::at(root);
    if git.has_config_hooks() {
        let key = format!("hook.folay-{}.event", event.name());
        if git.ask(&repo, &["config", "--local", "--get", &key]).ok().flatten().as_deref() == Some(event.git_event()) {
            return true;
        }
    }
    if git.ask(&repo, &["config", "--get", "core.hooksPath"]).ok().flatten().is_some() {
        return false;
    }
    let file = common_dir.join("hooks").join(event.git_event());
    #[cfg(unix)]
    if file.metadata().is_ok_and(|m| !is_executable(&m.permissions())) {
        return false;
    }
    fs::read_to_string(file).is_ok_and(|text| text.lines().any(|line| line == HOOK_START))
}

fn run_due_intervals(set: &[String], root: &Path, proj: &mut WatchedProject, now: Instant) {
    if proj.syncing.load(Ordering::SeqCst) {
        return;
    }
    let due = |intervals: &[(LayerName, Duration)], last: &mut BTreeMap<LayerName, Instant>| {
        let mut layers = Vec::new();
        for (name, interval) in intervals {
            if last.get(name).is_none_or(|t| now.saturating_duration_since(*t) >= *interval) {
                layers.push(name.clone());
                last.insert(name.clone(), now);
            }
        }
        layers
    };
    let due_pull = due(&proj.pull_intervals, &mut proj.last_pull);
    let due_push = due(&proj.push_intervals, &mut proj.last_push);
    spawn_sync(root, set, proj, None, due_pull, due_push);
}

#[derive(PartialEq, Eq)]
struct Head {
    branch: Option<String>,
    commit: Option<String>,
    // Two checkouts can arrive together, leaving the original branch and commit but a rewritten HEAD.
    modified: Option<SystemTime>,
}

fn read_head(git: &Git, root: &Path, git_dir: &Path) -> Head {
    let repo = crate::git::Repo::at(root);
    let branch = git.ask(&repo, &["symbolic-ref", "-q", "HEAD"]).ok().flatten();
    let commit = git.ask(&repo, &["rev-parse", "-q", "--verify", "HEAD"]).ok().flatten();
    let modified = git_dir.join("HEAD").metadata().and_then(|m| m.modified()).ok();
    Head { branch, commit, modified }
}

fn touches_shared_config(shared_dir: &Path, paths: &[PathBuf]) -> bool {
    let config = shared_dir.join("config.toml");
    let accepted = shared_dir.join("accepted");
    paths.iter().any(|path| path == &config || path.starts_with(&accepted))
}

/// Only edits to working files count. Recording an edit under saved/ or rewriting state must not trigger another save.
fn touches_private_files(own: &Path, paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| {
        let Ok(rel) = path.strip_prefix(own) else { return false };
        if let Ok(file) = rel.strip_prefix("working") {
            return file.file_name().is_some() && !file.components().any(|c| c.as_os_str() == ".git");
        }
        let Ok(layer) = rel.strip_prefix("layers") else { return false };
        let mut comps = layer.components();
        let Some(std::path::Component::Normal(layer_name)) = comps.next() else { return false };
        let rest = comps.as_path();
        rest.file_name().is_some_and(|name| name != "folay.lock")
            && !rest.components().any(|c| c.as_os_str() == ".git")
            && own.join("layers").join(layer_name).join(".git").exists()
    })
}

fn touches_project_worktree(root: &Path, paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| path.strip_prefix(root).is_ok_and(|rel| !rel.components().any(|c| c.as_os_str() == ".git")))
}

fn touches_git_refs(root: &Path, git_dir: &Path, common_dir: &Path, paths: &[PathBuf]) -> bool {
    let dot_git = root.join(".git");
    let is_ref_in = |dir: &Path, path: &Path| {
        path == dir.join("HEAD").as_path()
            || path == dir.join("packed-refs").as_path()
            || path.starts_with(dir.join("refs"))
    };
    paths.iter().any(|path| is_ref_in(git_dir, path) || is_ref_in(common_dir, path) || is_ref_in(&dot_git, path))
}

/// Expands configured project paths, plain parent folders, or globs (such as `~/work/*`) into git project roots.
fn discover_projects(git: &Git, scope: &WatchScope) -> BTreeSet<PathBuf> {
    if scope.patterns.is_empty() {
        return BTreeSet::from([scope.base.clone()]);
    }
    let mut roots = BTreeSet::new();
    for raw in &scope.patterns {
        let Ok(expanded) = files::expand_tilde(&scope.base, raw) else { continue };
        let text = expanded.to_string_lossy().replace('\\', "/");
        if !expanded.is_dir() && text.contains(['*', '?', '[']) {
            if let Some((prefix, glob)) = split_glob(&text) {
                collect_matching_repos(git, Path::new(&prefix), Some(&glob), &mut roots);
            }
        } else if let Ok(project) = Project::find(git, &expanded) {
            roots.insert(project.root);
        } else if expanded.is_dir() {
            collect_matching_repos(git, &expanded, None, &mut roots);
        }
    }
    roots
}

fn split_glob(pattern: &str) -> Option<(String, globset::GlobMatcher)> {
    let first_meta = pattern.find(['*', '?', '['])?;
    let prefix = match pattern.get(..first_meta)?.rfind('/') {
        Some(0) => "/".to_owned(),
        Some(idx) => {
            let candidate = pattern.get(..idx)?;
            // Preserve Windows drive roots such as `C:/` instead of `C:`.
            if candidate.len() == 2 && candidate.ends_with(':') {
                format!("{candidate}/")
            } else {
                candidate.to_owned()
            }
        }
        None => ".".to_owned(),
    };
    let matcher = GlobBuilder::new(pattern).literal_separator(true).build().ok()?.compile_matcher();
    Some((prefix, matcher))
}

fn collect_matching_repos(git: &Git, root: &Path, matcher: Option<&globset::GlobMatcher>, out: &mut BTreeSet<PathBuf>) {
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_symlink() || !path.is_dir() || path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if !path.join(".git").exists() {
                stack.push(path);
            } else if matcher.is_none_or(|m| m.is_match(path.to_string_lossy().replace('\\', "/")))
                && let Ok(project) = Project::find(git, &path)
            {
                out.insert(project.root);
            }
        }
    }
}

/// Preserve the caller's project and relative paths when the login manager starts elsewhere.
fn service_command(cli: &Cli, paths: &[PathBuf]) -> Result<Vec<String>> {
    let exe = files::strip_verbatim(&std::env::current_exe()?);
    let scope = WatchScope::new(&Git::find()?, cli, paths)?;
    let mut args = vec![exe.display().to_string(), "-C".into(), scope.base.display().to_string()];
    if scope.explicit && scope.patterns.is_empty() {
        args.extend(["-c".into(), "projects=[]".into()]);
    }
    args.push("watch".into());
    if scope.explicit && !scope.patterns.is_empty() {
        args.push("--".into());
        args.extend(scope.patterns);
    }
    Ok(args)
}

#[cfg(target_os = "linux")]
pub fn service(cli: &Cli, action: &ServiceAction) -> Result<()> {
    use std::process::Command;

    let dir = etcetera::choose_base_strategy()?.config_dir().join("systemd/user");
    let unit = dir.join("folay.service");
    let systemctl = |args: &[&str]| Command::new("systemctl").arg("--user").args(args).output();
    let reachable = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
        || std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|v| !v.is_empty());
    let run = |args: &[&str]| -> Result<()> {
        let out = systemctl(args).context("cannot run systemctl --user")?;
        anyhow::ensure!(
            out.status.success(),
            "systemctl --user {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    };
    match action {
        ServiceAction::Install { paths } => {
            let command = service_command(cli, paths)?
                .iter()
                .map(|arg| {
                    let escaped = arg
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"")
                        .replace('%', "%%")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r");
                    format!("\"{escaped}\"")
                })
                .collect::<Vec<_>>()
                .join(" ");
            if cli.dry_run {
                println!("Would write {} and enable folay.service\nExecStart=:{command}", unit.display());
                return Ok(());
            }
            // The ':' prefix keeps systemd from expanding dollar signs in paths.
            let content = format!(
                "[Unit]\nDescription=folay automatic overlay watcher\n\n\
                 [Service]\nExecStart=:{command}\nRestart=on-failure\nRestartSec=5\n\n\
                 [Install]\nWantedBy=default.target\n"
            );
            write_text(&unit, &content)?;
            if reachable {
                run(&["daemon-reload"])?;
                run(&["enable", "folay.service"])?;
                run(&["restart", "folay.service"])?;
            } else {
                eprintln!("folay: no user session, run 'systemctl --user enable --now folay.service' after login");
            }
            println!("Installed {}", unit.display());
        }
        ServiceAction::Remove => {
            if cli.dry_run {
                println!("Would disable folay.service and remove {}", unit.display());
                return Ok(());
            }
            if unit.exists() {
                if reachable {
                    run(&["disable", "--now", "folay.service"])?;
                }
                fs::remove_file(&unit).with_context(|| format!("cannot remove {}", unit.display()))?;
                if reachable {
                    run(&["daemon-reload"])?;
                }
                println!("Removed {}", unit.display());
            } else {
                println!("Service is not installed");
            }
        }
        ServiceAction::Status => {
            if !unit.is_file() {
                println!("not installed");
                return Ok(());
            }
            let state = systemctl(&["is-active", "folay.service"])
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "installed".to_owned());
            println!("{state} ({})", unit.display());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn service(cli: &Cli, action: &ServiceAction) -> Result<()> {
    use std::process::Command;

    let plist = etcetera::home_dir()?.join("Library/LaunchAgents/dev.folay.watch.plist");
    let active =
        || Command::new("launchctl").args(["list", "dev.folay.watch"]).output().is_ok_and(|o| o.status.success());
    let run = |op: &str| -> Result<()> {
        let out = Command::new("launchctl").args([op, "-w"]).arg(&plist).output().context("cannot run launchctl")?;
        anyhow::ensure!(out.status.success(), "launchctl {op} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        Ok(())
    };
    match action {
        ServiceAction::Install { paths } => {
            let command = service_command(cli, paths)?;
            if cli.dry_run {
                println!("Would write {} and load dev.folay.watch\n{command:?}", plist.display());
                return Ok(());
            }
            let args = command
                .iter()
                .map(|arg| {
                    let escaped = arg.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                    format!("<string>{escaped}</string>")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let content = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <plist version=\"1.0\">\n<dict>\n\
                 <key>Label</key><string>dev.folay.watch</string>\n\
                 <key>ProgramArguments</key><array>\n{args}\n</array>\n\
                 <key>RunAtLoad</key><true/>\n\
                 <key>KeepAlive</key><true/>\n\
                 </dict>\n</plist>\n"
            );
            if plist.exists() && active() {
                run("unload")?;
            }
            write_text(&plist, &content)?;
            run("load")?;
            println!("Installed {}", plist.display());
        }
        ServiceAction::Remove => {
            if cli.dry_run {
                println!("Would unload dev.folay.watch and remove {}", plist.display());
                return Ok(());
            }
            if plist.exists() {
                if active() {
                    run("unload")?;
                }
                fs::remove_file(&plist).with_context(|| format!("cannot remove {}", plist.display()))?;
                println!("Removed {}", plist.display());
            } else {
                println!("Service is not installed");
            }
        }
        ServiceAction::Status => {
            if !plist.is_file() {
                println!("not installed");
                return Ok(());
            }
            println!("{} ({})", if active() { "active" } else { "installed" }, plist.display());
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn service(cli: &Cli, action: &ServiceAction) -> Result<()> {
    use anyhow::bail;
    use std::process::Command;

    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    match action {
        ServiceAction::Install { paths } => {
            let command = service_command(cli, paths)?;
            anyhow::ensure!(!command.iter().any(|arg| arg.contains('"')), "a Windows path cannot contain a quote");
            let value = command
                .iter()
                .map(|arg| {
                    // A closing quote consumes the preceding backslash of a drive root or directory.
                    let trailing = arg.len() - arg.trim_end_matches('\\').len();
                    format!("\"{arg}{}\"", "\\".repeat(trailing))
                })
                .collect::<Vec<_>>()
                .join(" ");
            anyhow::ensure!(
                value.encode_utf16().count() <= 260,
                "Windows login entry exceeds 260 characters, use projects in user config"
            );
            if cli.dry_run {
                println!("Would add Windows login entry {RUN_KEY}\\folay\n{value}");
                return Ok(());
            }
            let out = Command::new("reg")
                .args(["add", RUN_KEY, "/v", "folay", "/t", "REG_SZ", "/d", &value, "/f"])
                .output()
                .context("cannot run reg.exe")?;
            if !out.status.success() {
                bail!("failed to add login entry: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            println!("Installed Windows login entry ({RUN_KEY}\\folay)");
        }
        ServiceAction::Remove => {
            if cli.dry_run {
                println!("Would remove Windows login entry {RUN_KEY}\\folay");
                return Ok(());
            }
            let out = Command::new("reg")
                .args(["delete", RUN_KEY, "/v", "folay", "/f"])
                .output()
                .context("cannot run reg.exe")?;
            if out.status.success() {
                println!("Removed Windows login entry");
            } else {
                println!("Service is not installed");
            }
        }
        ServiceAction::Status => {
            let out = Command::new("reg").args(["query", RUN_KEY, "/v", "folay"]).output();
            let installed = out.is_ok_and(|o| o.status.success());
            println!("{}", if installed { "installed (Windows login)" } else { "not installed" });
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn service(_: &Cli, _: &ServiceAction) -> Result<()> {
    anyhow::bail!("no service manager on this operating system; run `folay watch` under your supervisor")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_edits_exclude_watchers_own_writes_and_other_worktrees() {
        let own = Path::new("repo/.git/worktrees/other/folay");
        let edited = |path: &str| touches_private_files(own, &[own.join(path)]);
        assert!(edited("working/notes/A"));
        assert!(edited("working/folay.lock"));
        for path in ["state.json", "lock", "saved/mine/A", "working", "working/sub/.git/index"] {
            assert!(!edited(path), "{path}");
        }
        assert!(!touches_private_files(own, &[PathBuf::from("repo/.git/folay/working/A")]));
    }

    #[test]
    fn parses_triggers_and_intervals() {
        assert_eq!(Trigger::parse("checkout").unwrap(), Trigger::Checkout);
        assert_eq!(Trigger::parse("commit").unwrap(), Trigger::Commit);
        assert_eq!(Trigger::parse("change").unwrap(), Trigger::Change);
        assert_eq!(Trigger::parse("15m").unwrap(), Trigger::Every(Duration::from_mins(15)));
        assert_eq!(Trigger::parse("1h30m").unwrap(), Trigger::Every(Duration::from_mins(90)));
        assert!(Trigger::parse("0s").is_err());
        assert!(Trigger::parse("nonsense").is_err());
    }
}

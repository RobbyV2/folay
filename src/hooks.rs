use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::cli::Cli;
use crate::config::{Flow, GitEvent, Loaded, Trigger, write_text};
use crate::files;
use crate::git::Git;
use crate::project::Project;
use crate::sync::{self, Due, Via};

const HOOK_START: &str = "# folay start";
const HOOK_END: &str = "# folay end";
const HOOKS: [GitEvent; 3] = [GitEvent::Checkout, GitEvent::Commit, GitEvent::Merge];

/// Started by git, whose own command must not look as if it had failed.
pub fn hook(cli: &Cli, event: GitEvent, args: &[String]) {
    if let Err(error) = answer(cli, event, args) {
        eprintln!("folay: {error:#}");
    }
}

fn answer(cli: &Cli, event: GitEvent, args: &[String]) -> Result<()> {
    let is_wanted = match event {
        // The third argument is 0 if git checked out single files and stayed on the branch.
        GitEvent::Checkout => args.get(2).is_none_or(|flag| flag != "0"),
        GitEvent::Commit => true,
        // Worktrees share their hooks, and only those with sparse placement have a use for this one.
        GitEvent::Merge => crate::sparse::active(&Project::find(&Git::find()?, &cli.folder)?.git_dir)?,
    };
    if !is_wanted {
        return Ok(());
    }
    // A watcher sees the event as well, and git does not have to wait for a remote.
    let git = Git::find()?;
    let project = Project::find(&git, &cli.folder)?;
    let is_watched = project.is_watched();
    if is_watched && event == GitEvent::Commit && project.branch(&git)?.is_none() {
        // A detached commit changes no branch tip. Notify the watcher through the file it holds.
        fs::File::options().write(true).open(project.watched())?.set_modified(std::time::SystemTime::now())?;
    }
    let fired = Due::Fired(BTreeSet::from([Trigger::Git(event)]));
    let due = if is_watched { &Due::Files } else { &fired };
    sync::run(cli, &cli.folder, due, &Via::All, std::time::SystemTime::now())
}

/// Keeps the project's git hooks aligned with the `pull`/`push` triggers in `loaded`.
/// Uses git 2.54+ config-based hooks when available, falling back to marked lines in `.git/hooks/`.
pub fn sync_hooks(git: &Git, project: &Project, loaded: &Loaded) -> Result<()> {
    if has_sparse(project)? {
        return Ok(());
    }
    let hooks = hooks_dir(git, project)?;
    for event in HOOKS {
        let fired = BTreeSet::from([Trigger::Git(event)]);
        let want = [Flow::Pull, Flow::Push].map(|flow| sync::chosen(loaded, Some(&fired), &Via::All, flow));
        let want = want.iter().any(|layers| !layers.is_empty());
        let command = command(event)?;
        if git.has_config_hooks() && event != GitEvent::Merge {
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
    let mut edits = Vec::new();
    for event in HOOKS {
        edits.push(file_hook(&hooks, event, Some(&command(event)?), true)?);
    }
    for edit in edits {
        edit.apply()?;
    }
    if git.has_config_hooks() {
        let mut repo = project.repo();
        repo.env.insert("LC_ALL".to_owned(), "C".to_owned());
        for event in HOOKS {
            let hook = git_name(event);
            let hooks = git.ask(&repo, &["hook", "list", "-z", &hook])?;
            anyhow::ensure!(
                hooks.is_some_and(|names| names.split('\0').any(|name| name == "hook from hookdir")),
                "sparse placement requires an active local {hook} hook"
            );
        }
    }
    // A previous trigger may already have registered a config hook.
    for event in [GitEvent::Checkout, GitEvent::Commit] {
        sync_config_hook(git, project, event, None)?;
    }
    Ok(())
}

/// The line for git's shell, in either kind of hook. Its failure is not one of git.
fn command(event: GitEvent) -> Result<String> {
    Ok(format!("{} hook {event} \"$@\" || :", files::current_exe_quoted()?))
}

fn sync_config_hook(git: &Git, project: &Project, event: GitEvent, command: Option<&str>) -> Result<()> {
    let repo = project.repo();
    let name = git_name(event);
    let section = format!("hook.folay-{event}");
    let cmd_key = format!("{section}.command");
    let event_key = format!("{section}.event");
    let get = |key| git.ask(&repo, &["config", "--local", "--get", key]);
    if let Some(command) = command {
        // Git refuses to work at all with an event that has no command.
        for (key, value) in [(&cmd_key, command), (&event_key, &name)] {
            if get(key)?.as_deref() != Some(value) {
                git.run(&repo, &["config", "--local", key, value])?;
            }
        }
    } else if get(&cmd_key)?.is_some() {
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

fn git_name(event: GitEvent) -> String {
    format!("post-{event}")
}

/// If another tool owns the hooks folder, leave it alone.
fn hooks_dir(git: &Git, project: &Project) -> Result<Option<PathBuf>> {
    let hooks = project.common_dir.join("hooks");
    if hooks.is_symlink() || git.ask(&project.repo(), &["config", "--get", "core.hooksPath"])?.is_some() {
        return Ok(None);
    }
    Ok(Some(hooks))
}

fn file_hook(hooks: &Path, event: GitEvent, command: Option<&str>, required: bool) -> Result<HookEdit> {
    let want = command.is_some();
    let file = hooks.join(git_name(event));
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
        body.insert_str(at, &format!("{HOOK_START}\n{command}\n{HOOK_END}\n"));
    } else if body.is_empty() || body == "#!/bin/sh\n" {
        return Ok(HookEdit::Remove(file));
    }
    Ok(if body == old { HookEdit::Keep } else { HookEdit::Write(file, body, want) })
}

/// Hook definitions are shared even when sparse placement is active in just one worktree.
fn has_sparse(project: &Project) -> Result<bool> {
    if crate::sparse::active(&project.common_dir)? {
        return Ok(true);
    }
    let dirs = match fs::read_dir(project.common_dir.join("worktrees")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for dir in dirs {
        let dir = dir?;
        if dir.file_type()?.is_dir() && crate::sparse::active(&dir.path())? {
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

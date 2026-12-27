//! Keep Git from materializing a branch's files over private edits during checkout.
use std::collections::BTreeSet;
use std::fmt::Write;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::config::write_text;
use crate::git::{self, Git};
use crate::path::RelPath;
use crate::project::Project;

const SETTINGS: &str = "folay/sparse";
const CONFIG: &str = "# folay\n[core]\n\tsparseCheckout = true\n\tsparseCheckoutCone = false\n";
const PATTERNS: &str = "info/sparse-checkout";

/// Git may copy sparse patterns into a new worktree. Only the worktree with its own settings is active.
pub fn active(git_dir: &Path) -> Result<bool> {
    Ok(git_dir.join(SETTINGS).try_exists()?)
}

fn marked(body: &str) -> String {
    format!("# folay sparse-checkout {}\n{body}", blake3::hash(body.as_bytes()))
}

fn patterns(paths: &BTreeSet<RelPath>) -> String {
    let mut body = String::from("/*\n");
    // A branch can replace any parent with a file. Reopen its children, including ordinary siblings.
    for parent in paths.iter().flat_map(RelPath::folders).collect::<BTreeSet<_>>() {
        let line = parent.git_line();
        let _ = writeln!(body, "!{line}\n{line}/*");
    }
    for path in paths {
        let _ = writeln!(body, "!{}", path.git_line());
    }
    marked(&body)
}

/// A repository-local conditional include keeps the ordinary layout relocatable without
/// enabling worktreeConfig or copying sparse settings into future worktrees.
fn include(project: &Project) -> Result<(String, String)> {
    let name = |path: &Path| -> Result<String> {
        let text = path.to_str().context("Git directory is not UTF-8")?;
        Ok(if cfg!(windows) { text.replace('\\', "/") } else { text.to_owned() })
    };
    let relative = project.git_dir.strip_prefix(&project.common_dir)?;
    let literal = |path: &Path| -> Result<String> {
        Ok(name(path)?.replace('\\', "\\\\").replace('[', "\\[").replace('*', "\\*").replace('?', "\\?"))
    };
    let condition = if relative.as_os_str().is_empty() && project.git_dir.ends_with(".git") {
        "**/.git".to_owned()
    } else if relative.as_os_str().is_empty() {
        literal(&project.git_dir)?
    } else {
        format!("./{}", literal(relative)?)
    };
    Ok((format!("includeIf.gitdir:{condition}.path"), name(&relative.join(SETTINGS))?))
}

fn inspect(git: &Git, project: &Project) -> Result<(String, String, bool)> {
    let (key, value) = include(project)?;
    let query = |args: &[&str]| -> Result<String> {
        let out = git.try_run(&project.repo(), args)?;
        ensure!(matches!(out.status.code(), Some(0 | 1)), "git config: {}", String::from_utf8_lossy(&out.stderr));
        git::text(&out.stdout)
    };
    let existing = query(&["config", "--local", "--get-all", &key])?;
    ensure!(existing.is_empty() || existing == value, "another Git include uses {key}");
    let file = project.git_dir.join(PATTERNS);
    let config = project.git_dir.join(SETTINGS);
    let owned = active(&project.git_dir)?;
    ensure!(
        !config.is_symlink() && !file.is_symlink() && !project.git_dir.join("info").is_symlink(),
        "refusing to replace linked sparse-checkout settings"
    );
    if owned {
        ensure!(
            existing == value && fs::read(&config)? == CONFIG.as_bytes(),
            "folay's sparse-checkout settings have changed"
        );
    }
    if owned || file.try_exists()? {
        let text = fs::read_to_string(&file).with_context(|| format!("cannot read {}", file.display()))?;
        ensure!(
            text.split_once('\n').is_some_and(|(_, body)| marked(body) == text),
            "{} contains custom sparse-checkout patterns",
            file.display()
        );
    }
    let keys = r"^(core\.sparsecheckout(cone)?|index\.sparse|sparse\.expectfilesoutsideofpatterns)$";
    let settings = query(&["config", "--bool", "--get-regexp", keys])?;
    let mut flags = settings.lines().filter(|line| *line != "sparse.expectfilesoutsideofpatterns false");
    ensure!(
        !settings.contains("sparse.expectfilesoutsideofpatterns true"),
        "sparse.expectFilesOutsideOfPatterns must be false to protect private edits"
    );
    let expected = ["core.sparsecheckout true", "core.sparsecheckoutcone false"];
    ensure!(
        if owned { flags.eq(expected) } else { flags.next().is_none() },
        "this worktree has other Git sparse-checkout settings"
    );
    Ok((key, value, !existing.is_empty()))
}

pub fn check(git: &Git, project: &Project) -> Result<()> {
    inspect(git, project).map(drop)
}

/// Git removes a worktree's files but leaves its conditional include in the shared config.
fn prune_worktrees(git: &Git, project: &Project) -> Result<()> {
    let repo = project.repo();
    let keys = r"^includeif\.gitdir:\./worktrees/[^/]+\.path$";
    let Some(entries) = git.ask(&repo, &["config", "--local", "--null", "--get-regexp", keys])? else {
        return Ok(());
    };
    for entry in entries.split_terminator('\0') {
        let Some((key, value)) = entry.split_once('\n') else { continue };
        let Some(relative) = value.strip_suffix("/folay/sparse") else { continue };
        if relative.contains(['\\', '[', '*', '?']) || key != format!("includeif.gitdir:./{relative}.path") {
            continue;
        }
        // Leave user-defined or multi-valued include sections alone, even for a missing worktree.
        if project.common_dir.join(relative).symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && git.ask(&repo, &["config", "--local", "--null", "--get-all", key])? == Some(format!("{value}\0"))
        {
            git.run(&repo, &["config", "--local", "--unset", key])?;
        }
    }
    Ok(())
}

/// A branch that owns every private path still needs the checkout hook for the return trip.
pub fn configure(git: &Git, project: &Project, paths: &BTreeSet<RelPath>, enabled: bool) -> Result<()> {
    if !enabled && !active(&project.git_dir)? {
        return Ok(());
    }
    let (key, value, included) = inspect(git, project)?;
    prune_worktrees(git, project)?;
    let file = project.git_dir.join(PATTERNS);
    let config = project.git_dir.join(SETTINGS);
    if enabled {
        let text = patterns(paths);
        if !file.try_exists()? || fs::read_to_string(&file)? != text {
            write_text(&file, &text)?;
        }
        if !included {
            git.run(&project.repo(), &["config", "--local", "--add", &key, &value])?;
        }
        if !config.try_exists()? {
            write_text(&config, CONFIG)?;
            check(git, project)?;
        }
    } else {
        git.run(&project.repo(), &["config", "--local", "--unset", &key])?;
        fs::remove_file(config)?;
        fs::remove_file(file)?;
    }
    Ok(())
}

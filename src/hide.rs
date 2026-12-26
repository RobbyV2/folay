use std::collections::{BTreeSet, HashSet};
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Result, bail};

use crate::cli::Side;
use crate::config::{read_or_empty, write_text};
use crate::files::Content;
use crate::git::Git;
use crate::path::RelPath;
use crate::plan::Plan;
use crate::project::Project;
use crate::state::State;

/// Protect both the current plan and any files that have yet to be withdrawn.
pub fn hide(git: &Git, project: &Project, plan: &Plan, state: &mut State) -> Result<()> {
    let mut lines = plan.rules.git_lines();
    let mut seen: HashSet<String> = lines.iter().cloned().collect();
    // Keep old placements protected until their removal or restoration has succeeded.
    for path in plan.entries.keys().chain(state.placed.keys()) {
        let line = path.git_line();
        if seen.insert(line.clone()) {
            lines.push(line);
        }
    }
    write_block(project, "exclude", lines)?;
    let exposed = unignored(git, project, plan, state)?;
    if state.unignored != exposed {
        state.unignored = exposed;
        state.store()?;
    }
    let mut filtered = Vec::new();
    for path in &(&plan.replaces | state.replaced()) | &state.unignored {
        let quoted = path.git_line().replace('\\', "\\\\").replace('"', "\\\"");
        filtered.push(format!("\"{quoted}\" filter=folay"));
        if state.unignored.contains(&path) {
            filtered.push(format!("\"{quoted}/**\" filter=folay"));
        }
    }
    let in_use = write_block(project, "attributes", filtered)?;
    set_filter(git, project, in_use)
}

/// Paths whose files git would show, because the project's own `.gitignore` outranks the exclude file.
pub fn unignored(git: &Git, project: &Project, plan: &Plan, state: &State) -> Result<BTreeSet<RelPath>> {
    let hidden: BTreeSet<_> = plan
        .entries
        .keys()
        .chain(state.placed.keys())
        .filter(|path| {
            !plan.replaces.contains(*path) && !state.replaced().contains(*path) && !plan.left.contains(*path)
        })
        .cloned()
        .collect();
    if hidden.is_empty() {
        return Ok(hidden);
    }
    // With `./` git takes any name for what it is. `:` at its beginning would have a meaning otherwise.
    let input: Vec<_> = hidden.iter().map(|path| format!("./{path}")).collect();
    let ask = |input: &str| -> Result<Option<String>> {
        let output = git.try_with(&project.repo(), &["check-ignore", "-z", "--stdin"], input.as_bytes())?;
        // 1 says that none is ignored. More is an error, such as for a path in a submodule.
        Ok(if matches!(output.status.code(), Some(0 | 1)) { Some(String::from_utf8(output.stdout)?) } else { None })
    };
    if let Some(ignored) = ask(&input.join("\0"))? {
        let ignored: BTreeSet<_> = ignored.split('\0').filter_map(|path| path.strip_prefix("./")).collect();
        return Ok(hidden.into_iter().filter(|path| !ignored.contains(path.as_str())).collect());
    }
    let mut shown = BTreeSet::new();
    for path in hidden {
        // The project's git does not look at paths it cannot answer for.
        if ask(&format!("./{path}"))?.is_some_and(|ignored| ignored.is_empty()) {
            shown.insert(path);
        }
    }
    Ok(shown)
}

/// Replaces this worktree's lines in a shared file of `.git/info`.
/// Returns whether any worktree has lines in it.
fn write_block(project: &Project, name: &str, block: Vec<String>) -> Result<bool> {
    use crate::path::Pattern;

    let file = project.common_dir.join("info").join(name);
    let old = read_or_empty(&file)?;
    let own = project.git_dir.strip_prefix(&project.common_dir).unwrap_or(Path::new("")).to_string_lossy();
    let mut lines = Vec::new();
    let mut blocks = std::collections::BTreeMap::<_, Vec<String>>::new();
    let mut worktree = None;
    for line in old.lines() {
        if let Some(id) = line.strip_prefix(START) {
            worktree = Some(id);
        } else if let Some(id) = worktree {
            if line.starts_with(END) {
                worktree = None;
            } else if id != own {
                blocks.entry(id).or_default().push(line.to_owned());
            }
        } else {
            lines.push(line.to_owned());
        }
    }
    blocks.retain(|id, _| project.common_dir.join(id).is_dir());
    if !block.is_empty() {
        blocks.insert(own.as_ref(), block);
    }
    // Git takes the last match. An exception in one worktree cannot unhide a file placed in another.
    let in_use = !blocks.is_empty();
    let exceptions = blocks.len() > 1 && blocks.values().flatten().any(|line| line.starts_with('!'));
    let mut exact = Vec::new();
    for (id, block) in blocks {
        if exceptions {
            let (paths, rules) = block.into_iter().partition(|line| {
                line.strip_prefix('/').is_some_and(|text| matches!(Pattern::parse(text), Ok(Pattern::Path(_))))
            });
            append_block(&mut lines, id, rules);
            append_block(&mut exact, id, paths);
        } else {
            append_block(&mut lines, id, block);
        }
    }
    lines.extend(exact);
    lines.push(String::new());
    let new = lines.join("\n");
    if new != old {
        write_text(&file, &new)?;
    }
    Ok(in_use)
}

fn append_block(lines: &mut Vec<String>, id: &str, block: Vec<String>) {
    if !block.is_empty() {
        lines.push(format!("{START}{id}"));
        lines.extend(block);
        lines.push(format!("{END}{id}"));
    }
}

const START: &str = "# folay start ";
const END: &str = "# folay end ";

/// Tells the project's git about the filter while a path uses it. Git stops if it is required and folay is missing.
fn set_filter(git: &Git, project: &Project, in_use: bool) -> Result<()> {
    let repo = project.repo();
    let existing = git.ask(&repo, &["config", "--local", "--get-regexp", r"^filter\.folay\."])?;
    if in_use {
        let program = crate::files::current_exe_quoted()?;
        let command = |side: &str| format!("{program} filter {side} -- %f");
        let settings = [("required", "true".to_owned()), ("clean", command("clean")), ("smudge", command("smudge"))];
        for (key, value) in settings {
            let key = format!("filter.folay.{key}");
            let expected = format!("{key} {value}");
            if !existing.as_ref().is_some_and(|config| config.lines().any(|line| line == expected)) {
                git.run(&repo, &["config", "--local", &key, &value])?;
            }
        }
    } else if existing.is_some() {
        git.run(&repo, &["config", "--local", "--remove-section", "filter.folay"])?;
    }
    Ok(())
}

/// Stands between the project folder and the project's git, which starts it for the paths in the attributes block.
/// Git gets the project's version of a replaced file, and the folder gets ours.
pub fn filter(git: &Git, project: &Project, side: Side, path: &str) -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let path = RelPath::parse(path)?;
    let state = State::load(project)?;
    let output = match (side, state.replacement(&path)?) {
        (Side::Clean, Some(_)) => project.version(git, &path)?,
        (Side::Smudge, Some(Content::File { bytes, .. })) => bytes,
        (Side::Clean, None)
            if state.unignored.contains(&path) || path.folders().any(|folder| state.unignored.contains(&folder)) =>
        {
            bail!(
                "{path} belongs to an overlay. To commit it to the project anyway: \
             git -c filter.folay.required=false add {path}"
            )
        }
        _ => input,
    };
    Ok(std::io::stdout().write_all(&output)?)
}

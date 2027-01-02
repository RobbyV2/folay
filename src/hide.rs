use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Result, bail};

use crate::cli::Side;
use crate::config::{read_or_empty, write_text};
use crate::files::{Content, Files};
use crate::git::{Git, Repo};
use crate::path::{Pattern, RelPath};
use crate::plan::{Link, Plan};
use crate::project::Project;
use crate::state::State;

/// What cannot be had at a path, and why.
type Faults = BTreeMap<RelPath, String>;

/// Protect both the current plan and any files that have yet to be withdrawn. Returns the roots that git would show and
/// the protected files that it would not.
pub fn hide(git: &Git, project: &Project, plan: &Plan, state: &mut State) -> Result<Faults> {
    // Keep regular files protected until a change of placement actually takes effect.
    let protected: BTreeSet<_> = paths(plan, state)
        .filter(|p| {
            !is_root(plan, state, p)
                && !plan.replaces.contains(*p)
                && (plan.protected.contains(*p) || state.protected.contains(*p))
        })
        .cloned()
        .collect();
    let mut lines = plan.rules.git_lines(plan, &protected);
    for (text, pattern, active) in plan.rules.protected_rules() {
        if active && !matches!(pattern, Pattern::Path(p) if protected.contains(p) || plan.left.contains(p)) {
            lines.push(format!("{PROTECTED} {text}"));
        }
    }
    let mut seen: HashSet<String> = lines.iter().cloned().collect();
    for path in paths(plan, state) {
        if protected.contains(path) {
            continue;
        }
        let line = path.git_line();
        if seen.insert(line.clone()) {
            lines.push(line);
        }
    }
    if !protected.is_empty() {
        lines.push(PROTECTED.to_owned());
        lines.extend(protected.iter().map(|path| format!("!{}", path.git_line())));
    }
    write_block(git, project, "exclude", lines)?;
    let mut faults = Faults::new();
    let mut exposed = check(git, project, plan, state, &mut faults)?;
    // A branch's .gitignore can expose existing links. Git never runs a clean filter on a symlink.
    let (files, working) = (Files::open(&project.root)?, project.own.join("working"));
    for root in exposed.extract_if(.., |path| is_root(plan, state, path)) {
        if let Some(text) = state.links.get(root.as_path()) {
            files.unlink(&root, text)?;
        }
        if state.roots.contains_key(&root) && files.shows(&root, Link::Symlink, &root.join_to(&working)) {
            files.remove(&root)?;
        }
        let reason = "Git cannot hide this link. Remove the exception in .gitignore or use copy placement";
        faults.insert(root, reason.to_owned());
    }
    for path in protected.difference(&exposed) {
        let reason =
            format!("Git still ignores this protected file. Check its rules with git check-ignore -v -- {path}");
        faults.entry(path.clone()).or_insert(reason);
    }
    let mut filtered = BTreeSet::new();
    filtered.extend(state.sparse.iter().map(|path| filter_line(&path.git_line())));
    let mut rules = Vec::new();
    for (text, pattern, active) in plan.rules.protected_rules() {
        rules.push((text.to_owned(), active));
        if active {
            let mut line = pattern.git_line();
            if matches!(pattern, Pattern::Folder(_)) {
                line.push_str("**");
            }
            filtered.insert(filter_line(&line));
        }
    }
    if state.unignored != exposed || state.protected_rules != rules {
        state.unignored = exposed;
        state.protected_rules = rules;
        state.store()?;
    }
    for path in &(&plan.replaces | state.replaced()) | &state.unignored {
        if plan.parked_path(&path) {
            continue;
        }
        filtered.insert(filter_line(&path.git_line()));
        if state.unignored.contains(&path) && !protected.contains(&path) {
            filtered.insert(filter_line(&format!("{}/**", path.git_line())));
        }
    }
    match write_block(git, project, "attributes", filtered.into_iter().collect())? {
        InUse { before: false, now: false } => {}
        InUse { now, .. } => set_filter(git, project, now)?,
    }
    Ok(faults)
}

fn filter_line(line: &str) -> String {
    let quoted = line.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{quoted}\" filter=folay")
}

fn is_root(plan: &Plan, state: &State, path: &RelPath) -> bool {
    plan.roots.contains_key(path) || state.roots.contains_key(path) || plan.aliases.contains(path)
}

/// Git sees a directory link as one file and refuses to inspect paths through it.
/// Keep old placements covered until they have been withdrawn.
fn paths<'a>(plan: &'a Plan, state: &'a State) -> impl Iterator<Item = &'a RelPath> {
    let is_linked = |path: &RelPath| !state.roots.is_empty() && path.above().any(|p| state.roots.contains_key(p));
    plan.entries
        .keys()
        .chain(state.placed.keys())
        .chain(plan.roots.keys())
        .chain(&plan.aliases)
        .chain(state.roots.keys())
        .filter(move |path| !plan.left.contains(*path) && !plan.parked_path(path) && !is_linked(path))
}

/// A dry run leaves the current exclude block in place. Account for the proposed links and exceptions.
pub fn unignored(git: &Git, project: &Project, plan: &Plan, state: &State) -> Result<BTreeSet<RelPath>> {
    let mut shown = check(git, project, plan, state, &mut Faults::new())?;
    shown.retain(|path| !is_root(plan, state, path));
    shown.extend(plan.protected.iter().cloned());
    Ok(shown)
}

fn check(git: &Git, project: &Project, plan: &Plan, state: &State, faults: &mut Faults) -> Result<BTreeSet<RelPath>> {
    let hidden: BTreeSet<_> = paths(plan, state)
        .filter(|path| {
            !plan.replaces.contains(*path)
                && (!state.replaced().contains(*path) || plan.protected.contains(*path) || is_root(plan, state, path))
        })
        .cloned()
        .collect();
    let [ignored, unknown] = ignored(git, &project.repo(), &hidden.iter().collect::<Vec<_>>())?;
    for path in unknown.iter().filter(|path| is_root(plan, state, path) || plan.protected.contains(*path)) {
        let reason = "Git cannot check this path. Choose a path outside links and submodules";
        faults.insert(path.clone(), reason.to_owned());
    }
    Ok(&(&hidden - &ignored) - &unknown)
}

/// Those of the paths that git ignores in a working folder, and those for which it cannot say, such as in a submodule or
/// beyond a link. One of the latter ends git's answer for all, and the paths are then asked in halves.
pub fn ignored(git: &Git, repo: &Repo, paths: &[&RelPath]) -> Result<[BTreeSet<RelPath>; 2]> {
    if paths.is_empty() {
        return Ok([BTreeSet::new(), BTreeSet::new()]);
    }
    // With `./` git takes any name for what it is. `:` at its beginning would have a meaning otherwise.
    let input: Vec<_> = paths.iter().map(|path| format!("./{path}")).collect();
    let output = git.try_with(repo, &["check-ignore", "-z", "--stdin"], input.join("\0").as_bytes())?;
    // 1 says that none is ignored. More is an error.
    if matches!(output.status.code(), Some(0 | 1)) {
        let printed = String::from_utf8(output.stdout)?;
        let paths = printed.split('\0').filter_map(|path| RelPath::parse(path.strip_prefix("./")?).ok());
        return Ok([paths.collect(), BTreeSet::new()]);
    }
    if let [path] = paths {
        return Ok([BTreeSet::new(), BTreeSet::from([(*path).clone()])]);
    }
    let (first, second) = paths.split_at(paths.len() / 2);
    let ([a, b], [c, d]) = (ignored(git, repo, first)?, ignored(git, repo, second)?);
    Ok([&a | &c, &b | &d])
}

/// Whether any worktree has lines in a file of `.git/info`.
struct InUse {
    before: bool,
    now: bool,
}

/// Replaces this worktree's lines in a shared file of `.git/info`.
fn write_block(git: &Git, project: &Project, name: &str, block: Vec<String>) -> Result<InUse> {
    let file = project.common_dir.join("info").join(name);
    let old = read_or_empty(&file)?;
    let own = project.git_dir.strip_prefix(&project.common_dir).unwrap_or(Path::new("")).to_string_lossy();
    let mut lines = Vec::new();
    let mut blocks = BTreeMap::<_, Vec<String>>::new();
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
    let now = !blocks.is_empty();
    let exceptions = blocks.len() > 1 && blocks.values().flatten().any(|line| line.starts_with('!'));
    if exceptions {
        check_shared(&blocks, project.ignore_case(git)?)?;
    }
    let mut exact = Vec::new();
    let mut protected = Vec::new();
    for (id, block) in blocks {
        if exceptions {
            let (paths, mut rules): (Vec<_>, Vec<_>) = block.into_iter().partition(|line| {
                line.strip_prefix('/').is_some_and(|text| matches!(Pattern::parse(text), Ok(Pattern::Path(_))))
            });
            if let Some(start) = rules.iter().position(|line| line == PROTECTED) {
                append_block(&mut protected, id, rules.split_off(start));
            }
            append_block(&mut lines, id, rules);
            append_block(&mut exact, id, paths);
        } else {
            append_block(&mut lines, id, block);
        }
    }
    lines.extend(exact);
    lines.extend(protected);
    lines.push(String::new());
    let new = lines.join("\n");
    if new != old {
        write_text(&file, &new)?;
    }
    Ok(InUse { before: old.contains(START), now })
}

/// A worktree must not hide another's protected name, including a file not yet discovered by folay.
fn check_shared(blocks: &BTreeMap<&str, Vec<String>>, ignore_case: bool) -> Result<()> {
    let parse = |text: &str| {
        if ignore_case { Pattern::parse(&text.to_ascii_lowercase()) } else { Pattern::parse(text) }
    };
    for block in blocks.values() {
        let rules = block.iter().filter_map(|s| s.strip_prefix(PROTECTED)?.strip_prefix(' '));
        let files = block.iter().skip_while(|s| *s != PROTECTED).filter_map(|s| s.strip_prefix("!/"));
        let visible = rules.chain(files).map(parse).collect::<Result<Vec<_>>>()?;
        if visible.is_empty() {
            continue;
        }
        let own: HashSet<_> = block.iter().collect();
        for line in blocks.values().flatten().filter(|line| !own.contains(line)) {
            let Some(text) = line.strip_prefix('/') else { continue };
            let hidden = parse(text)?;
            if visible.iter().any(|pattern| conflicts(&hidden, pattern)) {
                bail!("{line}: worktrees share Git's exclude file. Choose the same protection in both worktrees");
            }
        }
    }
    Ok(())
}

fn conflicts(hidden: &Pattern, visible: &Pattern) -> bool {
    match (hidden, visible) {
        (Pattern::Path(h) | Pattern::Folder(h), Pattern::Path(v) | Pattern::Folder(v)) => {
            h == v || v.is_below(h) || visible.matches(h)
        }
        (_, Pattern::Path(v)) => hidden.matches(v) || v.folders().any(|folder| hidden.matches(&folder)),
        (Pattern::Path(h) | Pattern::Folder(h), Pattern::Glob { text, .. }) => {
            visible.matches(h) || may_overlap(&format!("{h}/**"), text)
        }
        (Pattern::Glob { text, .. }, Pattern::Folder(v)) => hidden.matches(v) || may_overlap(text, &format!("{v}/**")),
        (Pattern::Glob { text: a, .. }, Pattern::Glob { text: b, .. }) => may_overlap(a, b),
    }
}

/// Reject ambiguous overlaps. Distinct literal prefixes, suffixes or depths can prove two globs disjoint.
fn may_overlap(a: &str, b: &str) -> bool {
    fn bounds(pattern: &str) -> (&str, &str, usize) {
        let prefix = pattern.split(['*', '?', '[', '\\']).next().unwrap_or_default();
        let suffix = pattern.rsplit(['*', '?', ']', '\\']).next().unwrap_or_default();
        let depth = if pattern.contains("**") { prefix } else { pattern };
        (prefix, suffix, depth.matches('/').count())
    }
    let (pa, sa, da) = bounds(a);
    let (pb, sb, db) = bounds(b);
    (pa.starts_with(pb) || pb.starts_with(pa))
        && (sa.ends_with(sb) || sb.ends_with(sa))
        && (a.contains("**") || da >= db)
        && (b.contains("**") || db >= da)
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
const PROTECTED: &str = "# folay protected";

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
        (Side::Clean, None) if held_back(git, project, &state, &path)? => {
            bail!(
                "{path} belongs to an overlay. To commit it to the project anyway: \
             git -c filter.folay.required=false add -- {path}"
            )
        }
        _ => input,
    };
    Ok(std::io::stdout().write_all(&output)?)
}

/// A protected pattern also covers an untracked file created since the last folay command.
/// Files tracked on this branch still belong to the project, even before folay runs again.
fn held_back(git: &Git, project: &Project, state: &State, path: &RelPath) -> Result<bool> {
    let ignore_case = project.ignore_case(git)?;
    let contains = |paths: &BTreeSet<RelPath>, name: &RelPath| {
        paths.contains(name) || ignore_case && paths.iter().any(|p| p.as_str().eq_ignore_ascii_case(name.as_str()))
    };
    if contains(&state.sparse, path) {
        bail!("{path}: private working file. Run folay pull to finish switching branches");
    }
    let mut protected = contains(&state.protected, path);
    if !protected {
        let folded = ignore_case.then(|| path.folded());
        let path = folded.as_ref().unwrap_or(path);
        for (text, active) in state.protected_rules.iter().rev() {
            let pattern = if ignore_case { Pattern::parse(&text.to_ascii_lowercase())? } else { Pattern::parse(text)? };
            if pattern.matches(path) || !active && matches!(pattern, Pattern::Path(p) if path.is_below(&p)) {
                protected = *active;
                break;
            }
        }
    }
    if protected {
        let spec = if ignore_case { format!(":(top,literal,icase){path}") } else { path.pathspec() };
        return Ok(!project.tracked_paths(git, ignore_case, &[&spec])?.contains_key(path));
    }
    Ok(contains(&state.unignored, path) || path.folders().any(|folder| contains(&state.unignored, &folder)))
}

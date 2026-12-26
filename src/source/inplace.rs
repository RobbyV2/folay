use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};

use super::history::{
    AsideTarget, ConflictRules, Entries, History, Kind, Origin, PullMode, PullOutcome, Pushed, UpstreamFork,
};
use super::{Edits, Source};
use crate::config::{Conflict, read_or_empty, write_text};
use crate::files::{Content, EscapingLink};
use crate::git::{self, Git, Repo};
use crate::path::RelPath;
use crate::state::Edited;

/// A git repository in `.git/folay` whose working folder is the project. The files exist once, in the project.
///
/// The layer's version of a path is the committed one. Edits stay with folay until a push commits them. Git is told
/// only about the paths this layer supplies. Whatever else is in its commits, and every other file of the project, is
/// none of its business.
pub struct Inplace {
    history: History,
    origin: Origin,
    /// The mode and the object of every committed path in `HEAD`.
    committed: OnceLock<Entries>,
    /// Batch-loaded blobs for `HEAD`, populated lazily on the first `read()`.
    blobs: OnceLock<BTreeMap<RelPath, Content>>,
}

impl Inplace {
    /// `repo` has the project as its working folder.
    pub fn new(
        git: Arc<Git>,
        repo: Repo,
        origin: Origin,
        upstream_fork: Option<UpstreamFork>,
        aside: AsideTarget,
    ) -> Self {
        Self {
            history: History::new(git, repo, None, Kind::Inplace, upstream_fork, aside),
            origin,
            committed: OnceLock::new(),
            blobs: OnceLock::new(),
        }
    }

    fn committed(&self) -> Result<&Entries> {
        if let Some(committed) = self.committed.get() {
            return Ok(committed);
        }
        let entries = if self.history.is_born()? { self.history.entries(Some("HEAD"))? } else { Entries::new() };
        Ok(self.committed.get_or_init(|| entries))
    }

    /// Puts the edits into the index from what folay saved. The project folder is not read: a file that is missing
    /// there was not removed from the layer.
    fn stage(&self, edits: &Edits) -> Result<()> {
        let mut removals = String::new();
        let mut updates = String::new();
        let mut hidden = BTreeSet::new();
        for (path, edited) in edits {
            let (mode, bytes): (&str, Cow<'_, [u8]>) = match edited {
                Edited::Gone => {
                    let _ = write!(removals, "0 0000000000000000000000000000000000000000\t{path}\0");
                    continue;
                }
                Edited::Changed(Content::Link(target)) => {
                    ("120000", Cow::Owned(target.to_string_lossy().replace('\\', "/").into_bytes()))
                }
                Edited::Changed(Content::File { bytes, executable, .. }) => {
                    let executable = if cfg!(unix) {
                        *executable
                    } else {
                        self.committed()?.get(path).is_some_and(|(mode, _)| mode == "100755")
                    };
                    (if executable { "100755" } else { "100644" }, Cow::Borrowed(bytes.as_slice()))
                }
            };
            if !self.supplied(path) {
                hidden.insert(path.clone());
            }
            let args = ["hash-object", "-w", "--stdin", "--no-filters"];
            let object = git::text(&self.history.git.run_with(&self.history.repo, &args, &bytes)?)?;
            let _ = write!(updates, "{mode} {object}\t{path}\0");
        }
        removals.push_str(&updates);
        if !removals.is_empty() {
            self.history.git.run_with(
                &self.history.repo,
                &["update-index", "-z", "--index-info"],
                removals.as_bytes(),
            )?;
            // --index-info replaces the whole entry, including skip-worktree. A push retry may
            // autostash immediately, before the next session can restore the mask.
            self.history.mask(&hidden)?;
        }
        Ok(())
    }

    fn create(&self, git_dir: &Path) -> Result<()> {
        eprintln!("Fetching {}", self.origin.address);
        let part = git_dir.with_extension("part");
        if part.exists() {
            fs::remove_dir_all(&part)?;
        }
        let path = part.to_str().context("the project's path is not text")?;
        self.history.git.run(&Repo::at(&self.history.repo.work_tree), &["init", "-q", "--bare", path])?;
        let repo = Repo { git_dir: Some(part.clone()), ..self.history.repo.clone() };
        let history =
            History::new(self.history.git.clone(), repo, None, Kind::Inplace, None, self.history.aside.clone());
        history.run(&["config", "core.bare", "false"])?;
        history.run(&["config", "status.showUntrackedFiles", "no"])?;
        // The other paths have files here, those of others. Git before 2.36 does not mind, later ones have to be told.
        history.run(&["config", "sparse.expectFilesOutsideOfPatterns", "true"])?;
        ensure_raw_attributes(&part, &history)?;
        history.set_patterns("")?;
        write_text(&part.join("info/exclude"), "/*\n")?;
        history.follow(&self.origin)?;
        if history.is_born()? {
            history.run(&["read-tree", "HEAD"])?;
        }
        fs::rename(&part, git_dir).with_context(|| format!("cannot create {}", git_dir.display()))
    }
}

impl Source for Inplace {
    fn prepare(&self) -> Result<()> {
        let git_dir = self.history.repo.git_dir.as_deref().context("a repository in place has its own git folder")?;
        if self.origin.is_kept_in(&self.history, git_dir)? {
            ensure_raw_attributes(git_dir, &self.history)
        } else {
            self.create(git_dir)
        }
    }

    fn files(&self) -> Result<BTreeSet<RelPath>> {
        Ok(self.committed()?.keys().cloned().collect())
    }

    fn read(&self, path: &RelPath) -> Result<Option<Content>> {
        let committed = self.committed()?;
        if !committed.contains_key(path) {
            if path.folders().any(|dir| committed.contains_key(&dir)) {
                return Err(anyhow::Error::new(EscapingLink("the parent is not a folder in the layer")));
            }
            return Ok(None);
        }
        let blobs = match self.blobs.get() {
            Some(blobs) => blobs,
            None => {
                let contents = self.history.blobs(committed)?;
                self.blobs.get_or_init(|| contents)
            }
        };
        let content = blobs.get(path).context("missing blob in batch")?;
        if let Content::Link(target) = content
            && !self.history.safe_link(path, target, committed, blobs)
        {
            return Err(anyhow::Error::new(EscapingLink("symlink points outside the project or into .git")));
        }
        Ok(Some(content.clone()))
    }

    fn supply(&self, paths: &BTreeSet<RelPath>) -> Result<()> {
        // Keep any committed escaping symlink masked so git never checks it out or mistakes a user's regular file for
        // a typechange of the refused symlink.
        let committed = self.committed()?;
        let safe: BTreeSet<RelPath> = paths
            .iter()
            .filter(|path| {
                if path.folders().any(|dir| committed.contains_key(&dir)) {
                    false
                } else if committed.get(*path).is_some_and(|(mode, _)| mode == "120000") {
                    !matches!(self.read(path), Err(err) if err.downcast_ref::<EscapingLink>().is_some())
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        self.history.supply(safe)
    }

    fn supplied(&self, path: &RelPath) -> bool {
        self.history.supplied(path)
    }

    fn pull(
        &self,
        edits: &Edits,
        conflict: Conflict,
        path_conflicts: &BTreeMap<RelPath, Conflict>,
        mode: PullMode,
    ) -> Result<PullOutcome> {
        let committed = self.committed()?;
        let is_new = |path: &RelPath| self.supplied(path) && !committed.contains_key(path);
        let new = edits.iter().filter(|(path, edited)| *edited != Edited::Gone && is_new(path));
        let rules = ConflictRules { default: conflict, per_path: path_conflicts };
        self.history.pull(&new.map(|(path, _)| path.clone()).collect(), rules, mode)
    }

    fn push(
        &self,
        edits: &Edits,
        message: Option<&str>,
        trailers: &[String],
        conflict: Conflict,
        path_conflicts: &BTreeMap<RelPath, Conflict>,
        mode: PullMode,
    ) -> Result<Pushed> {
        let rules = ConflictRules { default: conflict, per_path: path_conflicts };
        self.history.push(!edits.is_empty(), message, trailers, rules, mode, &|| self.stage(edits))
    }

    fn history(&self) -> Option<&History> {
        Some(&self.history)
    }
}

const RAW_ATTRIBUTES: &str = "* -text -eol -filter -ident -working-tree-encoding\n";

/// Disables git line-ending conversion and filters so the project's `.gitattributes` and global `core.autocrlf`
/// never alter layer bytes during merge or checkout.
fn ensure_raw_attributes(git_dir: &Path, history: &History) -> Result<()> {
    let attrs = git_dir.join("info/attributes");
    if !attrs.is_file() || read_or_empty(&attrs)? != RAW_ATTRIBUTES {
        write_text(&attrs, RAW_ATTRIBUTES)?;
    }
    for (key, value) in [("core.autocrlf", "false"), ("core.safecrlf", "false"), ("core.eol", "lf")] {
        if history.ask(&["config", "--local", "--get", key])?.as_deref() != Some(value) {
            history.run(&["config", key, value])?;
        }
    }
    Ok(())
}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};

use super::folder::Folder;
use super::history::{AsideTarget, ConflictRules, History, Kind, Origin, PullMode, PullOutcome, Pushed, UpstreamFork};
use super::{Edits, Source};
use crate::config::Conflict;
use crate::files::Content;
use crate::git::{Git, Repo};
use crate::path::{Pattern, RelPath};
use crate::state::Edited;

/// A git checkout next to the project: a clone folay keeps in `.git/folay`, or one the user has.
pub struct Tree {
    history: History,
    folder: Folder,
    origin: Option<Origin>,
}

impl Tree {
    /// `origin` is `None` for a checkout the user has.
    pub fn new(
        git: Arc<Git>,
        repo: Repo,
        dir: Option<RelPath>,
        origin: Option<Origin>,
        upstream_fork: Option<UpstreamFork>,
        aside: AsideTarget,
    ) -> Self {
        let folder = Folder::new(repo.work_tree.clone(), dir.as_ref());
        let kind = if origin.is_some() { Kind::Own } else { Kind::Checkout };
        Self { history: History::new(git, repo, dir, kind, upstream_fork, aside), folder, origin }
    }

    /// Clones into a folder beside the final one, so that a clone is there completely or not at all.
    fn clone_from(&self, origin: &Origin, to: &Path) -> Result<()> {
        eprintln!("Cloning {}", origin.address);
        let part = to.with_extension("part");
        if part.exists() {
            fs::remove_dir_all(&part)?;
        }
        fs::create_dir_all(&part)?;
        let repo = Repo { work_tree: part.clone(), ..self.history.repo.clone() };
        let history = History::new(
            self.history.git.clone(),
            repo,
            self.history.dir.clone(),
            Kind::Own,
            None,
            self.history.aside.clone(),
        );
        history.run(&["init", "-q"])?;
        history.follow(origin)?;
        self.check_out(&history)?;
        fs::rename(&part, to).with_context(|| format!("cannot create {}", to.display()))
    }

    /// Has the layer's folder, and nothing else, in the working folder.
    fn check_out(&self, history: &History) -> Result<()> {
        let wanted = self.history.dir.clone().map_or("/*".to_owned(), |dir| Pattern::Folder(dir).git_line()) + "\n";
        if history.set_patterns(&wanted)? && history.is_born()? {
            history.run(&["read-tree", "-m", "-u", "HEAD"])?;
        }
        Ok(())
    }
}

impl Source for Tree {
    fn prepare(&self) -> Result<()> {
        let Some(origin) = &self.origin else { return Ok(()) };
        let clone = &self.history.repo.work_tree;
        if origin.is_kept_in(&self.history, clone)? {
            return self.check_out(&self.history);
        }
        self.clone_from(origin, clone)
    }

    fn files(&self) -> Result<BTreeSet<RelPath>> {
        let known = self.history.paths(&["ls-files", "-z", "-c", "-o", "--exclude-standard"])?;
        let gone = self.history.paths(&["ls-files", "-z", "-d"])?;
        Ok(&known - &gone)
    }

    fn read(&self, path: &RelPath) -> Result<Option<Content>> {
        self.folder.read(path)
    }

    fn root(&self) -> Option<&Path> {
        self.folder.root()
    }

    fn take(&self, edits: &Edits) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        self.folder.take(edits)?;
        // An ignore rule of the user or of the repository could hide them from git otherwise.
        let changed = edits.iter().filter(|(_, edited)| *edited != Edited::Gone).map(|(path, _)| path.clone());
        self.history.make_known(&changed.collect())
    }

    fn pull(
        &self,
        _: &Edits,
        conflict: Conflict,
        path_conflicts: &BTreeMap<RelPath, Conflict>,
        mode: PullMode,
    ) -> Result<PullOutcome> {
        let rules = ConflictRules { default: conflict, per_path: path_conflicts };
        self.history.pull(&self.history.new_paths()?, rules, mode)
    }

    fn push(
        &self,
        _: &Edits,
        message: Option<&str>,
        trailers: &[String],
        conflict: Conflict,
        path_conflicts: &BTreeMap<RelPath, Conflict>,
        mode: PullMode,
    ) -> Result<Pushed> {
        let stage = || self.history.run(&["add", "-A", "--", &self.history.scope()]).map(drop);
        let rules = ConflictRules { default: conflict, per_path: path_conflicts };
        self.history.push(false, message, trailers, rules, mode, &stage)
    }

    fn history(&self) -> Option<&History> {
        Some(&self.history)
    }
}

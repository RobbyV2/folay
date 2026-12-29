use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use anyhow::Result;

use super::folder::Folder;
use super::history::{AsideTarget, History, Kind, Origin, Pushed, UpstreamFork};
use super::{Edits, Failed, Source};
use crate::config::{self, RemoteKey};
use crate::files::{Content, Hash};
use crate::git::{Git, Repo};
use crate::path::{Pattern, RelPath};
use crate::state::Edited;

/// A git checkout next to the project: a clone folay keeps in `.git/folay`, or one the user has.
pub struct Tree {
    history: History,
    folder: Folder,
    origin: Option<Origin>,
    /// The links in the index, where git writes them as text files.
    links: OnceLock<BTreeMap<RelPath, Content>>,
}

impl Tree {
    /// `origin` is `None` for a checkout the user has.
    pub fn new(
        git: Arc<Git>,
        repo: Repo,
        dir: Option<RelPath>,
        origin: Option<Origin>,
        upstream_fork: Option<UpstreamFork>,
        remotes: BTreeMap<RemoteKey, config::Remote>,
        aside: AsideTarget,
    ) -> Self {
        let folder = Folder::new(repo.work_tree.clone(), dir.as_ref());
        let kind = if origin.is_some() { Kind::Own } else { Kind::Checkout };
        Self {
            history: History::new(git, repo, dir, kind, upstream_fork, remotes, aside),
            folder,
            origin,
            links: OnceLock::new(),
        }
    }

    /// What edits are filed under. A rebase leaves the branch only for as long as it takes.
    pub fn branch(&self) -> Result<String> {
        let branch = match self.history.ask(&["symbolic-ref", "-q", "HEAD"])? {
            Some(branch) => Some(branch),
            None => self.history.rebased_branch()?,
        };
        branch.map_or_else(|| crate::git::text(&self.history.run(&["rev-parse", "--verify", "HEAD"])?), Ok)
    }

    fn links(&self) -> Result<&BTreeMap<RelPath, Content>> {
        if let Some(links) = self.links.get() {
            return Ok(links);
        }
        let entries = if self.history.lacks_links()? { self.history.entries(None)? } else { BTreeMap::new() };
        let links = self.history.blobs(entries.iter().filter(|(_, (mode, _))| mode == "120000"))?;
        Ok(self.links.get_or_init(|| links))
    }

    /// Has the layer's folder, and nothing else, in the working folder. Git marks what is not there in its index, which it
    /// writes last.
    fn check_out(&self, history: &History) -> Result<()> {
        let wanted = self.history.dir.clone().map_or("/*".to_owned(), |dir| Pattern::Folder(dir).git_line()) + "\n";
        if (history.set_patterns(&wanted)? || !history.masked()?.is_empty()) && history.is_born()? {
            history.load_missing("HEAD")?;
            history.run(&["read-tree", "-m", "-u", "HEAD"])?;
        }
        Ok(())
    }
}

impl Source for Tree {
    fn prepare(&self, to: Option<&Path>) -> Result<()> {
        let Some(origin) = &self.origin else { return Ok(()) };
        let clone = to.unwrap_or(&self.history.repo.work_tree);
        if origin.is_kept_in(&self.history, clone)? {
            return self.check_out(&self.history);
        }
        origin.clone_to(clone, &self.history, |history| self.check_out(history))
    }

    fn files(&self) -> Result<BTreeSet<RelPath>> {
        self.history.files()
    }

    fn read(&self, path: &RelPath) -> Result<Option<Content>> {
        let there = self.folder.read(path)?;
        match (self.links()?.get(path), &there) {
            (Some(link @ Content::Link(target)), Some(Content::File { bytes, .. }))
                if *bytes == target.as_os_str().as_encoded_bytes() =>
            {
                self.folder.checked(path, Some(link.clone()))
            }
            _ => Ok(there),
        }
    }

    fn has_stand_in(&self, path: &RelPath) -> Result<bool> {
        Ok(self.links()?.contains_key(path))
    }

    fn root(&self) -> Option<&Path> {
        self.folder.root()
    }

    fn take(&self, edits: &Edits, seen: &[Option<Hash>]) -> Result<Failed> {
        if edits.is_empty() {
            return Ok(Failed::new());
        }
        let failed = self.folder.put(edits, seen, |files, path, new, seen| {
            files.swap(path, new, || Ok(self.read(path)?.as_ref().map(Content::hash).as_ref() == seen))
        })?;
        // An ignore rule of the user or of the repository could hide them from git otherwise.
        let changed = edits.iter().filter(|(path, edited)| *edited != Edited::Gone && !failed.contains_key(path));
        self.history.make_known(&changed.map(|(path, _)| path.clone()).collect())?;
        Ok(failed)
    }

    fn push(
        &self,
        _: &Edits,
        message: Option<&str>,
        trailers: &[String],
        chosen: &mut Option<BTreeSet<RelPath>>,
    ) -> Result<Pushed> {
        self.history.push(false, message, trailers, chosen, &|index, only| self.history.stage(index, only))
    }

    fn stage(&self, _: &Edits, chosen: Option<&BTreeSet<RelPath>>) -> Result<()> {
        self.history.stage(&self.history.repo, chosen)
    }

    fn history(&self) -> Option<&History> {
        Some(&self.history)
    }
}

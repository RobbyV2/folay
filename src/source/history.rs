use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, bail, ensure};

use crate::config::{Conflict, LayerName, read_or_empty, write_text};
use crate::files::{Content, Files, Hop, resolves_inside_with};
use crate::git::{self, Git, Repo};
use crate::path::{Pattern, RelPath};
use crate::project;

/// An upstream repository that a fork layer merges on `pull`.
#[derive(Clone)]
pub struct UpstreamFork {
    pub address: String,
    pub at: Option<String>,
    pub dir: Option<RelPath>,
}

/// Where `conflict = "theirs"` writes displaced user edits, and the project root for display.
#[derive(Clone)]
pub struct AsideTarget {
    pub own: PathBuf,
    pub root: PathBuf,
    pub layer: String,
}

/// Default conflict policy for a layer together with per-path overrides.
#[derive(Clone, Copy)]
pub struct ConflictRules<'a> {
    pub default: Conflict,
    pub per_path: &'a BTreeMap<RelPath, Conflict>,
}

impl ConflictRules<'_> {
    fn for_path(self, path: &RelPath) -> Conflict {
        self.per_path.get(path).copied().unwrap_or(self.default)
    }

    fn has_disagreeing(self) -> bool {
        self.per_path.values().any(|rule| *rule != self.default)
    }

    fn partition(self, clashes: &BTreeSet<RelPath>) -> (BTreeSet<RelPath>, BTreeSet<RelPath>, BTreeSet<RelPath>) {
        let (mut mine, mut theirs, mut unresolved) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for path in clashes {
            match self.for_path(path) {
                Conflict::Mine => {
                    mine.insert(path.clone());
                }
                Conflict::Theirs => {
                    theirs.insert(path.clone());
                }
                Conflict::Merge | Conflict::Rebase => {
                    unresolved.insert(path.clone());
                }
            }
        }
        (mine, theirs, unresolved)
    }
}

/// Mode and object id by layer-relative path, from the index or a tree.
pub(super) type Entries = BTreeMap<RelPath, (String, String)>;

/// A git repository that holds a layer, and the folder in it that is the layer.
pub struct History {
    pub git: Arc<Git>,
    pub repo: Repo,
    pub dir: Option<RelPath>,
    pub kind: Kind,
    pub upstream_fork: Option<UpstreamFork>,
    pub trailers: OnceLock<BTreeMap<(RelPath, LayerName), String>>,
    pub aside: AsideTarget,
    discarded: Mutex<BTreeMap<RelPath, Content>>,
    /// Includes new files which have no index entry to carry a skip-worktree flag yet.
    supplied: Mutex<BTreeSet<RelPath>>,
}

/// How much of the repository is folay's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A clone folay made. Its index holds what the user staged for the next push.
    Own,
    /// The same, with the project folder as its working folder. Files it does not know are the project's.
    Inplace,
    /// A checkout the user works in. Only the layer's folder is touched.
    Checkout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullMode {
    Manual,
    /// Undoes clashes instead of leaving conflict markers in the working tree.
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullOutcome {
    Clean,
    /// An automatic pull hit clashes and aborted them; `status` reports these paths.
    AutoClashed(BTreeSet<RelPath>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pushed {
    Nothing,
    Sent,
    /// Committed, and there is no remote to send it to.
    Kept,
    /// An automatic push hit clashes during update and aborted them; `status` reports these paths.
    AutoClashed(BTreeSet<RelPath>),
}

/// Exclusive lock on a layer's git repository, shared across projects using the same checkout.
pub struct HistoryLock {
    _file: Option<File>,
    pub path: PathBuf,
}

/// What a repository of folay follows: an address, and a branch, tag or commit there.
pub struct Origin {
    pub address: String,
    pub at: Option<String>,
}

impl Origin {
    /// Whether `data` holds the repository that `wanted` describes. One that was made for something else is removed,
    /// unless it has work that is nowhere else.
    pub fn is_kept_in(&self, wanted: &History, data: &Path) -> Result<bool> {
        if !data.exists() {
            return Ok(false);
        }
        let (git_dir, kind) =
            if data.join(".git").exists() { (None, Kind::Own) } else { (Some(data.to_owned()), Kind::Inplace) };
        let repo = Repo { work_tree: data.to_owned(), git_dir, ..wanted.repo.clone() };
        let there = History::new(wanted.git.clone(), repo, None, kind, None, wanted.aside.clone());
        let is = |key: &str, value: &str| {
            Ok::<_, anyhow::Error>(there.ask(&["config", "--get", key])? == Some(value.to_owned()))
        };
        let at = self.at.as_deref().unwrap_or_default();
        if kind == wanted.kind && is("folay.address", &self.address)? && is("folay.at", at)? {
            return Ok(true);
        }
        ensure!(
            !there.has_unsent()?,
            "its source changed, and its old repository has edits that are not pushed. Change it back and push them, or \
             delete {}",
            data.display()
        );
        fs::remove_dir_all(data)?;
        Ok(false)
    }
}

/// The remote branch the current branch goes with.
struct Upstream {
    remote: String,
    branch: String,
}

impl Upstream {
    /// Git's local copy of the remote branch.
    fn tracking(&self) -> String {
        format!("refs/remotes/{}/{}", self.remote, self.branch)
    }
}

impl History {
    pub fn new(
        git: Arc<Git>,
        repo: Repo,
        dir: Option<RelPath>,
        kind: Kind,
        upstream_fork: Option<UpstreamFork>,
        aside: AsideTarget,
    ) -> Self {
        Self {
            git,
            repo,
            dir,
            kind,
            upstream_fork,
            trailers: OnceLock::new(),
            aside,
            discarded: Mutex::new(BTreeMap::new()),
            supplied: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn take_discarded(&self) -> BTreeMap<RelPath, Content> {
        std::mem::take(&mut *self.discarded.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    pub fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.git.run(&self.repo, args)
    }

    pub fn ask(&self, args: &[&str]) -> Result<Option<String>> {
        self.git.ask(&self.repo, args)
    }

    /// The layer's folder. A layer in place has none of its own.
    pub fn folder(&self) -> Option<PathBuf> {
        let root = &self.repo.work_tree;
        (self.kind != Kind::Inplace).then(|| self.dir.as_ref().map_or(root.clone(), |dir| dir.join_to(root)))
    }

    /// Only clones made by folay can be removed with their layer.
    pub fn owned_path(&self) -> Option<&Path> {
        match self.kind {
            Kind::Own => Some(&self.repo.work_tree),
            Kind::Inplace => self.repo.git_dir.as_deref(),
            Kind::Checkout => None,
        }
    }

    /// The commit `HEAD` points to, if the repository has any commits.
    pub fn head_commit(&self) -> Result<Option<String>> {
        self.commit_of("HEAD")
    }

    pub(super) fn entries(&self, tree: Option<&str>) -> Result<Entries> {
        let scope = self.scope();
        let output = match tree {
            Some(tree) => self.run(&["ls-tree", "-r", "-z", "--end-of-options", tree, "--", &scope])?,
            None => self.run(&["ls-files", "-s", "-z", "--", &scope])?,
        };
        let mut entries = Entries::new();
        for line in output.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok()) {
            let Some((facts, raw)) = line.split_once('\t') else { continue };
            let path = match &self.dir {
                Some(dir) => raw.strip_prefix(dir.as_str()).and_then(|rest| rest.strip_prefix('/')),
                None => Some(raw),
            };
            let Some(Ok(path)) = path.map(RelPath::parse) else { continue };
            let mut facts = facts.split(' ');
            let (Some(mode), Some(second), Some(third)) = (facts.next(), facts.next(), facts.next()) else { continue };
            let object = match (second, third) {
                ("blob", oid) | (oid, "0") if mode != "160000" => oid,
                _ => continue,
            };
            entries.insert(path, (mode.to_owned(), object.to_owned()));
        }
        Ok(entries)
    }

    /// The output of `cat-file --batch` follows input order. Each blob may contain arbitrary bytes.
    pub(super) fn blobs<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a RelPath, &'a (String, String))>,
    ) -> Result<BTreeMap<RelPath, Content>> {
        let mut order = Vec::new();
        let mut input = String::new();
        for (path, (mode, object)) in entries {
            order.push((path, mode));
            input.push_str(object);
            input.push('\n');
        }
        let mut result = BTreeMap::new();
        if order.is_empty() {
            return Ok(result);
        }
        let output = self.git.run_with(&self.repo, &["cat-file", "--batch"], input.as_bytes())?;
        let mut cursor = output.as_slice();
        for (path, mode) in order {
            let nl = cursor.iter().position(|b| *b == b'\n').context("malformed git cat-file --batch header")?;
            let (header, rest) = cursor.split_at(nl);
            let header = std::str::from_utf8(header)?;
            let size = header
                .rsplit_once(' ')
                .and_then(|(_, s)| s.parse::<usize>().ok())
                .with_context(|| format!("missing blob size in {header:?}"))?;
            let body = rest.strip_prefix(b"\n").context("missing header delimiter")?;
            let (bytes, rest) = body.split_at_checked(size).context("truncated git cat-file --batch blob")?;
            cursor = rest.strip_prefix(b"\n").context("missing blob delimiter")?;
            let content = if mode == "120000" {
                Content::Link(std::str::from_utf8(bytes)?.into())
            } else {
                Content::File { bytes: bytes.to_owned(), executable: cfg!(unix) && mode == "100755", private: false }
            };
            result.insert(path.clone(), content);
        }
        Ok(result)
    }

    pub fn read_tree_at(&self, commit: &str, paths: &[RelPath]) -> Result<BTreeMap<RelPath, Content>> {
        let wanted: BTreeSet<_> = paths.iter().collect();
        self.blobs(self.entries(Some(commit))?.iter().filter(|(path, _)| wanted.contains(path)))
    }

    /// A link may point at another link that is present in git but does not exist on disk yet.
    pub(super) fn safe_link(
        &self,
        path: &RelPath,
        target: &Path,
        entries: &Entries,
        blobs: &BTreeMap<RelPath, Content>,
    ) -> bool {
        let root = self.folder().unwrap_or_else(|| self.repo.work_tree.clone());
        resolves_inside_with(&root, path, target, &|rel| match blobs.get(rel) {
            Some(Content::Link(target)) => Hop::Link(target.clone()),
            _ if entries.contains_key(rel) => Hop::File,
            _ => Hop::Disk,
        })
    }

    fn escaping_links(&self, entries: &Entries) -> Result<BTreeSet<RelPath>> {
        let links = self.blobs(entries.iter().filter(|(_, (mode, _))| mode == "120000"))?;
        Ok(links
            .iter()
            .filter_map(|(path, content)| match content {
                Content::Link(target) if !self.safe_link(path, target, entries, &links) => Some(path.clone()),
                _ => None,
            })
            .collect())
    }

    /// Finds the latest `Folay-Base: <path> <lower> <ref>` trailer across commits, cached per layer.
    pub fn override_base_trailer(&self, path: &RelPath, lower: &LayerName) -> Result<Option<String>> {
        let map = if let Some(cached) = self.trailers.get() {
            cached
        } else {
            let mut parsed = BTreeMap::new();
            if self.is_born()?
                && let Some(body) =
                    self.ask(&["log", "--grep", "Folay-Base: ", "-F", "--format=%B", "--", &self.scope()])?
            {
                for line in body.lines() {
                    if let Some(rest) = line.strip_prefix("Folay-Base: ") {
                        let rest = rest.trim_end();
                        let split = match rest.split_once(" hash:") {
                            Some((before, hash_val)) => {
                                before.rsplit_once(' ').map(|(p, l)| (p, l, format!("hash:{hash_val}")))
                            }
                            None => {
                                let mut parts = rest.rsplitn(3, ' ');
                                match (parts.next(), parts.next(), parts.next()) {
                                    (Some(reference), Some(lower_str), Some(path_str)) => {
                                        Some((path_str, lower_str, reference.to_owned()))
                                    }
                                    _ => None,
                                }
                            }
                        };
                        if let Some((path_str, lower_str, reference)) = split
                            && let (Ok(p), Ok(l)) = (RelPath::parse(path_str), LayerName::parse(lower_str))
                        {
                            parsed.entry((p, l)).or_insert(reference);
                        }
                    }
                }
            }
            self.trailers.get_or_init(|| parsed)
        };
        Ok(map.get(&(path.clone(), lower.clone())).cloned())
    }

    fn default_branch(&self, remote: &str) -> Result<Option<String>> {
        let default = self.ask(&["ls-remote", "--symref", remote, "HEAD"])?.unwrap_or_default();
        Ok(default
            .lines()
            .find_map(|line| line.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"))
            .map(str::to_owned))
    }

    /// The commit a revision names.
    fn commit_of(&self, revision: &str) -> Result<Option<String>> {
        self.ask(&["rev-parse", "-q", "--verify", &format!("{revision}^{{commit}}")])
    }

    /// Makes a new repository follow its origin. A branch that does not exist yet comes into being with the first push.
    /// Nothing is checked out.
    pub fn follow(&self, origin: &Origin) -> Result<()> {
        self.run(&["config", "--", "folay.address", &origin.address])?;
        self.run(&["config", "--", "folay.at", origin.at.as_deref().unwrap_or_default()])?;
        if self.kind != Kind::Checkout {
            self.run(&["config", "core.autocrlf", "false"])?;
            self.run(&["config", "core.safecrlf", "false"])?;
        }
        self.run(&["remote", "add", "--", "origin", &origin.address])?;
        // Only use partial clone when `dir` narrows the checkout; otherwise a full fetch avoids N lazy blob fetches.
        if self.dir.is_some() && is_gits_own(&origin.address) {
            // Git after 2.27 does all of this by itself. Files left out are fetched later, which takes protocol 2.
            for (key, value) in [
                ("core.repositoryFormatVersion", "1"),
                ("extensions.partialClone", "origin"),
                ("protocol.version", "2"),
            ] {
                self.run(&["config", key, value])?;
            }
            self.run(&["fetch", "-q", "--filter=blob:none", "--tags", "origin"])?;
        } else {
            self.run(&["fetch", "-q", "--tags", "origin"])?;
        }
        let default = self.default_branch("origin")?;
        let branch = origin.at.as_deref().or(default.as_deref()).unwrap_or("main");
        let remote = self.commit_of(&format!("refs/remotes/origin/{branch}"))?;
        if remote.is_none()
            && let Some(commit) = self.commit_of(branch)?
        {
            self.run(&["update-ref", "--no-deref", "HEAD", &commit])?;
            return Ok(());
        }
        self.run(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?;
        self.run(&["config", &format!("branch.{branch}.remote"), "origin"])?;
        self.run(&["config", &format!("branch.{branch}.merge"), &format!("refs/heads/{branch}")])?;
        if let Some(commit) = remote {
            self.run(&["update-ref", "HEAD", &commit])?;
        }
        Ok(())
    }

    /// Whether there is a commit.
    pub fn is_born(&self) -> Result<bool> {
        Ok(self.commit_of("HEAD")?.is_some())
    }

    fn data(&self, name: &str) -> Result<PathBuf> {
        let path = git::text(&self.run(&["rev-parse", "--git-path", name])?)?;
        Ok(self.repo.work_tree.join(path))
    }

    /// Limits the working folder to what matches the patterns. Git leaves everything else alone, there and in later
    /// versions. Returns whether they were others before.
    pub fn set_patterns(&self, patterns: &str) -> Result<bool> {
        let file = self.data("info/sparse-checkout")?;
        if file.is_file() && read_or_empty(&file)? == patterns {
            return Ok(false);
        }
        self.run(&["config", "core.sparseCheckout", "true"])?;
        self.run(&["config", "core.sparseCheckoutCone", "false"])?;
        write_text(&file, patterns)?;
        Ok(true)
    }

    fn upstream(&self) -> Result<Option<Upstream>> {
        let Some(branch) = self.ask(&["symbolic-ref", "--short", "-q", "HEAD"])? else { return Ok(None) };
        let get = |key: &str| self.ask(&["config", "--get", &format!("branch.{branch}.{key}")]);
        Ok(match (get("remote")?, get("merge")?) {
            (Some(remote), Some(merge)) => {
                Some(Upstream { remote, branch: merge.trim_start_matches("refs/heads/").to_owned() })
            }
            _ => None,
        })
    }

    /// The argument that limits a git command to the layer.
    pub fn scope(&self) -> String {
        match &self.dir {
            Some(dir) => Pattern::Folder(dir.clone()).pathspec(),
            None => ":/".to_owned(),
        }
    }

    /// The layer's paths among those a command prints.
    pub fn paths(&self, args: &[&str]) -> Result<BTreeSet<RelPath>> {
        let scope = self.scope();
        let paths = self.git.paths(&self.repo, &[args, &["--", &scope]].concat())?;
        let inside = |path: RelPath| match &self.dir {
            Some(dir) => RelPath::parse(path.as_str().strip_prefix(dir.as_str())?.strip_prefix('/')?).ok(),
            None => Some(path),
        };
        Ok(paths.into_iter().filter_map(inside).collect())
    }

    /// Files in the layer's folder that are in no commit and that nobody staged.
    pub fn new_paths(&self) -> Result<BTreeSet<RelPath>> {
        if self.kind == Kind::Inplace {
            return Ok(BTreeSet::new());
        }
        let untracked = self.paths(&["ls-files", "-z", "-o", "--exclude-standard"])?;
        Ok(&untracked | &self.paths(&["diff", "--name-only", "--diff-filter=A", "-z"])?)
    }

    /// Tells git about files, without staging what is in them.
    pub fn make_known(&self, paths: &BTreeSet<RelPath>) -> Result<()> {
        self.with_paths(&["add", "-f", "-N"], &(paths - &self.paths(&["ls-files", "-z"])?))
    }

    fn staged(&self) -> Result<BTreeSet<RelPath>> {
        self.paths(&["diff", "--cached", "--name-only", "--no-renames", "-z"])
    }

    /// Paths with changes that are in no commit. In place these are only the staged ones, as folay keeps the others.
    fn uncommitted(&self) -> Result<BTreeSet<RelPath>> {
        let mut paths = self.staged()?;
        if self.kind != Kind::Inplace {
            paths.append(&mut self.paths(&["diff", "--name-only", "--no-renames", "-z"])?);
            paths.append(&mut self.new_paths()?);
        }
        Ok(paths)
    }

    /// Paths whose latest version the remote does not have.
    pub fn waiting(&self) -> Result<BTreeSet<RelPath>> {
        let mut paths = self.uncommitted()?;
        if let Some(upstream) = self.upstream()?
            && self.is_born()?
        {
            let tracking = upstream.tracking();
            paths.append(&mut if self.commit_of(&tracking)?.is_some() {
                self.paths(&["diff", "--name-only", "--no-renames", "-z", &format!("{tracking}...HEAD")])?
            } else {
                self.paths(&["ls-tree", "-r", "--name-only", "-z", "HEAD"])?
            });
        }
        Ok(paths)
    }

    /// Paths the remote has, or the last commit if there is no remote.
    pub fn published(&self) -> Result<BTreeSet<RelPath>> {
        let commit = self.upstream()?.map_or("HEAD".to_owned(), |upstream| upstream.tracking());
        match self.commit_of(&commit)? {
            Some(commit) => self.paths(&["ls-tree", "-r", "--name-only", "-z", &commit]),
            None => Ok(BTreeSet::new()),
        }
    }

    /// Whether there are edits, stashes or commits, on any branch or detached HEAD, that no remote has.
    pub fn has_unsent(&self) -> Result<bool> {
        let head = self.commit_of("HEAD")?;
        let pinned = head.is_some()
            && self.ask(&["symbolic-ref", "-q", "HEAD"])?.is_none()
            && self
                .ask(&["config", "--get", "folay.at"])?
                .as_deref()
                .is_some_and(|at| !at.is_empty() && self.commit_of(at).ok().flatten() == head);
        let commits: &[&str] = if head.is_some() && !pinned {
            &["rev-list", "-n", "1", "--branches", "HEAD", "--not", "--remotes"]
        } else {
            &["rev-list", "-n", "1", "--branches", "--not", "--remotes"]
        };
        // Removing an owned checkout also removes paths outside the active subfolder.
        let dirty = if self.kind == Kind::Own {
            !self.run(&["status", "--porcelain", "-z", "--ignored"])?.is_empty()
        } else {
            !self.uncommitted()?.is_empty()
        };
        Ok(dirty || self.stash()?.is_some() || !self.run(commits)?.is_empty())
    }

    /// The latest stash.
    fn stash(&self) -> Result<Option<String>> {
        self.commit_of("refs/stash")
    }

    pub(super) fn supplied(&self, path: &RelPath) -> bool {
        self.supplied.lock().is_ok_and(|paths| paths.contains(path))
    }

    /// Git replaces the outermost directory link. Remembering its children would follow the link.
    pub fn worktree_roots(&self, paths: BTreeSet<RelPath>) -> BTreeSet<RelPath> {
        paths
            .into_iter()
            .map(|path| {
                let link = path.folders().find(|dir| dir.join_to(&self.repo.work_tree).is_symlink());
                link.unwrap_or(path)
            })
            .collect()
    }

    pub(super) fn supply(&self, paths: BTreeSet<RelPath>) -> Result<()> {
        self.set_patterns(&paths.iter().map(|path| path.git_line() + "\n").collect::<String>())?;
        // Git cannot mark a path that is in a clash.
        let known = &self.paths(&["ls-files", "-z"])? - &self.clashes()?;
        let before = self.masked()?;
        let hidden = &known - &paths;
        self.mask(&(&hidden - &before))?;
        self.update_index("--no-skip-worktree", &(&before & &paths))?;
        *self.supplied.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = paths;
        Ok(())
    }

    /// `update-index` takes plain paths, not pathspecs.
    fn update_index(&self, flag: &str, paths: &BTreeSet<RelPath>) -> Result<()> {
        if !paths.is_empty() {
            let input: String = paths.iter().flat_map(|path| [path.as_str(), "\0"]).collect();
            self.git.run_with(&self.repo, &["update-index", flag, "-z", "--stdin"], input.as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn mask(&self, paths: &BTreeSet<RelPath>) -> Result<()> {
        self.update_index("--skip-worktree", paths)
    }

    /// Paths of the layer whose files here are not its own.
    pub fn masked(&self) -> Result<BTreeSet<RelPath>> {
        let printed = self.run(&["ls-files", "-t", "-z"])?;
        let lines = printed.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok());
        Ok(lines.filter_map(|line| RelPath::parse(line.strip_prefix("S ")?).ok()).collect())
    }

    /// Paths that git could not merge and that are not marked as resolved with `git add`.
    pub fn clashes(&self) -> Result<BTreeSet<RelPath>> {
        self.paths(&["diff", "--name-only", "--diff-filter=U", "-z"])
    }

    fn ensure_no_clash(&self) -> Result<()> {
        let clashes = self.clashes()?;
        let then = if self.in_rebase()? { ", and then: folay git rebase --continue" } else { "" };
        ensure!(
            clashes.is_empty(),
            "{} changed on both sides. Edit what git left in it, then mark it with: folay git add <path>{then}",
            listed(&clashes)
        );
        Ok(())
    }

    /// Whether a git rebase is currently active (git can leave a stale `REBASE_HEAD` after `rebase --continue`).
    fn in_rebase(&self) -> Result<bool> {
        Ok(self.data("rebase-merge")?.is_dir() || self.data("rebase-apply")?.is_dir())
    }

    /// Whether a merge or rebase is currently in progress.
    pub fn in_merge_or_rebase(&self) -> Result<bool> {
        Ok(self.commit_of("MERGE_HEAD")?.is_some() || self.in_rebase()?)
    }

    /// Several projects can use one checkout, and one folay at a time works in it.
    pub fn lock(&self) -> Result<HistoryLock> {
        let common = self.ask(&["rev-parse", "--git-common-dir"])?.context("the layer's repository is gone")?;
        let common_dir = self.repo.work_tree.join(common);
        let canonical_dir = fs::canonicalize(&common_dir).unwrap_or(common_dir);
        let lock_path = crate::files::strip_verbatim(&canonical_dir).join("folay.lock");
        if std::env::var_os(project::LOCKED_REPOS_ENV).is_some_and(|val| {
            std::env::split_paths(&val).any(|p| {
                p == lock_path || fs::canonicalize(&p).is_ok_and(|c| crate::files::strip_verbatim(&c) == lock_path)
            })
        }) {
            return Ok(HistoryLock { _file: None, path: lock_path });
        }
        let file = project::lock(&lock_path)?;
        Ok(HistoryLock { _file: Some(file), path: lock_path })
    }

    pub fn incoming(&self) -> Result<BTreeSet<RelPath>> {
        let upstream = self.upstream()?;
        if upstream.is_none() && self.upstream_fork.is_none() {
            return Ok(BTreeSet::new());
        }
        // Fetch into disposable Git data. The original working directory keeps relative remote URLs
        // meaningful, and alternates let Git negotiate from the local HEAD without copying its history.
        let temp = tempfile::tempdir()?;
        let bare = Repo::at(temp.path());
        self.git.run(&bare, &["init", "--bare", "-q"])?;
        let objects = self.data("objects")?;
        fs::write(temp.path().join("objects/info/alternates"), format!("{}\n", objects.display()))?;
        let shallow = self.data("shallow")?;
        if shallow.is_file() {
            fs::copy(shallow, temp.path().join("shallow"))?;
        }
        let mut repo = Repo { git_dir: Some(temp.path().to_owned()), ..self.repo.clone() };
        repo.config.insert("core.hooksPath".to_owned(), temp.path().join("no-hooks").display().to_string());
        repo.config.insert("fetch.recurseSubmodules".to_owned(), "false".to_owned());
        for name in ["config", "config.worktree"] {
            let file = self.data(name)?;
            if file.is_file() {
                self.git.run(&repo, &["config", "--local", "--add", "include.path", &file.display().to_string()])?;
            }
        }
        if let Some(head) = self.head_commit()? {
            self.git.run(&repo, &["update-ref", "--no-deref", "HEAD", &head])?;
        }
        let preview = Self::new(
            self.git.clone(),
            repo,
            self.dir.clone(),
            self.kind,
            self.upstream_fork.clone(),
            self.aside.clone(),
        );
        preview.incoming_from(upstream)
    }

    fn incoming_from(&self, upstream: Option<Upstream>) -> Result<BTreeSet<RelPath>> {
        let mut paths = BTreeSet::new();
        if let Some(upstream) = upstream {
            self.run(&["fetch", "-q", &upstream.remote])?;
            let tracking = upstream.tracking();
            if self.commit_of(&tracking)?.is_some() {
                if self.is_born()? {
                    paths.extend(self.paths(&[
                        "diff",
                        "--name-only",
                        "--no-renames",
                        "-z",
                        &format!("HEAD...{tracking}"),
                    ])?);
                } else {
                    paths.extend(self.paths(&["ls-tree", "-r", "--name-only", "-z", &tracking])?);
                }
            }
        }
        if let Some(fork) = &self.upstream_fork {
            let fetch_args: Vec<&str> = match fork.at.as_deref() {
                Some(at) => vec!["fetch", "-q", "--", &fork.address, at],
                None => vec!["fetch", "-q", "--", &fork.address],
            };
            let output = self.git.try_run(&self.repo, &fetch_args)?;
            if !output.status.success() {
                let err = String::from_utf8_lossy(&output.stderr);
                ensure!(err.contains("couldn't find remote ref"), "git {}: {}", fetch_args.join(" "), err.trim());
                return Ok(paths);
            }
            if let Some(up_commit) = self.commit_of("FETCH_HEAD")? {
                let tree = |rev: &str, dir: Option<&RelPath>| {
                    let spec = dir.map_or_else(|| format!("{rev}^{{tree}}"), |dir| format!("{rev}:{dir}"));
                    self.ask(&["rev-parse", "-q", "--verify", &spec])
                };
                if let Some(up_tree) = tree(&up_commit, fork.dir.as_ref())? {
                    if self.is_born()? {
                        let merged = match &fork.dir {
                            None => self
                                .git
                                .try_run(&self.repo, &["merge-base", "--is-ancestor", &up_commit, "HEAD"])?
                                .status
                                .success(),
                            Some(up_dir) => {
                                let marker = format!("Folay-Upstream-Dir: {up_dir}");
                                self.ask(&["log", "-n", "1", "--grep", &marker, "-F", "--format=%T"])?
                                    .is_some_and(|tree| tree == up_tree)
                            }
                        };
                        if !merged {
                            if let Some(own_tree) = tree("HEAD", self.dir.as_ref())? {
                                paths.extend(self.git.paths(
                                    &self.repo,
                                    &["diff-tree", "-r", "--name-only", "--no-renames", "-z", &own_tree, &up_tree],
                                )?);
                            } else {
                                paths.extend(
                                    self.git.paths(&self.repo, &["ls-tree", "-r", "--name-only", "-z", &up_tree])?,
                                );
                            }
                        }
                    } else {
                        paths.extend(self.git.paths(&self.repo, &["ls-tree", "-r", "--name-only", "-z", &up_tree])?);
                    }
                }
            }
        }
        Ok(paths)
    }

    /// Fetches and merges. Edits that are in no commit stay in none. `new` are files that are in no commit either.
    pub fn pull(&self, new: &BTreeSet<RelPath>, rules: ConflictRules<'_>, mode: PullMode) -> Result<PullOutcome> {
        self.update(new, rules, mode)
    }

    fn save_aside(&self, path: &RelPath, content: &Content) -> Result<()> {
        let kept = crate::state::write_set_aside(&self.aside.own, &self.aside.layer, path, content)?;
        eprintln!(
            "{path}: your edit gave way and is kept in {}",
            kept.strip_prefix(&self.aside.root).unwrap_or(&kept).display()
        );
        if let Ok(mut guard) = self.discarded.lock() {
            guard.insert(path.clone(), content.clone());
        }
        Ok(())
    }

    fn abort_in_progress(&self, pre_head: Option<&str>, before_stash: Option<&str>) -> Result<()> {
        if self.commit_of("MERGE_HEAD")?.is_some() {
            self.run(&["merge", "--abort"])?;
        } else if self.in_rebase()? {
            self.run(&["rebase", "--abort"])?;
        } else {
            // Autostash pop clashed after HEAD already advanced; roll HEAD back and restore the stashed edits.
            if let Some(head) = pre_head {
                self.run(&["reset", "--hard", "-q", head])?;
            } else {
                let clashes = self.clashes()?;
                if !clashes.is_empty() {
                    self.with_paths(&["checkout", "-q", "--theirs"], &clashes)?;
                    self.with_paths(&["reset", "-q"], &clashes)?;
                }
            }
            if self.stash()?.as_deref() != before_stash {
                self.run(&["stash", "pop", "-q"])?;
            }
        }
        Ok(())
    }

    fn update(&self, new: &BTreeSet<RelPath>, rules: ConflictRules<'_>, mode: PullMode) -> Result<PullOutcome> {
        self.ensure_no_clash()?;
        if let Some(upstream) = self.upstream()? {
            self.run(&["fetch", "-q", &upstream.remote])?;
            let tracking = upstream.tracking();
            if self.commit_of(&tracking)?.is_some()
                && let clashed @ PullOutcome::AutoClashed(_) = self.merge_ref(&tracking, new, rules, mode, false)?
            {
                return Ok(clashed);
            }
        }
        if let Some(fork) = &self.upstream_fork {
            return self.pull_upstream_fork(fork, new, rules, mode);
        }
        Ok(PullOutcome::Clean)
    }

    fn pull_upstream_fork(
        &self,
        fork: &UpstreamFork,
        new: &BTreeSet<RelPath>,
        rules: ConflictRules<'_>,
        mode: PullMode,
    ) -> Result<PullOutcome> {
        const REMOTE: &str = "folay-upstream";
        if self.ask(&["remote", "get-url", REMOTE])?.as_deref() != Some(fork.address.as_str()) {
            let _ = self.git.try_run(&self.repo, &["remote", "remove", REMOTE]);
            self.run(&["remote", "add", "--", REMOTE, &fork.address])?;
        }
        self.run(&["fetch", "-q", "--tags", REMOTE])?;
        let default = self.default_branch(REMOTE)?;
        let branch = fork.at.as_deref().or(default.as_deref()).unwrap_or("main");
        let tracking = format!("refs/remotes/{REMOTE}/{branch}");
        let up_commit = match self.commit_of(&tracking)? {
            Some(commit) => Some(commit),
            None if fork.at.is_some() => self.commit_of(branch)?,
            None => None,
        };
        let Some(up_commit) = up_commit else { return Ok(PullOutcome::Clean) };
        let target = if let Some(up_dir) = &fork.dir {
            let tree_spec = format!("{up_commit}:{up_dir}");
            let Some(tree_oid) = self.ask(&["rev-parse", "-q", "--verify", &tree_spec])? else {
                return Ok(PullOutcome::Clean);
            };
            let synthetic = "refs/folay/upstream";
            let marker = format!("Folay-Upstream-Dir: {up_dir}");
            let from_log =
                self.ask(&["log", "-n", "1", "--grep", &marker, "-F", "--format=%H"])?.filter(|s| !s.is_empty());
            let prev = match from_log {
                Some(oid) => Some(oid),
                None => self.commit_of(synthetic)?,
            };
            let prev_tree = prev
                .as_deref()
                .and_then(|c| self.ask(&["rev-parse", "-q", "--verify", &format!("{c}^{{tree}}")]).ok().flatten());
            let commit_oid = match prev.as_deref() {
                Some(prev_oid) if prev_tree.as_deref() == Some(tree_oid.as_str()) => prev_oid.to_owned(),
                _ => {
                    // Copy author/committer metadata from `up_commit` so every machine builds the same commit OID.
                    let mut repo = self.repo.clone();
                    if let Some(meta) =
                        self.ask(&["show", "-s", "--format=%an%n%ae%n%at +0000%n%cn%n%ce%n%ct +0000", &up_commit])?
                    {
                        let lines: Vec<&str> = meta.lines().collect();
                        if let [an, ae, ad, cn, ce, cd] = lines.as_slice() {
                            repo.env.insert("GIT_AUTHOR_NAME".to_owned(), (*an).to_owned());
                            repo.env.insert("GIT_AUTHOR_EMAIL".to_owned(), (*ae).to_owned());
                            repo.env.insert("GIT_AUTHOR_DATE".to_owned(), (*ad).to_owned());
                            repo.env.insert("GIT_COMMITTER_NAME".to_owned(), (*cn).to_owned());
                            repo.env.insert("GIT_COMMITTER_EMAIL".to_owned(), (*ce).to_owned());
                            repo.env.insert("GIT_COMMITTER_DATE".to_owned(), (*cd).to_owned());
                        }
                    }
                    let msg = format!("Upstream snapshot\n\n{marker}");
                    let mut args = vec!["commit-tree", &tree_oid, "-m", &msg];
                    if let Some(parent) = prev.as_deref() {
                        args.extend(["-p", parent]);
                    }
                    git::text(&self.git.run(&repo, &args)?)?
                }
            };
            self.run(&["update-ref", synthetic, &commit_oid])?;
            commit_oid
        } else {
            up_commit
        };
        if !self.is_born()?
            && let Some(dir) = &self.dir
        {
            self.seed_unborn_dir(dir, &target, new)?;
            return Ok(PullOutcome::Clean);
        }
        if self.is_born()?
            && self.git.try_run(&self.repo, &["merge-base", "--is-ancestor", &target, "HEAD"])?.status.success()
        {
            return Ok(PullOutcome::Clean);
        }
        self.merge_ref(&target, new, rules, mode, true)
    }

    /// Seeds an unborn fork under `dir` via a temporary index so existing local edits under `dir` are preserved.
    fn seed_unborn_dir(&self, dir: &RelPath, target: &str, new: &BTreeSet<RelPath>) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut indexed = self.repo.clone();
        indexed.env.insert(
            "GIT_INDEX_FILE".to_owned(),
            tmp.path().join("index").to_str().context("temporary index path is not UTF-8")?.to_owned(),
        );
        self.git.run(&indexed, &["read-tree", &format!("--prefix={dir}/"), target])?;
        let tree = git::text(&self.git.run(&indexed, &["write-tree"])?)?;
        let oid = git::text(&self.run(&["commit-tree", &tree, "-p", target, "-m", "Merge upstream"])?)?;
        self.run(&["update-ref", "HEAD", &oid])?;
        self.run(&["read-tree", "HEAD"])?;
        let missing: Vec<RelPath> = self
            .git
            .paths(&self.repo, &["ls-tree", "-r", "--name-only", "-z", "HEAD"])?
            .into_iter()
            .filter(|path| path.join_to(&self.repo.work_tree).symlink_metadata().is_err())
            .collect();
        if !missing.is_empty() {
            let input: String = missing.iter().flat_map(|path| [path.as_str(), "\0"]).collect();
            self.git.run_with(&self.repo, &["checkout-index", "-z", "--stdin"], input.as_bytes())?;
        }
        if self.kind != Kind::Inplace {
            self.make_known(new)?;
        }
        Ok(())
    }

    /// Excludes in-place paths that collide with a real directory on disk OR are escaping symlinks in `target`, so
    /// `git merge` neither deletes a user's directory nor materializes an escaping symlink into the project folder.
    fn mask_colliding_dirs(&self, target: &str) -> Result<BTreeSet<RelPath>> {
        if self.kind != Kind::Inplace {
            return Ok(BTreeSet::new());
        }
        let target_entries = self.entries(Some(target))?;
        let known = self.paths(&["ls-files", "-z"])?;
        let mut colliding = self.escaping_links(&target_entries)?;
        colliding.extend(
            target_entries
                .keys()
                .chain(&known)
                .filter(|path| path.join_to(&self.repo.work_tree).symlink_metadata().is_ok_and(|meta| meta.is_dir()))
                .cloned(),
        );
        if colliding.is_empty() {
            return Ok(colliding);
        }
        // Git may remove children during a directory-to-file change even when the new file is masked.
        // Mask the children too and let hidden_changes preserve their contents across the merge.
        let mut paths = self.supplied.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        paths.retain(|path| !colliding.contains(path) && !path.folders().any(|dir| colliding.contains(&dir)));
        self.supply(paths)?;
        Ok(colliding)
    }

    /// Materializes missing promisor blobs inside `self.dir` for `target` (and `merge-base`) in one batched fetch
    /// before `git merge`, working around git's partial-clone bug where `merge --autostash` asks `upload-pack` for
    /// locally-created merged blobs.
    fn prefetch_scope(&self, target: &str) -> Result<()> {
        let Some(dir) = &self.dir else { return Ok(()) };
        if self.kind != Kind::Own {
            return Ok(());
        }
        let Some(promisor) = self.ask(&["config", "--get", "extensions.partialClone"])? else {
            return Ok(());
        };
        let mut revs = vec![target.to_owned()];
        if let Some(base) = self.ask(&["merge-base", "HEAD", target])? {
            revs.push(base);
        }
        let mut trees = Vec::new();
        for rev in revs {
            let spec = format!("{rev}:{dir}");
            if let Some(tree) = self.ask(&["rev-parse", "-q", "--verify", &spec])? {
                trees.push(tree);
            }
        }
        if trees.is_empty() {
            return Ok(());
        }
        let mut rev_list = vec!["rev-list", "--objects", "--missing=print"];
        for tree in &trees {
            rev_list.push(tree.as_str());
        }
        let output = self.git.try_run(&self.repo, &rev_list)?;
        if !output.status.success() {
            return Ok(());
        }
        let missing: Vec<&str> = std::str::from_utf8(&output.stdout)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix('?').and_then(|rest| rest.split_whitespace().next()))
            .collect();
        for chunk in missing.chunks(500) {
            let mut args =
                vec!["fetch", "-q", "--no-tags", "--no-write-fetch-head", "--recurse-submodules=no", promisor.as_str()];
            args.extend_from_slice(chunk);
            let _ = self.git.try_run(&self.repo, &args)?;
        }
        Ok(())
    }

    /// Restores a leftover `MERGE_AUTOSTASH` ref after an aborted/failed `git merge --autostash` so edits stay on disk.
    fn restore_leftover_autostash(&self) {
        if self.in_merge_or_rebase().unwrap_or(true) {
            return;
        }
        if let Ok(Some(oid)) = self.commit_of("MERGE_AUTOSTASH") {
            let _ = self.git.try_run(&self.repo, &["stash", "apply", "-q", &oid]);
            let _ = self.git.try_run(&self.repo, &["update-ref", "-d", "MERGE_AUTOSTASH"]);
        }
    }

    fn read_stage_entry(&self, path: &RelPath, stage: &str) -> Result<Option<(String, String)>> {
        let spec = self.full(path)?.pathspec();
        let output = self.run(&["ls-files", "-u", "-z", "--", &spec])?;
        for line in output.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok()) {
            if let Some((facts, _)) = line.split_once('\t')
                && let [mode, object, s] = facts.split(' ').collect::<Vec<_>>().as_slice()
                && *s == stage
            {
                return Ok(Some(((*mode).to_owned(), (*object).to_owned())));
            }
        }
        Ok(None)
    }

    fn read_stage(&self, path: &RelPath, stage: &str) -> Result<Option<Content>> {
        let Some((mode, object)) = self.read_stage_entry(path, stage)? else { return Ok(None) };
        let bytes = self.run(&["cat-file", "blob", &object])?;
        if mode == "120000" {
            return Ok(Some(Content::Link(String::from_utf8(bytes)?.into())));
        }
        Ok(Some(Content::File { bytes, executable: cfg!(unix) && mode == "100755", private: false }))
    }

    /// Git's ort strategy gives the regular file in a file/link conflict a temporary name.
    /// Restore its index stages at the original path so it cannot be committed as a new file.
    pub fn join_split_conflicts(&self) -> Result<()> {
        let clashes = self.clashes()?;
        let mut pairs = clashes
            .iter()
            .filter_map(|alias| {
                let original = alias.as_str().rmatch_indices('~').find_map(|(i, _)| {
                    let path = RelPath::parse(alias.as_str().get(..i)?).ok()?;
                    clashes.get(&path)
                })?;
                Some((original, alias))
            })
            .peekable();
        if pairs.peek().is_none() {
            return Ok(());
        }
        let other = if self.in_rebase()? {
            "REBASE_HEAD"
        } else if self.commit_of("MERGE_HEAD")?.is_some() {
            "MERGE_HEAD"
        } else {
            "refs/stash"
        };
        let ours = self.entries(Some("HEAD"))?;
        let theirs = self.entries(Some(other))?;
        let files = Files::open(&self.repo.work_tree)?;
        for (path, alias) in pairs {
            if ours.contains_key(alias) || theirs.contains_key(alias) {
                continue;
            }
            let (Some(left), Some(right)) = (ours.get(path), theirs.get(path)) else { continue };
            let (stage, file, link_stage, link) = match (left.0.as_str(), right.0.as_str()) {
                ("100644" | "100755", "120000") => ("2", left, "3", right),
                ("120000", "100644" | "100755") => ("3", right, "2", left),
                _ => continue,
            };
            // Neither a '~' in a name nor a particular branch label identifies Git's temporary file.
            if self.read_stage_entry(alias, stage)?.as_ref() != Some(file)
                || self.read_stage_entry(path, link_stage)?.as_ref() != Some(link)
            {
                continue;
            }
            let (original, extra) = (self.full(path)?, self.full(alias)?);
            ensure!(
                files.read(&extra)? == self.read_stage(alias, stage)?
                    && files.read(&original)? == self.read_stage(path, link_stage)?,
                "{alias} or {path} changed during the merge"
            );
            let (mode, oid) = file;
            let mut index = format!("0 {oid}\t{extra}\0");
            if let Some((base_mode, base_oid)) = self.read_stage_entry(alias, "1")? {
                let _ = write!(index, "{base_mode} {base_oid} 1\t{original}\0");
            }
            let _ = write!(index, "{mode} {oid} {stage}\t{original}\0");
            self.git.run_with(&self.repo, &["update-index", "-z", "--index-info"], index.as_bytes())?;
            self.run(&["checkout-index", "-f", &format!("--stage={stage}"), "--", original.as_str()])?;
            files.remove(&extra)?;
        }
        Ok(())
    }

    fn merge_ref(
        &self,
        target: &str,
        new: &BTreeSet<RelPath>,
        rules: ConflictRules<'_>,
        mode: PullMode,
        is_upstream_fork: bool,
    ) -> Result<PullOutcome> {
        self.prefetch_scope(target)?;
        let colliding = self.mask_colliding_dirs(target)?;
        let mut filtered;
        let new = if colliding.is_empty() {
            new
        } else {
            filtered = new.clone();
            filtered.retain(|path| self.supplied(path));
            &filtered
        };
        let files = Files::open(&self.repo.work_tree)?;
        let hidden = &self.hidden_changes(target, new)? - &colliding;
        let remembered = files.remember(self.worktree_roots(hidden))?;
        let pre_head = self.commit_of("HEAD")?;
        // Git sets edits aside while it merges, and only those of files it knows.
        self.with_paths(&["add", "-f"], new)?;
        let unrelated = is_upstream_fork && self.is_born()? && self.ask(&["merge-base", "HEAD", target])?.is_none();
        let subtree = is_upstream_fork.then(|| self.dir.as_ref().map(|d| format!("subtree={d}"))).flatten();
        let conflict = rules.default;
        let disagree = rules.has_disagreeing();
        // Never pass `-X theirs` to git merge: committed clashes must go through `resolve_merge_clashes` so
        // discarded user commits are saved into `.git/folay/set-aside/` as promised.
        let mut action: Vec<String> = match conflict {
            Conflict::Rebase if !is_upstream_fork => vec!["rebase", "-q", "--autostash"],
            Conflict::Mine if !disagree => vec!["merge", "-q", "--ff", "--no-edit", "--autostash", "-X", "ours"],
            Conflict::Merge | Conflict::Rebase | Conflict::Mine | Conflict::Theirs => {
                vec!["merge", "-q", "--ff", "--no-edit", "--autostash"]
            }
        }
        .into_iter()
        .map(str::to_owned)
        .collect();
        if unrelated {
            action.push("--allow-unrelated-histories".to_owned());
        }
        if let Some(opt) = subtree {
            action.push("-X".to_owned());
            action.push(opt);
        }
        action.push(target.to_owned());
        let action_refs: Vec<&str> = action.iter().map(String::as_str).collect();
        let before = self.stash()?;
        let output = self.git.try_run(&self.repo, &action_refs)?;
        let raw_clashes = self.clashes()?;
        let was_merged = raw_clashes.is_empty();
        if !was_merged {
            self.join_split_conflicts()?;
            if conflict != Conflict::Rebase {
                self.keep_changed()?;
            }
        }
        let mut clashes = self.clashes()?;
        let resolved = self
            .resolve_merge_clashes(&mut clashes, rules, mode)
            .and_then(|()| self.resolve_rebase_clashes(&mut clashes, rules, mode))
            .and_then(|()| self.resolve_autostash_clashes(&mut clashes, rules, mode, before.as_deref()));
        if let Err(err) = resolved {
            if mode == PullMode::Auto {
                let _ = self.abort_in_progress(pre_head.as_deref(), before.as_deref());
                let _ = self.take_discarded();
                let _ = files.put_back(remembered);
                let _ = self.with_paths(&["reset", "-q"], new);
                if self.kind != Kind::Inplace {
                    let _ = self.make_known(new);
                }
                if !clashes.is_empty() {
                    return Ok(PullOutcome::AutoClashed(clashes));
                }
            }
            return Err(err);
        }
        if !clashes.is_empty() && mode == PullMode::Auto {
            self.abort_in_progress(pre_head.as_deref(), before.as_deref())?;
            let _ = self.take_discarded();
            files.put_back(remembered)?;
            self.with_paths(&["reset", "-q"], new)?;
            if self.kind != Kind::Inplace {
                self.make_known(new)?;
            }
            return Ok(PullOutcome::AutoClashed(clashes));
        }
        files.put_back(remembered)?;
        if was_merged && !output.status.success() {
            if self.in_rebase().unwrap_or(false) {
                let _ = self.git.try_run(&self.repo, &["rebase", "--abort"]);
            } else {
                if self.commit_of("MERGE_HEAD").ok().flatten().is_some() {
                    let _ = self.git.try_run(&self.repo, &["merge", "--abort"]);
                }
                self.restore_leftover_autostash();
            }
            let _ = self.with_paths(&["reset", "-q"], new);
            if self.kind != Kind::Inplace {
                let _ = self.make_known(new);
            }
            bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        self.ensure_no_clash()?;
        self.with_paths(&["reset", "-q"], new)?;
        if self.kind != Kind::Inplace {
            self.make_known(new)?;
        }
        Ok(PullOutcome::Clean)
    }

    fn resolve_merge_clashes(
        &self,
        clashes: &mut BTreeSet<RelPath>,
        rules: ConflictRules<'_>,
        mode: PullMode,
    ) -> Result<()> {
        if clashes.is_empty() || self.commit_of("MERGE_HEAD")?.is_none() {
            return Ok(());
        }
        let (mine, theirs, unresolved) = rules.partition(clashes);
        if mode == PullMode::Auto && !unresolved.is_empty() {
            *clashes = unresolved;
            return Ok(());
        }
        if !mine.is_empty() {
            self.take_stage(&mine, "2", false)?;
        }
        if !theirs.is_empty() {
            for path in &theirs {
                if let Some(content) = self.read_stage(path, "2")? {
                    self.save_aside(path, &content)?;
                }
            }
            self.take_stage(&theirs, "3", false)?;
        }
        *clashes = self.clashes()?;
        if clashes.is_empty() && self.commit_of("MERGE_HEAD")?.is_some() {
            self.run(&["commit", "-q", "--no-edit"])?;
            *clashes = self.clashes()?;
        }
        Ok(())
    }

    /// Resolves per-path `mine`/`theirs` clashes during an active `git rebase`.
    /// During rebase, git's `--ours` / stage 2 is upstream and `--theirs` / stage 3 is our rebased commit.
    fn resolve_rebase_clashes(
        &self,
        clashes: &mut BTreeSet<RelPath>,
        rules: ConflictRules<'_>,
        mode: PullMode,
    ) -> Result<()> {
        while !clashes.is_empty() && self.in_rebase()? {
            let (mine, theirs, unresolved) = rules.partition(clashes);
            if mode == PullMode::Auto && !unresolved.is_empty() {
                *clashes = unresolved;
                return Ok(());
            }
            if mine.is_empty() && theirs.is_empty() {
                break;
            }
            if !mine.is_empty() {
                self.take_stage(&mine, "3", false)?;
            }
            if !theirs.is_empty() {
                for path in &theirs {
                    if let Some(content) = self.read_stage(path, "3")? {
                        self.save_aside(path, &content)?;
                    }
                }
                self.take_stage(&theirs, "2", false)?;
            }
            *clashes = self.clashes()?;
            if !clashes.is_empty() {
                break;
            }
            let mut repo = self.repo.clone();
            repo.env.insert("GIT_EDITOR".to_owned(), "true".to_owned());
            let output = self.git.try_run(&repo, &["rebase", "--continue"])?;
            *clashes = self.clashes()?;
            if !output.status.success() && clashes.is_empty() {
                bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
            }
        }
        Ok(())
    }

    /// Resolves clashed paths to `stage` via `update-index` (working cleanly even outside sparse-checkout on in-place
    /// layers), or removes them when that side deleted the file. When `unstage` is true (autostash), leaves index clean.
    fn take_stage(&self, paths: &BTreeSet<RelPath>, stage: &str, unstage: bool) -> Result<()> {
        let files = Files::open(&self.repo.work_tree)?;
        let mut to_reset = BTreeSet::new();
        for path in paths {
            let full = self.full(path)?;
            let hidden = self.kind == Kind::Inplace && !self.supplied(path);
            match self.read_stage_entry(path, stage)? {
                Some((mode, object)) => {
                    self.run(&["update-index", "--add", "--cacheinfo", &format!("{mode},{object},{full}")])?;
                    if hidden {
                        self.mask(&BTreeSet::from([full]))?;
                    } else {
                        self.run(&["checkout-index", "-f", "--", full.as_str()])?;
                    }
                }
                None => {
                    self.run(&["update-index", "--force-remove", "--", full.as_str()])?;
                    if !hidden {
                        files.remove(&full)?;
                    }
                }
            }
            if unstage {
                to_reset.insert(path.clone());
            }
        }
        if !to_reset.is_empty() {
            self.with_paths(&["reset", "-q"], &to_reset)?;
        }
        Ok(())
    }

    fn resolve_autostash_clashes(
        &self,
        clashes: &mut BTreeSet<RelPath>,
        rules: ConflictRules<'_>,
        mode: PullMode,
        before_stash: Option<&str>,
    ) -> Result<()> {
        if clashes.is_empty() || self.in_merge_or_rebase()? {
            return Ok(());
        }
        // The clash is with the edits that were set aside. To git they are the other side now.
        let (mine, theirs, unresolved) = rules.partition(clashes);
        if mode == PullMode::Auto && !unresolved.is_empty() {
            *clashes = unresolved;
            return Ok(());
        }
        if !mine.is_empty() {
            self.take_stage(&mine, "3", true)?;
        }
        if !theirs.is_empty() {
            for path in &theirs {
                if let Some(content) = self.read_stage(path, "3")? {
                    self.save_aside(path, &content)?;
                }
            }
            self.take_stage(&theirs, "2", true)?;
        }
        *clashes = self.clashes()?;
        if clashes.is_empty() && self.stash()?.as_deref() != before_stash {
            self.run(&["stash", "drop", "-q"])?;
        }
        Ok(())
    }

    /// A conflict in a hidden file would overwrite someone else's copy. Preview outside the project.
    fn clean_merge(&self, base: &str, other: &str) -> Result<bool> {
        if self.git.version >= (2, 38) {
            return Ok(self.git.try_run(&self.repo, &["merge-tree", "--write-tree", "HEAD", other])?.status.success());
        }
        let temp = tempfile::tempdir()?;
        let mut preview = self.repo.clone();
        preview.work_tree = temp.path().join("tree");
        fs::create_dir(&preview.work_tree)?;
        preview.config.insert("core.sparseCheckout".to_owned(), "false".to_owned());
        preview.env.insert(
            "GIT_INDEX_FILE".to_owned(),
            temp.path().join("index").to_str().context("temporary index path is not UTF-8")?.to_owned(),
        );
        self.git.run(&preview, &["read-tree", "--reset", "-u", "HEAD"])?;
        Ok(self.git.try_run(&preview, &["merge-recursive", base, "--", "HEAD", other])?.status.success())
    }

    /// Paths of the layer that either side changed and that are not supplied to the project, whose files there are
    /// others. Fails if one of them cannot be merged without looking at it, as git would mark the clash in that file.
    fn hidden_changes(&self, other: &str, new: &BTreeSet<RelPath>) -> Result<BTreeSet<RelPath>> {
        if self.kind != Kind::Inplace {
            return Ok(BTreeSet::new());
        }
        let within = |side: &str| self.paths(&["ls-tree", "-r", "--name-only", "-z", side]);
        let supplied = &(&self.paths(&["ls-files", "-z"])? - &self.masked()?) | new;
        let Some(base) = self.ask(&["merge-base", "HEAD", other])? else {
            return Ok(&within(other)? - &supplied);
        };
        let changed = |side: &str| self.paths(&["diff", "--name-only", "--no-renames", "-z", &base, side]);
        let other_changed = changed(other)?;
        let head_changed = changed("HEAD")?;
        let hidden_other = &other_changed - &supplied;
        let both = &(&(&hidden_other & &head_changed) & &within("HEAD")?) & &within(other)?;
        ensure!(
            both.is_empty() || self.clean_merge(&base, other)?,
            "{} changed on both sides, and the project has another file there now. Pull where it has not, for example \
             on another branch",
            listed(&both)
        );
        Ok(&(&other_changed | &head_changed) - &supplied)
    }

    /// Ends clashes between a change and a removal: the version that is left stays.
    fn keep_changed(&self) -> Result<()> {
        let printed = self.run(&["ls-files", "-u", "-z", "--", &self.scope()])?;
        let mut sides: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
        for line in printed.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok()) {
            if let Some((facts, path)) = line.split_once('\t')
                && let [mode, object, stage] = facts.split(' ').collect::<Vec<_>>().as_slice()
                && *stage != "1"
            {
                sides.entry(path).or_default().push((mode, object));
            }
        }
        let mut hidden = BTreeSet::new();
        for (path, versions) in sides {
            if let [(mode, object)] = versions.as_slice() {
                self.run(&["update-index", "--add", "--cacheinfo", &format!("{mode},{object},{path}")])?;
                if self.kind != Kind::Inplace {
                    self.run(&["checkout-index", "-f", "--", path])?;
                } else if let Ok(path) = RelPath::parse(path)
                    && !self.supplied(&path)
                {
                    hidden.insert(path);
                }
            }
        }
        self.mask(&hidden)?;
        if self.commit_of("MERGE_HEAD")?.is_some() && self.clashes()?.is_empty() {
            self.run(&["commit", "-q", "--no-edit"])?;
        }
        Ok(())
    }

    /// Commits what is staged or, if nothing is, what `stage` stages, and sends it. If the remote has newer commits,
    /// they are merged first.
    pub fn push(
        &self,
        edited: bool,
        message: Option<&str>,
        trailers: &[String],
        rules: ConflictRules<'_>,
        mode: PullMode,
        stage: &dyn Fn() -> Result<()>,
    ) -> Result<Pushed> {
        if self.ask(&["symbolic-ref", "-q", "HEAD"])?.is_none() {
            ensure!(
                !edited && self.uncommitted()?.is_empty(),
                "it is at {}, which is no branch, and edits cannot be sent there",
                self.ask(&["describe", "--tags", "--always"])?.unwrap_or_default()
            );
            return Ok(Pushed::Nothing);
        }
        self.ensure_no_clash()?;
        self.commit(message, trailers, stage)?;
        if !self.is_born()? {
            return Ok(Pushed::Nothing);
        }
        let Some(upstream) = self.upstream()? else { return Ok(Pushed::Kept) };
        let ahead = format!("{}..HEAD", upstream.tracking());
        // Commits that do not concern the layer are not folay's to send, though they go along with those that do.
        if self.ask(&["rev-list", "--count", &ahead, "--", &self.scope()])?.as_deref() == Some("0") {
            return Ok(Pushed::Nothing);
        }
        if !self.send(&upstream)? {
            if let PullOutcome::AutoClashed(clashes) = self.update(&self.new_paths()?, rules, mode)? {
                return Ok(Pushed::AutoClashed(clashes));
            }
            ensure!(self.send(&upstream)?, "others keep pushing to it, try again");
        }
        Ok(Pushed::Sent)
    }

    /// Returns false if the remote has commits that are missing here.
    fn send(&self, upstream: &Upstream) -> Result<bool> {
        // Merges and commits made with `folay git` may have bypassed automatic staging.
        let entries = self.entries(Some("HEAD"))?;
        let mut refused = self.escaping_links(&entries)?;
        if !refused.is_empty()
            && let Some(base) = self.commit_of(&upstream.tracking())?
        {
            let previous = self.entries(Some(&base))?;
            refused.retain(|path| entries.get(path) != previous.get(path));
        }
        ensure!(refused.is_empty(), "{}: symlink points outside the layer or into .git", listed(&refused));
        let target = format!("HEAD:refs/heads/{}", upstream.branch);
        let output = self.git.try_run(&self.repo, &["push", "--porcelain", &upstream.remote, &target])?;
        let behind = String::from_utf8_lossy(&output.stdout).lines().any(|line| line.contains("[rejected]"));
        ensure!(output.status.success() || behind, "{}", String::from_utf8_lossy(&output.stderr).trim());
        Ok(!behind)
    }

    fn commit(&self, message: Option<&str>, trailers: &[String], stage: &dyn Fn() -> Result<()>) -> Result<()> {
        if self.kind == Kind::Checkout {
            let changed = self.uncommitted()?;
            if !changed.is_empty() {
                self.make_known(&self.new_paths()?)?;
                let message = with_trailers(message.map_or_else(|| describe(&changed), str::to_owned), trailers);
                self.run(&["commit", "-q", "--only", "-m", &message, "--", &self.scope()])?;
            }
            return Ok(());
        }
        let auto_staged = self.staged()?.is_empty();
        let new_before = if auto_staged && self.kind != Kind::Inplace { self.new_paths()? } else { BTreeSet::new() };
        if auto_staged {
            stage()?;
        }
        let staged = self.staged()?;
        if !staged.is_empty() || self.commit_of("MERGE_HEAD")?.is_some() {
            let commit = || {
                let refused = &self.escaping_links(&self.entries(None)?)? & &staged;
                ensure!(
                    refused.is_empty(),
                    "{}: staged symlink points outside the layer or into .git",
                    listed(&refused)
                );
                let message = with_trailers(message.map_or_else(|| describe(&staged), str::to_owned), trailers);
                self.run(&["commit", "-q", "-m", &message])
            };
            if let Err(err) = commit() {
                // Undo auto-staging if commit fails (for example signing) so the next push stages fresh edits.
                if auto_staged {
                    if self.is_born()? {
                        let _ = self.run(&["reset", "-q", "HEAD"]);
                    } else {
                        let _ = self.run(&["rm", "-r", "-q", "--cached", "--", &self.scope()]);
                    }
                    if !new_before.is_empty() {
                        let _ = self.make_known(&new_before);
                    }
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Runs a command on some of the layer's paths, and nothing if there are none.
    fn with_paths(&self, args: &[&str], paths: &BTreeSet<RelPath>) -> Result<()> {
        self.git.run_on(&self.repo, args, &paths.iter().map(|path| self.full(path)).collect::<Result<Vec<_>>>()?)
    }

    fn full(&self, path: &RelPath) -> Result<RelPath> {
        match &self.dir {
            Some(dir) => RelPath::parse(&format!("{dir}/{path}")),
            None => Ok(path.clone()),
        }
    }
}

/// Whether git reaches an address by itself. The programs that others go through can refuse a repository with files
/// left out.
fn is_gits_own(address: &str) -> bool {
    match address.split_once("://") {
        Some((scheme, _)) => matches!(scheme, "file" | "git" | "http" | "https" | "ssh"),
        None => !address.contains("::"),
    }
}

fn with_trailers(mut message: String, trailers: &[String]) -> String {
    if !trailers.is_empty() {
        message.push_str("\n\n");
        message.push_str(&trailers.join("\n"));
    }
    message
}

/// The default message of a commit.
fn describe(paths: &BTreeSet<RelPath>) -> String {
    if paths.is_empty() { "Merge".to_owned() } else { format!("Update {}", listed(paths)) }
}

/// `A, B and 3 more`
fn listed(paths: &BTreeSet<RelPath>) -> String {
    let names: Vec<_> = paths.iter().map(RelPath::as_str).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first, second] => format!("{first} and {second}"),
        [first, second, rest @ ..] => format!("{first}, {second} and {} more", rest.len()),
    }
}

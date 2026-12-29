use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use walkdir::WalkDir;

use crate::config::{Conflict, LayerName, read_or_empty, write_text};
use crate::files::{Content, Files, Hash, Hop, is_beginning, resolves_inside_with};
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

impl UpstreamFork {
    /// Several projects can fetch different upstreams into one shared checkout.
    fn refs(&self) -> String {
        format!("refs/folay/forks/{}", blake3::hash(self.address.as_bytes()))
    }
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
}

/// Settles clashes between commits by the rules.
struct Judge<'a> {
    rules: ConflictRules<'a>,
    /// Which stage of git has the version of this device. A rebase takes its commits for the other side.
    mine: usize,
    given_up: Vec<(RelPath, Content)>,
}

/// Whom a commit comes from: the layer's own remote, or the one it is a fork of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Remote {
    Own,
    Upstream,
}

impl Remote {
    pub const ALL: [Self; 2] = [Self::Own, Self::Upstream];
}

/// Puts edits into an index, those of some paths or all.
type Fill<'a> = dyn Fn(&Repo, Option<&BTreeSet<RelPath>>) -> Result<()> + 'a;

/// Mode and object id by layer-relative path, from the index or a tree.
pub(super) type Entries = BTreeMap<RelPath, Entry>;

/// A git repository that holds a layer, and the folder in it that is the layer.
pub struct History {
    pub git: Arc<Git>,
    pub repo: Repo,
    pub dir: Option<RelPath>,
    pub kind: Kind,
    pub upstream_fork: Option<UpstreamFork>,
    pub trailers: OnceLock<BTreeMap<(RelPath, LayerName), String>>,
    pub aside: AsideTarget,
    facts: OnceLock<Facts>,
    /// Includes new files which have no index entry to carry a skip-worktree flag yet.
    supplied: Mutex<BTreeSet<RelPath>>,
}

/// What stays the same about a repository while folay works in it.
struct Facts {
    git_dir: PathBuf,
    common_dir: PathBuf,
    /// The branch `HEAD` is on.
    branch: Option<String>,
    config: BTreeMap<String, String>,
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
    /// Leaves no clash behind for somebody to find, neither in a file nor in git.
    Auto,
}

/// A move of the branch to a commit, decided for the one that it was at. Without that the branch has none yet.
pub struct Step {
    pub from: Option<String>,
    pub to: String,
}

/// A merge or rebase that the user has to finish.
pub struct Unsettled {
    /// The commit that comes in, for a rebase with the commits on top of it that went well.
    onto: String,
    /// The first commit of a rebase that did not go well.
    stopped_at: Option<String>,
    joined: Joined,
}

/// Mode and object id of a file.
type Entry = (String, String);

/// A path with the number and the entry of one of its versions in a merge.
type Stage = (RelPath, usize, Entry);

/// The merge of two commits, computed without touching a file.
#[derive(Default)]
struct Joined {
    /// At the open paths it has nothing, or something of git's making.
    tree: String,
    /// Paths of the repository that clashed and about which a rule decided.
    decided: BTreeSet<RelPath>,
    open: BTreeSet<RelPath>,
}

/// What the user has to do about a merge or rebase. It lasts as long as that is in progress.
#[derive(Debug)]
pub struct Waits(String);

impl std::fmt::Display for Waits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Waits {}

/// How a commit of others can come in.
pub enum Way {
    /// By moving the branch on.
    Ahead(Step),
    /// By a merge or rebase of git in the files, where nothing else may be changed.
    InFiles(Unsettled),
    /// Not without a decision about these paths of the repository.
    Clash(BTreeSet<RelPath>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pushed {
    Nothing,
    /// [`History::deliver`] sends this commit and those before it.
    Ready(String),
    Sent,
    /// Committed, and there is no remote to send it to.
    Kept,
    /// The remote or the branch here has newer commits. What was to be sent are edits again.
    Refused,
}

/// Interrupted work belongs to one branch of one worktree. Two branches may start at the same commit.
struct Recovery {
    worktree: String,
    branch: String,
    own: String,
    /// A push of the user's index. Taking back this commit leaves that index intact.
    picked: String,
    step: String,
    /// Only this tree can leave a partial file. Paths with edits have their old entries here.
    writing: String,
    merging: String,
}

impl Recovery {
    fn mark(&self, step: &Step) -> String {
        format!("{}/{}", self.step, step.from.as_deref().unwrap_or("first"))
    }
}

const LOCK: &str = "folay.lock";

/// Exclusive lock on a layer's git repository, shared across projects using the same checkout.
pub struct HistoryLock {
    file: Option<File>,
    pub path: PathBuf,
}

impl Drop for HistoryLock {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = file.set_len(0);
        }
    }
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
        let is = |key: &str, value: &str| Ok::<_, anyhow::Error>(there.config(key)? == Some(value));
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

    /// Makes the repository that `wanted` describes. That happens beside its place, so that it is there completely or
    /// not at all.
    pub fn clone_to(&self, to: &Path, wanted: &History, fill: impl FnOnce(&History) -> Result<()>) -> Result<()> {
        eprintln!("Cloning {}", self.address);
        let part = to.with_extension("part");
        if part.exists() {
            fs::remove_dir_all(&part)?;
        }
        fs::create_dir_all(&part)?;
        let repo = Repo { work_tree: part.clone(), git_dir: None, ..wanted.repo.clone() };
        let history =
            History::new(wanted.git.clone(), repo, wanted.dir.clone(), wanted.kind, None, wanted.aside.clone());
        history.follow(self)?;
        fill(&history)?;
        let made = if wanted.kind == Kind::Inplace { &part.join(".git") } else { &part };
        fs::rename(made, to).with_context(|| format!("cannot create {}", to.display()))?;
        if part.exists() { fs::remove_dir(part).map_err(Into::into) } else { Ok(()) }
    }
}

/// The remote branch the current branch goes with.
struct Upstream {
    /// A name from git's config, or an address.
    remote: String,
    branch: String,
    url: Option<String>,
}

/// Projects that share a checkout can share an answer about the same branch, including a failure.
#[derive(serde::Deserialize, serde::Serialize)]
struct Answer {
    began: SystemTime,
    tracking: Option<String>,
    result: Result<(), String>,
}

impl Upstream {
    /// Names and branch names can be reused when the address changes.
    fn key(&self) -> blake3::Hash {
        let address = self.url.as_deref().unwrap_or_default();
        blake3::hash(format!("{}\0{address}\0{}", self.remote, self.branch).as_bytes())
    }

    /// Git's local copy of the remote branch.
    fn tracking(&self) -> String {
        if self.url.is_some() {
            format!("refs/remotes/{}/{}", self.remote, self.branch)
        } else {
            format!("refs/folay/remote/{}", self.key())
        }
    }

    /// The last complete answer, even if Git has since pruned its tracking branch.
    fn loaded(&self) -> String {
        format!("refs/folay/loaded/{}", self.key())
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
            facts: OnceLock::new(),
            supplied: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.git.run(&self.repo, args)
    }

    pub fn ask(&self, args: &[&str]) -> Result<Option<String>> {
        self.git.ask(&self.repo, args)
    }

    fn facts(&self) -> Result<&Facts> {
        if let Some(facts) = self.facts.get() {
            return Ok(facts);
        }
        let folders = git::text(&self.run(&["rev-parse", "--git-dir", "--git-common-dir"])?)?;
        let folder = |line: Option<&str>| {
            let folder = self.repo.work_tree.join(line.context("git did not name its folders")?);
            Ok::<_, anyhow::Error>(crate::files::strip_verbatim(&fs::canonicalize(&folder).unwrap_or(folder)))
        };
        let mut lines = folders.lines();
        let (git_dir, common_dir) = (folder(lines.next())?, folder(lines.next())?);
        let printed = self.run(&["config", "--list", "-z"])?;
        let lines = printed.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok());
        // A key without a value stands for true.
        let config = lines.map(|line| line.split_once('\n').unwrap_or((line, "true")));
        let config = config.map(|(key, value)| (key.to_owned(), value.to_owned())).collect();
        let branch = self.ask(&["symbolic-ref", "-q", "HEAD"])?;
        let branch = branch.and_then(|name| Some(name.strip_prefix("refs/heads/")?.to_owned()));
        Ok(self.facts.get_or_init(|| Facts { git_dir, common_dir, branch, config }))
    }

    /// A setting, by its key as git lists it: in lowercase, except for a name in the middle.
    pub fn config(&self, key: &str) -> Result<Option<&str>> {
        Ok(self.facts()?.config.get(key).map(String::as_str))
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

    /// The commit that the layer is in. One of folay counts once the remote has it.
    pub fn version(&self) -> Result<Option<String>> {
        match self.pending_push()? {
            Some((_, own)) => self.commit_of(&format!("{own}^")),
            None => self.head_commit(),
        }
    }

    fn recovery(&self) -> Result<Recovery> {
        let facts = self.facts()?;
        let tree = facts.git_dir.strip_prefix(&facts.common_dir).unwrap_or(&facts.git_dir);
        let branch = facts.branch.as_ref().map_or_else(|| "HEAD".to_owned(), |name| format!("refs/heads/{name}"));
        let remote = self.upstream()?.map_or_else(String::new, |remote| remote.key().to_string());
        let tree = blake3::hash(tree.as_os_str().as_encoded_bytes());
        let worktree = format!("refs/folay/recovery/{:.24}", tree.to_hex().as_str());
        let id = blake3::hash(format!("{branch}\0{remote}").as_bytes());
        let root = format!("{worktree}/{:.32}", id.to_hex().as_str());
        Ok(Recovery {
            worktree,
            branch,
            own: format!("{root}/own"),
            picked: format!("{root}/picked"),
            step: format!("{root}/step"),
            writing: format!("{root}/step/writing"),
            merging: format!("{root}/merging"),
        })
    }

    /// The index belongs to the currently checked out branch, even when two names point at the same commit.
    fn check_branch(&self) -> Result<()> {
        if self.kind == Kind::Checkout {
            let current = self.ask(&["symbolic-ref", "-q", "HEAD"])?;
            let branch = current.as_deref().and_then(|name| name.strip_prefix("refs/heads/"));
            ensure!(branch == self.facts()?.branch.as_deref(), "the checkout switched branches, try again");
        }
        Ok(())
    }

    fn pending_push(&self) -> Result<Option<(String, String)>> {
        let Recovery { own, picked, .. } = self.recovery()?;
        let refs = self.run(&["for-each-ref", "--format=%(refname) %(objectname)", &own, &picked])?;
        Ok(git::text(&refs)?.lines().find_map(|line| {
            let (name, id) = line.split_once(' ')?;
            (name == own || name == picked).then(|| (name.to_owned(), id.to_owned()))
        }))
    }

    fn finish_push(&self) -> Result<()> {
        let Recovery { own, picked, .. } = self.recovery()?;
        self.move_refs("folay push: committed", &format!("delete {own}\ndelete {picked}\n"))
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

    /// Links and files of an in-place layer always use the unconverted bytes.
    pub(super) fn blobs<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a RelPath, &'a Entry)>,
    ) -> Result<BTreeMap<RelPath, Content>> {
        let entries: Vec<_> = entries.into_iter().collect();
        let mut result = BTreeMap::new();
        if entries.is_empty() {
            return Ok(result);
        }
        let mut input = String::new();
        for (_, (_, object)) in &entries {
            let _ = writeln!(input, "{object}");
        }
        let output = self.git.run_with(&self.repo, &["cat-file", "--batch=%(objectsize)"], input.as_bytes())?;
        let mut rest = output.as_slice();
        for (path, (mode, object)) in entries {
            let mut header = String::new();
            rest.read_line(&mut header)?;
            let size = header.trim_end().parse().with_context(|| format!("{path}: {object} is missing"))?;
            let (bytes, others) = rest.split_at_checked(size).context("git cat-file ended")?;
            rest = others.strip_prefix(b"\n").context("git cat-file left out the newline")?;
            result.insert(path.clone(), content(mode, bytes.to_owned())?);
        }
        Ok(result)
    }

    /// An empty worktree makes Git read attributes from this tree's index, including those above a sparse folder.
    /// checkout-index preserves leading spaces in paths and separates files even when a filter changes their size.
    fn contents(
        &self,
        commit: &str,
        entries: Entries,
        name: impl Fn(&RelPath) -> Result<RelPath>,
    ) -> Result<BTreeMap<RelPath, Content>> {
        if self.kind == Kind::Inplace || entries.values().all(|(mode, _)| mode == "120000") {
            return self.blobs(&entries);
        }
        let folder = tempfile::tempdir()?;
        let mut repo = self.index_from_tree(&folder, Some(commit))?;
        repo.git_dir = Some(self.data(".")?);
        folder.path().clone_into(&mut repo.work_tree);
        // A failed optional smudge would pass the unconverted bytes to the merge as if they were an edit.
        for (key, value) in &self.facts()?.config {
            if let Some((driver, "smudge" | "process")) = key.rsplit_once('.')
                && driver.starts_with("filter.")
                && !value.is_empty()
            {
                repo.config.insert(format!("{driver}.required"), "true".to_owned());
            }
        }
        let input = entries.keys().map(|path| Ok(format!("{}\0", name(path)?))).collect::<Result<String>>()?;
        let output = self.git.run_with(&repo, &["checkout-index", "--temp", "-z", "--stdin"], input.as_bytes())?;
        let mut records = std::str::from_utf8(&output)?.split_terminator('\0');
        let mut result = BTreeMap::new();
        for ((path, (mode, _)), expected) in entries.into_iter().zip(input.split_terminator('\0')) {
            let (temp, at) = records.next().and_then(|line| line.split_once('\t')).context("git left out a file")?;
            ensure!(at == expected, "git checked out {at} instead of {expected}");
            let bytes = fs::read(folder.path().join(temp)).with_context(|| format!("git did not write {at}"))?;
            result.insert(path, content(&mode, bytes)?);
        }
        Ok(result)
    }

    /// The version of a path with this hash, if a commit has it.
    pub fn version_with(&self, path: &RelPath, hash: &Hash) -> Result<Option<Content>> {
        if !self.is_born()? {
            return Ok(None);
        }
        let spec = self.full(path)?.pathspec();
        let printed =
            self.run(&["log", "--no-show-signature", "--reflog", "--format=%T", "--no-renames", "-m", "--", &spec])?;
        // A partial clone may lack an old version. It is not worth waiting for the network.
        let (offline, value) = self.git.offline();
        let mut repo = self.repo.clone();
        repo.env.insert(offline.to_owned(), value.to_owned());
        let here = Self::new(self.git.clone(), repo, self.dir.clone(), self.kind, None, self.aside.clone());
        let mut seen = BTreeSet::new();
        let wanted = BTreeSet::from([path.clone()]);
        for tree in std::str::from_utf8(&printed)?.lines() {
            if seen.insert(tree)
                && let Ok(mut found) = here.read_tree_at(tree, &wanted)
                && let Some(content) = found.remove(path).filter(|content| content.hash() == *hash)
            {
                return Ok(Some(content));
            }
        }
        Ok(None)
    }

    /// The committed versions of these paths.
    pub fn committed(&self, paths: &BTreeSet<RelPath>) -> Result<BTreeMap<RelPath, Content>> {
        if !paths.is_empty()
            && let Some(commit) = self.head_commit()?
        {
            return self.read_tree_at(&commit, paths);
        }
        Ok(BTreeMap::new())
    }

    pub fn read_tree_at(&self, commit: &str, wanted: &BTreeSet<RelPath>) -> Result<BTreeMap<RelPath, Content>> {
        let mut entries = self.entries(Some(commit))?;
        entries.retain(|path, _| wanted.contains(path));
        self.contents(commit, entries, |path| self.full(path))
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
            // In place the other files are the project's, and the session knows which of its links are folay's own.
            _ if self.kind == Kind::Inplace || entries.contains_key(rel) => Hop::File,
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
                && let Some(body) = self.ask(&[
                    "log",
                    "--no-show-signature",
                    "--grep",
                    "Folay-Base: ",
                    "-F",
                    "--format=%B",
                    "--",
                    &self.scope(),
                ])?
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
        let default = git::text(&self.network(&["ls-remote", "--symref", remote, "HEAD"])?)?;
        Ok(default
            .lines()
            .find_map(|line| line.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"))
            .map(str::to_owned))
    }

    /// The commit a revision names.
    fn commit_of(&self, revision: &str) -> Result<Option<String>> {
        self.ask(&["rev-parse", "-q", "--verify", &format!("{revision}^{{commit}}")])
    }

    /// Clones `origin` into the working folder and checks nothing out. A branch that does not exist yet comes into being
    /// with the first push.
    fn follow(&self, origin: &Origin) -> Result<()> {
        let address = format!("folay.address={}", origin.address);
        let at = format!("folay.at={}", origin.at.as_deref().unwrap_or_default());
        // The branch of an empty remote that does not name one.
        let mut args = vec!["-c", "init.defaultBranch=main", "clone", "--progress"];
        args.extend(["--no-checkout", "--no-local", "--origin=origin", "-c", &address, "-c", &at]);
        args.extend(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false"]);
        // Only use partial clone when `dir` narrows the checkout; otherwise a full fetch avoids N lazy blob fetches.
        if self.dir.is_some() && is_gits_own(&origin.address) {
            // Files left out are fetched later, which takes protocol 2. Git 2.27 has another default.
            args.extend(["--filter=blob:none", "-c", "protocol.version=2"]);
        }
        args.extend(["--", &origin.address, "."]);
        self.network(&args)?;
        let branch = match &origin.at {
            Some(at) => at,
            // It does not know the setting either.
            None if self.git.version < (2, 28) && !self.is_born()? => "main",
            None => return Ok(()),
        };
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

    pub fn data(&self, name: &str) -> Result<PathBuf> {
        let facts = self.facts()?;
        // Worktrees of one repository share these.
        let is_shared = matches!(name, "objects" | "shallow" | "config");
        Ok(if is_shared { &facts.common_dir } else { &facts.git_dir }.join(name))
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
        let facts = self.facts()?;
        let Some(branch) = &facts.branch else { return Ok(None) };
        let get = |key: &str| facts.config.get(&format!("branch.{branch}.{key}"));
        let url = |name: &str| facts.config.get(&format!("remote.{name}.url")).cloned();
        if let (Some(remote), Some(merge)) = (get("remote"), get("merge")) {
            let branch = merge.trim_start_matches("refs/heads/").to_owned();
            return Ok(Some(Upstream { remote: remote.clone(), branch, url: url(remote) }));
        }
        // A repository made by hand can have a remote and no tracking branch. A push gives the branch the same name.
        let remotes = facts.config.keys().filter_map(|key| key.strip_prefix("remote.")?.strip_suffix(".url"));
        let remote = remotes.min_by_key(|name| *name != "origin");
        Ok(remote.map(|remote| Upstream { remote: remote.to_owned(), branch: branch.clone(), url: url(remote) }))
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
        Ok(paths.iter().filter_map(|path| self.within(path)).collect())
    }

    /// A path of the repository as the layer names it.
    pub fn within(&self, path: &RelPath) -> Option<RelPath> {
        match &self.dir {
            Some(dir) => RelPath::parse(path.as_str().strip_prefix(dir.as_str())?.strip_prefix('/')?).ok(),
            None => Some(path.clone()),
        }
    }

    /// Paths of the layer that differ from the last commit, with git's two letters for the index and the file. The
    /// repositories of others in its folder are not part of it.
    fn changed(&self) -> Result<Vec<(RelPath, char, char)>> {
        let new = if self.kind == Kind::Inplace { "-uno" } else { "-uall" };
        let args = ["status", "--porcelain", "-z", "--no-renames", "--ignore-submodules", new, "--", &self.scope()];
        let printed = self.run(&args)?;
        let lines = printed.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok());
        let parse = |line: &str| {
            let mut letters = line.chars();
            let (index, file) = (letters.next()?, letters.next()?);
            let path = RelPath::parse(line.get(3..)?).ok()?;
            Some((self.within(&path)?, index, file))
        };
        Ok(lines.filter_map(parse).collect())
    }

    /// The files of the layer that are there, known to git or new.
    pub fn files(&self) -> Result<BTreeSet<RelPath>> {
        let printed =
            self.run(&["ls-files", "-z", "-t", "-s", "-o", "-d", "--exclude-standard", "--", &self.scope()])?;
        let (mut there, mut gone) = (BTreeSet::new(), BTreeSet::new());
        for line in printed.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok()) {
            let Some((letter, rest)) = line.split_once(' ') else { continue };
            // Only what git knows comes with a mode, and a repository in the folder has one of its own.
            let (mode, name) = if letter == "?" { ("", rest) } else { rest.split_once('\t').unwrap_or_default() };
            if !mode.starts_with("160000")
                && let Some(path) = RelPath::parse(name).ok().and_then(|path| self.within(&path))
            {
                if letter == "R" { &mut gone } else { &mut there }.insert(path);
            }
        }
        Ok(&there - &gone)
    }

    /// Tells git about files that it ignores, without staging what is in them. It lists other new files anyway, and an
    /// entry for one would be in the way of a stash.
    pub fn make_known(&self, paths: &BTreeSet<RelPath>) -> Result<()> {
        let mut unknown = paths - &self.paths(&["ls-files", "-z"])?;
        if !unknown.is_empty() {
            let names = unknown.iter().map(|path| Ok(format!("{}\0", self.full(path)?))).collect::<Result<String>>()?;
            let ignored = self.git.try_with(&self.repo, &["check-ignore", "-z", "--stdin"], names.as_bytes())?.stdout;
            let ignored: BTreeSet<_> = ignored.split(|byte| *byte == 0).collect();
            let is_there = |path: &RelPath| path.join_to(&self.repo.work_tree).symlink_metadata().is_ok();
            let is_ignored = |path: &RelPath| ignored.contains(path.as_str().as_bytes());
            unknown.retain(|path| self.full(path).is_ok_and(|full| is_ignored(&full) && is_there(&full)));
        }
        self.with_paths(&["add", "-f", "-N"], &unknown)
    }

    /// Whether git writes links as text files, since the system has none.
    pub(super) fn lacks_links(&self) -> Result<bool> {
        Ok(self.config("core.symlinks")? == Some("false"))
    }

    /// Without links git takes a file in the place of one for a link too. One that says something else is a file.
    fn stage_types(&self, repo: &Repo) -> Result<()> {
        if !self.lacks_links()? {
            return Ok(());
        }
        let printed = self.git.run(repo, &["diff", "--raw", "--no-renames", "-z", "--", &self.scope()])?;
        let mut fields = printed.split(|byte| *byte == 0).filter_map(|field| std::str::from_utf8(field).ok());
        let mut files = Vec::new();
        while let (Some(facts), Some(path)) = (fields.next(), fields.next()) {
            if facts.starts_with(":120000") && facts.ends_with('M') {
                files.push(RelPath::parse(path)?);
            }
        }
        self.git.run_on(repo, &["-c", "core.symlinks=true", "add", "-f"], &files)
    }

    /// Has an index hold what changed as the files are, for these paths or for all.
    pub(super) fn stage(&self, repo: &Repo, only: Option<&BTreeSet<RelPath>>) -> Result<()> {
        self.stage_types(repo)?;
        let (mut gone, mut there) = (Vec::new(), Vec::new());
        for (path, index, file) in self.changed()? {
            if only.is_none_or(|only| only.contains(&path)) {
                let is_gone = matches!((index, file), (_, 'D') | ('D', ' '));
                if is_gone { &mut gone } else { &mut there }.push(self.full(&path)?);
            }
        }
        self.git.run_on(repo, &["rm", "-q", "-f", "--cached", "--ignore-unmatch"], &gone)?;
        self.git.run_on(repo, &["add", "-f"], &there)
    }

    pub fn staged(&self) -> Result<BTreeSet<RelPath>> {
        self.paths(&["diff", "--cached", "--name-only", "--no-renames", "-z"])
    }

    /// A push from an existing checkout uses its files, even when its index has a removal.
    pub fn staged_removals(&self) -> Result<BTreeSet<RelPath>> {
        if self.kind == Kind::Checkout {
            return Ok(BTreeSet::new());
        }
        self.paths(&["diff", "--cached", "--name-only", "--no-renames", "--diff-filter=D", "-z"])
    }

    /// Paths with changes that are in no commit. In place these are only the staged ones, as folay keeps the others.
    pub fn uncommitted(&self) -> Result<BTreeSet<RelPath>> {
        if self.kind == Kind::Inplace {
            return self.staged();
        }
        Ok(self.changed()?.into_iter().map(|(path, ..)| path).collect())
    }

    /// Paths whose latest version the remote does not have.
    pub fn waiting(&self) -> Result<BTreeSet<RelPath>> {
        let mut paths = self.uncommitted()?;
        if let Some(upstream) = self.upstream()?
            && self.is_born()?
        {
            let tracking = upstream.tracking();
            paths.append(&mut if self.commit_of(&tracking)?.is_some() {
                self.paths(&["diff", "--name-only", "--no-renames", "-z", &format!("{tracking}...HEAD")])
                    .or_else(|_| self.paths(&["ls-tree", "-r", "--name-only", "-z", "HEAD"]))?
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
            && self.facts()?.branch.is_none()
            && self.config("folay.at")?.is_some_and(|at| !at.is_empty() && self.commit_of(at).ok().flatten() == head);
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
        self.mask(&self.repo, &(&hidden - &before))?;
        self.update_index(&self.repo, "--no-skip-worktree", &(&before & &paths))?;
        *self.supplied.lock().unwrap_or_else(PoisonError::into_inner) = paths;
        Ok(())
    }

    /// `update-index` takes plain paths, not pathspecs.
    pub(super) fn update_index(&self, index: &Repo, flag: &str, paths: &BTreeSet<RelPath>) -> Result<()> {
        if !paths.is_empty() {
            let input: String = paths.iter().flat_map(|path| [path.as_str(), "\0"]).collect();
            self.git.run_with(index, &["update-index", flag, "-z", "--stdin"], input.as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn mask(&self, index: &Repo, paths: &BTreeSet<RelPath>) -> Result<()> {
        self.update_index(index, "--skip-worktree", paths)
    }

    /// Paths of the layer whose files here are not its own.
    pub fn masked(&self) -> Result<BTreeSet<RelPath>> {
        let printed = self.run(&["ls-files", "-t", "-z", "--", &self.scope()])?;
        let lines = printed.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok());
        Ok(lines.filter_map(|line| self.within(&RelPath::parse(line.strip_prefix("S ")?).ok()?)).collect())
    }

    /// Paths of the layer that git could not merge and that are not marked as resolved with `git add`.
    pub fn clashes(&self) -> Result<BTreeSet<RelPath>> {
        Ok(self.unmerged()?.iter().filter_map(|path| self.within(path)).collect())
    }

    /// The same for the repository, which git merges as a whole and which can serve several projects.
    fn unmerged(&self) -> Result<BTreeSet<RelPath>> {
        self.git.paths(&self.repo, &["diff", "--name-only", "--diff-filter=U", "-z"])
    }

    fn ensure_no_clash(&self) -> Result<()> {
        let clashes = self.unmerged()?;
        if clashes.is_empty() {
            return Ok(());
        }
        let then = if self.in_rebase()? { ", and then: folay git rebase --continue" } else { "" };
        let paths = clashes.iter().map(from_the_root).collect::<Vec<_>>().join(" ");
        let text = format!(
            "{} changed on both sides. Edit what git left there, then mark it with: folay git add {paths}{then}",
            listed(&clashes)
        );
        Err(Waits(text).into())
    }

    /// Fails with what the user has to do while a merge or rebase is in progress.
    pub fn ensure_no_merge(&self) -> Result<()> {
        if !self.in_merge_or_rebase()? {
            return Ok(());
        }
        self.ensure_no_clash()?;
        Err(Waits("a merge in its repository waits for you. Finish it with folay git, and push".to_owned()).into())
    }

    /// Whether a git rebase is currently active (git can leave a stale `REBASE_HEAD` after `rebase --continue`).
    fn in_rebase(&self) -> Result<bool> {
        Ok(self.data("rebase-merge")?.is_dir() || self.data("rebase-apply")?.is_dir())
    }

    /// The branch that a rebase in progress will return to.
    pub fn rebased_branch(&self) -> Result<Option<String>> {
        let name = read_or_empty(&self.data("rebase-merge/head-name")?)?;
        Ok(Some(name.trim_end().to_owned()).filter(|name| !name.is_empty()))
    }

    /// Whether git merges this very commit, or rebases onto it.
    fn is_merging(&self, commit: &str) -> Result<bool> {
        let names = ["MERGE_HEAD", "rebase-merge/onto", "rebase-apply/onto"].into_iter();
        let others: Vec<_> = names.map(|name| read_or_empty(&self.data(name)?)).collect::<Result<_>>()?;
        Ok(others.iter().any(|other| other.trim_end() == commit))
    }

    fn in_merge(&self) -> Result<bool> {
        Ok(self.data("MERGE_HEAD")?.exists())
    }

    /// Whether a merge or rebase is currently in progress.
    pub fn in_merge_or_rebase(&self) -> Result<bool> {
        Ok(self.in_merge()? || self.in_rebase()?)
    }

    /// Several projects can use one checkout, and one folay at a time works in it.
    pub fn lock(&self) -> Result<HistoryLock> {
        self.lock_with(|path| project::lock(path).map(Some))?.context("a lock that was waited for")
    }

    /// `None` if another folay works in it now.
    pub fn try_lock(&self) -> Result<Option<HistoryLock>> {
        self.lock_with(project::try_lock)
    }

    fn lock_with(&self, lock: impl FnOnce(&Path) -> Result<Option<File>>) -> Result<Option<HistoryLock>> {
        let path = self.facts()?.common_dir.join(LOCK);
        let is_ours = |held: &Path| {
            held == path || fs::canonicalize(held).is_ok_and(|held| crate::files::strip_verbatim(&held) == path)
        };
        if std::env::var_os(project::LOCKED_REPOS_ENV)
            .is_some_and(|held| std::env::split_paths(&held).any(|held| is_ours(&held)))
        {
            return Ok(Some(HistoryLock { file: None, path }));
        }
        let Some(file) = lock(&path)? else { return Ok(None) };
        // The file holds a byte while somebody works, and one that is found there is from a run that was killed.
        let began = file.metadata()?;
        if began.len() > 0 {
            self.clear_locks(began.modified()?)?;
        }
        file.set_len(0)?;
        (&file).write_all(b"1")?;
        Ok(Some(HistoryLock { file: Some(file), path }))
    }

    /// Only folay runs git in its own clones. In a checkout any lock, however old, can still be the user's.
    fn clear_locks(&self, since: SystemTime) -> Result<()> {
        if self.kind == Kind::Checkout {
            return Ok(());
        }
        let facts = self.facts()?;
        for data in BTreeSet::from([&facts.git_dir, &facts.common_dir]) {
            let refs = data.join("refs");
            let entries = WalkDir::new(data).min_depth(1).into_iter();
            let entries = entries.filter_entry(|at| at.file_type().is_file() || at.path().starts_with(&refs)).flatten();
            for lock in entries.filter(|at| at.path().extension() == Some("lock".as_ref())) {
                while lock.file_name() != LOCK
                    && let Ok(left) = lock.path().metadata().and_then(|meta| meta.modified())
                    && left >= since
                {
                    if left.elapsed().is_ok_and(|age| age < Duration::from_secs(5)) {
                        std::thread::sleep(Duration::from_millis(100));
                    } else {
                        fs::remove_file(lock.path())?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The layer's paths that a pull would change.
    pub fn incoming(&self) -> Result<BTreeSet<RelPath>> {
        // Fetch into disposable Git data. The original working directory keeps relative remote URLs
        // meaningful, and alternates let Git negotiate from the local HEAD without copying its history.
        let temp = tempfile::tempdir()?;
        let bare = Repo::at(temp.path());
        let format = git::text(&self.run(&["rev-parse", "--show-object-format"])?)?;
        self.git.run(&bare, &["init", "--bare", "-q", "--object-format", &format])?;
        let objects = self.data("objects")?;
        fs::write(temp.path().join("objects/info/alternates"), format!("{}\n", objects.display()))?;
        let shallow = self.data("shallow")?;
        if shallow.is_file() {
            fs::copy(shallow, temp.path().join("shallow"))?;
        }
        let mut repo = Repo { git_dir: Some(temp.path().to_owned()), ..self.repo.clone() };
        repo.config.insert("core.hooksPath".to_owned(), temp.path().join("no-hooks").display().to_string());
        for name in ["config", "config.worktree"] {
            let file = self.data(name)?;
            if file.is_file() {
                self.git.run(&repo, &["config", "--local", "--add", "include.path", &file.display().to_string()])?;
            }
        }
        if let Some(branch) = &self.facts()?.branch {
            self.git.run(&repo, &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?;
        }
        let refs = self.upstream()?.map(|remote| [remote.tracking(), remote.loaded()]).into_iter().flatten();
        for name in refs.chain(["HEAD".to_owned()]) {
            if let Some(commit) = self.commit_of(&name)? {
                self.git.run(&repo, &["update-ref", &name, &commit])?;
            }
        }
        let preview = Self::new(
            self.git.clone(),
            repo,
            self.dir.clone(),
            self.kind,
            self.upstream_fork.clone(),
            self.aside.clone(),
        );
        let mut paths = BTreeSet::new();
        for from in Remote::ALL {
            preview.fetch(from)?;
            if let Some(commit) = preview.arrived(from)? {
                paths.append(&mut preview.changes(&commit, from)?);
            }
        }
        Ok(paths)
    }

    /// Asks a remote. Bringing in what it has takes no network afterwards.
    pub fn fetch(&self, from: Remote) -> Result<()> {
        if from == Remote::Upstream {
            let Some(fork) = &self.upstream_fork else { return Ok(()) };
            let refs = fork.refs();
            let branches = format!("+refs/heads/*:{refs}/heads/*");
            let tags = format!("+refs/tags/*:{refs}/tags/*");
            self.download(&["--prune", "--", &fork.address, &branches, &tags])?;
            if fork.at.is_none()
                && let Some(branch) = self.default_branch(&fork.address)?
            {
                self.run(&["symbolic-ref", &format!("{refs}/HEAD"), &format!("{refs}/heads/{branch}")])?;
            }
            return Ok(());
        }
        let Some(upstream) = self.upstream()? else { return Ok(()) };
        let (tracking, branch) = (upstream.tracking(), format!("refs/heads/{}", upstream.branch));
        // A branch can be missing before the first push. One that was there and is gone is an error.
        if self.commit_of(&tracking)?.is_none()
            && self.commit_of(&upstream.loaded())?.is_none()
            && self.network(&["ls-remote", "--", &upstream.remote, &branch])?.is_empty()
        {
            return Ok(());
        }
        // Folders are always wanted, also where the user's clone leaves them out.
        let partial = self.promisor()?.filter(|name| *name == upstream.remote).map(|_| "--filter=blob:none");
        let what = ["--", &upstream.remote, &format!("+{branch}:{tracking}")];
        self.download(&[partial.as_slice(), &what].concat())?;
        let commit = self.commit_of(&tracking)?.context("the remote did not supply the requested branch")?;
        self.load_missing(&commit)?;
        self.run(&["update-ref", &upstream.loaded(), &commit])?;
        Ok(())
    }

    fn download(&self, what: &[&str]) -> Result<()> {
        let fetch = ["fetch", "--progress", "--no-tags", "--recurse-submodules=no"];
        self.network(&[&fetch, what].concat()).map(drop)
    }

    /// The same for a round that began at `since`. An answer that somebody else got after that is as good as an own one.
    /// The repository stays free for other work meanwhile.
    pub fn fetch_since(&self, since: SystemTime) -> Result<[Result<()>; 2]> {
        let path = self.data("folay.asked")?;
        let mut asked = project::lock(&path)?;
        let tracking = self.upstream()?.map(|remote| remote.loaded());
        let previous = serde_json::from_reader::<_, Answer>(&asked).ok();
        if previous.is_none() {
            // It was killed while it asked.
            self.clear_locks(asked.metadata()?.modified()?)?;
        }
        let own = match previous {
            Some(answer) if answer.tracking == tracking && (since..=SystemTime::now()).contains(&answer.began) => {
                answer
            }
            _ => {
                asked.set_len(0)?;
                asked.rewind()?;
                let began = SystemTime::now();
                let result = self.fetch(Remote::Own).map_err(|error| format!("{error:#}"));
                let answer = Answer { began, tracking, result };
                serde_json::to_writer(&asked, &answer)?;
                answer
            }
        };
        // One checkout can hold several forks, each of a different upstream.
        Ok([own.result.map_err(anyhow::Error::msg), self.fetch(Remote::Upstream)])
    }

    fn network(&self, args: &[&str]) -> Result<Vec<u8>> {
        git::printed(args, self.git.network(&self.repo, args, true)?)
    }

    fn is_ancestor(&self, older: &str, newer: &str) -> Result<bool> {
        Ok(self.git.try_run(&self.repo, &["merge-base", "--is-ancestor", older, newer])?.status.success())
    }

    /// The commit a remote had when it was asked, unless the branch has it already.
    pub fn arrived(&self, from: Remote) -> Result<Option<String>> {
        let commit = match (from, &self.upstream_fork) {
            (Remote::Own, _) => match self.upstream()? {
                Some(upstream) => self.commit_of(&upstream.loaded())?,
                None => None,
            },
            (Remote::Upstream, Some(fork)) => self.fork_commit(fork)?,
            (Remote::Upstream, None) => None,
        };
        Ok(match (commit, self.start()?) {
            (Some(commit), Some(start)) if self.is_ancestor(&commit, &start)? => None,
            (commit, _) => commit,
        })
    }

    fn changes(&self, commit: &str, from: Remote) -> Result<BTreeSet<RelPath>> {
        if from == Remote::Upstream {
            let dir = self.dir.as_ref().map_or_else(|| "HEAD^{tree}".to_owned(), |dir| format!("HEAD:{dir}"));
            let own = self.ask(&["rev-parse", "-q", "--verify", &dir])?;
            let theirs = format!("{commit}^{{tree}}");
            return match own {
                Some(own) => {
                    self.git.paths(&self.repo, &["diff-tree", "-r", "--name-only", "--no-renames", "-z", &own, &theirs])
                }
                None => self.git.paths(&self.repo, &["ls-tree", "-r", "--name-only", "-z", &theirs]),
            };
        }
        if self.is_born()? {
            self.paths(&["diff", "--name-only", "--no-renames", "-z", &format!("HEAD...{commit}")])
        } else {
            self.paths(&["ls-tree", "-r", "--name-only", "-z", commit])
        }
    }

    /// Git writes the index last. Where it already has the incoming version, every difference on disk is a later edit.
    fn pending(&self, start: &str, to: &str) -> Result<BTreeSet<RelPath>> {
        let changed = self.git.paths(&self.repo, &["diff", "--name-only", "--no-renames", "-z", start, to])?;
        let left = self.git.paths(&self.repo, &["diff", "--cached", "--name-only", "--no-renames", "-z", to])?;
        Ok(&changed & &left)
    }

    /// The paths of the repository where an edit is in the way of a step: those that it changes, and those that cannot be
    /// beside its files, since it has a folder where they are a file, or the reverse.
    pub fn in_the_way(&self, step: &Step) -> Result<[BTreeSet<RelPath>; 2]> {
        let start = self.tree_of(step.from.as_deref())?;
        let changed = self.pending(&start, &step.to)?;
        let mut edited = self.git.paths(&self.repo, &["diff", "--name-only", "--no-renames", "-z"])?;
        let staged = ["diff", "--cached", "--name-only", "--no-renames", "-z", &start];
        edited.append(&mut self.git.paths(&self.repo, &staged)?);
        edited.append(&mut self.git.paths(&self.repo, &["ls-files", "-z", "-o", "--exclude-standard"])?);
        let misfits = edited.extract_if(.., |path| path.misfits(&changed).next().is_some()).collect();
        edited.retain(|path| changed.contains(path));
        Ok([edited, misfits])
    }

    /// The commit that the branch is at, if it has one. Whatever is decided for it is carried out on it, or not at all.
    fn start(&self) -> Result<Option<String>> {
        match &self.facts()?.branch {
            Some(branch) => self.commit_of(&format!("refs/heads/{branch}")),
            None => self.head_commit(),
        }
    }

    /// The commit, or a tree without files.
    fn tree_of(&self, commit: Option<&str>) -> Result<String> {
        match commit {
            Some(commit) => Ok(commit.to_owned()),
            None => git::text(&self.git.run_with(&self.repo, &["hash-object", "-t", "tree", "-w", "--stdin"], &[])?),
        }
    }

    /// Changes refs in one step, or none of them if one is not where a line expects it. Without an id there is no commit.
    fn move_refs(&self, reason: &str, lines: &str) -> Result<()> {
        self.git.run_with(&self.repo, &["update-ref", "-m", reason, "--stdin"], lines.as_bytes()).map(drop)
    }

    /// The entries of a commit at these paths of the repository.
    fn tree(&self, commit: &str, paths: &BTreeSet<RelPath>) -> Result<Entries> {
        let mut entries = Entries::new();
        if !paths.is_empty() {
            for line in self.run(&["ls-tree", "-r", "-z", commit])?.split(|byte| *byte == 0) {
                if let Some((facts, name)) = std::str::from_utf8(line).ok().and_then(|line| line.split_once('\t'))
                    && let [mode, _, object] = facts.split(' ').collect::<Vec<_>>().as_slice()
                    && let Ok(path) = RelPath::parse(name)
                    && paths.contains(&path)
                {
                    entries.insert(path, ((*mode).to_owned(), (*object).to_owned()));
                }
            }
        }
        Ok(entries)
    }

    /// What there is at these paths of the repository before and after a step.
    pub fn both_versions(&self, step: &Step, paths: &BTreeSet<RelPath>) -> Result<[BTreeMap<RelPath, Content>; 2]> {
        let versions = |commit: &str| self.contents(commit, self.tree(commit, paths)?, |path| Ok(path.clone()));
        Ok([versions(&self.tree_of(step.from.as_deref())?)?, versions(&step.to)?])
    }

    /// Leaves the edits at these paths to the caller, who put the committed versions there. In place a merge does not look
    /// at the files.
    pub fn release(&self, paths: &BTreeSet<RelPath>) -> Result<()> {
        self.unstage(self.head_commit()?.as_deref(), paths)?;
        if self.kind == Kind::Inplace {
            let mut supplied = self.supplied.lock().unwrap_or_else(PoisonError::into_inner).clone();
            supplied.retain(|path| !paths.contains(path));
            return self.supply(supplied);
        }
        Ok(())
    }

    /// Has the index hold these paths as a commit has them.
    fn unstage(&self, commit: Option<&str>, paths: &BTreeSet<RelPath>) -> Result<()> {
        match commit {
            Some(commit) => self.with_paths(&["reset", "-q", commit], paths),
            None => self.with_paths(&["rm", "-r", "-q", "-f", "--cached", "--ignore-unmatch"], paths),
        }
    }

    fn save_aside(&self, path: &RelPath, content: &Content) -> Result<()> {
        let kept = crate::state::write_set_aside(&self.aside.own, &self.aside.layer, path, content)?;
        eprintln!(
            "{path}: your edit gave way and is kept in {}",
            kept.strip_prefix(&self.aside.root).unwrap_or(&kept).display()
        );
        Ok(())
    }

    /// What a fork takes from its upstream. For a folder there, a commit with only that folder stands for it.
    fn fork_commit(&self, fork: &UpstreamFork) -> Result<Option<String>> {
        let refs = fork.refs();
        let commit = match &fork.at {
            None => self.commit_of(&format!("{refs}/HEAD"))?,
            Some(at) => {
                let mut found = self.commit_of(&format!("{refs}/heads/{at}"))?;
                if found.is_none() {
                    found = self.commit_of(&format!("{refs}/tags/{at}"))?;
                }
                // A pin must belong to this upstream. A local branch with the same name never stands for it.
                if found.is_none()
                    && at.len() >= 4
                    && at.bytes().all(|b| b.is_ascii_hexdigit())
                    && let Some(id) = self.commit_of(at)?
                    && id.starts_with(at)
                    && !self.run(&["for-each-ref", "--count=1", "--contains", &id, &refs])?.is_empty()
                {
                    found = Some(id);
                }
                ensure!(found.is_some(), "the upstream has no branch, tag or commit {at}");
                found
            }
        };
        let (Some(commit), Some(dir)) = (&commit, &fork.dir) else { return Ok(commit) };
        let verify = |spec: String| self.ask(&["rev-parse", "-q", "--verify", &spec]);
        let Some(tree) = verify(format!("{commit}:{dir}"))? else { return Ok(None) };
        let marker = format!("Folay-Upstream-Dir: {dir}");
        let merged = self.ask(&["rev-list", "-n", "1", "--grep", &marker, "-F", "HEAD"])?.filter(|s| !s.is_empty());
        if let Some(previous) = &merged
            && verify(format!("{previous}^{{tree}}"))?.as_ref() == Some(&tree)
        {
            return Ok(merged);
        }
        // Copy author/committer metadata from the commit so every machine builds the same commit OID.
        let mut repo = self.repo.clone();
        repo.env.extend(self.made_by(commit)?.0);
        let message = format!("Upstream snapshot\n\n{marker}");
        let mut args = vec!["commit-tree", &tree, "-m", &message];
        if let Some(parent) = &merged {
            args.extend(["-p", parent]);
        }
        git::text(&self.git.run(&repo, &args)?).map(Some)
    }

    /// Who made a commit, as the variables for another one, and its message.
    fn made_by(&self, commit: &str) -> Result<(BTreeMap<String, String>, String)> {
        // Settings change what `git show` prints, and not what this does.
        let format = "--format=%an%x00%ae%x00@%ad%x00%cn%x00%ce%x00@%cd%x00%B";
        let printed = self.run(&["rev-list", "-n", "1", "--date=raw", "--encoding=UTF-8", format, commit])?;
        let printed = String::from_utf8(printed)?;
        let (_, facts) = printed.split_once('\n').context("git named no commit")?;
        let mut facts = facts.splitn(7, '\0').map(str::to_owned);
        let names =
            ["AUTHOR_NAME", "AUTHOR_EMAIL", "AUTHOR_DATE", "COMMITTER_NAME", "COMMITTER_EMAIL", "COMMITTER_DATE"];
        let people = names.iter().map(|name| format!("GIT_{name}")).zip(facts.by_ref()).collect();
        Ok((people, facts.next().context("git left something out about a commit")?))
    }

    /// The files of a commit in a folder, as a commit on top of it.
    fn below(&self, dir: &RelPath, commit: &str) -> Result<String> {
        let folder = tempfile::tempdir()?;
        let apart = self.with_index(&folder)?;
        self.git.run(&apart, &["read-tree", &format!("--prefix={dir}/"), commit])?;
        let tree = git::text(&self.git.run(&apart, &["write-tree"])?)?;
        git::text(&self.run(&["commit-tree", &tree, "-p", commit, "-m", "Merge upstream"])?)
    }

    /// The same repository with an index of its own, which leaves the real one alone.
    fn with_index(&self, folder: &tempfile::TempDir) -> Result<Repo> {
        let mut repo = self.repo.clone();
        let index = folder.path().join("index");
        repo.env.insert("GIT_INDEX_FILE".to_owned(), index.to_str().context("temporary path is not UTF-8")?.to_owned());
        Ok(repo)
    }

    /// Git 2.27's read-tree checks every blob, including those outside a partial clone's folder.
    fn index_from_tree(&self, folder: &tempfile::TempDir, tree: Option<&str>) -> Result<Repo> {
        let index = self.with_index(folder)?;
        if let Some(tree) = tree {
            self.git.run(&index, &["reset", "-q", tree, "--", "."])?;
        }
        Ok(index)
    }

    fn abort(&self) -> Result<()> {
        let running = if self.in_rebase()? { "rebase" } else { "merge" };
        self.run(&[running, "--abort"]).map(drop)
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
        let mut paths = self.supplied.lock().unwrap_or_else(PoisonError::into_inner).clone();
        paths.retain(|path| !colliding.contains(path) && !path.folders().any(|dir| colliding.contains(&dir)));
        self.supply(paths)?;
        Ok(colliding)
    }

    /// The remote that has what a partial clone left out.
    fn promisor(&self) -> Result<Option<&str>> {
        let mut remotes = self.facts()?.config.keys().filter_map(|key| key.strip_prefix("remote."));
        Ok(remotes.find_map(|key| key.strip_suffix(".promisor")))
    }

    /// Loads what a partial clone left out of a commit, so that nothing waits for the network later.
    pub(super) fn load_missing(&self, commit: &str) -> Result<()> {
        let Some(promisor) = self.promisor()? else { return Ok(()) };
        let base = self.ask(&["merge-base", "HEAD", commit])?;
        let mut trees: Vec<_> = base.into_iter().chain([commit.to_owned()]).map(|at| at + "^{tree}").collect();
        if self.kind == Kind::Checkout {
            // What else is not there is left out by the user.
            if let Some(start) = self.start()? {
                trees.push(format!("^{start}^{{tree}}"));
            }
        } else {
            trees.extend(["--".to_owned(), self.scope()]);
            // The attributes of a folder come from the folders above it too.
            for above in self.dir.iter().flat_map(RelPath::folders).map(|dir| format!("{dir}/")).chain([String::new()])
            {
                trees.push(RelPath::parse(&(above + ".gitattributes"))?.pathspec());
            }
        }
        let mut list = vec!["rev-list", "--objects", "--no-object-names", "--missing=print"];
        list.extend(trees.iter().map(String::as_str));
        // A clone that lacks folders as well cannot tell.
        let Some(printed) = self.ask(&list)? else { return Ok(()) };
        let missing: Vec<_> = printed.lines().filter_map(|line| line.strip_prefix('?')).collect();
        missing.chunks(500).try_for_each(|some| self.download(&[&[promisor], some].concat()))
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
        let Some((mode, _)) = self.read_stage_entry(path, stage)? else { return Ok(None) };
        let bytes = self.run(&["cat-file", "--filters", &format!(":{stage}:{}", self.full(path)?)])?;
        content(&mode, bytes).map(Some)
    }

    fn blob(&self, (mode, object): &Entry) -> Result<Content> {
        content(mode, self.run(&["cat-file", "blob", object])?)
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
        } else if self.in_merge()? {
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

    /// How a commit comes in. What rules give up of ours for it is kept aside.
    pub fn way(&self, commit: &str, from: Remote, rules: ConflictRules<'_>, mode: PullMode) -> Result<Way> {
        let dir = self.dir.as_ref().filter(|_| from == Remote::Upstream);
        let place = |commit: &str| dir.map_or_else(|| Ok(commit.to_owned()), |dir| self.below(dir, commit));
        let Some(start) = self.start()? else { return Ok(Way::Ahead(Step { from: None, to: place(commit)? })) };
        if self.is_ancestor(&start, commit)? {
            return Ok(Way::Ahead(Step { from: Some(start), to: commit.to_owned() }));
        }
        let mut judge = Judge { rules, mine: 2, given_up: Vec::new() };
        let mut done = if from == Remote::Own && rules.default == Conflict::Rebase {
            judge.mine = 3;
            self.replay(&start, commit, &mut judge)?
        } else {
            // The commit that a fork in a folder and its upstream both come from has the files outside of the folder.
            let base = if dir.is_some() { self.ask(&["merge-base", &start, commit])? } else { None };
            let base = base.map(|base| place(&base)).transpose()?;
            let joined = self.join(&start, &place(commit)?, base.as_deref(), &mut judge)?;
            Unsettled { onto: commit.to_owned(), stopped_at: None, joined }
        };
        let is_settled = done.joined.open.is_empty();
        if !is_settled && mode == PullMode::Auto {
            return Ok(Way::Clash(done.joined.open));
        }
        for (path, content) in &judge.given_up {
            self.save_aside(path, content)?;
        }
        if !is_settled {
            return Ok(Way::InFiles(done));
        }
        if judge.mine == 2 {
            done.onto = self.commit_tree(&done.joined.tree, &[&start, commit], "Merge", &self.repo)?;
        }
        Ok(Way::Ahead(Step { from: Some(start), to: done.onto }))
    }

    fn ensure_index_free(&self) -> Result<()> {
        let lock = self.data("index.lock")?;
        ensure!(
            !lock.try_exists()?,
            "git has the index locked. Let it finish, or remove {} if no git is running in that repository",
            lock.display()
        );
        Ok(())
    }

    /// Begins a step, unless the branch has moved. Until the step is done or the branch moves, it comes before anything
    /// else, and what came with it cannot pass for an edit.
    pub fn begin(&self, step: &Step) -> Result<()> {
        self.ensure_index_free()?;
        let from = step.from.as_deref().unwrap_or_default();
        let recovery = self.recovery()?;
        let lines = format!("verify {} {from}\nupdate {} {}\n", recovery.branch, recovery.mark(step), step.to);
        let begun = self.move_refs("folay begins", &lines);
        if self.start()? == step.from { begun } else { Ok(()) }
    }

    /// Git takes a file away and then writes the new one bit by bit. Where it was killed at that, the old file comes back.
    fn mend(&self, step: &Step) -> Result<()> {
        if self.kind == Kind::Inplace {
            return Ok(());
        }
        let start = self.tree_of(step.from.as_deref())?;
        let mut changed = self.pending(&start, &step.to)?;
        if self.kind == Kind::Own {
            changed.retain(|path| self.within(path).is_some());
        }
        let [before, after] = self.both_versions(step, &changed)?;
        let files = Files::open(&self.repo.work_tree)?;
        let is_folder = |path: &RelPath| Some(path.join_to(files.root()).symlink_metadata().ok()?.is_dir());
        for (path, new) in after {
            let there = files.file_at(&path)?;
            if there.as_ref() == before.get(&path) {
                continue;
            }
            let is_cut = match &there {
                Some(there) => *there != new && is_beginning(there, Some(&new)),
                None => is_folder(&path).is_none() && !path.folders().any(|above| is_folder(&above) == Some(false)),
            };
            if is_cut {
                // A save made while git was stopped can also be a prefix of the incoming file.
                if let Some(content) = &there {
                    self.save_aside(self.within(&path).as_ref().unwrap_or(&path), content)?;
                }
                files.swap(&path, before.get(&path), || Ok(files.file_at(&path)? == there))?;
            }
        }
        Ok(())
    }

    /// Moves the branch and the files on. What is at the `edited` paths of the repository stays there, and an edit at any
    /// other path that changes is an error, as is a branch that moved. The files of a layer in place are for folay to
    /// place.
    pub fn advance(&self, step: &Step, edited: &BTreeSet<RelPath>) -> Result<()> {
        self.check_branch()?;
        let Step { from, to } = step;
        let recovery = self.recovery()?;
        let start = self.tree_of(from.as_deref())?;
        let (old, new) = (self.tree(&start, edited)?, self.tree(to, edited)?);
        let switch = |index: &Repo, entries: &Entries| {
            let lines = edited.iter().map(|path| index_line(path, entries.get(path), &start));
            self.git.run_with(index, &["update-index", "-z", "--index-info"], lines.collect::<String>().as_bytes())
        };
        let mut others = to.clone();
        if !edited.is_empty() {
            let folder = tempfile::tempdir()?;
            let apart = self.index_from_tree(&folder, Some(to))?;
            switch(&apart, &old)?;
            others = git::text(&self.git.run(&apart, &["write-tree", "--missing-ok"])?)?;
        }
        if self.kind == Kind::Inplace {
            self.unstage(from.as_deref(), &(&self.staged()? & &self.changes(to, Remote::Own)?))?;
            self.run(&["read-tree", "-i", "-m", &start, to])?;
        } else {
            self.run(&["update-ref", &recovery.writing, &others])?;
            self.run(&["read-tree", "-m", "-u", &start, &others])?;
        }
        if !edited.is_empty() {
            switch(&self.repo, &new)?;
        }
        let (from, mark) = (from.as_deref().unwrap_or_default(), recovery.mark(step));
        let Recovery { branch, writing, .. } = recovery;
        self.move_refs("folay pull", &format!("update {branch} {to} {from}\ndelete {mark}\ndelete {writing}\n"))
    }

    /// Joins commits of both sides in the files, and leaves to the user what no rule decides. `edited` are paths of a
    /// layer in place whose files hold edits. Git leaves files alone that such a layer does not supply, apart from a few
    /// cases that are undone here.
    pub fn merge(&self, way: &Unsettled, from: Remote, edited: &BTreeSet<RelPath>) -> Result<()> {
        let Unsettled { onto, stopped_at, joined } = way;
        let subtree = self.dir.as_ref().filter(|_| from == Remote::Upstream).map(|dir| format!("-Xsubtree={dir}"));
        let first = stopped_at.as_ref().map(|commit| format!("{commit}^"));
        let mut action = if self.kind == Kind::Inplace { vec!["-c", "core.fileMode=false"] } else { Vec::new() };
        match &first {
            Some(first) => action.extend(["rebase", "-q", "--no-autostash", "--onto", onto, first]),
            None => {
                action.extend(["merge", "-q", "--ff", "--no-edit", "--no-autostash", "--allow-unrelated-histories"]);
                action.extend(subtree.as_deref().into_iter().chain([onto.as_str()]));
            }
        }
        let colliding = self.mask_colliding_dirs(onto)?;
        let hidden = self.hidden_changes(onto)?;
        let unseen = &(&joined.open & &hidden) - edited;
        ensure!(
            unseen.is_empty(),
            "{} changed on both sides, and the project has another file there now. Pull where it has not, for example \
             on another branch",
            listed(&unseen)
        );
        let files = Files::open(&self.repo.work_tree)?;
        let remembered = files.remember(self.worktree_roots(&hidden - &colliding))?;
        self.run(&["update-ref", &self.recovery()?.merging, onto])?;
        let left = self.leave_open(&action, joined);
        if left.is_err() {
            self.end_merge(onto)?;
        }
        files.put_back(remembered)?;
        left?;
        self.ensure_no_merge()
    }

    fn leave_open(&self, action: &[&str], joined: &Joined) -> Result<()> {
        let output = self.git.try_run(&self.repo, action)?;
        if self.unmerged()?.is_empty() {
            if self.in_merge_or_rebase()? {
                self.abort()?;
            }
            ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr).trim());
        } else {
            self.join_split_conflicts()?;
            self.settle(joined)?;
        }
        self.run(&["update-ref", "-d", &self.recovery()?.merging]).map(drop)
    }

    /// Puts what rules decided into the index and the files. These commands write the files first, and git can abort the
    /// merge at any time.
    fn settle(&self, joined: &Joined) -> Result<()> {
        let entries = self.tree(&joined.tree, &joined.decided)?;
        let is_seen = |path: &&RelPath| self.kind != Kind::Inplace || self.supplied(path);
        let (seen, hidden): (Vec<_>, Vec<_>) = joined.decided.iter().partition(is_seen);
        let (there, gone): (Vec<_>, Vec<_>) = seen.into_iter().partition(|path| entries.contains_key(*path));
        self.git.run_on(&self.repo, &["checkout", "-q", &joined.tree], there)?;
        self.git.run_on(&self.repo, &["rm", "-q", "-f", "--ignore-unmatch"], gone)?;
        if !hidden.is_empty() {
            let lines: String = hidden.iter().map(|path| index_line(path, entries.get(*path), &joined.tree)).collect();
            self.git.run_with(&self.repo, &["update-index", "-z", "--index-info"], lines.as_bytes())?;
            self.mask(&self.repo, &hidden.into_iter().filter(|path| entries.contains_key(*path)).cloned().collect())?;
        }
        Ok(())
    }

    /// Ends what is left of a merge that the user was not told about.
    fn end_merge(&self, commit: &str) -> Result<()> {
        if self.is_merging(commit)? {
            self.abort()?;
        } else {
            self.mend(&Step { from: self.start()?, to: commit.to_owned() })?;
        }
        self.run(&["update-ref", "-d", &self.recovery()?.merging]).map(drop)
    }

    /// The merge of two commits, computed without touching a file. The commit that both come from is for git to find if
    /// it is not given.
    fn join(&self, ours: &str, theirs: &str, base: Option<&str>, judge: &mut Judge<'_>) -> Result<Joined> {
        let (tree, stages) = self.merge_tree(ours, theirs, base)?;
        if stages.is_empty() {
            return Ok(Joined { tree, ..Joined::default() });
        }
        let mut lines = String::new();
        let mut clashes: BTreeMap<RelPath, [Option<Entry>; 3]> = BTreeMap::new();
        for (path, stage, entry) in stages {
            // Where the other side has a link or a folder, git calls a file by its side.
            let own = [ours, theirs].iter().find_map(|side| path.as_str().strip_suffix(side)?.strip_suffix('~'));
            let own = own.map(RelPath::parse).transpose()?;
            if own.is_some() {
                lines += &index_line(&path, None, &tree);
            }
            let sides = clashes.entry(own.unwrap_or(path)).or_default();
            sides.get_mut(stage - 1).context("git has three stages")?.get_or_insert(entry);
        }
        let files = self.git.paths(&self.repo, &["ls-tree", "-r", "--name-only", "-z", &tree])?;
        let (mut decided, mut open) = (BTreeSet::new(), BTreeSet::new());
        for (path, [base, ours, theirs]) in clashes {
            let (mine, other) = if judge.mine == 2 { (ours, theirs) } else { (theirs, ours) };
            // Only a person can tell what becomes of a file and a folder with one name.
            let own = self.within(&path).filter(|_| !files.iter().any(|file| file.is_below(&path)));
            let entry = match (own.as_ref().map(|own| judge.rules.for_path(own)), mine, other) {
                (Some(rule @ (Conflict::Mine | Conflict::Theirs)), mine, other) => {
                    let blob = |entry: Option<&Entry>| entry.map(|entry| self.blob(entry)).transpose();
                    let (content, theirs) = (blob(mine.as_ref())?, blob(other.as_ref())?);
                    let (side, winner) = if rule == Conflict::Mine { ("--ours", mine) } else { ("--theirs", other) };
                    let merged = match (&content, &theirs) {
                        (Some(content), Some(theirs)) => self
                            .git
                            .merge_file(content, blob(base.as_ref())?.as_ref(), theirs, "theirs", Some(side))
                            .ok(),
                        _ => None,
                    };
                    if rule == Conflict::Theirs {
                        judge.given_up.extend(own.zip(content));
                    }
                    match (winner, merged) {
                        (Some((mode, _)), Some(Content::File { bytes, .. })) => {
                            let write = ["hash-object", "-w", "--stdin", "--no-filters"];
                            Some((mode, git::text(&self.git.run_with(&self.repo, &write, &bytes)?)?))
                        }
                        (winner, _) => winner,
                    }
                }
                // Of a change and a removal, the change stays.
                (Some(_), Some(one), None) | (Some(_), None, Some(one)) => Some(one),
                _ => {
                    open.insert(path);
                    continue;
                }
            };
            lines += &index_line(&path, entry.as_ref(), &tree);
            decided.insert(path);
        }
        let folder = tempfile::tempdir()?;
        let apart = self.index_from_tree(&folder, Some(&tree))?;
        self.git.run_with(&apart, &["update-index", "-z", "--index-info"], lines.as_bytes())?;
        Ok(Joined { tree: git::text(&self.git.run(&apart, &["write-tree", "--missing-ok"])?)?, decided, open })
    }

    /// The tree that git makes of two commits, and the versions of the paths that it could not merge.
    fn merge_tree(&self, ours: &str, theirs: &str, base: Option<&str>) -> Result<(String, Vec<Stage>)> {
        let failed = |output: &Output| String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if self.git.version >= if base.is_some() { (2, 40) } else { (2, 38) } {
            let base = base.map(|base| format!("--merge-base={base}"));
            let mut args = vec!["merge-tree", "--write-tree", "-z", "--no-messages"];
            args.extend(["--allow-unrelated-histories"].into_iter().chain(base.as_deref()).chain([ours, theirs]));
            let output = self.git.try_run(&self.repo, &args)?;
            ensure!(output.status.code().is_some_and(|code| code < 2), "{}", failed(&output));
            let end = output.stdout.iter().position(|byte| *byte == 0).context("git named no tree")?;
            let (tree, stages) = output.stdout.split_at(end);
            return Ok((git::text(tree)?, stages_in(stages)?));
        }
        let temp = tempfile::tempdir()?;
        let mut preview = self.with_index(&temp)?;
        preview.work_tree = temp.path().join("tree");
        fs::create_dir(&preview.work_tree)?;
        preview.git_dir = Some(self.data(".")?);
        // Leave the other folders of a partial clone out of this checkout too. Their blobs are not on disk.
        if self.kind != Kind::Own {
            preview.config.insert("core.sparseCheckout".to_owned(), "false".to_owned());
        }
        self.git.run(&preview, &["read-tree", "--reset", "-u", ours])?;
        let found = if base.is_none() { self.ask(&["merge-base", ours, theirs])? } else { None };
        let mut args = vec!["merge-recursive"];
        args.extend(base.or(found.as_deref()));
        args.extend(["--", ours, theirs]);
        let output = self.git.try_run(&preview, &args)?;
        ensure!(output.status.code().is_some_and(|code| code < 2), "{}", failed(&output));
        let stages = stages_in(&self.git.run(&preview, &["ls-files", "-u", "-z"])?)?;
        let lines: String = stages.iter().map(|(path, ..)| index_line(path, None, ours)).collect();
        self.git.run_with(&preview, &["update-index", "-z", "--index-info"], lines.as_bytes())?;
        Ok((git::text(&self.git.run(&preview, &["write-tree", "--missing-ok"])?)?, stages))
    }

    /// The commits up to `start` put on top of another one, as a rebase does it, without touching a file.
    fn replay(&self, start: &str, onto: &str, judge: &mut Judge<'_>) -> Result<Unsettled> {
        let mut done = Unsettled { onto: onto.to_owned(), stopped_at: None, joined: Joined::default() };
        let range = format!("{onto}..{start}");
        let commits = git::text(&self.run(&["rev-list", "--reverse", "--no-merges", "--topo-order", &range])?)?;
        for commit in commits.lines() {
            let parent =
                self.commit_of(&format!("{commit}^"))?.context("a commit without a parent cannot be rebased")?;
            done.joined = self.join(&done.onto, commit, Some(&parent), judge)?;
            if !done.joined.open.is_empty() {
                done.stopped_at = Some(commit.to_owned());
                break;
            }
            let tree = &done.joined.tree;
            if self.ask(&["rev-parse", &format!("{}^{{tree}}", done.onto)])?.as_ref() == Some(tree) {
                continue;
            }
            let (people, text) = self.made_by(commit)?;
            let mut repo = self.repo.clone();
            repo.env.extend(people.into_iter().filter(|(key, _)| key.starts_with("GIT_AUTHOR")));
            done.onto = self.commit_tree(tree, &[&done.onto], text.trim_end(), &repo)?;
        }
        Ok(done)
    }

    fn commit_tree(&self, tree: &str, parents: &[&str], text: &str, repo: &Repo) -> Result<String> {
        let mut args = vec!["commit-tree", tree, "-m", text];
        args.extend(parents.iter().flat_map(|parent| ["-p", parent]));
        if self.config("commit.gpgsign")?.is_some_and(|value| !matches!(value, "false" | "no" | "off" | "0")) {
            args.push("-S");
        }
        git::text(&self.git.run(repo, &args)?)
    }

    /// Paths that either side changed in a layer in place and whose files here are others.
    fn hidden_changes(&self, other: &str) -> Result<BTreeSet<RelPath>> {
        if self.kind != Kind::Inplace {
            return Ok(BTreeSet::new());
        }
        let supplied = &self.paths(&["ls-files", "-z"])? - &self.masked()?;
        let changed = match self.ask(&["merge-base", "HEAD", other])? {
            Some(base) => {
                let changed = |side: &str| self.paths(&["diff", "--name-only", "--no-renames", "-z", &base, side]);
                &changed("HEAD")? | &changed(other)?
            }
            None => self.paths(&["ls-tree", "-r", "--name-only", "-z", other])?,
        };
        Ok(&changed - &supplied)
    }

    /// Commits what is staged or, if nothing is, what `stage` stages. `chosen` remembers what the user had staged for
    /// another attempt.
    pub fn push(
        &self,
        edited: bool,
        message: Option<&str>,
        trailers: &[String],
        chosen: &mut Option<BTreeSet<RelPath>>,
        stage: &Fill<'_>,
    ) -> Result<Pushed> {
        if self.facts()?.branch.is_none() {
            ensure!(
                !edited && self.uncommitted()?.is_empty(),
                "it is at {}, which is no branch, and edits cannot be sent there",
                self.ask(&["describe", "--tags", "--always"])?.unwrap_or_default()
            );
            return Ok(Pushed::Nothing);
        }
        self.ensure_no_clash()?;
        let last = match self.commit(message, trailers, chosen, stage)? {
            Pushed::Ready(last) => last,
            other => return Ok(other),
        };
        let Some(upstream) = self.upstream()? else {
            self.finish_push()?;
            return Ok(Pushed::Kept);
        };
        // Commits that do not concern the layer are not folay's to send, though they go along with those that do.
        let ahead = format!("{}..{last}", upstream.tracking());
        let is_ahead = self.ask(&["rev-list", "--count", &ahead, "--", &self.scope()])?.as_deref() != Some("0");
        Ok(if is_ahead { Pushed::Ready(last) } else { Pushed::Nothing })
    }

    /// Sends the commits up to this one. The one of folay is taken back if it does not arrive.
    pub fn deliver(&self, last: &str) -> Result<Pushed> {
        let upstream = self.upstream()?.context("there is no remote")?;
        let arrived = self.send_to(&upstream, last);
        if matches!(arrived, Ok(true)) {
            self.finish_push()?;
        } else {
            self.take_back()?;
        }
        Ok(if arrived? { Pushed::Sent } else { Pushed::Refused })
    }

    /// Ends what a run that was cut short left. A step that it began is handed back, to be carried out from the start. A
    /// merge of the user stays, and a step has to wait for its end.
    pub fn tidy(&self) -> Result<Option<Step>> {
        self.take_back()?;
        let recovery = self.recovery()?;
        let refs = ["for-each-ref", "--format=%(refname) %(objectname)", &recovery.worktree];
        let marks = git::text(&self.run(&refs)?)?;
        let (mut begun, mut writing) = (None, None);
        for (mark, commit) in marks.lines().filter_map(|line| line.split_once(' ')) {
            if mark != recovery.merging && !mark.starts_with(&recovery.step) {
                // Git can carry the partly updated index and files across a switch to another branch.
                if mark.ends_with("/step/writing") {
                    ensure!(
                        self.run(&["status", "--porcelain", "-z"])?.is_empty(),
                        "return to the previous checkout branch and finish its interrupted pull first"
                    );
                }
                continue;
            }
            let step = Step { from: self.start()?, to: commit.to_owned() };
            if mark == recovery.merging {
                self.end_merge(commit)?;
            } else if mark == recovery.writing {
                writing = Some(step);
            } else if mark == recovery.mark(&step) {
                begun = Some(step);
            } else {
                self.run(&["update-ref", "-d", mark])?;
            }
        }
        if self.in_merge_or_rebase()? {
            return Ok(None);
        }
        if begun.is_some() {
            self.ensure_index_free()?;
        }
        if let Some(step) = writing {
            if begun.is_some() {
                self.mend(&step)?;
            }
            self.run(&["update-ref", "-d", &recovery.writing])?;
        }
        Ok(begun)
    }

    /// Turns the commit of folay that did not reach the remote into edits again, also after a push that was cut short.
    /// One that the user went on from stays.
    fn take_back(&self) -> Result<()> {
        let Some((mark, own)) = self.pending_push()? else { return Ok(()) };
        let (before, head) = (self.commit_of(&format!("{own}^"))?, self.head_commit()?);
        let has_arrived = match self.upstream()? {
            Some(upstream) => self.is_ancestor(&own, &upstream.tracking())?,
            None => false,
        };
        let is_last = head.as_ref() == Some(&own) && !has_arrived && !self.in_merge_or_rebase()?;
        // The branch is still here if folay was killed before it moved. The index comes first, since a git of the user
        // that commits holds it.
        let recovery = self.recovery()?;
        if mark == recovery.own && (is_last || head == before) {
            let start = self.tree_of(before.as_deref())?;
            let changed = ["diff", "--name-only", "--no-renames", "-z", &start, &own];
            self.unstage(before.as_deref(), &self.paths(&changed)?)?;
            if self.kind != Kind::Inplace {
                self.make_known(&self.paths(&[&changed[..], &["--diff-filter=A"]].concat())?)?;
            }
        }
        let back = format!("update {} {} {own}\n", recovery.branch, before.unwrap_or_default());
        self.move_refs("folay push: taken back", &format!("{}delete {mark} {own}\n", if is_last { &back } else { "" }))
    }

    /// Returns false if the remote has commits that are missing here.
    fn send_to(&self, upstream: &Upstream, commit: &str) -> Result<bool> {
        // Merges and commits made with `folay git` may have bypassed automatic staging.
        let entries = self.entries(Some(commit))?;
        let mut refused = self.escaping_links(&entries)?;
        if !refused.is_empty()
            && let Some(base) = self.commit_of(&upstream.tracking())?
        {
            let previous = self.entries(Some(&base))?;
            refused.retain(|path| entries.get(path) != previous.get(path));
        }
        ensure!(refused.is_empty(), "{}: symlink points outside the layer or into .git", listed(&refused));
        // Only a fast-forward of the branch we saw can succeed. The lease also catches deletion between
        // fetch and push, which Git would otherwise take as permission to create the branch anew.
        let branch = format!("refs/heads/{}", upstream.branch);
        let last = match self.commit_of(&upstream.tracking())? {
            Some(last) => Some(last),
            None => self.commit_of(&upstream.loaded())?,
        };
        if let Some(last) = &last
            && !self.is_ancestor(last, commit)?
        {
            return Ok(false);
        }
        let target = format!("{commit}:{branch}");
        let lease = format!("--force-with-lease={branch}:{}", last.as_deref().unwrap_or_default());
        let args = ["push", "--porcelain", "--progress", &lease, "--", &upstream.remote, &target];
        let output = self.git.network(&self.repo, &args, false)?;
        // Two pushes at the same moment can both find the branch where they expect it, and one then finds it locked.
        let says = |text: &[u8], what: &str| String::from_utf8_lossy(text).contains(what);
        let behind = says(&output.stdout, "[rejected]")
            || says(&output.stdout, "incorrect old value")
            || says(&output.stderr, "cannot lock ref");
        ensure!(output.status.success() || behind, "{}", String::from_utf8_lossy(&output.stderr).trim());
        if !behind {
            self.run(&["update-ref", &upstream.loaded(), commit])?;
        }
        Ok(!behind)
    }

    /// Puts one commit on the branch, or says that the branch moved.
    fn commit(
        &self,
        message: Option<&str>,
        trailers: &[String],
        chosen: &mut Option<BTreeSet<RelPath>>,
        stage: &Fill<'_>,
    ) -> Result<Pushed> {
        if self.in_merge()? {
            // Git commits a merge only as a whole.
            self.run(&["commit", "-q", "--no-edit"])?;
        }
        let start = self.start()?;
        let staged = if self.kind == Kind::Checkout { BTreeSet::new() } else { self.staged()? };
        let is_all = chosen.is_none() && staged.is_empty();
        let folder = tempfile::tempdir()?;
        // An index of its own leaves alone what the user has staged elsewhere, and what is not complete yet.
        let index = if is_all { self.index_from_tree(&folder, start.as_deref())? } else { self.repo.clone() };
        if is_all {
            stage(&index, None)?;
        } else if chosen.is_none() {
            *chosen = Some(staged);
        }
        let tree = git::text(&self.git.run(&index, &["write-tree", "--missing-ok"])?)?;
        let before = self.tree_of(start.as_deref())?;
        let paths = self.paths(&["diff", "--name-only", "--no-renames", "-z", &before, &tree])?;
        if paths.is_empty() {
            return Ok(start.map_or(Pushed::Nothing, Pushed::Ready));
        }
        let refused = &self.escaping_links(&self.entries(Some(&tree))?)? & &paths;
        ensure!(refused.is_empty(), "{}: symlink points outside the layer or into .git", listed(&refused));
        let message = message.map_or_else(|| format!("Update {}", listed(&paths)), str::to_owned);
        let parents: Vec<_> = start.iter().map(String::as_str).collect();
        let own = self.commit_tree(&tree, &parents, &with_trailers(message, trailers), &self.repo)?;
        self.check_branch()?;
        let recovery = self.recovery()?;
        self.run(&["update-ref", if is_all { &recovery.own } else { &recovery.picked }, &own])?;
        if is_all && self.kind != Kind::Inplace {
            // The user can commit the index at any moment, and what it lacks then would be removed.
            self.run(&["reset", "-q", &own, "--", &self.scope()])?;
        }
        let from = start.as_deref().unwrap_or_default();
        let moved = self.move_refs("folay push", &format!("update {} {own} {from}\n", recovery.branch));
        if moved.is_err() && self.start()? != start {
            return Ok(Pushed::Refused);
        }
        moved?;
        if is_all && self.kind == Kind::Inplace {
            stage(&self.repo, None)?;
        }
        Ok(Pushed::Ready(own))
    }

    /// Runs a command on some of the layer's paths, and nothing if there are none.
    fn with_paths(&self, args: &[&str], paths: &BTreeSet<RelPath>) -> Result<()> {
        self.git.run_on(&self.repo, args, &paths.iter().map(|path| self.full(path)).collect::<Result<Vec<_>>>()?)
    }

    pub fn full(&self, path: &RelPath) -> Result<RelPath> {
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

/// A path as an argument of git in any folder of the repository.
fn from_the_root(path: &RelPath) -> String {
    let is_plain = |c: char| c.is_alphanumeric() || "/._-+@%".contains(c);
    if path.as_str().chars().all(is_plain) {
        format!(":/{path}")
    } else {
        format!("'{}'", path.pathspec().replace('\'', "'\\''"))
    }
}

/// The versions of paths that git could not merge.
fn stages_in(printed: &[u8]) -> Result<Vec<Stage>> {
    let parse = |line: &[u8]| {
        let (facts, path) = std::str::from_utf8(line)?.split_once('\t').context("git named no path")?;
        let [mode, object, stage] = facts.split(' ').collect::<Vec<_>>()[..] else { bail!("unknown stage {facts}") };
        Ok((RelPath::parse(path)?, stage.parse()?, (mode.to_owned(), object.to_owned())))
    };
    printed.split(|byte| *byte == 0).filter(|line| !line.is_empty()).map(parse).collect()
}

fn content(mode: &str, bytes: Vec<u8>) -> Result<Content> {
    if mode == "120000" {
        return Ok(Content::Link(String::from_utf8(bytes)?.into()));
    }
    Ok(Content::File { bytes, executable: cfg!(unix) && mode == "100755", private: false })
}

/// A line for `update-index --index-info`. A path without an entry goes, and that takes an id as long as `id`.
fn index_line(path: &RelPath, entry: Option<&Entry>, id: &str) -> String {
    match entry {
        Some((mode, object)) => format!("{mode} {object}\t{path}\0"),
        None => format!("0 {}\t{path}\0", "0".repeat(id.len())),
    }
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

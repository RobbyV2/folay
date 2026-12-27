use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::config::LayerName;
use crate::files;
use crate::git::{self, Git, Repo};
use crate::path::RelPath;
use crate::plan::CONFIG;

/// Environment variable carrying lock paths already held by an outer folay process.
pub const LOCKED_REPOS_ENV: &str = "FOLAY_LOCKED_REPOS";

/// A content filter can replace bytes, but Git records file type and executable bits separately.
#[derive(Clone, Copy, Debug)]
pub enum IndexMode {
    File { executable: bool },
    Other,
}

/// Git matches sparse patterns using core.ignoreCase, but checkout-index needs the original spelling.
#[derive(Default)]
pub struct Tracked {
    entries: BTreeMap<RelPath, (IndexMode, Option<RelPath>)>,
    pub skipped: BTreeSet<RelPath>,
    ignore_case: bool,
}

impl Tracked {
    pub fn insert(&mut self, path: RelPath, mode: IndexMode) {
        if self.ignore_case {
            self.entries.insert(path.folded(), (mode, Some(path)));
        } else {
            self.entries.insert(path, (mode, None));
        }
    }

    pub fn entry(&self, path: &RelPath) -> Option<(&RelPath, &IndexMode)> {
        let key = self.ignore_case.then(|| path.folded());
        let (name, (mode, original)) = self.entries.get_key_value(key.as_ref().unwrap_or(path))?;
        Some((original.as_ref().unwrap_or(name), mode))
    }

    pub fn get(&self, path: &RelPath) -> Option<&IndexMode> {
        self.entry(path).map(|(_, mode)| mode)
    }

    pub fn contains_key(&self, path: &RelPath) -> bool {
        self.get(path).is_some()
    }

    pub fn claims(&self, path: &RelPath) -> bool {
        self.collisions(path).next().is_some()
    }

    /// A branch can track a private file's parent, the same name or a path below it.
    pub fn collisions(&self, path: &RelPath) -> impl Iterator<Item = &RelPath> {
        let key = if self.ignore_case { path.folded() } else { path.clone() };
        let ancestors = key.folders().find_map(|p| self.entries.get_key_value(&p));
        let prefix = key.clone();
        let tree = self
            .entries
            .range(key.clone()..)
            .take_while(move |(p, _)| p.as_str().starts_with(prefix.as_str()))
            .filter(move |(p, _)| **p == key || p.is_below(&key));
        ancestors.into_iter().chain(tree).map(|(p, (_, original))| original.as_ref().unwrap_or(p))
    }
}

/// The git repository folay places files into.
pub struct Project {
    pub root: PathBuf,
    /// Git's data of this worktree.
    pub git_dir: PathBuf,
    /// Git's data shared by all worktrees. The same as `git_dir` in the main one.
    pub common_dir: PathBuf,
    /// Settings, the same in every worktree.
    pub shared: PathBuf,
    /// What was placed in this worktree, and saved edits.
    pub own: PathBuf,
}

impl Project {
    pub fn find(git: &Git, from: &Path) -> Result<Self> {
        if let Some(project) = Self::discover(git, from)? {
            return Ok(project);
        }
        // A shell inside a linked folder reports its physical path inside the worktree's Git directory.
        let absolute = files::strip_verbatim(&from.canonicalize()?);
        if let Some(working) = absolute.ancestors().find(|p| p.ends_with("folay/working"))
            && let Some(data) = working.parent().and_then(Path::parent)
        {
            let marker = data.join("gitdir");
            let dot_git = if marker.is_file() {
                files::strip_verbatim(&data.join(fs::read_to_string(marker)?.trim_end()))
            } else {
                data.to_owned()
            };
            if let Some(root) = dot_git.parent()
                && let Some(project) = Self::discover(git, root)?
                && project.git_dir == data
            {
                return Ok(project);
            }
        }
        anyhow::bail!("{} is not inside a git repository", from.display())
    }

    fn discover(git: &Git, from: &Path) -> Result<Option<Self>> {
        let asked = ["rev-parse", "--show-toplevel", "--absolute-git-dir", "--git-common-dir"];
        let output = git.try_run(&Repo::at(from), &asked)?;
        if !output.status.success() {
            return Ok(None);
        }
        let printed = git::text(&output.stdout)?;
        let mut lines = printed.lines();
        let mut next = || lines.next().context("git did not name the project's folders");
        let (root, git_dir) = (files::strip_verbatim(Path::new(next()?)), files::strip_verbatim(Path::new(next()?)));
        let common_dir = files::strip_verbatim(&fs::canonicalize(from.join(next()?))?);
        let (shared, own) = (common_dir.join("folay"), git_dir.join("folay"));
        Ok(Some(Self { root, git_dir, common_dir, shared, own }))
    }

    /// The folder with a layer's git data. A dry run makes new ones among its copies.
    pub fn layer(&self, name: &LayerName) -> PathBuf {
        let kept = self.git_dir.join("folay").join("layers").join(name.as_str());
        if kept.exists() { kept } else { self.own.join("layers").join(name.as_str()) }
    }

    /// The same project with folay's records in another folder, where a dry run can change them.
    pub fn with_copies(self, folder: &Path) -> Result<Self> {
        let (shared, own) = (folder.join("shared"), folder.join("own"));
        fs::create_dir_all(&shared)?;
        fs::create_dir_all(&own)?;
        for name in ["config.toml", "accepted"] {
            copy(&self.shared.join(name), &shared.join(name))?;
        }
        for name in ["state.json", "saved", "base", "replaced"] {
            copy(&self.own.join(name), &own.join(name))?;
        }
        Ok(Self { shared, own, ..self })
    }

    pub fn repo(&self) -> Repo {
        Repo::at(&self.root)
    }

    /// The names a template can use. `host` and `owner` are missing without an `origin`.
    pub fn names(&self, git: &Git) -> Result<BTreeMap<&'static str, String>> {
        let ask = |args: &[&str]| git.ask(&self.repo(), args);
        let folder = self.root.file_name().context("the project folder has no name")?;
        let mut names = BTreeMap::from([
            ("os", std::env::consts::OS.to_owned()),
            ("project", folder.to_string_lossy().into_owned()),
        ]);
        if let Some(branch) = ask(&["symbolic-ref", "--short", "-q", "HEAD"])? {
            names.insert("branch", branch);
        }
        if let Some(origin) = ask(&["config", "--get", "remote.origin.url"])? {
            let url = gix_url::parse(origin.as_str()).with_context(|| format!("cannot read the origin {origin}"))?;
            let path = url.path.to_string();
            let path = path.trim_matches('/').trim_end_matches(".git");
            let (owner, name) = path.rsplit_once('/').unwrap_or(("", path));
            if !name.is_empty() {
                names.insert("project", name.to_owned());
            }
            if let Some(host) = url.host() {
                names.insert("host", host.to_owned());
                names.insert("owner", owner.to_owned());
            }
        }
        Ok(names)
    }

    pub fn ignore_case(&self, git: &Git) -> Result<bool> {
        Ok(git.ask(&self.repo(), &["config", "--bool", "core.ignoreCase"])?.as_deref() == Some("true"))
    }

    pub fn tracked(&self, git: &Git) -> Result<Tracked> {
        self.tracked_paths(git, self.ignore_case(git)?, &[])
    }

    pub fn tracked_paths(&self, git: &Git, ignore_case: bool, specs: &[&str]) -> Result<Tracked> {
        let repo = self.repo();
        let mut tracked = Tracked { ignore_case, ..Tracked::default() };
        // A sparse-aware read can clear skip-worktree in memory merely because the private file is present.
        let list = ["-c", "core.sparseCheckout=false", "ls-files", "-t", "--stage", "-z", "--"];
        let output = git.run(&repo, &[list.as_slice(), specs].concat())?;
        let mut intents = None;
        for line in output.split(|b| *b == 0) {
            let Ok(line) = std::str::from_utf8(line) else { continue };
            let Some((info, name)) = line.split_once('\t') else { continue };
            let Some((flag, info)) = info.split_once(' ') else { continue };
            let Ok(path) = RelPath::parse(name) else { continue };
            let Some((mode, object)) = info.split_once(' ') else { continue };
            // Only empty blobs can be placeholders from `git add -N` (SHA-1 or SHA-256).
            if matches!(
                object,
                "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0"
                    | "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813 0"
            ) {
                if intents.is_none() {
                    intents = Some(self.intent_to_add(git, specs)?);
                }
                if intents.as_ref().is_some_and(|names| names.contains(&path)) {
                    continue;
                }
            }
            let mode = match (mode, info.ends_with(" 0")) {
                ("100644", true) => IndexMode::File { executable: false },
                ("100755", true) => IndexMode::File { executable: true },
                _ => IndexMode::Other,
            };
            if flag == "S" {
                tracked.skipped.insert(path.clone());
            }
            tracked.insert(path, mode);
        }
        Ok(tracked)
    }

    /// Compare only staged additions, so this is safe even from inside Git's clean filter.
    /// A genuinely staged empty file belongs to the project. An intent-to-add entry does not.
    fn intent_to_add(&self, git: &Git, specs: &[&str]) -> Result<BTreeSet<RelPath>> {
        let additions = |flag| {
            let args = ["diff", "--cached", "--no-renames", "--name-only", "-z", "--diff-filter=A", flag, "--"];
            git.paths(&self.repo(), &[args.as_slice(), specs].concat())
        };
        let mut paths = additions("--ita-visible-in-index")?;
        if !paths.is_empty() {
            let staged = additions("--ita-invisible-in-index")?;
            paths.retain(|path| !staged.contains(path));
        }
        Ok(paths)
    }

    /// Files the project does not track below these pathspecs, hidden ones too, and folders that are repositories of
    /// their own.
    pub fn untracked(&self, git: &Git, pathspecs: &[String]) -> Result<(BTreeSet<RelPath>, BTreeSet<RelPath>)> {
        let args = ["ls-files", "-z", "-o", "--"].into_iter().chain(pathspecs.iter().map(String::as_str));
        let printed = if pathspecs.is_empty() { Vec::new() } else { git.run(&self.repo(), &args.collect::<Vec<_>>())? };
        let names = printed.split(|byte| *byte == 0).filter_map(|name| std::str::from_utf8(name).ok());
        let (folders, files): (Vec<_>, Vec<_>) = names.partition(|name| name.ends_with('/'));
        let parse = |names: Vec<&str>| {
            names.iter().filter_map(|name| RelPath::parse(name.trim_end_matches('/')).ok()).collect()
        };
        Ok((parse(files), parse(folders)))
    }

    /// The project's own version of a file it tracks, as git would write it into the folder without folay.
    pub fn version(&self, git: &Git, path: &RelPath) -> Result<Vec<u8>> {
        let unfiltered = ["-c", "filter.folay.required=false", "-c", "filter.folay.smudge="];
        git.run(&self.repo(), &[unfiltered.as_slice(), &["cat-file", "--filters", &format!(":{path}")]].concat())
    }

    /// The text of the `folay.toml` the project itself tracks, in the version of its index. Empty without one.
    pub fn settings(&self, git: &Git) -> Result<String> {
        let output = git.try_run(&self.repo(), &["show", &format!(":{CONFIG}")])?;
        if output.status.success() { Ok(String::from_utf8(output.stdout)?) } else { Ok(String::new()) }
    }

    /// A preview reads under any existing locks without creating or changing the project's files.
    pub fn read_lock(&self) -> Result<ProjectLock> {
        let mut held = Vec::new();
        for folder in self.lock_folders() {
            match File::open(folder.join("lock")) {
                Ok(file) => {
                    file.lock_shared()?;
                    held.push(file);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(ProjectLock { _held: held })
    }

    fn lock_folders(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.shared.as_path()).chain((self.shared != self.own).then_some(self.own.as_path()))
    }

    /// Held while folay works in this repository and worktree. Locks shared data first so worktrees never race.
    pub fn lock(&self) -> Result<ProjectLock> {
        let mut held = Vec::new();
        for folder in self.lock_folders() {
            create_private(folder)?;
            held.push(lock(&folder.join("lock"))?);
        }
        Ok(ProjectLock { _held: held })
    }

    /// A busy project must not stall the watcher.
    pub fn try_lock(&self) -> Result<Option<ProjectLock>> {
        let mut held = Vec::new();
        for folder in self.lock_folders() {
            create_private(folder)?;
            let Some(file) = try_lock_once(&folder.join("lock"))? else { return Ok(None) };
            held.push(file);
        }
        Ok(Some(ProjectLock { _held: held }))
    }
}

pub struct ProjectLock {
    _held: Vec<File>,
}

fn try_lock_once(path: &Path) -> Result<Option<File>> {
    let file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Waits for another folay that holds the lock. It ends with the file's last handle.
pub fn lock(path: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            eprintln!("Waiting for another folay");
            file.lock()?;
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    Ok(file)
}

/// Creates a folder that only its owner can look into. It holds copies of files that others may not read.
fn create_private(folder: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder).with_context(|| format!("cannot create {}", folder.display()))?;
    ensure!(folder.symlink_metadata()?.is_dir(), "{} must be a directory", folder.display());
    crate::access::apply(folder, &crate::access::Access::Private)
}

/// Saved edits can be dangling links or point at folders. Copy their text without walking the target.
fn copy(from: &Path, to: &Path) -> Result<()> {
    let meta = match from.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if meta.is_symlink() {
        let target = fs::read_link(from)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, to)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::{FileTypeExt, symlink_dir, symlink_file};
            if meta.file_type().is_symlink_dir() {
                symlink_dir(target, to)?;
            } else {
                symlink_file(target, to)?;
            }
        }
    } else if meta.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let name = entry?.file_name();
            copy(&from.join(&name), &to.join(&name))?;
        }
    } else if meta.is_file() {
        fs::copy(from, to)?;
    }
    Ok(())
}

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
        let asked = ["rev-parse", "--show-toplevel", "--absolute-git-dir", "--git-common-dir"];
        let output = git.try_run(&Repo::at(from), &asked)?;
        ensure!(output.status.success(), "{} is not inside a git repository", from.display());
        let printed = git::text(&output.stdout)?;
        let mut lines = printed.lines();
        let mut next = || lines.next().context("git did not name the project's folders");
        let (root, git_dir) = (files::strip_verbatim(Path::new(next()?)), files::strip_verbatim(Path::new(next()?)));
        let common_dir = files::strip_verbatim(&fs::canonicalize(from.join(next()?))?);
        let (shared, own) = (common_dir.join("folay"), git_dir.join("folay"));
        Ok(Self { root, git_dir, common_dir, shared, own })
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

    pub fn tracked(&self, git: &Git) -> Result<BTreeMap<RelPath, IndexMode>> {
        let output = git.run(&self.repo(), &["ls-files", "--stage", "-z"])?;
        let entries = output.split(|b| *b == 0).filter_map(|line| {
            let (info, path) = std::str::from_utf8(line).ok()?.split_once('\t')?;
            let mode = match (info.split_once(' ')?.0, info.ends_with(" 0")) {
                ("100644", true) => IndexMode::File { executable: false },
                ("100755", true) => IndexMode::File { executable: true },
                _ => IndexMode::Other,
            };
            Some((RelPath::parse(path).ok()?, mode))
        });
        Ok(entries.collect())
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

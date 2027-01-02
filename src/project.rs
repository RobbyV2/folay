use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use etcetera::BaseStrategy as _;

use crate::config::{LayerName, user_config_dir};
use crate::files::{self, Content};
use crate::git::{self, Git, Repo};
use crate::path::RelPath;
use crate::plan::CONFIG;

/// What a template can call the project.
type Names = BTreeMap<&'static str, String>;

pub(crate) fn device_names() -> Names {
    let mut names =
        BTreeMap::from([("os", std::env::consts::OS.to_owned()), ("arch", std::env::consts::ARCH.to_owned())]);
    if let Ok(hostname) = hostname::get()
        && let Some(name) = hostname.to_str().filter(|name| !name.is_empty())
    {
        names.insert("hostname", name.to_owned());
    }
    if let Ok(dirs) = etcetera::base_strategy::choose_native_strategy() {
        for (key, path) in [
            ("home", Some(dirs.home_dir().to_owned())),
            ("config_dir", Some(dirs.config_dir())),
            ("data_dir", Some(dirs.data_dir())),
            ("cache_dir", Some(dirs.cache_dir())),
            ("state_dir", dirs.state_dir()),
            ("runtime_dir", dirs.runtime_dir()),
        ] {
            if let Some(path) = path.as_deref().and_then(|path| path.components().as_path().to_str()) {
                names.insert(key, path.to_owned());
            }
        }
    }
    names
}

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
    /// The index that this was read from.
    index: Option<IndexStamp>,
}

/// Git replaces its index as a whole.
#[derive(PartialEq, Eq)]
pub(crate) struct IndexStamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    ino: u64,
}

/// Git is changing files of the project, or did so since its index was read.
#[derive(Debug)]
pub struct GitIsWriting;

impl fmt::Display for GitIsWriting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("git is at work in this project and holds its index.lock. Run it again when git is done")
    }
}

impl std::error::Error for GitIsWriting {}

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

#[derive(Default)]
struct Config {
    ignore_case: bool,
    origin: Option<String>,
}

/// A checkout or a folder with a private, empty index outside it.
#[derive(Clone)]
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
    plain: bool,
}

/// A replacement at an old path must not inherit its edits or cleanup jobs.
#[derive(PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Folder {
    root: PathBuf,
    inode: u64,
    created: Option<SystemTime>,
}

impl Folder {
    fn at(root: &Path) -> Result<Self> {
        use cap_fs_ext::MetadataExt;
        let dir = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
        let meta = dir.dir_metadata()?;
        let created = meta.created().ok().map(cap_std::time::SystemTime::into_std);
        Ok(Self { root: root.to_owned(), inode: meta.ino(), created })
    }

    fn data(folders: &Path, root: &Path) -> PathBuf {
        folders.join(format!("{:.24}", blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex().as_str()))
    }

    fn read(data: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&fs::read(data.join("folder"))?)?)
    }
}

impl Project {
    /// Only this user's explicit registration can make an ordinary folder a project.
    pub fn init(git: &Git, from: &Path, dry_run: bool) -> Result<()> {
        let root = files::strip_verbatim(&from.canonicalize()?);
        let config = files::strip_verbatim(&std::path::absolute(user_config_dir()?)?);
        ensure!(
            !config.starts_with(&root) && !root.starts_with(&config),
            "choose a folder separate from {}",
            config.display()
        );
        ensure!(
            !git.try_run(&Repo::at(&root), &["rev-parse", "--git-dir"])?.status.success()
                && !root.ancestors().any(|path| path.join(".git").exists()),
            "inside a git repository, use folay clone directly"
        );
        if let Some(project) = Self::registered(&root)? {
            ensure!(project.root == root, "already inside {}", project.root.display());
            println!("Already initialized {}", root.display());
            return Ok(());
        }
        let folders = config.join("folders");
        let data = Folder::data(&folders, &root);
        if folders.is_dir() {
            for other in fs::read_dir(&folders)? {
                let other = other?.path();
                if other.join("folder").is_file() {
                    let child = Folder::read(&other)?.root;
                    ensure!(!child.starts_with(&root) || !child.is_dir(), "already contains {}", child.display());
                }
            }
        }
        if dry_run {
            println!("Would initialize {} in {}", root.display(), data.display());
            return Ok(());
        }
        create_private(&folders)?;
        let temp = tempfile::tempdir_in(&folders)?;
        let repo = Repo { git_dir: Some(temp.path().to_owned()), ..Repo::at(&root) };
        git.run(&repo, &["init", "-q", "--template="])?;
        create_private(&temp.path().join("folay"))?;
        fs::write(temp.path().join("folder"), serde_json::to_vec(&Folder::at(&root)?)?)?;
        fs::rename(temp.path(), &data)?;
        println!("Initialized {} in {}", root.display(), data.display());
        Ok(())
    }

    fn registered(from: &Path) -> Result<Option<Self>> {
        let folders = user_config_dir()?.join("folders");
        if !folders.is_dir() {
            return Ok(None);
        }
        let folders = files::strip_verbatim(&folders.canonicalize()?);
        for root in from.ancestors() {
            if root.join(".git").exists() {
                break;
            }
            let data = Folder::data(&folders, root);
            if data.is_dir() {
                ensure!(
                    !data.is_symlink() && Folder::read(&data)? == Folder::at(root)?,
                    "{} was replaced. Move its old records from {} before running folay init again",
                    root.display(),
                    data.display()
                );
                return Ok(Some(Self::new(root.to_owned(), data.clone(), data, true)));
            }
        }
        Ok(None)
    }

    pub fn is_plain(&self) -> bool {
        self.plain
    }

    /// A plain folder's empty index knows nothing about a checkout under it.
    pub fn check_paths<'a>(&self, paths: impl IntoIterator<Item = &'a RelPath>) -> Result<()> {
        if self.is_plain() {
            let mut seen = BTreeSet::new();
            for path in paths {
                for part in path.above().chain([path.as_str()]) {
                    if !seen.insert(part) {
                        continue;
                    }
                    let dir = self.root.join(part);
                    if dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                        ensure!(
                            !(dir.join(".git").try_exists()?
                                || dir.join("HEAD").is_file() && dir.join("objects").is_dir()),
                            "{part} is a separate repository"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn find(git: &Git, from: &Path) -> Result<Self> {
        Self::lookup(git, from)?.with_context(|| {
            format!("{} is not inside a git repository. Run folay init to use an ordinary folder", from.display())
        })
    }

    /// Only absence, never a broken registration, permits a search for other projects.
    pub fn lookup(git: &Git, from: &Path) -> Result<Option<Self>> {
        if let Some(project) = Self::discover(git, from)? {
            if !project.is_plain()
                && user_config_dir()?.join("folders").is_dir()
                && let Some(old) = Self::registered(&files::strip_verbatim(&from.canonicalize()?))?
            {
                anyhow::bail!(
                    "{} is now inside {}. Move its old records from {} before using the checkout",
                    old.root.display(),
                    project.root.display(),
                    old.git_dir.display()
                );
            }
            return Ok(Some(project));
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
                return Ok(Some(project));
            }
        }
        Self::registered(&absolute)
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
        // Git can discover the private repository when invoked from a directory link.
        if common_dir.parent().is_some_and(|dir| dir.ends_with("folders"))
            && let Some(registered) = Self::registered(&files::strip_verbatim(&root.canonicalize()?))?
            && registered.git_dir == common_dir
        {
            return Ok(Some(registered));
        }
        Ok(Some(Self::new(root, git_dir, common_dir, false)))
    }

    fn new(root: PathBuf, git_dir: PathBuf, common_dir: PathBuf, plain: bool) -> Self {
        let (shared, own) = (common_dir.join("folay"), git_dir.join("folay"));
        Self { root, git_dir, common_dir, shared, own, plain }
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
        Repo { git_dir: self.is_plain().then(|| self.git_dir.clone()), ..Repo::at(&self.root) }
    }

    /// Asks git for all at once. Names that cannot be read must not keep the caller from what it does with the rest.
    pub fn look(&self, git: &Git) -> Result<(Tracked, Result<Names>)> {
        std::thread::scope(|scope| {
            let stamp = self.index_stamp();
            let index = scope.spawn(|| self.index(git, &[]));
            let branch = scope.spawn(|| self.branch(git));
            let config = self.config(git)?;
            let mut tracked = self.tracked_in(git, &joined(index)?, config.ignore_case, &[])?;
            tracked.index = stamp;
            Ok((tracked, joined(branch).and_then(|branch| self.names_of(config, branch))))
        })
    }

    pub fn names(&self, git: &Git) -> Result<Names> {
        self.names_of(self.config(git)?, self.branch(git)?)
    }

    pub fn branch(&self, git: &Git) -> Result<Option<String>> {
        if self.is_plain() {
            return Ok(None);
        }
        git.ask(&self.repo(), &["symbolic-ref", "--short", "-q", "HEAD"])
    }

    fn config(&self, git: &Git) -> Result<Config> {
        let keys = ["config", "--null", "--get-regexp", r"^(core\.ignorecase|remote\.origin\.url)$"];
        let mut config = Config::default();
        for setting in git.ask(&self.repo(), &keys)?.unwrap_or_default().split_terminator('\0') {
            match setting.split_once('\n').unwrap_or((setting, "true")) {
                ("core.ignorecase", value) => {
                    config.ignore_case = ["true", "yes", "on", "1"].iter().any(|yes| value.eq_ignore_ascii_case(yes));
                }
                (_, value) => config.origin = Some(value.to_owned()),
            }
        }
        Ok(config)
    }

    /// `host` and `owner` are missing without an `origin`.
    fn names_of(&self, config: Config, branch: Option<String>) -> Result<Names> {
        let folder = self.root.file_name().context("the project folder has no name")?;
        let mut names = device_names();
        names.insert("root", self.root.to_string_lossy().into_owned());
        names.insert("folder", folder.to_string_lossy().into_owned());
        names.insert("project", folder.to_string_lossy().into_owned());
        if let Some(branch) = branch {
            names.insert("branch", branch);
        }
        if let Some(origin) = config.origin {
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
        Ok(self.config(git)?.ignore_case)
    }

    pub fn tracked_paths(&self, git: &Git, ignore_case: bool, specs: &[&str]) -> Result<Tracked> {
        self.tracked_in(git, &self.index(git, specs)?, ignore_case, specs)
    }

    pub(crate) fn index_stamp(&self) -> Option<IndexStamp> {
        let meta = self.git_dir.join("index").metadata().ok()?;
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(&meta);
        Some(IndexStamp {
            modified: meta.modified().ok()?,
            len: meta.len(),
            #[cfg(unix)]
            ino,
        })
    }

    /// Whether git wrote no file since `tracked` was read. It locks its index before the first one and replaces it after
    /// the last.
    pub fn is_still(&self, tracked: &Tracked) -> bool {
        self.index_stamp() == tracked.index && !self.git_dir.join("index.lock").exists()
    }

    /// Whether the project's repository has a content, as it does with all that git writes into the folder.
    pub fn has(&self, git: &Git, path: &RelPath, content: &Content) -> Result<bool> {
        let mut repo = self.repo();
        repo.config.insert("filter.folay.clean".to_owned(), String::new());
        repo.config.insert("filter.folay.required".to_owned(), "false".to_owned());
        repo.env.insert("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned());
        let filter = format!("--path={path}");
        let object = match content {
            Content::File { bytes, .. } => git.run_with(&repo, &["hash-object", "--stdin", &filter], bytes)?,
            Content::Link(target) => {
                git.run_with(&repo, &["hash-object", "--stdin"], target.as_os_str().as_encoded_bytes())?
            }
        };
        Ok(git.ask(&repo, &["cat-file", "-e", std::str::from_utf8(&object)?.trim()])?.is_some())
    }

    fn index(&self, git: &Git, specs: &[&str]) -> Result<Vec<u8>> {
        // A sparse-aware read can clear skip-worktree in memory merely because the private file is present.
        let list = ["-c", "core.sparseCheckout=false", "ls-files", "-t", "--stage", "-z", "--"];
        git.run(&self.repo(), &[list.as_slice(), specs].concat())
    }

    fn tracked_in(&self, git: &Git, index: &[u8], ignore_case: bool, specs: &[&str]) -> Result<Tracked> {
        let mut tracked = Tracked { ignore_case, ..Tracked::default() };
        let mut intents = None;
        for line in index.split(|b| *b == 0) {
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

    /// Files the project does not track below these pathspecs, hidden ones too, and as text those that cannot be part of
    /// an overlay: folders that are repositories of their own, and names that no [`RelPath`] can have.
    pub fn untracked(&self, git: &Git, pathspecs: &[String]) -> Result<(BTreeSet<RelPath>, BTreeSet<String>)> {
        let args = ["ls-files", "-z", "-o", "--"].into_iter().chain(pathspecs.iter().map(String::as_str));
        let printed = if pathspecs.is_empty() { Vec::new() } else { git.run(&self.repo(), &args.collect::<Vec<_>>())? };
        let (mut files, mut others) = (BTreeSet::new(), BTreeSet::new());
        for name in printed.split(|byte| *byte == 0).filter(|name| !name.is_empty()) {
            match std::str::from_utf8(name).ok().and_then(|name| RelPath::parse(name).ok()) {
                Some(path) => drop(files.insert(path)),
                None => drop(others.insert(String::from_utf8_lossy(name).trim_end_matches('/').to_owned())),
            }
        }
        Ok((files, others))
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

    /// The file whose lock the one watcher of a project holds.
    pub fn watched(&self) -> PathBuf {
        self.own.join("watched")
    }

    pub fn watch_lock(&self) -> Result<Option<File>> {
        create_private(&self.own)?;
        let file = self.watched();
        for _ in 0..20 {
            // Somebody who only wants to know whether there is a watcher holds it for a moment.
            if let Some(lock) = try_lock(&file)? {
                return Ok(Some(lock));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(None)
    }

    pub fn is_watched(&self) -> bool {
        try_lock(&self.watched()).is_ok_and(|lock| lock.is_none())
    }
}

pub fn joined<T>(thread: std::thread::ScopedJoinHandle<'_, T>) -> T {
    thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

pub struct ProjectLock {
    _held: Vec<File>,
}

pub fn try_lock(path: &Path) -> Result<Option<File>> {
    let file = lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Waits for another folay that holds the lock. It ends with the file's last handle.
pub fn lock(path: &Path) -> Result<File> {
    if let Some(file) = try_lock(path)? {
        return Ok(file);
    }
    if std::io::stderr().is_terminal() {
        eprintln!("Waiting for another folay");
    }
    let file = lock_file(path)?;
    file.lock()?;
    Ok(file)
}

pub fn lock_file(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.create(true).read(true).write(true).truncate(false);
    options.open(path).with_context(|| format!("cannot open {}", path.display()))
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

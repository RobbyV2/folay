use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, Metadata, OpenOptions, ReadDir};
use tempfile::NamedTempFile;

use crate::path::RelPath;
use crate::plan::Link;

/// Error returned when a layer symlink escapes the project/layer root or enters `.git`.
#[derive(Debug)]
pub struct EscapingLink(pub &'static str);

impl std::fmt::Display for EscapingLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for EscapingLink {}

/// What is at a path: a file, or a link by its text.
#[derive(Debug, Clone)]
pub enum Content {
    /// `private` if only the owner may read it. That is not part of the content, and carried over to new files.
    File {
        bytes: Vec<u8>,
        executable: bool,
        private: bool,
    },
    Link(PathBuf),
}

impl PartialEq for Content {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File { bytes, executable, .. }, Self::File { bytes: others, executable: its, .. }) => {
                bytes == others && executable == its
            }
            (Self::Link(target), Self::Link(other)) => target == other,
            _ => false,
        }
    }
}

impl Eq for Content {}

impl Content {
    pub fn text(text: &str) -> Self {
        Self::File { bytes: text.as_bytes().to_owned(), executable: false, private: false }
    }

    pub fn hash(&self) -> String {
        match self {
            Self::File { bytes, executable: false, .. } => blake3::hash(bytes).to_string(),
            Self::File { bytes, executable: true, .. } => format!("{} executable", blake3::hash(bytes)),
            Self::Link(target) => link_hash(target),
        }
    }

    /// Raw bytes hash ignoring the executable bit (used when `access.mode` controls permissions).
    pub fn bytes_hash(&self) -> String {
        match self {
            Self::File { bytes, .. } => blake3::hash(bytes).to_string(),
            Self::Link(target) => link_hash(target),
        }
    }
}

fn link_hash(target: &Path) -> String {
    format!("link:{}", blake3::hash(target.as_os_str().as_encoded_bytes()).to_hex())
}

/// A folder and the files below it. Nothing outside can be written through it, not even through links in it.
pub struct Files {
    root: PathBuf,
    dir: Dir,
}

/// A FIFO or device must never be opened as an ordinary file.
fn file_or_link(parent: &Dir, name: &Path) -> io::Result<Metadata> {
    let meta = parent.symlink_metadata(name)?;
    if meta.is_file() || meta.is_symlink() {
        Ok(meta)
    } else if meta.is_dir() {
        Err(io::Error::new(ErrorKind::IsADirectory, format!("{} is a directory", name.display())))
    } else {
        Err(io::Error::new(ErrorKind::InvalidInput, "expected a regular file"))
    }
}

impl Files {
    /// The folder is created if it is missing.
    pub fn open(root: &Path) -> Result<Self> {
        let open = || {
            fs::create_dir_all(root)?;
            Dir::open_ambient_dir(root, ambient_authority())
        };
        let dir = open().with_context(|| format!("cannot open the folder {}", root.display()))?;
        Ok(Self { root: root.to_owned(), dir })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A layer's optional subdirectory follows the same rules as paths inside it.
    pub fn open_below(base: &Path, root: &Path, create: bool) -> Result<Self> {
        let base_dir = Dir::open_ambient_dir(base, ambient_authority())?;
        let dir = Self::descend(base_dir, root.strip_prefix(base)?, create)?;
        Ok(Self { root: root.to_owned(), dir })
    }

    fn entries(&self, folder: Option<&RelPath>) -> io::Result<ReadDir> {
        match folder {
            Some(folder) => Self::descend(self.dir.try_clone()?, folder.as_path(), false)?.entries(),
            None => self.dir.entries(),
        }
    }

    /// Scan without following directory links. A source can skip Git metadata and unsupported
    /// names. A whole working folder must account for everything before it can be moved.
    pub fn collect(&self, start: Option<&RelPath>, files: &mut BTreeSet<RelPath>) -> Result<()> {
        let mut open = vec![start.cloned()];
        while let Some(folder) = open.pop() {
            let prefix = folder.as_ref().map_or_else(String::new, |p| format!("{p}/"));
            for entry in self.entries(folder.as_ref())? {
                let entry = entry?;
                let name = entry.file_name();
                let parsed = name
                    .to_str()
                    .context("working filename is not UTF-8")
                    .and_then(|n| RelPath::parse(&format!("{prefix}{n}")));
                let path = match parsed {
                    Err(_) if start.is_none() => continue,
                    other => other?,
                };
                let kind = entry.file_type()?;
                if kind.is_symlink() || kind.is_file() {
                    files.insert(path);
                } else if kind.is_dir() {
                    open.push(Some(path));
                } else {
                    ensure!(start.is_none(), "{path}: expected an ordinary file");
                }
            }
        }
        Ok(())
    }

    /// Hold the containing directory while operating on a single name. Even links into this tree
    /// would let an overlay name a different path from the one in the plan.
    fn leaf<'a>(&self, path: &'a Path, create: bool) -> io::Result<(Dir, &'a Path)> {
        let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
        let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
        Ok((Self::descend(self.dir.try_clone()?, folder, create)?, Path::new(name)))
    }

    fn descend(mut parent: Dir, path: &Path, create: bool) -> io::Result<Dir> {
        for part in path {
            let open = || parent.open_dir_nofollow(part);
            parent = match open() {
                Ok(next) => next,
                Err(error) if create && error.kind() == ErrorKind::NotFound => {
                    if let Err(error) = parent.create_dir(part)
                        && error.kind() != ErrorKind::AlreadyExists
                    {
                        return Err(error);
                    }
                    open()?
                }
                Err(_) if parent.symlink_metadata(part).is_ok_and(|meta| meta.is_symlink()) => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        format!("{} contains a directory link", path.display()),
                    ));
                }
                Err(error) => return Err(error),
            };
        }
        Ok(parent)
    }

    /// For external tools that require an absolute path. They may create missing parents.
    pub fn checked_path(&self, path: &RelPath) -> Result<PathBuf> {
        match self.leaf(path.as_path(), false) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(error).with_context(|| format!("cannot access {path}"))
            }
            _ => Ok(path.join_to(&self.root)),
        }
    }

    fn inspect<T>(
        &self,
        path: &RelPath,
        file: impl FnOnce(File) -> io::Result<T>,
        link: impl FnOnce(PathBuf) -> T,
    ) -> Result<Option<T>> {
        let read = || {
            let (parent, name) = self.leaf(path.as_path(), false)?;
            let meta = file_or_link(&parent, name)?;
            if meta.is_symlink() {
                return Ok(link(parent.read_link_contents(name)?));
            }
            file(parent.open_with(name, OpenOptions::new().read(true).follow(FollowSymlinks::No))?)
        };
        match read() {
            Ok(value) => Ok(Some(value)),
            Err(error) if is_missing(&error) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("cannot read {path} in {}", self.root.display())),
        }
    }

    pub fn read(&self, path: &RelPath) -> Result<Option<Content>> {
        self.inspect(
            path,
            |mut file| {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                let (executable, private) = mode(&file)?;
                Ok(Content::File { bytes, executable, private })
            },
            Content::Link,
        )
    }

    /// Keep in-place writes to a provider output or a private working copy off other names of this file.
    pub fn detach_shared(&self, path: &RelPath) -> Result<()> {
        let shared = self.inspect(path, |file| Ok((file.metadata()?.nlink() > 1).then_some(file)), |_| None)?;
        if let Some(mut file) = shared.flatten() {
            let full = self.checked_path(path)?;
            let mut copy = NamedTempFile::new_in(full.parent().context("a file has a folder")?)?;
            io::copy(&mut file, &mut copy)?;
            copy.as_file().set_permissions(file.metadata()?.permissions().into_std(copy.as_file())?)?;
            // Windows can refuse to replace a hardlink while its destination is open.
            drop(file);
            copy.persist(full).with_context(|| format!("cannot detach hardlink at {path}"))?;
        }
        Ok(())
    }

    pub fn set_executable(&self, path: &RelPath, executable: bool) -> Result<()> {
        self.inspect(path, |file| set_executable(&file, executable).map(|()| Some(())), |_| None)?
            .flatten()
            .with_context(|| format!("{path} is not a regular file"))
    }

    pub fn hash_of(&self, path: &RelPath) -> Result<Option<String>> {
        self.hash_inner(path, true)
    }

    pub fn bytes_hash_of(&self, path: &RelPath) -> Result<Option<String>> {
        self.hash_inner(path, false)
    }

    fn hash_inner(&self, path: &RelPath, include_exec: bool) -> Result<Option<String>> {
        self.inspect(
            path,
            |mut file| {
                let executable = include_exec && mode(&file)?.0;
                let mut hasher = blake3::Hasher::new();
                hasher.update_reader(&mut file)?;
                let digest = hasher.finalize().to_hex();
                Ok(if executable { format!("{digest} executable") } else { digest.to_string() })
            },
            |target| link_hash(&target),
        )
    }

    pub fn write(&self, path: &RelPath, content: &Content) -> Result<()> {
        self.write_inner(path, content, false)
    }

    /// Check space and file-size limits before modifying a source file with no history.
    pub fn write_atomic(&self, path: &RelPath, content: &Content) -> Result<()> {
        self.write_inner(path, content, true)
    }

    fn write_inner(&self, path: &RelPath, content: &Content, stage: bool) -> Result<()> {
        let write = || -> Result<()> {
            let (bytes, executable, private) = match content {
                Content::File { bytes, executable, private } => (bytes, *executable, *private),
                Content::Link(target) => return self.new_link(path, Link::Symlink, target),
            };
            let (parent, name) = self.leaf(path.as_path(), true)?;
            let meta = match file_or_link(&parent, name) {
                Ok(meta) => Some(meta),
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            if stage && meta.is_some() {
                let full = path.join_to(&self.root);
                let mut probe = NamedTempFile::new_in(full.parent().context("a file has a folder")?)?;
                #[cfg(windows)]
                if private {
                    crate::access::apply(probe.path(), &crate::access::Access::Private)?;
                }
                probe.write_all(bytes)?;
                probe.flush()?;
            }
            let mut existing = meta.as_ref().is_some_and(Metadata::is_file);
            if meta.is_some_and(|meta| meta.is_symlink()) {
                parent.remove_file_or_symlink(name)?;
            }
            let mut options = OpenOptions::new();
            options.write(true).create_new(!existing).follow(FollowSymlinks::No);
            if private {
                restrict(&mut options);
            }
            let mut file = parent.open_with(name, &options)?;
            if private {
                // A second name could be an ordinary project file. Never write private bytes through it.
                if existing && file.metadata()?.nlink() > 1 {
                    drop(file);
                    parent.remove_file_or_symlink(name)?;
                    file = parent.open_with(name, options.create_new(true))?;
                    existing = false;
                }
                #[cfg(windows)]
                crate::access::apply(&path.join_to(&self.root), &crate::access::Access::Private)?;
                #[cfg(unix)]
                if existing {
                    restrict_existing(&file)?;
                }
            }
            if existing {
                file.set_len(0)?;
            }
            if let Err(error) = file.write_all(bytes).and_then(|()| set_executable(&file, executable)) {
                if !existing {
                    drop(file);
                    let _ = parent.remove_file_or_symlink(name);
                }
                return Err(error.into());
            }
            Ok(())
        };
        write().with_context(|| format!("cannot write {path} in {}", self.root.display()))
    }

    pub fn link(&self, path: &RelPath, link: Link, target: &Path) -> Result<()> {
        let target = self.text(path, link, target);
        self.new_link(path, link, &target).with_context(|| format!("cannot link {path} to {}", target.display()))
    }

    fn new_link(&self, path: &RelPath, link: Link, target: &Path) -> Result<()> {
        let (parent, name) = self.leaf(path.as_path(), true)?;
        match file_or_link(&parent, name) {
            Ok(_) => parent.remove_file_or_symlink(name)?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        match link {
            #[cfg(unix)]
            Link::Symlink => parent.symlink_contents(target, name)?,
            #[cfg(windows)]
            Link::Symlink => symlink(target, &path.join_to(&self.root))?,
            Link::Hardlink => {
                let source =
                    Dir::open_ambient_dir(target.parent().context("a file has a folder")?, ambient_authority())?;
                source.hard_link(target.file_name().context("a file has a name")?, &parent, name)?;
            }
        }
        Ok(())
    }

    /// Expose a private working copy only if the project has no entry at this name.
    pub fn expose(&self, path: &RelPath, target: &Path) -> Result<()> {
        let text = self.text(path, Link::Symlink, target);
        let (parent, name) = self.leaf(path.as_path(), true)?;
        #[cfg(unix)]
        parent.symlink_contents(&text, name)?;
        #[cfg(windows)]
        {
            let _ = (parent, name);
            symlink(&text, &path.join_to(&self.root))?;
        }
        Ok(())
    }

    pub fn make_dir(&self, path: &RelPath) -> Result<()> {
        Self::descend(self.dir.try_clone()?, path.as_path(), true)?;
        Ok(())
    }

    /// Move a placement as a unit, with both parents opened without following links.
    pub fn move_to(&self, path: &RelPath, dest: &Self) -> Result<()> {
        let (parent, name) = self.leaf(path.as_path(), false)?;
        let (other, new) = dest.leaf(path.as_path(), true)?;
        parent.rename(name, &other, new).with_context(|| format!("cannot move {path} into {}", dest.root.display()))
    }

    /// A path below this folder without the folder, so that it stays right when the folder is moved. Others as they are.
    pub fn relative(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.root).unwrap_or(path).to_owned()
    }

    /// Whether the path is the link that [`Files::link`] makes. `target` can be one of [`Files::relative`].
    pub fn shows(&self, path: &RelPath, link: Link, target: &Path) -> bool {
        let target = &self.root.join(target);
        match link {
            Link::Symlink => {
                let text = self.leaf(path.as_path(), false).and_then(|(parent, name)| parent.read_link_contents(name));
                text.is_ok_and(|text| text.as_os_str() == self.text(path, link, target).as_os_str())
            }
            Link::Hardlink => {
                self.checked_path(path).is_ok_and(|file| same_file::is_same_file(file, target).unwrap_or(false))
            }
        }
    }

    /// What a link at `path` says. A symlink to a file below this folder is relative, so that the folder can be moved.
    pub fn text(&self, path: &RelPath, link: Link, target: &Path) -> PathBuf {
        match (link, target.strip_prefix(&self.root)) {
            (Link::Symlink, Ok(inside)) => {
                let up = path.as_path().components().skip(1).map(|_| std::ffi::OsStr::new(".."));
                up.chain(inside).collect()
            }
            #[cfg(windows)]
            (Link::Symlink, _) => target.components().collect(),
            _ => target.to_owned(),
        }
    }

    /// Remembers what is at some paths, for [`Files::put_back`].
    pub fn remember(&self, paths: impl IntoIterator<Item = RelPath>) -> Result<Vec<(RelPath, Option<Content>)>> {
        paths.into_iter().map(|path| Ok((path.clone(), self.read(&path)?))).collect()
    }

    /// Undoes what somebody else did at remembered paths.
    pub fn put_back(&self, remembered: Vec<(RelPath, Option<Content>)>) -> Result<()> {
        for (path, before) in remembered {
            if self.read(&path)? != before {
                match before {
                    Some(content) => self.write(&path, &content)?,
                    None => self.remove(&path)?,
                }
            }
        }
        Ok(())
    }

    pub fn remove(&self, path: &RelPath) -> Result<()> {
        self.remove_entry(path, |parent, name| parent.remove_file_or_symlink(name))
    }

    /// For a provider directory whose contents were recorded and verified unchanged.
    pub fn remove_provider_dir(&self, path: &RelPath) -> Result<()> {
        self.remove_entry(path, |parent, name| parent.remove_dir_all(name))
    }

    fn remove_entry(&self, path: &RelPath, remove: impl FnOnce(Dir, &Path) -> io::Result<()>) -> Result<()> {
        match self.leaf(path.as_path(), false).and_then(|(parent, name)| remove(parent, name)) {
            Err(error) if is_missing(&error) => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot remove {path} in {}", self.root.display()));
            }
            Ok(()) => {}
        }
        self.prune(path);
        Ok(())
    }

    pub fn prune(&self, path: &RelPath) {
        for folder in path.as_path().ancestors().skip(1).filter(|folder| !folder.as_os_str().is_empty()) {
            if self.leaf(folder, false).and_then(|(parent, name)| parent.remove_dir(name)).is_err() {
                break;
            }
        }
    }
}

/// How [`resolves_inside_with`] treats an intermediate path component.
pub enum Hop {
    /// An ordinary file (for example a folay-managed link to a layer's regular file), not followed further.
    File,
    /// A planned or committed symlink with its target path.
    Link(PathBuf),
    /// Inspect the filesystem under `root`.
    Disk,
}

/// Resolves a symlink placed at `path` -> `target` below `root`, following any existing intermediate symlinks even
/// when the final target does not exist. Returns `false` if any hop leaves `root`, loops, or enters `.git`.
pub fn resolves_inside_dir(root: &Path, path: &RelPath, target: &Path) -> bool {
    resolves_inside_with(root, path, target, &|_| Hop::Disk)
}

/// Like [`resolves_inside_dir`], consulting `resolve_hop` for managed files and planned/committed symlinks.
pub fn resolves_inside_with(root: &Path, path: &RelPath, target: &Path, resolve_hop: &dyn Fn(&RelPath) -> Hop) -> bool {
    if !path.resolves_inside(target) {
        return false;
    }
    let mut stack: Vec<String> = path.as_str().split('/').map(str::to_owned).collect();
    stack.pop();
    let mut pending: std::collections::VecDeque<String> = target
        .components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            Component::ParentDir => Some("..".to_owned()),
            Component::Normal(s) => s.to_str().map(str::to_owned),
            Component::RootDir | Component::Prefix(_) => Some("/".to_owned()),
        })
        .collect();
    let mut hops = 0usize;
    while let Some(part) = pending.pop_front() {
        if part == "/" {
            return false;
        }
        if part == ".." {
            if stack.pop().is_none() {
                return false;
            }
            continue;
        }
        let base = part.split(':').next().unwrap_or(&part).trim_end_matches(['.', ' ']);
        if base.is_empty() || base.eq_ignore_ascii_case(".git") || base.eq_ignore_ascii_case("git~1") {
            return false;
        }
        stack.push(part);
        let rel_str = stack.join("/");
        let hop = RelPath::parse(&rel_str).ok().map_or(Hop::Disk, |rel| resolve_hop(&rel));
        let link_target = match hop {
            Hop::File => None,
            Hop::Link(target) => Some(target),
            Hop::Disk => {
                let candidate = stack.iter().fold(root.to_owned(), |acc, seg| acc.join(seg));
                if candidate.is_symlink() {
                    match fs::read_link(&candidate) {
                        Ok(target) => Some(target),
                        Err(_) => return false,
                    }
                } else {
                    None
                }
            }
        };
        if let Some(next_target) = link_target {
            hops += 1;
            if hops > 40 {
                return false;
            }
            stack.pop();
            let mut next_parts = Vec::new();
            for comp in next_target.components() {
                match comp {
                    Component::CurDir => {}
                    Component::ParentDir => next_parts.push("..".to_owned()),
                    Component::Normal(s) => {
                        let Some(s) = s.to_str() else { return false };
                        next_parts.push(s.to_owned());
                    }
                    Component::RootDir | Component::Prefix(_) => return false,
                }
            }
            for seg in next_parts.into_iter().rev() {
                pending.push_front(seg);
            }
        }
    }
    !stack.is_empty()
}

/// Strips the Windows `\\?\` verbatim prefix so paths match those returned by git and `etcetera`.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(text) = path.to_str()
        && let Some(stripped) = text.strip_prefix(r"\\?\")
    {
        return PathBuf::from(stripped);
    }
    path.to_owned()
}

/// Expands a leading `~` (or `~/` / `~\`) and resolves relative paths against `base`.
pub fn expand_tilde(base: &Path, text: &str) -> Result<PathBuf> {
    let path = match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            etcetera::home_dir()?.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => base.join(text),
    };
    Ok(strip_verbatim(&std::path::absolute(path)?))
}

/// The current executable quoted for git config commands (`filter` and `hook`), with forward slashes.
pub fn current_exe_quoted() -> Result<String> {
    let exe = strip_verbatim(&std::env::current_exe()?).display().to_string().replace('\\', "/").replace('\'', "'\\''");
    Ok(format!("'{exe}'"))
}

/// A path without `.` and `..`, which are taken by their text.
pub fn plain(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                plain.pop();
            }
            Component::CurDir => {}
            part => plain.push(part),
        }
    }
    plain
}

pub fn relative_path(from: &Path, to: &Path) -> Option<PathBuf> {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let from_absolute = from
        .first()
        .is_some_and(|component| matches!(component, std::path::Component::RootDir | std::path::Component::Prefix(_)));
    let to_absolute = to
        .first()
        .is_some_and(|component| matches!(component, std::path::Component::RootDir | std::path::Component::Prefix(_)));
    if from_absolute != to_absolute || common == 0 && from_absolute {
        return None;
    }
    let mut relative = PathBuf::new();
    for _ in common..from.len() {
        relative.push("..");
    }
    for component in to.iter().skip(common) {
        relative.push(component.as_os_str());
    }
    Some(if relative.as_os_str().is_empty() { PathBuf::from(".") } else { relative })
}

fn is_missing(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Windows has two kinds of symlinks.
#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    // Windows stores relative targets literally. A slash from a Git tree would make the link unreadable.
    let target: PathBuf = target.components().collect();
    if link.parent().is_some_and(|parent| parent.join(&target).is_dir()) {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// Whether the owner may run the file, and whether nobody else may do anything with it.
#[cfg(unix)]
fn mode(file: &File) -> std::io::Result<(bool, bool)> {
    use cap_std::fs::PermissionsExt;
    let mode = file.metadata()?.permissions().mode();
    Ok((mode & 0o100 != 0, mode.trailing_zeros() >= 6))
}

/// Makes a file that is created one that only its owner may read, from its first moment on.
#[cfg(unix)]
fn restrict(options: &mut OpenOptions) {
    use cap_std::fs::OpenOptionsExt;
    options.mode(0o600);
}

#[cfg(unix)]
fn restrict_existing(file: &File) -> std::io::Result<()> {
    use cap_std::fs::PermissionsExt;
    let mut permissions = file.metadata()?.permissions();
    let mode = permissions.mode();
    let wanted = mode & !0o077;
    if wanted != mode {
        permissions.set_mode(wanted);
        file.set_permissions(permissions)?;
    }
    Ok(())
}

/// Whoever may read the file may then run it, as with git.
#[cfg(unix)]
fn set_executable(file: &File, executable: bool) -> std::io::Result<()> {
    use cap_std::fs::PermissionsExt;
    let mut permissions = file.metadata()?.permissions();
    let mode = permissions.mode();
    let wanted = if executable { mode | (mode & 0o444) >> 2 } else { mode & !0o111 };
    if wanted != mode {
        permissions.set_mode(wanted);
        file.set_permissions(permissions)?;
    }
    Ok(())
}

#[cfg(windows)]
#[expect(clippy::unnecessary_wraps, reason = "the signature is the one of Unix")]
fn mode(_: &File) -> std::io::Result<(bool, bool)> {
    Ok((false, false))
}

#[cfg(windows)]
fn restrict(_: &mut OpenOptions) {}

#[cfg(windows)]
#[expect(clippy::unnecessary_wraps, reason = "the signature is the one of Unix")]
fn set_executable(_: &File, _: bool) -> std::io::Result<()> {
    Ok(())
}

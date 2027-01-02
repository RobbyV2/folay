use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, Metadata, OpenOptions, ReadDir};
use serde::{Deserialize, Serialize};
use tempfile::TempPath;

use crate::path::RelPath;
use crate::plan::Link;

/// Error returned when a layer symlink escapes the project/layer root or enters `.git`.
#[derive(Debug)]
pub struct EscapingLink(pub &'static str);

impl fmt::Display for EscapingLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for EscapingLink {}

/// A program made a new file at a path while folay exchanged the one with this text.
#[derive(Debug)]
pub struct Overtaken(pub Content);

impl fmt::Display for Overtaken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("another file was made there while folay was at work, and the next run takes it up")
    }
}

impl std::error::Error for Overtaken {}

/// Somebody saved a path after the scan. The file stays as it is, and the next scan finds it.
#[derive(Debug)]
pub struct Newer;

impl fmt::Display for Newer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("it was saved while folay was at work, and the next run takes it up")
    }
}

impl std::error::Error for Newer {}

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

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::File { bytes, .. } => std::str::from_utf8(bytes).ok(),
            Self::Link(_) => None,
        }
    }

    pub fn hash(&self) -> Hash {
        match self {
            Self::File { bytes, executable, .. } => Hash::file(blake3::hash(bytes), *executable),
            Self::Link(target) => Hash::link(target),
        }
    }

    /// Raw bytes hash ignoring the executable bit (used when `access.mode` controls permissions).
    pub fn bytes_hash(&self) -> Hash {
        Hash::from(self.hash().bytes().to_owned())
    }
}

/// Whether a file is what was written of another before that was interrupted.
pub fn is_beginning(content: &Content, of: Option<&Content>) -> bool {
    match (content, of) {
        (Content::File { bytes: beginning, .. }, Some(Content::File { bytes, .. })) => bytes.starts_with(beginning),
        _ => false,
    }
}

/// What is at a path, by its hash, and the stamp of the file or folder it was read from. Only the content counts when
/// two are compared.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(from = "String")]
pub struct Hash {
    text: String,
    stamp: Cell<Option<Stamp>>,
}

impl Hash {
    fn file(digest: blake3::Hash, executable: bool) -> Self {
        Self::from(format!("{digest}{}", if executable { EXECUTABLE } else { "" }))
    }

    fn of(mut file: impl Read, executable: bool) -> io::Result<Self> {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(&mut file)?;
        Ok(Self::file(hasher.finalize(), executable))
    }

    fn link(target: &Path) -> Self {
        Self::from(format!("link:{}", blake3::hash(target.as_os_str().as_encoded_bytes())))
    }

    pub fn is_link(&self) -> bool {
        self.text.starts_with("link:")
    }

    pub fn is_folder(&self) -> bool {
        self.text.starts_with("dir:")
    }

    /// Without the executable bit.
    pub fn bytes(&self) -> &str {
        self.text.strip_suffix(EXECUTABLE).unwrap_or(&self.text)
    }

    /// For decisions that cannot be taken back. The next comparison reads the file.
    pub fn without_stamp(&self) -> Self {
        Self::from(self.text.clone())
    }

    /// `known` if its stamp is still the one that is there. Otherwise what `read` finds, which also gives `known` a new
    /// stamp if it is the same.
    fn since(
        known: Option<&Self>,
        stamp: impl FnOnce() -> Option<Stamp>,
        read: impl FnOnce() -> Result<Option<Self>>,
    ) -> Result<Option<Self>> {
        if let Some(known) = known.filter(|known| known.stamp.get().is_some_and(|had| stamp() == Some(had))) {
            return Ok(Some(known.clone()));
        }
        let now = read()?;
        if let Some((known, now)) = known.zip(now.as_ref()).filter(|(known, now)| known == now) {
            known.stamp.set(now.stamp.get());
        }
        Ok(now)
    }
}

const EXECUTABLE: &str = " executable";

impl PartialEq for Hash {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Hash {}

impl PartialEq<Hash> for &str {
    fn eq(&self, other: &Hash) -> bool {
        *self == other.text
    }
}

impl std::ops::Deref for Hash {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<String> for Hash {
    fn from(mut text: String) -> Self {
        let mut stamp = None;
        if let Some((hash, known)) = text.split_once('@') {
            stamp = u128::from_str_radix(known, 16).ok().map(Stamp);
            text.truncate(hash.len());
        }
        Self { text, stamp: Cell::new(stamp) }
    }
}

impl Serialize for Hash {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.stamp.get() {
            Some(Stamp(stamp)) => serializer.collect_str(&format_args!("{}@{stamp:x}", self.text)),
            None => serializer.serialize_str(&self.text),
        }
    }
}

/// All that the system says about when a file last changed. A file that still has it has the same content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp(u128);

/// Seconds until every later change gets other times. Some filesystems count them in steps of two seconds. A program that
/// writes through a memory mapping changes them once until the system has stored the file, half a minute later at most.
/// Debug builds only wait for the first, for the tests.
#[cfg(unix)]
const SETTLED: i64 = if cfg!(debug_assertions) { 2 } else { 60 };

impl Stamp {
    fn new(facts: blake3::Hash) -> Self {
        Self(facts.as_bytes().first_chunk().copied().map_or(0, u128::from_le_bytes))
    }

    /// To be taken before the file is read. `None` if a change from now on could leave the same times.
    #[cfg(unix)]
    fn of(meta: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        let facts = [
            MetadataExt::dev(meta).cast_signed(),
            MetadataExt::ino(meta).cast_signed(),
            meta.size().cast_signed(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ];
        let settled = meta.is_file() && meta.ctime().saturating_add(SETTLED) < now.cast_signed();
        settled.then(|| Self::new(blake3::hash(facts.map(i64::to_le_bytes).as_flattened())))
    }

    /// Windows says when a file was last written, and any program can set that back.
    #[cfg(windows)]
    fn of(_: &fs::Metadata) -> Option<Self> {
        None
    }
}

/// The hash of everything in a folder. Its stamp is made of the stamps of its files.
pub fn folder_hash(root: &Path, known: Option<&Hash>) -> Result<Option<Hash>> {
    let stamps = tree_digest(root, |hasher, _, meta| {
        let stamp = Stamp::of(meta);
        Ok(stamp.map(|stamp| _ = hasher.update(&stamp.0.to_le_bytes())))
    })?;
    let stamp = stamps.map(Stamp::new);
    let read = || {
        let digest = tree_digest(root, |hasher, path, meta| {
            hasher.update(&meta.len().to_le_bytes());
            hasher.update_reader(&mut fs::File::open(path)?)?;
            Ok(Some(()))
        })?;
        Ok(digest.map(|digest| Hash { stamp: Cell::new(stamp), ..Hash::from(format!("dir:{digest}")) }))
    };
    Hash::since(known, || stamp, read)
}

/// Include empty directories and links by name so adding either keeps the whole tree on removal. `None` as soon as
/// `file` has nothing to add for a file.
fn tree_digest(
    root: &Path,
    mut file: impl FnMut(&mut blake3::Hasher, &Path, &fs::Metadata) -> Result<Option<()>>,
) -> Result<Option<blake3::Hash>> {
    let mut stack = vec![root.to_owned()];
    let mut hasher = blake3::Hasher::new();
    while let Some(dir) = stack.pop() {
        let mut entries = fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let meta = path.symlink_metadata()?;
            hasher.update(path.strip_prefix(root)?.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            if meta.is_dir() {
                hasher.update(b"d");
                stack.push(path);
            } else if meta.is_symlink() {
                hasher.update(b"l");
                hasher.update(fs::read_link(path)?.as_os_str().as_encoded_bytes());
                hasher.update(b"\0");
            } else {
                ensure!(meta.is_file(), "{} is not a regular file", path.display());
                hasher.update(b"f");
                if file(&mut hasher, &path, &meta)?.is_none() {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(hasher.finalize()))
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

    /// Files and links below the whole folder or one in it, without following links. In a folder of the project, what
    /// can never be part of an overlay is listed apart, as text for the user: repositories of their own, sockets and the
    /// like, and names that no [`RelPath`] can have.
    pub fn collect(&self, start: Option<&RelPath>) -> Result<(BTreeSet<RelPath>, BTreeSet<String>)> {
        let (mut files, mut others) = (BTreeSet::new(), BTreeSet::new());
        let mut open = vec![start.cloned()];
        while let Some(folder) = open.pop() {
            let entries = self.entries(folder.as_ref())?.collect::<io::Result<Vec<_>>>()?;
            if start.is_some() && entries.iter().any(|entry| entry.file_name() == ".git") {
                others.extend(folder.map(|folder| folder.to_string()));
                continue;
            }
            let prefix = folder.map_or_else(String::new, |p| format!("{p}/"));
            for entry in entries {
                let name = entry.file_name();
                let path = name.to_str().and_then(|name| RelPath::parse(&format!("{prefix}{name}")).ok());
                let kind = entry.file_type()?;
                match path {
                    Some(path) if kind.is_symlink() || kind.is_file() => drop(files.insert(path)),
                    Some(path) if kind.is_dir() => open.push(Some(path)),
                    _ if start.is_some() => drop(others.insert(format!("{prefix}{}", name.to_string_lossy()))),
                    _ => {}
                }
            }
        }
        Ok((files, others))
    }

    /// Everything that is directly in a folder. A name that no path of the project can have is an error.
    pub fn children(&self, folder: &RelPath) -> Result<Vec<RelPath>> {
        let path = |entry: io::Result<cap_std::fs::DirEntry>| {
            let name = entry?.file_name();
            RelPath::parse(&format!("{folder}/{}", name.to_str().context("a filename is not UTF-8")?))
        };
        self.entries(Some(folder))?.map(path).collect()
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

    /// The same, where a folder of that name says that the file is gone.
    pub fn file_at(&self, path: &RelPath) -> Result<Option<Content>> {
        let is_folder = path.join_to(&self.root).symlink_metadata().is_ok_and(|meta| meta.is_dir());
        if is_folder { Ok(None) } else { self.read(path) }
    }

    /// Keep in-place writes to a provider output or a private working copy off other names of this file.
    pub fn detach_shared(&self, path: &RelPath) -> Result<()> {
        if self.inspect(path, |file| Ok(file.metadata()?.nlink() > 1), |_| false)? == Some(true) {
            let own = path.beside();
            self.remove(&own)?;
            fs::copy(self.checked_path(path)?, own.join_to(&self.root))
                .with_context(|| format!("cannot detach hardlink at {path}"))?;
            self.rename(&own, path)?;
        }
        Ok(())
    }

    pub fn set_executable(&self, path: &RelPath, executable: bool) -> Result<()> {
        self.inspect(path, |file| set_executable(&file, executable).map(|()| Some(())), |_| None)?
            .flatten()
            .with_context(|| format!("{path} is not a regular file"))
    }

    /// The hash of what is at a path. A file that has not changed since `known` is not read.
    pub fn hash_of(&self, path: &RelPath, known: Option<&Hash>) -> Result<Option<Hash>> {
        let read = |file: File| {
            let executable = mode(&file)?.0;
            let file = file.into_std();
            let stamp = Stamp::of(&file.metadata()?);
            Ok(Hash { stamp: Cell::new(stamp), ..Hash::of(file, executable)? })
        };
        Hash::since(
            known,
            || Stamp::of(&path.join_to(&self.root).symlink_metadata().ok()?),
            || self.inspect(path, read, |target| Hash::link(&target)),
        )
    }

    /// Makes a file or symlink where nothing is.
    pub fn create(&self, path: &RelPath, content: &Content) -> Result<()> {
        let create = || -> Result<()> {
            let (parent, name) = self.leaf(path.as_path(), true)?;
            let (bytes, executable, private) = match content {
                Content::File { bytes, executable, private } => (bytes, *executable, *private),
                #[cfg(unix)]
                Content::Link(target) => return parent.symlink_contents(target, name).map_err(taken),
                #[cfg(windows)]
                Content::Link(target) => return symlink(target, &path.join_to(&self.root)).map_err(taken),
            };
            let mut options = OpenOptions::new();
            options.write(true).create_new(true).follow(FollowSymlinks::No);
            if private {
                restrict(&mut options);
            }
            let mut file = parent.open_with(name, &options).map_err(taken)?;
            #[cfg(windows)]
            if private {
                crate::access::apply(&path.join_to(&self.root), &crate::access::Access::Private)?;
            }
            if let Err(error) = file.write_all(bytes).and_then(|()| set_executable(&file, executable)) {
                drop(file);
                let _ = parent.remove_file_or_symlink(name);
                return Err(error.into());
            }
            Ok(())
        };
        create().with_context(|| format!("cannot write {path} in {}", self.root.display()))
    }

    /// Makes a link where nothing is.
    pub fn link(&self, path: &RelPath, link: Link, target: &Path) -> Result<()> {
        let text = self.text(path, link, target);
        if link == Link::Symlink {
            return self.create(path, &Content::Link(text));
        }
        let create = || -> Result<()> {
            let (parent, name) = self.leaf(path.as_path(), true)?;
            let source = Dir::open_ambient_dir(target.parent().context("a file has a folder")?, ambient_authority())?;
            source.hard_link(target.file_name().context("a file has a name")?, &parent, name).map_err(taken)
        };
        create().with_context(|| format!("cannot link {path} to {}", text.display()))
    }

    /// Expose a private working copy only if the project has no entry at this name.
    pub fn expose(&self, path: &RelPath, target: &Path) -> Result<()> {
        self.link(path, Link::Symlink, target)
    }

    /// Leave replacements and the containing folder alone, including outside the project.
    pub fn unlink(&self, path: &RelPath, text: &Path) -> Result<()> {
        let (parent, name) = match self.leaf(path.as_path(), false) {
            Err(error) if is_missing(&error) => return Ok(()),
            result => result?,
        };
        if parent.read_link_contents(name).is_ok_and(|actual| actual == text) {
            parent.remove_file_or_symlink(name)?;
        }
        Ok(())
    }

    /// Writes through the file that is there, which keeps its owner, permissions and other names. If that is cut short,
    /// it has the beginning of the new text. Returns false if there is no file to write through.
    pub fn overwrite(&self, path: &RelPath, seen: Option<&Hash>, content: &Content) -> Result<bool> {
        let Content::File { bytes, executable, private } = content else { return Ok(false) };
        let write = || -> Result<bool> {
            let (parent, name) = self.leaf(path.as_path(), false)?;
            if !file_or_link(&parent, name)?.is_file() {
                return Ok(false);
            }
            let mut file =
                parent.open_with(name, OpenOptions::new().read(true).write(true).follow(FollowSymlinks::No))?;
            // A second name could be an ordinary project file. Never write private bytes through it.
            if *private && file.metadata()?.nlink() > 1 {
                return Ok(false);
            }
            if let Some(seen) = seen {
                let was_executable = mode(&file)?.0;
                ensure!(Hash::of(&mut file, was_executable)? == *seen, Newer);
                file.rewind()?;
            }
            if *private {
                #[cfg(windows)]
                crate::access::apply(&path.join_to(&self.root), &crate::access::Access::Private)?;
                #[cfg(unix)]
                restrict_existing(&file)?;
            }
            self.write_through(path, file, bytes, *executable)?;
            Ok(true)
        };
        match write() {
            Err(error) if error.downcast_ref().is_some_and(is_missing) => Ok(false),
            written => written.with_context(|| format!("cannot write {path} in {}", self.root.display())),
        }
    }

    /// A rename can leave this write on an unlinked file. The editor still saw the previous version.
    fn write_through(&self, path: &RelPath, mut file: File, bytes: &[u8], executable: bool) -> Result<()> {
        file.set_len(0)?;
        file.write_all(bytes)?;
        set_executable(&file, executable)?;
        let written = file.metadata()?;
        let same = |current: File| {
            let at = current.metadata()?;
            Ok(at.dev() == written.dev() && at.ino() == written.ino())
        };
        ensure!(self.inspect(path, same, |_| false)? == Some(true), Newer);
        Ok(())
    }

    /// Puts a new file in the place of what is there, or nothing. If that is cut short, the old one is still there. A
    /// path that is not `is_seen` once the new file is ready has something [`Newer`], which stays.
    pub fn swap(&self, path: &RelPath, new: Option<&Content>, is_seen: impl FnOnce() -> Result<bool>) -> Result<()> {
        let Some(content) = new else {
            ensure!(is_seen()?, Newer);
            return self.remove(path);
        };
        let new = self.stage(path, content)?;
        let swapped = is_seen().and_then(|is_seen| {
            ensure!(is_seen, Newer);
            self.rename(&new, path)
        });
        swapped.or_else(|error| self.remove(&new).and(Err(error)))
    }

    /// The same for a folder whose files keep their owner, permissions and links. A file is written through, and a full
    /// disk is found out before the old text is gone.
    pub fn write(&self, path: &RelPath, new: Option<&Content>, seen: Option<&Hash>) -> Result<()> {
        if let (Some(content), Some(_)) = (new, seen) {
            let trial = path.beside();
            self.remove(&trial)?;
            self.create(&trial, content)?;
            self.remove(&trial)?;
            if self.overwrite(path, seen, content)? {
                return sync(&[path.join_to(&self.root)]);
            }
        }
        self.swap(path, new, || Ok(self.hash_of(path, None)?.as_ref() == seen))
    }

    /// The whole text, where it does not matter what is there.
    pub fn replace(&self, path: &RelPath, content: &Content) -> Result<()> {
        self.swap(path, Some(content), || Ok(true))
    }

    /// Writes a file out beside its place, with the permissions of the one that is there.
    fn stage(&self, path: &RelPath, content: &Content) -> Result<RelPath> {
        // [`Files::restore`] must not find the beginning of one.
        let new = path.beside().beside();
        self.remove(&new)?;
        self.create(&new, content)?;
        #[cfg(unix)]
        if let Content::File { executable, private, .. } = content
            && let Some(there) =
                self.inspect(path, |file| Ok(Some(file.metadata()?.permissions())), |_| None)?.flatten()
        {
            let adopt = |file: File| {
                file.set_permissions(there)?;
                if *private {
                    restrict_existing(&file)?;
                }
                set_executable(&file, *executable)
            };
            self.inspect(&new, adopt, |_| ())?;
        }
        if matches!(content, Content::File { .. }) {
            sync(&[new.join_to(&self.root)])?;
        }
        Ok(new)
    }

    /// Takes away what the scan saw at a path, and lets `put` make what comes in its place. If either fails, it is there
    /// again. What was saved since is [`Newer`] and stays.
    pub fn exchange(
        &self,
        path: &RelPath,
        is_seen: impl FnOnce(&RelPath) -> Result<bool>,
        put: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let old = path.beside();
        match self.rename(path, &old) {
            Err(error) if error.downcast_ref().is_some_and(is_missing) => return put(),
            moved => moved?,
        }
        let exchanged = is_seen(&old).and_then(|is_seen| {
            ensure!(is_seen, Newer);
            put()
        });
        if exchanged.is_err() {
            return match self.restore(path)? {
                Some(old) => Err(Overtaken(old).into()),
                None => exchanged,
            };
        }
        if old.join_to(&self.root).symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            return self.remove_entry(&old, |parent, name| parent.remove_dir_all(name));
        }
        self.remove(&old)
    }

    /// Puts back what [`Files::exchange`] took away, also after a run that was killed. A file that is there by now is
    /// newer, and the caller has to keep what is returned.
    pub fn restore(&self, path: &RelPath) -> Result<Option<Content>> {
        let beside = path.beside();
        let full = beside.join_to(&self.root);
        if full.symlink_metadata().is_err() {
            return Ok(None);
        }
        let mut old = TempPath::try_from_path(full)?;
        old.disable_cleanup(true);
        match old.persist_noclobber(self.checked_path(path)?) {
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                let old = self.file_at(&beside)?;
                self.remove(&beside)?;
                Ok(old.filter(|old| self.file_at(path).ok().flatten().as_ref() != Some(old)))
            }
            put => put.map(|()| None).with_context(|| format!("cannot put {path} back in {}", self.root.display())),
        }
    }

    /// Moves a file that [`Files::exchange`] took away over its copy in the layer, if they have the same rights. A program
    /// that keeps it open then writes on in the layer.
    #[cfg(unix)]
    pub fn pass_on(&self, path: &RelPath, seen: &Hash, copy: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let old = path.beside().join_to(&self.root);
        let rights = |file: &Path| {
            let meta = file.symlink_metadata().ok()?;
            let is_alone = meta.is_file() && MetadataExt::nlink(&meta) == 1 && !has_acl(file);
            is_alone.then(|| (MetadataExt::dev(&meta), meta.uid(), meta.gid(), meta.mode()))
        };
        let Some(ours) = rights(&old).filter(|ours| rights(copy).as_ref() == Some(ours)) else { return Ok(()) };
        sync(std::slice::from_ref(&old))?;
        if Hash::of(fs::File::open(copy)?, ours.3 & 0o100 != 0)? == *seen {
            fs::rename(old, copy).with_context(|| format!("cannot move {path} to {}", copy.display()))?;
        }
        Ok(())
    }

    fn rename(&self, from: &RelPath, to: &RelPath) -> Result<()> {
        let rename = || -> Result<()> {
            let (parent, name) = self.leaf(from.as_path(), false)?;
            Ok(parent.rename(name, &parent, to.as_path().file_name().context("a file has a name")?)?)
        };
        rename().with_context(|| format!("cannot move {from} in {}", self.root.display()))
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
                self.swap(&path, before.as_ref(), || Ok(true))?;
            }
        }
        Ok(())
    }

    pub fn remove(&self, path: &RelPath) -> Result<()> {
        self.remove_entry(path, |parent, name| parent.remove_file_or_symlink(name))
    }

    pub fn remove_empty_dir(&self, path: &RelPath) -> Result<()> {
        self.remove_entry(path, |parent, name| parent.remove_dir(name))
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
    /// An ordinary file or folder. A link that folay placed is one too, for everybody who follows links.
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

/// A path that means the same from every folder and, below the home folder, on every machine.
pub fn portable(folder: &Path, text: &str) -> Result<String> {
    let path = plain(&expand_tilde(&strip_verbatim(&folder.canonicalize()?), text)?);
    Ok(match path.strip_prefix(strip_verbatim(&etcetera::home_dir()?)) {
        Ok(rest) => format!("~/{}", rest.display().to_string().replace('\\', "/")),
        Err(_) => path.display().to_string(),
    })
}

/// This program's file, as it was when first asked for. After an upgrade a running program finds itself no more, and
/// the name it is called by, often a link into the folder of one version, leads to the new one.
pub fn program() -> Result<&'static Path> {
    static PROGRAM: LazyLock<io::Result<PathBuf>> = LazyLock::new(|| {
        let own = std::env::current_exe()?;
        let name = PathBuf::from(std::env::args_os().next().unwrap_or_default());
        let named = if name.components().count() > 1 {
            vec![std::path::absolute(&name)?]
        } else {
            let folders = std::env::var_os("PATH").unwrap_or_default();
            std::env::split_paths(&folders)
                .filter(|folder| folder.is_absolute())
                .map(|folder| folder.join(&name))
                .collect()
        };
        let named = named.into_iter().find(|file| same_file::is_same_file(file, &own).unwrap_or(false));
        Ok(strip_verbatim(&named.unwrap_or(own)))
    });
    PROGRAM.as_deref().map_err(|error| anyhow!("cannot find the folay program: {error}"))
}

/// The same quoted for git config commands (`filter` and `hook`), with forward slashes.
pub fn current_exe_quoted() -> Result<String> {
    Ok(format!("'{}'", program()?.display().to_string().replace('\\', "/").replace('\'', "'\\''")))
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

/// Has the system write files out. Only then may a record say that they are whole.
pub fn sync(files: &[PathBuf]) -> Result<()> {
    let write_out = |file: &PathBuf| match fs::File::options().read(true).write(cfg!(windows)).open(file) {
        Err(error) if is_missing(&error) => Ok(()),
        file => file?.sync_data(),
    };
    // The system writes many at a time in little more than the time for one.
    std::thread::scope(|scope| {
        let parts = files.chunks(files.len().div_ceil(16).max(1));
        let threads: Vec<_> = parts.map(|part| scope.spawn(move || part.iter().try_for_each(write_out))).collect();
        threads.into_iter().try_for_each(|thread| Ok(crate::project::joined(thread)?))
    })
}

fn taken(error: io::Error) -> anyhow::Error {
    if error.kind() == ErrorKind::AlreadyExists { Newer.into() } else { error.into() }
}

#[cfg(target_os = "linux")]
fn has_acl(file: &Path) -> bool {
    rustix::fs::getxattr_query(file, "system.posix_acl_access").is_ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn has_acl(_: &Path) -> bool {
    false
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_write_through_an_open_file_notices_an_atomic_save() {
        let root = tempfile::tempdir().unwrap();
        let (files, path) = (Files::open(root.path()).unwrap(), RelPath::parse("N").unwrap());
        let open = files.dir.create("N").unwrap();
        files.replace(&path, &Content::text("later")).unwrap();
        let error = files.write_through(&path, open, b"merged", false).unwrap_err();
        assert!(error.is::<Newer>());
        assert_eq!(files.read(&path).unwrap(), Some(Content::text("later")));
    }

    #[test]
    fn a_file_has_no_stamp_while_a_change_could_leave_the_same() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a");
        fs::write(&file, "1").unwrap();
        fs::File::open(&file).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(Stamp::of(&file.symlink_metadata().unwrap()), None);
        std::thread::sleep(std::time::Duration::from_millis(3100));
        assert!(Stamp::of(&file.symlink_metadata().unwrap()).is_some());
    }

    #[test]
    fn a_text_whose_name_is_taken_meanwhile_is_not_lost() {
        let root = tempfile::tempdir().unwrap();
        let (files, path) = (Files::open(root.path()).unwrap(), RelPath::parse("notes").unwrap());
        fs::write(root.path().join("notes"), "important").unwrap();
        let put = || {
            fs::write(root.path().join("notes"), "one more line")?;
            files.link(&path, Link::Symlink, Path::new("/elsewhere"))
        };
        let error = files.exchange(&path, |_| Ok(true), put).unwrap_err();
        assert_eq!(error.downcast_ref::<Overtaken>().unwrap().0, Content::text("important"));
        assert_eq!(fs::read_to_string(root.path().join("notes")).unwrap(), "one more line");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

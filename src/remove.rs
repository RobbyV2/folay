use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, FileType, Metadata};

use crate::config::{Loaded, Rule};
use crate::files;
use crate::git::Git;
use crate::path::RelPath;
use crate::plan::{CONFIG, Rules};
use crate::project::{GitIsWriting, Project};
use crate::source;
use crate::state::State;
use crate::template::Engine;

/// A scan never follows a link. Keep the names it saw so removal cannot sweep in a later arrival.
struct Entry {
    name: String,
    stamp: Stamp,
    children: Vec<Entry>,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    kind: FileType,
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    id: (u64, u64),
}

impl Stamp {
    fn of(meta: &Metadata) -> Result<Self> {
        Ok(Self {
            kind: meta.file_type(),
            modified: meta.modified()?.into_std(),
            len: meta.len(),
            #[cfg(unix)]
            id: (meta.dev(), meta.ino()),
        })
    }
}

fn metadata(parent: &Dir, name: &str) -> Result<Option<Metadata>> {
    match parent.symlink_metadata(name) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        other => Ok(Some(other?)),
    }
}

fn mount(dir: &Dir) -> Result<u64> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{AtFlags, StatxFlags, statx};
        // Bind mounts can have the same device number as their parent.
        let flag = StatxFlags::MNT_ID;
        if let Ok(stat) = statx(dir, "", AtFlags::EMPTY_PATH, flag)
            && stat.stx_mask & flag.bits() != 0
        {
            return Ok(stat.stx_mnt_id);
        }
    }
    Ok(dir.dir_metadata()?.dev())
}

fn descend(parent: &Dir, name: &str) -> Result<Dir> {
    let dir = parent.open_dir_nofollow(name)?;
    ensure!(mount(&dir)? == mount(parent)?, "{name} is a mount point");
    let has = |name| metadata(&dir, name).map(|entry| entry.is_some());
    let repository = has(".git")? || has("HEAD")? && has("objects")?;
    ensure!(!repository, "{name} is another repository");
    Ok(dir)
}

impl Entry {
    fn scan(
        parent: &Dir,
        path: &RelPath,
        name: &str,
        meta: &Metadata,
        rules: Option<&Rules>,
    ) -> Result<(Self, SystemTime)> {
        if let Some((_, Rule::On(t))) = rules.and_then(|rules| rules.for_path(path)) {
            ensure!(!t.is_generated() && t.layers.as_ref().is_some_and(Vec::is_empty), "{path} belongs to an overlay");
        }
        let stamp = Stamp::of(meta)?;
        let mut newest = stamp.modified;
        let mut children = Vec::new();
        if meta.is_dir() {
            let dir = descend(parent, name)?;
            for child in dir.entries()? {
                let file = child?.file_name();
                let file = file.to_str().context("a filename is not UTF-8")?;
                let path = RelPath::parse(&format!("{path}/{file}"))?;
                let (entry, time) = Self::scan(&dir, &path, file, &dir.symlink_metadata(file)?, rules)?;
                newest = newest.max(time);
                if rules.is_some() {
                    children.push(entry);
                }
            }
        } else {
            ensure!(meta.is_file() || meta.is_symlink(), "{path} is not an ordinary file");
        }
        Ok((Self { name: name.to_owned(), stamp, children }, newest))
    }

    fn delete(self, parent: &Dir) -> Result<()> {
        let name = &self.name;
        ensure!(self.stamp == Stamp::of(&parent.symlink_metadata(name)?)?, "{name} changed during cleanup");
        if self.stamp.kind.is_dir() {
            let dir = descend(parent, name)?;
            for child in self.children {
                child.delete(&dir)?;
            }
            drop(dir);
            parent.remove_dir(name)?;
        } else {
            parent.remove_file_or_symlink(name)?;
        }
        Ok(())
    }
}

fn scan(root: &Path, path: &RelPath, rules: Option<&Rules>) -> Result<Option<(Dir, Entry, SystemTime)>> {
    let mut parent = Dir::open_ambient_dir(root, ambient_authority())?;
    let mut parts = path.as_str().split('/').peekable();
    while let Some(name) = parts.next() {
        let Some(meta) = metadata(&parent, name)? else { return Ok(None) };
        ensure!(!meta.is_symlink(), "{name} is a link");
        // A short name or a different spelling on a case-insensitive volume could bypass the path rules.
        if rules.is_some() {
            let exact = parent.entries()?.any(|entry| entry.is_ok_and(|entry| entry.file_name() == name));
            ensure!(exact, "use the exact name of {name}");
        }
        if parts.peek().is_none() {
            let (entry, newest) = Entry::scan(&parent, path, name, &meta, rules)?;
            return Ok(Some((parent, entry, newest)));
        }
        parent = descend(&parent, name)?;
    }
    Ok(None)
}

pub fn modified(root: &Path, path: &RelPath) -> Result<Option<SystemTime>> {
    Ok(scan(root, path, None)?.map(|(_, _, time)| time))
}

fn overlaps(one: &Path, two: &Path) -> bool {
    one.starts_with(two) || two.starts_with(one)
}

fn ensure_unmanaged(git: &Git, project: &Project, loaded: &Loaded, path: &RelPath) -> Result<()> {
    let target = path.join_to(&project.root).canonicalize()?;
    for dir in [&project.git_dir, &project.common_dir] {
        ensure!(!overlaps(&target, &dir.canonicalize()?), "{path} overlaps git's data");
    }
    if !loaded.order.is_empty() {
        let engine = Engine::new(&project.names(git)?, &loaded.config.env);
        for (name, layer) in loaded.layers() {
            let (from, dir) = source::location(&engine, layer)?;
            if !source::is_url(&from) {
                let root = files::expand_tilde(&project.root, &from)?;
                let folder = dir.map_or_else(|| root.clone(), |dir| dir.join_to(&root));
                if folder.try_exists()? {
                    ensure!(!overlaps(&target, &folder.canonicalize()?), "{path} overlaps layer {name}");
                }
            }
        }
    }
    let folded = path.folded();
    if project.own.join("state.json").try_exists()? {
        let state = State::load(project)?;
        for link in state.links.keys().filter(|key| key.is_relative()) {
            ensure!(
                !overlaps(folded.as_path(), Path::new(&link.as_os_str().to_ascii_lowercase())),
                "{} is an overlay link",
                link.display()
            );
        }
        let known = state.placed.keys().chain(state.roots.keys()).chain(&state.protected).chain(state.uploading.keys());
        let saved = state.holders().flat_map(|holder| state.edits(holder).map(|(file, _)| file));
        for other in known.chain(saved) {
            ensure!(!overlaps(folded.as_path(), other.folded().as_path()), "{other} belongs to an overlay");
        }
    }
    // Include intent-to-add entries and unmerged paths, even with names folay cannot place.
    let first = path.above().next().unwrap_or_else(|| path.as_str());
    let spec = format!(":(top,icase,literal){first}");
    let lock = project.git_dir.join("index.lock");
    ensure!(!lock.try_exists()?, GitIsWriting);
    let stamp = project.index_stamp();
    let tracked = git.run(&project.repo(), &["--no-literal-pathspecs", "ls-files", "-z", "--", &spec])?;
    for name in tracked.split(|&b| b == 0).filter(|name| !name.is_empty()) {
        let name = String::from_utf8_lossy(name);
        ensure!(!overlaps(folded.as_path(), Path::new(&name.to_ascii_lowercase())), "{name} is tracked by git");
    }
    ensure!(!lock.try_exists()? && stamp == project.index_stamp(), GitIsWriting);
    Ok(())
}

/// Caller holds the project lock. Recheck the entire tree even when the watcher thinks it is idle.
pub fn remove(
    git: &Git,
    project: &Project,
    loaded: &Loaded,
    path: &RelPath,
    idle: Option<Duration>,
    dry_run: bool,
) -> Result<()> {
    ensure!(!path.is_within(|name| name.eq_ignore_ascii_case(CONFIG)), "{CONFIG} is folay's configuration");
    let rules = Rules::parse(&loaded.config.paths, &loaded.config.provider)?;
    let Some((parent, entry, newest)) = scan(&project.root, path, Some(&rules))? else { return Ok(()) };
    if idle.is_some_and(|wait| !newest.elapsed().is_ok_and(|age| age >= wait)) {
        println!("Skipped {path} because it is still active");
        return Ok(());
    }
    ensure_unmanaged(git, project, loaded, path)?;
    if dry_run {
        println!("Would remove {path}");
    } else {
        entry.delete(&parent)?;
        println!("Removed {path}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::config::{Layer, LayerName, Treatment};
    use crate::git::Repo;
    use crate::plan::Root;

    fn project() -> Result<(tempfile::TempDir, Git, Project)> {
        let tmp = tempfile::tempdir()?;
        let git = Git::find()?;
        git.run(&Repo::at(tmp.path()), &["init", "-q"])?;
        let project = Project::find(&git, tmp.path())?;
        Ok((tmp, git, project))
    }

    #[test]
    fn check_the_newest_entry_and_leave_the_parent() -> Result<()> {
        let (_tmp, git, project) = project()?;
        let root = &project.root;
        let path = RelPath::parse("a/b")?;
        let run = |idle, dry| remove(&git, &project, &Loaded::default(), &path, idle, dry);
        assert_eq!(modified(root, &path)?, None);
        run(None, false)?;
        fs::create_dir_all(root.join("a/b/c"))?;
        let file = root.join("a/b/c/item");
        fs::File::create(&file)?.set_modified(SystemTime::now() + Duration::from_hours(2))?;
        assert_eq!(modified(root, &path)?, Some(file.metadata()?.modified()?));
        run(Some(Duration::from_secs(1)), false)?;
        run(None, true)?;
        assert!(file.is_file());
        run(None, false)?;
        assert!(!root.join("a/b").exists() && root.join("a").is_dir());
        Ok(())
    }

    #[test]
    fn refuse_tracked_content_git_locks_and_nested_repositories() -> Result<()> {
        let (_tmp, git, project) = project()?;
        let root = &project.root;
        let run = |name| remove(&git, &project, &Loaded::default(), &RelPath::parse(name)?, None, false);
        fs::create_dir_all(root.join("out/sub"))?;
        fs::write(root.join("out/item"), b"")?;
        fs::write(root.join("out/sub/item"), b"")?;
        fs::write(project.git_dir.join("index.lock"), b"")?;
        assert!(run("out").is_err());
        fs::remove_file(project.git_dir.join("index.lock"))?;
        git.run(&project.repo(), &["add", "-f", "-N", "out/item"])?;
        assert!(run("out").is_err());
        git.run(&project.repo(), &["add", "-f", "out/item"])?;
        assert!(run("out/item").is_err());
        fs::remove_file(root.join("out/item"))?;
        fs::create_dir(root.join("out/item"))?;
        fs::write(root.join("out/item/file"), b"")?;
        assert!(run("out/item/file").is_err());
        for marker in [".git", "HEAD"] {
            fs::create_dir_all(root.join("out/sub/objects"))?;
            fs::write(root.join("out/sub").join(marker), b"")?;
            assert!(run("out/sub").is_err());
            assert!(run("out/sub/item").is_err());
            fs::remove_file(root.join("out/sub").join(marker))?;
        }
        assert!(root.join("out/sub/item").is_file());
        run("out/sub/item")?;
        assert!(!root.join("out/sub/item").exists());
        Ok(())
    }

    #[test]
    fn keep_placements_new_overlay_files_and_local_sources() -> Result<()> {
        let (_tmp, git, project) = project()?;
        let path = RelPath::parse("notes")?;
        fs::create_dir_all(project.root.join("notes"))?;
        fs::write(project.root.join("notes/new"), b"")?;
        let run = |loaded: &Loaded| remove(&git, &project, loaded, &path, None, false);
        let mut loaded = Loaded::default();
        loaded.config.paths.insert("notes/*".to_owned(), Rule::On(Box::<Treatment>::default()));
        assert!(run(&loaded).is_err());
        let layer = LayerName::parse("local-notes")?;
        loaded.config.paths.clear();
        loaded.config.layer.insert(layer.clone(), Layer { from: Some("notes".to_owned()), ..Layer::default() });
        loaded.order.push(layer);
        assert!(run(&loaded).is_err());
        let mut state = State::load(&project)?;
        state.roots.insert(path.clone(), Root::Directory);
        state.store()?;
        assert!(run(&Loaded::default()).is_err());
        assert!(project.root.join("notes/new").is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn never_follow_links_or_clean_a_link_by_name() -> Result<()> {
        use std::os::unix::fs::symlink;
        let (_tmp, git, project) = project()?;
        let root = &project.root;
        let run = |name| remove(&git, &project, &Loaded::default(), &RelPath::parse(name)?, None, false);
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("keep"), b"")?;
        fs::create_dir(root.join("out"))?;
        symlink(outside.path(), root.join("out/link"))?;
        assert!(run("out/link/keep").is_err());
        assert!(run("out/link").is_err());
        run("out")?;
        assert!(outside.path().join("keep").is_file());
        Ok(())
    }

    #[test]
    fn late_changes_do_not_get_swept_away() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let name = tmp.path().join("item");
        fs::write(&name, b"")?;
        let path = RelPath::parse("item")?;
        let (parent, entry, _) = scan(tmp.path(), &path, Some(&Rules::default()))?.unwrap();
        fs::write(&name, b"new")?;
        assert!(entry.delete(&parent).is_err());
        assert_eq!(fs::read(&name)?, b"new");
        Ok(())
    }
}

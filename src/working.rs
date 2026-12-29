//! Git owns the names in the checkout. A private working copy owns the bytes behind each declared link.
use std::collections::BTreeSet;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::config::LayerName;
use crate::files::{self, Content, EscapingLink, Files, Hop};
use crate::git::Repo;
use crate::path::RelPath;
use crate::plan::{Link, Root};
use crate::project::{GitIsWriting, IndexMode};
use crate::session::Session;
use crate::state::Holder;
use crate::{hide, hooks, sparse};

fn metadata(files: &Files, path: &RelPath) -> Result<Option<Metadata>> {
    match files.checked_path(path)?.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Root {
    fn accepts(self, meta: &Metadata) -> bool {
        match self {
            Self::Directory => meta.is_dir(),
            Self::File => meta.is_file(),
        }
    }
}

impl Session {
    /// Git skipped these names on checkout. Move private bytes first, then record exactly
    /// which index entries are missing so an interrupted checkout never adopts project bytes.
    pub fn park_sparse(&mut self) -> Result<()> {
        let claimed: Vec<_> = self.state.sparse.iter().filter(|p| self.tracked.claims(p)).cloned().collect();
        if claimed.is_empty() {
            return Ok(());
        }
        let ready = sparse::active(&self.project.git_dir).and_then(|active| {
            ensure!(active, "this worktree lost its sparse checkout settings");
            sparse::check(&self.git, &self.project)
        });
        for path in claimed {
            let parked = match &ready {
                Ok(()) => self.park(&path),
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            if let Err(error) = parked {
                self.problems.insert(path.to_string(), format!("{error:#}"));
            }
        }
        self.state.store()?;
        if ready.is_ok() { sparse::configure(&self.git, &self.project, &self.state.sparse, true) } else { Ok(()) }
    }

    fn park(&mut self, path: &RelPath) -> Result<()> {
        let collisions: Vec<_> = self.tracked.collisions(path).cloned().collect();
        let incoming: Vec<_> = collisions.iter().filter(|p| self.tracked.skipped.contains(*p)).cloned().collect();
        if self.is_exposed(path) {
            self.files.remove(path)?;
        } else if let Some(meta) = metadata(&self.files, path)? {
            ensure!(meta.is_file(), BLOCKS);
            if !incoming.is_empty() {
                self.take_in(path)?;
                self.files.prune(path);
            } else if let Some(content) = self.files.read(path)? {
                // Explicit path checkouts and index writes can clear skip-worktree.
                // Preserve the visible bytes, then materialize every colliding project name.
                let is_project = collisions.contains(path)
                    && self.project.version(&self.git, path).is_ok_and(
                        |bytes| matches!(&content, Content::File { bytes: current, .. } if *current == bytes),
                    );
                if !is_project {
                    self.keep(path, &content, "ambiguous edit")?;
                }
                self.files.remove(path)?;
            }
        }
        self.state.checkout.extend(if incoming.is_empty() { collisions } else { incoming });
        self.state.sparse.remove(path);
        Ok(())
    }

    /// Scope both index operations to the vacated paths. Reapplying all sparse rules can
    /// affect unrelated staged changes, and checkout-index without --force preserves new work.
    pub fn finish_checkout(&mut self) -> Result<()> {
        if self.state.checkout.is_empty() {
            return Ok(());
        }
        let mut paths = String::new();
        let mut blocked = BTreeSet::new();
        for path in &self.state.checkout {
            let Some(mode) = self.tracked.get(path) else { continue };
            match metadata(&self.files, path)? {
                Some(meta) if meta.is_dir() && !matches!(mode, IndexMode::Other) => {
                    self.problems.insert(path.to_string(), BLOCKS.to_owned());
                    blocked.insert(path.clone());
                }
                Some(_) => {}
                None => {
                    paths.push_str(path.as_str());
                    paths.push('\0');
                }
            }
        }
        if !paths.is_empty() {
            let repo = self.project.repo();
            self.git.run_with(&repo, &["update-index", "--no-skip-worktree", "-z", "--stdin"], paths.as_bytes())?;
            self.git.run_with(&repo, &["checkout-index", "-u", "-z", "--stdin"], paths.as_bytes())?;
        }
        self.state.checkout = blocked;
        self.state.store()
    }

    /// Another tool can own the hooks and the sparse settings, and then only these files wait.
    pub fn check_sparse(&mut self) {
        let sparse: Vec<_> = self.plan.sparse.iter().filter(|path| !self.is_blocked(path)).cloned().collect();
        if sparse.is_empty() {
            return;
        }
        let ready = sparse::check(&self.git, &self.project)
            .and_then(|()| if self.is_dry() { Ok(()) } else { hooks::require_checkout(&self.git, &self.project) });
        if let Err(error) = ready {
            self.faults.extend(sparse.into_iter().map(|path| (path, format!("{error:#}"))));
        }
    }

    pub fn sync_sparse(&mut self) -> Result<bool> {
        if self.is_dry() {
            return Ok(false);
        }
        // Git keeps away from a private file that cannot be shown now, or could not make way for the project's.
        let stays = |path: &&RelPath| self.plan.sparse.contains(*path) || self.tracked.claims(path);
        let usable: BTreeSet<_> = self.plan.sparse.iter().filter(|path| !self.is_blocked(path)).cloned().collect();
        let mut paths = &usable - &self.plan.parked;
        paths.extend(self.state.sparse.iter().filter(stays).cloned());
        let enabled = !paths.is_empty() || !usable.is_empty();
        if let Err(error) = sparse::configure(&self.git, &self.project, &paths, enabled) {
            let concerned = &self.plan.sparse | &self.state.sparse;
            self.problems.extend(concerned.into_iter().map(|path| (path.to_string(), format!("{error:#}"))));
            return Ok(false);
        }
        if self.state.sparse == paths {
            return Ok(false);
        }
        self.state.sparse = paths;
        self.state.store()?;
        Ok(true)
    }

    fn make_private(&mut self) -> Result<()> {
        if self.working.is_none() {
            self.working = Some(Files::open_below(&self.project.own, &self.project.own.join("working"), true)?);
        }
        Ok(())
    }

    fn private(&self) -> Result<&Files> {
        self.working.as_ref().context("no private working files yet, run folay pull")
    }

    /// Whether the link that belongs at the name of a root is there.
    pub(crate) fn is_exposed(&self, root: &RelPath) -> bool {
        self.private().is_ok_and(|work| self.files.shows(root, Link::Symlink, &root.join_to(work.root())))
    }

    /// Read the previous placement even if this branch or a new rule changes its destination.
    /// Editors can replace a file link with an ordinary file. That new file is the next local edit.
    pub fn disk(&self, path: &RelPath) -> &Files {
        if let Some(working) = &self.working
            && let Some((_, kind)) = Root::find(&self.state.roots, path)
            && (kind == Root::Directory
                || !path.join_to(&self.project.root).symlink_metadata().is_ok_and(|m| m.is_file()))
        {
            return working;
        }
        &self.files
    }

    /// The text of a layer's link where it is placed. With `link = "project"` it leads to the path that the project has
    /// for it. A link that stays in its folder keeps its text, and stays right when a part of the folder is copied.
    fn placed_text(&self, path: &RelPath, target: &Path) -> Option<PathBuf> {
        if !self.plan.links_to_project(path) {
            return Some(target.to_owned());
        }
        let (at, (root, _)) = (path.resolved(target)?, self.plan.root(path)?);
        if at == *root || at.is_below(root) {
            return Some(target.to_owned());
        }
        let link = path.join_to(self.disk(path).root());
        files::relative_path(link.parent()?, &at.join_to(&self.project.root))
    }

    /// The same link as a layer has it, relative to its path in the project.
    pub fn layer_text(&self, path: &RelPath, text: &Path) -> PathBuf {
        let from_project = || {
            let (placed, link) = (path.join_to(self.disk(path).root()), path.join_to(&self.project.root));
            let target = files::relative_path(link.parent()?, &files::plain(&placed.parent()?.join(text)))?;
            path.resolved(&target).map(|_| target)
        };
        let is_moved = self.plan.links_to_project(path);
        is_moved.then(from_project).flatten().unwrap_or_else(|| text.to_owned())
    }

    /// What is written for a layer's content. Without links a text file says where one leads, as with git.
    pub fn as_placed(&self, path: &RelPath, content: Content) -> Result<Content> {
        let Content::Link(target) = &content else { return Ok(content) };
        if !self.can_link() {
            return Ok(Content::text(&target.to_string_lossy()));
        }
        let text = self.placed_text(path, target);
        Ok(Content::Link(text.ok_or(EscapingLink("symlink leads outside the project or into .git"))?))
    }

    pub fn link_stays_inside(&self, path: &RelPath, target: &Path) -> bool {
        self.safe_link(path, target, &|_| Hop::Disk)
    }

    /// Whether a layer's link stays in the project. In a private folder without `link = "project"` it has to stay in
    /// that folder, since it would lead somewhere else from there. `hop` knows about files that are not placed yet.
    pub fn safe_link(&self, path: &RelPath, target: &Path, hop: &dyn Fn(&RelPath) -> Hop) -> bool {
        let hop = |rel: &RelPath| {
            if self.plan.roots.contains_key(rel) || self.state.roots.contains_key(rel) {
                return Hop::File;
            }
            match hop(rel) {
                // A managed link to a regular file can still be there while the file becomes a copy.
                Hop::Disk
                    if self.layer_symlink(rel)
                        && self.state.placed.get(rel).and_then(|p| p.link.as_ref()).is_some_and(|(_, file)| {
                            self.project.root.join(file).symlink_metadata().is_ok_and(|meta| meta.is_file())
                        }) =>
                {
                    Hop::File
                }
                Hop::Disk => std::fs::read_link(rel.join_to(self.disk(rel).root()))
                    .map_or(Hop::File, |text| Hop::Link(self.layer_text(rel, &text))),
                known => known,
            }
        };
        let project = &self.project.root;
        match self.plan.root(path) {
            Some((_, Root::File)) => false,
            Some((root, Root::Directory)) if !self.plan.links_to_project(path) => {
                let inside = path.as_str().strip_prefix(root.as_str()).and_then(|rest| rest.strip_prefix('/'));
                let hop = |rel: &RelPath| RelPath::parse(&format!("{root}/{rel}")).map_or(Hop::File, |rel| hop(&rel));
                inside
                    .and_then(|path| RelPath::parse(path).ok())
                    .is_some_and(|path| files::resolves_inside_with(project, &path, target, &hop))
            }
            _ => files::resolves_inside_with(project, path, target, &hop),
        }
    }

    /// Brings the roots together with what is at their names in the project: files that a program saved over a link, or
    /// a folder that git left or that somebody made again. A root for which that fails waits, and is left alone.
    pub fn join_roots(&mut self) -> Result<()> {
        let before = std::mem::take(&mut self.faults);
        for (root, kind) in &self.state.roots.clone() {
            if !self.plan.parked_path(root)
                && let Err(error) = self.rejoin(root, *kind)
            {
                ensure!(!error.is::<GitIsWriting>(), error);
                self.faults.insert(root.clone(), format!("{error:#}"));
            }
        }
        for (root, kind) in &self.plan.roots {
            if !self.plan.parked_path(root)
                && !self.plan.faults.contains_key(root)
                && self.state.roots.get(root) != Some(kind)
                && let Err(error) = self.check_root(root, *kind)
            {
                self.faults.insert(root.clone(), format!("{error:#}"));
            }
        }
        // Edits at the name of a new root with a fault were not saved, and it cannot take them over in this run.
        for (root, reason) in before {
            if self.plan.roots.contains_key(&root)
                && !self.state.roots.contains_key(&root)
                && !matches!(metadata(&self.files, &root), Ok(None))
            {
                self.faults.entry(root).or_insert(reason);
            }
        }
        Ok(())
    }

    fn rejoin(&mut self, root: &RelPath, kind: Root) -> Result<()> {
        if !self.is_dry() {
            self.make_private()?;
        }
        let Some(meta) = metadata(&self.files, root)?.filter(|_| !self.is_exposed(root)) else { return Ok(()) };
        ensure!(kind.accepts(&meta), IN_THE_WAY);
        if !self.is_dry() {
            self.take_over(root)?;
            self.expose(root)?;
        }
        Ok(())
    }

    /// Whether a new root can take over what is there.
    fn check_root(&self, root: &RelPath, kind: Root) -> Result<()> {
        let disk = self.disk(root);
        if let Some(meta) = metadata(disk, root)? {
            ensure!(kind.accepts(&meta) || kind == Root::File && self.layer_symlink(root), IN_THE_WAY);
            if kind == Root::Directory {
                for path in disk.collect(Some(root))?.0 {
                    if !self.state.roots.contains_key(&path)
                        && !self.layer_symlink(&path)
                        && let Some(Content::Link(target)) = disk.read(&path)?
                    {
                        ensure!(self.link_stays_inside(&path, &target), "the link {path} leaves the folder");
                    }
                }
            }
        }
        if let Some(work) = &self.working
            && Root::find(&self.state.roots, root).is_none()
            && metadata(work, root)?.is_some()
            && !self.state.roots.keys().any(|p| p.is_below(root))
        {
            bail!("there is a private working copy that folay does not know in {}", work.root().display());
        }
        Ok(())
    }

    fn take_over(&mut self, root: &RelPath) -> Result<()> {
        let Some(meta) = metadata(&self.files, root)? else { return Ok(()) };
        if !self.project.is_still(&self.tracked) {
            let inside = if meta.is_dir() { self.files.collect(Some(root))?.0 } else { BTreeSet::from([root.clone()]) };
            for path in inside {
                if let Some(content) = self.files.read(&path)? {
                    self.ensure_own(&path, &content)?;
                }
            }
        }
        self.take_in(root)
    }

    /// Moves what is at a name in the project behind the link, file by file. Both sides may have been edited since they
    /// were separated. The one in the project came last, and a private file that differs is kept aside. A file with a
    /// link of its own is an exception if folay knows its state, since editors save over such a link.
    fn take_in(&mut self, path: &RelPath) -> Result<()> {
        let Some(new) = metadata(&self.files, path)? else { return Ok(()) };
        match metadata(self.private()?, path)? {
            Some(old) if old.is_dir() && new.is_dir() => {
                let entries = self.files.children(path).with_context(|| format!("cannot join both folders {path}"))?;
                for entry in entries {
                    self.take_in(&entry)?;
                }
                return self.files.remove_empty_dir(path);
            }
            Some(old) if old.is_dir() => {
                let content = self.files.read(path)?.context("the file is gone")?;
                self.keep(path, &content, "file at the place of a private folder")?;
                return self.files.remove(path);
            }
            Some(_) => {
                let old = self.private()?.read(path)?.context("the private file is gone")?;
                let is_saved_over = self.state.roots.get(path) == Some(&Root::File)
                    && self.state.placed.get(path).is_some_and(|placed| placed.hash == old.hash());
                if !is_saved_over && (new.is_dir() || self.files.read(path)?.as_ref() != Some(&old)) {
                    self.keep(path, &old, "previous private edit")?;
                }
                if new.is_dir() {
                    self.private()?.remove(path)?;
                }
            }
            None => {}
        }
        if new.is_file() {
            self.files.detach_shared(path)?;
        }
        self.files.move_to(path, self.private()?)
    }

    fn keep(&mut self, path: &RelPath, content: &Content, what: &str) -> Result<()> {
        let kept = self.state.set_aside(&Holder::new(&LayerName::parse("working")?, "working"), path, content)?;
        eprintln!("{path}: {what} kept in {}", self.files.relative(&kept).display());
        Ok(())
    }

    pub fn working_path(&self, path: &RelPath) -> Result<PathBuf> {
        let working = self.private()?;
        let (root, kind) = Root::find(&self.state.roots, path)
            .with_context(|| format!("{path} has no private working path, use backed or directory placement"))?;
        ensure!(root == path || kind == Root::Directory, "{root} is a file");
        ensure!(
            metadata(working, path)?.is_some_and(|m| m.is_file() || m.is_dir()),
            "{path} is not a working file or directory"
        );
        Ok(path.join_to(working.root()))
    }

    /// Git sees a folder link as one file. Folders that leave the plan are listed too, before the first push under a new
    /// rule. Returns the files whose ignore rules git could not check.
    pub fn working_files(
        &mut self,
        files: &mut BTreeSet<RelPath>,
        skipped: &mut BTreeSet<String>,
    ) -> Result<BTreeSet<RelPath>> {
        // What is at the name in the project joins the private folder first.
        files.retain(|path| !matches!(self.plan.root(path), Some((_, Root::Directory))));
        let mut found = BTreeSet::new();
        for (root, kind) in &self.state.roots {
            let is_open = *kind == Root::Directory && !self.plan.parked_path(root) && !self.is_blocked(root);
            let Some(work) = self.working.as_ref().filter(|_| is_open) else { continue };
            if metadata(work, root)?.is_none() {
                continue;
            }
            match work.collect(Some(root)) {
                Ok((mut inside, mut others)) => {
                    found.append(&mut inside);
                    skipped.append(&mut others);
                }
                Err(error) => drop(self.problems.insert(root.to_string(), format!("{error:#}"))),
            }
        }
        found.retain(|path| !self.plan.entries.contains_key(path));
        let new = found.iter().filter(|path| !self.state.placed.contains_key(*path)).cloned().collect();
        let [ignored, unknown] = self.ignored(&new)?;
        files.extend(&(&found - &ignored) - &unknown);
        Ok(unknown)
    }

    /// New files that git would leave alone, by an ignore file of the user, of the folder or of the layer they are for,
    /// and those for which it cannot say.
    fn ignored(&self, files: &BTreeSet<RelPath>) -> Result<[BTreeSet<RelPath>; 2]> {
        let (mut ignored, mut unknown) = (BTreeSet::new(), BTreeSet::new());
        if files.is_empty() {
            return Ok([ignored, unknown]);
        }
        let mut ask = |repo: &Repo, paths: &[&RelPath]| -> Result<()> {
            let [mut some, mut others] = hide::ignored(&self.git, repo, paths)?;
            ignored.append(&mut some);
            unknown.append(&mut others);
            Ok(())
        };
        // A repository without anything in it has only the ignore files of the user and of the working folder.
        let empty = tempfile::tempdir()?;
        self.git.run(&Repo::at(empty.path()), &["init", "-q", "--bare", "--template="])?;
        for layer in self.layers() {
            let is_own = |path: &&RelPath| self.plan.target(path).is_some_and(|name| layer.holder.is_of(name));
            let own: Vec<_> = files.iter().filter(is_own).collect();
            let mut here = Repo { git_dir: Some(empty.path().to_owned()), ..Repo::at(self.private()?.root()) };
            if let Some((repo, Some(folder))) = layer.repository()
                && folder.is_dir()
            {
                // The layer's repository also knows the user's file, and can make exceptions to it.
                here.config.insert("core.excludesFile".to_owned(), String::new());
                ask(&Repo { work_tree: folder, ..repo.clone() }, &own)?;
            }
            ask(&here, &own)?;
        }
        unknown.retain(|path| !ignored.contains(path));
        Ok([ignored, unknown])
    }

    fn layer_symlink(&self, path: &RelPath) -> bool {
        self.state
            .placed
            .get(path)
            .and_then(|p| p.link.as_ref())
            .is_some_and(|(link, target)| *link == Link::Symlink && self.files.shows(path, *link, target))
    }

    /// Returns roots that left the plan to the project. A folder can then split into individual files, or the reverse.
    pub fn retire_roots(&mut self) -> bool {
        let mut changed = false;
        for (root, kind) in self.state.roots.clone() {
            if self.plan.parked_path(&root) || self.plan.roots.get(&root) == Some(&kind) {
                continue;
            }
            if self.is_dry() {
                println!("detach {root}");
                continue;
            }
            match self.retire(&root) {
                Ok(()) => {
                    self.state.roots.remove(&root);
                    changed = true;
                }
                Err(error) => drop(self.problems.insert(root.to_string(), format!("{error:#}"))),
            }
        }
        changed
    }

    fn retire(&self, root: &RelPath) -> Result<()> {
        let work = self.private()?;
        if self.is_exposed(root) {
            self.files.remove(root)?;
        }
        if metadata(work, root)?.is_some() {
            ensure!(metadata(&self.files, root)?.is_none(), IN_THE_WAY);
            work.move_to(root, &self.files)?;
            work.prune(root);
        }
        Ok(())
    }

    /// Takes over what is at the names of new roots.
    pub fn adopt_roots(&mut self) -> Result<bool> {
        let new = |(root, _): &(&RelPath, &Root)| {
            !self.state.roots.contains_key(*root) && !self.plan.parked_path(root) && !self.is_blocked(root)
        };
        let new: Vec<_> = self.plan.roots.iter().filter(new).map(|(root, kind)| (root.clone(), *kind)).collect();
        if new.is_empty() {
            return Ok(false);
        }
        if self.is_dry() {
            for (root, kind) in new {
                println!("link {root} to private working {}", if kind == Root::File { "file" } else { "directory" });
            }
            return Ok(false);
        }
        self.make_private()?;
        // Record ownership before the first rename. A retry can then distinguish a moved file from unrelated bytes.
        for (root, kind) in &new {
            match self.detach_layer_links(root, *kind) {
                Ok(()) => drop(self.state.roots.insert(root.clone(), *kind)),
                Err(error) => drop(self.faults.insert(root.clone(), format!("{error:#}"))),
            }
        }
        self.state.store()?;
        for (root, _) in new {
            if !self.is_blocked(&root)
                && let Err(error) = self.take_over(&root)
            {
                self.faults.insert(root, format!("{error:#}"));
            }
        }
        Ok(true)
    }

    /// A private working copy cannot alias a writable layer, including through an old hardlink.
    fn detach_layer_links(&mut self, root: &RelPath, kind: Root) -> Result<()> {
        let paths = match kind {
            Root::File => BTreeSet::from([root.clone()]),
            Root::Directory if metadata(&self.files, root)?.is_some() => self.files.collect(Some(root))?.0,
            Root::Directory => BTreeSet::new(),
        };
        for path in paths {
            if self.layer_symlink(&path) {
                self.files.remove(&path)?;
            } else if kind == Root::Directory {
                self.files.detach_shared(&path)?;
            }
            if let Some(placed) = self.state.placed.get_mut(&path) {
                placed.link = None;
            }
        }
        Ok(())
    }

    pub fn expose_working(&mut self) {
        for (root, kind) in self.plan.roots.clone() {
            if self.state.roots.get(&root) != Some(&kind) || self.plan.parked_path(&root) || self.is_blocked(&root) {
                continue;
            }
            match self.expose(&root) {
                Ok(true) if !self.quiet => println!("link {root}"),
                Ok(_) => {}
                Err(error) => drop(self.faults.insert(root, format!("{error:#}"))),
            }
        }
    }

    /// Puts the link of a root into the project, unless it is there.
    fn expose(&self, root: &RelPath) -> Result<bool> {
        let work = self.private()?;
        if self.state.roots.get(root) == Some(&Root::Directory) {
            work.make_dir(root)?;
        }
        if metadata(work, root)?.is_none() || self.is_exposed(root) {
            return Ok(false);
        }
        let target = root.join_to(work.root());
        self.files.expose(root, &target).with_context(|| format!("cannot link it to {}", target.display()))?;
        Ok(true)
    }
}

const IN_THE_WAY: &str = "cannot replace an unrelated file or link with a working link";
const BLOCKS: &str = "what is there blocks the project file. Move it aside and run folay pull";

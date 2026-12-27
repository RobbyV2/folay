//! Git owns the names in the checkout. A private working copy owns the bytes behind each declared link.
use std::collections::BTreeSet;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::config::{LayerName, LinkTarget};
use crate::files::{self, Content, Files, Hop};
use crate::path::RelPath;
use crate::plan::{Link, Root};
use crate::project::IndexMode;
use crate::session::Session;
use crate::sparse;
use crate::state::Holder;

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
        if self.state.sparse.is_empty() {
            return Ok(());
        }
        let claimed: Vec<_> = self.state.sparse.iter().filter(|p| self.tracked.claims(p)).cloned().collect();
        if claimed.is_empty() {
            return Ok(());
        }
        ensure!(sparse::active(&self.project.git_dir)?, "this worktree lost its sparse checkout settings");
        sparse::check(&self.git, &self.project)?;
        for path in claimed {
            let collisions: Vec<_> = self.tracked.collisions(&path).cloned().collect();
            let incoming: Vec<_> = collisions.iter().filter(|p| self.tracked.skipped.contains(*p)).cloned().collect();
            if incoming.is_empty() {
                // Explicit path checkouts and index writes can clear skip-worktree.
                // Preserve the visible bytes, then materialize every colliding project name.
                let work = self.working.as_ref().context("private working tree is missing")?;
                if self.files.shows(&path, Link::Symlink, &path.join_to(work.root())) {
                    self.files.remove(&path)?;
                } else if let Some(meta) = metadata(&self.files, &path)? {
                    ensure!(
                        meta.is_file(),
                        "{path}: a directory blocks the project file. Move it aside and run folay pull"
                    );
                    if let Some(content) = self.files.read(&path)? {
                        let is_project = collisions.iter().any(|candidate| candidate == &path)
                            && self.project.version(&self.git, &path).is_ok_and(
                                |bytes| matches!(&content, Content::File { bytes: current, .. } if *current == bytes),
                            );
                        if !is_project {
                            let holder = Holder::new(&LayerName::parse("working")?, "working");
                            let kept = self.state.set_aside(&holder, &path, &content)?;
                            eprintln!("{path}: ambiguous edit kept in {}", self.files.relative(&kept).display());
                        }
                        self.files.remove(&path)?;
                    }
                }
                self.state.checkout.extend(collisions);
                self.state.sparse.remove(&path);
                continue;
            }
            let work = self.working.as_ref().context("private working tree is missing")?;
            if self.files.shows(&path, Link::Symlink, &path.join_to(work.root())) {
                self.files.remove(&path)?;
            } else if let Some(meta) = metadata(&self.files, &path)? {
                ensure!(meta.is_file(), "{path}: expected a private working file");
                self.adopt(&path, Root::File, true)?;
                self.files.prune(&path);
            }
            self.state.checkout.extend(incoming);
            self.state.sparse.remove(&path);
        }
        self.state.store()?;
        sparse::configure(&self.git, &self.project, &self.state.sparse, true)
    }

    /// Scope both index operations to the vacated paths. Reapplying all sparse rules can
    /// affect unrelated staged changes, and checkout-index without --force preserves new work.
    pub fn finish_checkout(&mut self) -> Result<()> {
        if self.state.checkout.is_empty() {
            return Ok(());
        }
        let mut paths = String::new();
        for path in &self.state.checkout {
            let Some(mode) = self.tracked.get(path) else { continue };
            if let Some(meta) = metadata(&self.files, path)? {
                ensure!(
                    !meta.is_dir() || matches!(mode, IndexMode::Other),
                    "{path}: a directory blocks the project file. Move it aside and run folay pull"
                );
            } else {
                paths.push_str(path.as_str());
                paths.push('\0');
            }
        }
        if !paths.is_empty() {
            let repo = self.project.repo();
            self.git.run_with(&repo, &["update-index", "--no-skip-worktree", "-z", "--stdin"], paths.as_bytes())?;
            self.git.run_with(&repo, &["checkout-index", "-u", "-z", "--stdin"], paths.as_bytes())?;
        }
        self.state.checkout.clear();
        self.state.store()
    }

    pub fn sync_sparse(&mut self) -> Result<bool> {
        if self.is_dry() {
            return Ok(false);
        }
        let paths = &self.plan.sparse - &self.plan.parked;
        if !self.plan.sparse.is_empty() && !sparse::active(&self.project.git_dir)? {
            crate::auto::require_checkout(&self.git, &self.project)?;
        }
        sparse::configure(&self.git, &self.project, &paths, !self.plan.sparse.is_empty())?;
        if self.state.sparse == paths {
            return Ok(false);
        }
        self.state.sparse = paths;
        self.state.store()?;
        Ok(true)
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

    /// Resolve a content link in the directory where it will actually live. Links that
    /// cross a working root could change meaning when the directory moves.
    pub fn safe_link(&self, path: &RelPath, target: &Path, hop: &dyn Fn(&RelPath) -> Hop) -> bool {
        let resolve_hop = |rel: &RelPath| match hop(rel) {
            Hop::Link(target) if self.plan.link_target(rel) == Some(LinkTarget::Project) => {
                self.logical_link(rel, &target).map_or(Hop::Disk, Hop::Link)
            }
            other => other,
        };
        if self.plan.link_target(path) == Some(LinkTarget::Project) {
            let target = self.logical_link(path, target).unwrap_or_else(|| target.to_owned());
            return files::resolves_inside_with(&self.project.root, path, &target, &resolve_hop);
        }
        let Some((root, kind)) = self.plan.root(path) else {
            return files::resolves_inside_with(&self.project.root, path, target, &resolve_hop);
        };
        if kind == Root::File {
            return false;
        }
        let Some(child) = path.as_str().strip_prefix(root.as_str()).and_then(|rest| rest.strip_prefix('/')) else {
            return false;
        };
        let Ok(child) = RelPath::parse(child) else { return false };
        let folder = root.join_to(self.disk(path).root());
        files::resolves_inside_with(&folder, &child, target, &|rel| {
            RelPath::parse(&format!("{root}/{rel}")).map_or(Hop::Disk, |p| hop(&p))
        })
    }

    /// An atomic save to a standalone alias leaves a regular file at its name. Put the new
    /// version behind the link before scanning, so even a status followed by checkout is safe.
    pub fn rejoin_files(&mut self) -> Result<()> {
        for (path, kind) in self.state.roots.clone() {
            if self.plan.parked_path(&path) {
                continue;
            }
            let Some(meta) = metadata(&self.files, &path)? else { continue };
            if kind == Root::Directory && meta.is_dir() {
                // A move was interrupted before adoption or after returning the folder to the project.
                let work = self.working.as_ref().context("private working tree is missing")?;
                ensure!(metadata(work, &path)?.is_none(), "{path}: both project and private copies exist");
                self.state.roots.remove(&path);
            } else if !self.is_dry() && kind == Root::File && meta.is_file() {
                self.adopt(&path, kind, true)?;
                let work = self.working.as_ref().context("private working tree is missing")?;
                self.files.expose(&path, &path.join_to(work.root()))?;
            }
        }
        Ok(())
    }

    pub fn working_path(&self, path: &RelPath) -> Result<PathBuf> {
        let working = self.working.as_ref().context("no private working files yet, run folay pull")?;
        let (root, kind) = Root::find(&self.state.roots, path)
            .with_context(|| format!("{path} has no private working path, use backed or directory placement"))?;
        ensure!(root == path || kind == Root::Directory, "{root} is a file");
        ensure!(
            metadata(working, path)?.is_some_and(|m| m.is_file() || m.is_dir()),
            "{path} is not a working file or directory"
        );
        Ok(path.join_to(working.root()))
    }

    /// Git enumerates only the link itself. Scan retiring folders too, before the first push under a new rule.
    pub fn working_files(&self, files: &mut BTreeSet<RelPath>) -> Result<()> {
        let retiring = self.state.roots.iter().filter(|(p, k)| self.plan.roots.get(*p) != Some(*k));
        for (root, kind) in self.plan.roots.iter().chain(retiring) {
            if *kind != Root::Directory || self.plan.parked_path(root) {
                continue;
            }
            let disk = self.disk(root);
            let Some(meta) = metadata(disk, root)? else { continue };
            ensure!(meta.is_dir(), "{root}: directory placement needs an ordinary folder");
            if self.state.roots.contains_key(root) {
                disk.collect(Some(root), files)?;
                continue;
            }
            let mut moving = BTreeSet::new();
            disk.collect(Some(root), &mut moving)?;
            for path in &moving {
                if path.join_to(disk.root()).is_symlink()
                    && !self.state.roots.contains_key(path)
                    && !self.layer_symlink(path)
                    && let Some(Content::Link(target)) = disk.read(path)?
                {
                    ensure!(self.link_stays_inside(path, &target), "{path}: link leaves the working folder");
                }
            }
            files.append(&mut moving);
        }
        Ok(())
    }

    /// Check the whole move before withdrawing any links or committing a new rule.
    pub fn check_working(&self) -> Result<()> {
        for (path, kind) in &self.plan.roots {
            if self.plan.parked_path(path) || self.state.roots.get(path) == Some(kind) {
                continue;
            }
            let disk = self.disk(path);
            if let Some(meta) = metadata(disk, path)? {
                ensure!(
                    kind.accepts(&meta) || *kind == Root::File && self.layer_symlink(path),
                    "{path}: cannot replace an unrelated file or link with a working link"
                );
            }
            if let Some(work) = &self.working
                && Root::find(&self.state.roots, path).is_none()
                && metadata(work, path)?.is_some()
                && !self.state.roots.keys().any(|p| p.is_below(path))
            {
                anyhow::bail!("{path}: unregistered private working copy in {}", work.root().display());
            }
        }
        Ok(())
    }

    fn layer_symlink(&self, path: &RelPath) -> bool {
        self.state
            .placed
            .get(path)
            .and_then(|p| p.link.as_ref())
            .is_some_and(|(link, target)| *link == Link::Symlink && self.files.shows(path, *link, target))
    }

    /// Return retired roots first, allowing a folder to split into individual files or the reverse.
    pub fn arrange_working(&mut self) -> Result<bool> {
        if self.state.roots.is_empty() && self.plan.roots.is_empty() {
            return Ok(false);
        }
        let mut changed = false;
        for (path, kind) in self.state.roots.clone() {
            if self.plan.parked_path(&path) || self.plan.roots.get(&path) == Some(&kind) {
                continue;
            }
            if self.is_dry() {
                println!("detach {path}");
                continue;
            }
            let work = self.working.as_ref().context("private working tree is missing")?;
            let target = path.join_to(work.root());
            if self.files.shows(&path, Link::Symlink, &target) {
                self.files.remove(&path)?;
            }
            if metadata(work, &path)?.is_some() {
                ensure!(metadata(&self.files, &path)?.is_none(), "{path}: both project and private copies exist");
                work.move_to(&path, &self.files)?;
                work.prune(&path);
            }
            self.state.roots.remove(&path);
            changed = true;
        }
        let mut incoming = Vec::new();
        for (path, kind) in &self.plan.roots {
            if self.plan.parked_path(path) {
                continue;
            }
            let current = self.state.roots.contains_key(path);
            if current
                && self
                    .working
                    .as_ref()
                    .is_some_and(|work| self.files.shows(path, Link::Symlink, &path.join_to(work.root())))
            {
                continue;
            }
            if self.is_dry() {
                println!("link {path} to private working {}", if *kind == Root::File { "file" } else { "directory" });
                continue;
            }
            if self.working.is_none() {
                self.working = Some(Files::open_below(&self.project.own, &self.project.own.join("working"), true)?);
            }
            if !current && let Some(work) = &self.working {
                ensure!(metadata(work, path)?.is_none(), "{path}: unregistered private working copy");
            }
            incoming.push((path.clone(), *kind, current));
        }
        // Record ownership before the first rename. A retry can then distinguish a moved file from unrelated bytes.
        for (path, kind, current) in &incoming {
            if !current {
                self.detach_layer_links(path, *kind)?;
                self.state.roots.insert(path.clone(), *kind);
                changed = true;
            }
        }
        if changed {
            self.state.store()?;
        }
        for (path, kind, current) in incoming {
            self.adopt(&path, kind, current)?;
        }
        Ok(changed)
    }

    fn adopt(&mut self, path: &RelPath, kind: Root, current: bool) -> Result<()> {
        let work = self.working.as_ref().context("missing working directory")?;
        let private = metadata(work, path)?;
        if let Some(meta) = &private {
            ensure!(current && kind.accepts(meta), "{path}: unexpected entry in private working tree");
        }
        if let Some(meta) = metadata(&self.files, path)? {
            ensure!(kind.accepts(&meta), "{path}: cannot replace an unrelated file or link with a working link");
            if private.is_some() {
                ensure!(current && kind == Root::File, "{path}: both project and private copies exist");
                // Both names may have been edited since an atomic save separated them.
                if let Some(old) = work.read(path)?
                    && self.state.placed.get(path).is_none_or(|p| p.hash != old.hash())
                    && self.files.read(path)?.as_ref() != Some(&old)
                {
                    let holder = Holder::new(&LayerName::parse("working")?, "working");
                    let kept = self.state.set_aside(&holder, path, &old)?;
                    eprintln!("{path}: previous private edit kept in {}", self.files.relative(&kept).display());
                }
            }
            if kind == Root::File {
                self.files.detach_shared(path)?;
            }
            self.files.move_to(path, work)?;
        } else if kind == Root::Directory {
            work.make_dir(path)?;
        }
        Ok(())
    }

    /// A private working copy cannot alias a writable layer, including through an old hardlink.
    fn detach_layer_links(&mut self, root: &RelPath, kind: Root) -> Result<()> {
        let mut paths = BTreeSet::new();
        if kind == Root::File {
            paths.insert(root.clone());
        } else if metadata(&self.files, root)?.is_some() {
            self.files.collect(Some(root), &mut paths)?;
        }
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

    pub fn expose_working(&self) -> Result<()> {
        let Some(work) = &self.working else { return Ok(()) };
        for (root, kind) in &self.plan.roots {
            if self.plan.parked_path(root) {
                continue;
            }
            let target = root.join_to(work.root());
            if *kind == Root::Directory {
                work.make_dir(root)?;
            } else if !metadata(work, root)?.is_some_and(|m| m.is_file()) {
                continue;
            }
            if !self.files.shows(root, Link::Symlink, &target) {
                self.files
                    .expose(root, &target)
                    .with_context(|| format!("cannot link {root} to {}", target.display()))?;
                if !self.quiet {
                    println!("link {root}");
                }
            }
        }
        Ok(())
    }
}

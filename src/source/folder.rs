use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};

use super::{Edits, Failed, Source};
use crate::files::{Content, EscapingLink, Files, Hash, resolves_inside_dir};
use crate::path::RelPath;
use crate::state::Edited;

/// A plain folder, or the working folder of a git checkout.
pub struct Folder {
    whole: PathBuf,
    root: PathBuf,
    dir: OnceLock<Files>,
}

impl Folder {
    pub fn new(whole: PathBuf, dir: Option<&RelPath>) -> Self {
        let root = dir.map_or_else(|| whole.clone(), |dir| dir.join_to(&whole));
        Self { whole, root, dir: OnceLock::new() }
    }

    fn open_dir(&self, create: bool) -> Result<&Files> {
        if let Some(files) = self.dir.get() {
            return Ok(files);
        }
        let opened = Files::open_below(&self.whole, &self.root, create)
            .with_context(|| format!("cannot open {}", self.root.display()))?;
        Ok(self.dir.get_or_init(|| opened))
    }

    pub fn checked(&self, path: &RelPath, content: Option<Content>) -> Result<Option<Content>> {
        if let Some(Content::Link(target)) = &content
            && !resolves_inside_dir(&self.root, path, target)
        {
            return Err(anyhow::Error::new(EscapingLink("symlink points outside the layer or into .git")));
        }
        Ok(content)
    }

    /// Removals come first, since a file can take the place of a folder. A path that fails holds back no other.
    pub fn put(
        &self,
        edits: &Edits,
        seen: &[Option<Hash>],
        write: impl Fn(&Files, &RelPath, Option<&Content>, Option<&Hash>) -> Result<()>,
    ) -> Result<Failed> {
        let mut failed = Failed::new();
        let (gone, changed): (Vec<_>, Vec<_>) =
            edits.iter().zip(seen).partition(|((_, edited), _)| *edited == Edited::Gone);
        for ((path, edited), seen) in gone.into_iter().chain(changed) {
            let new = match edited {
                Edited::Changed(content) => Some(content),
                Edited::Gone if self.is_there() => None,
                Edited::Gone => continue,
            };
            let files = self.open_dir(new.is_some())?;
            match write(files, path, new, seen.as_ref()) {
                Ok(()) if new.is_none() => files.prune(path),
                Ok(()) => {}
                Err(error) => drop(failed.insert(path.clone(), error)),
            }
        }
        Ok(failed)
    }
}

impl Source for Folder {
    fn prepare(&self, _: Option<&Path>) -> Result<()> {
        ensure!(self.whole.is_dir(), "there is no folder {}", self.whole.display());
        Ok(())
    }

    fn is_there(&self) -> bool {
        self.root.is_dir()
    }

    fn files(&self) -> Result<BTreeSet<RelPath>> {
        if self.is_there() { Ok(self.open_dir(false)?.collect(None)?.0) } else { Ok(BTreeSet::new()) }
    }

    fn read(&self, path: &RelPath) -> Result<Option<Content>> {
        if !self.is_there() {
            return Ok(None);
        }
        self.checked(path, self.open_dir(false)?.file_at(path)?)
    }

    fn take(&self, edits: &Edits, seen: &[Option<Hash>]) -> Result<Failed> {
        self.put(edits, seen, Files::write)
    }

    fn root(&self) -> Option<&Path> {
        Some(&self.root)
    }
}

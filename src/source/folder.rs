use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};

use super::{Edits, Source};
use crate::files::{Content, EscapingLink, Files, resolves_inside_dir};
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
}

impl Source for Folder {
    fn prepare(&self) -> Result<()> {
        ensure!(self.whole.is_dir(), "there is no folder {}", self.whole.display());
        Ok(())
    }

    fn is_there(&self) -> bool {
        self.root.is_dir()
    }

    fn files(&self) -> Result<BTreeSet<RelPath>> {
        let mut files = BTreeSet::new();
        if !self.is_there() {
            return Ok(files);
        }
        let dir = self.open_dir(false)?;
        let mut open = vec![None];
        while let Some(folder) = open.pop() {
            let prefix = folder.as_ref().map_or_else(String::new, |path| format!("{path}/"));
            for entry in dir.entries(folder.as_ref())? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(Ok(path)) = name.to_str().map(|name| RelPath::parse(&format!("{prefix}{name}"))) else {
                    continue;
                };
                let kind = entry.file_type()?;
                if kind.is_symlink() || kind.is_file() {
                    files.insert(path);
                } else if kind.is_dir() {
                    open.push(Some(path));
                }
            }
        }
        Ok(files)
    }

    fn read(&self, path: &RelPath) -> Result<Option<Content>> {
        if !self.is_there() {
            return Ok(None);
        }
        let content = self.open_dir(false)?.read(path)?;
        if let Some(Content::Link(target)) = &content
            && !resolves_inside_dir(&self.root, path, target)
        {
            return Err(anyhow::Error::new(EscapingLink("symlink points outside the layer or into .git")));
        }
        Ok(content)
    }

    fn take(&self, edits: &Edits) -> Result<()> {
        for (path, edited) in edits {
            match edited {
                Edited::Changed(content) => self.open_dir(true)?.write_atomic(path, content)?,
                Edited::Gone if self.is_there() => self.open_dir(false)?.remove(path)?,
                Edited::Gone => {}
            }
        }
        Ok(())
    }

    fn root(&self) -> Option<&Path> {
        Some(&self.root)
    }
}

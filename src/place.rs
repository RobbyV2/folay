use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use anyhow::{Error, Result};

use crate::access::{self, Access};
use crate::files::{Content, Files};
use crate::path::RelPath;
use crate::plan::Link;
use crate::state::{Placed, State};

/// One change to the project folder.
pub enum Action {
    /// Through the file that is there, if there is one.
    Write(Content),
    /// Instead of a link. Writing through a hard link would change the other file too.
    Replace(Content),
    Link(Link, PathBuf),
    Remove,
    /// Removes a provider-managed directory that folay recorded and verified unchanged.
    RemoveDir,
}

/// What to do at a path, if anything, and what is there afterwards. `placed` is `None` for a path folay gives up.
pub struct Step {
    pub path: RelPath,
    pub action: Option<Action>,
    pub placed: Option<Placed>,
    pub access: Access,
    /// True when permissions should be ensured even if file bytes are unchanged.
    pub reapply_access: bool,
    /// True for replaced tracked paths where git may restore the project's version between scan and place.
    pub is_replaced: bool,
}

impl Step {
    pub fn announce(&self) {
        if let Some(action) = &self.action {
            println!("{action} {}", self.path);
        }
    }

    fn carry_out(&self, files: &Files) -> Result<()> {
        match &self.action {
            Some(Action::Write(content)) => files.write(&self.path, content),
            Some(Action::Replace(content)) => {
                files.remove(&self.path)?;
                files.write(&self.path, content)
            }
            Some(Action::Link(link, target)) => files.link(&self.path, *link, target),
            Some(Action::Remove) => files.remove(&self.path),
            Some(Action::RemoveDir) => files.remove_provider_dir(&self.path),
            None => Ok(()),
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Write(_) | Self::Replace(_) => "write",
            Self::Link(..) => "link",
            Self::Remove | Self::RemoveDir => "remove",
        })
    }
}

/// Carries out the steps and returns those that failed. The record says beforehand which files are written, with what
/// was there. If that is interrupted or fails mid-write, `writing: true` stays set so a truncated file is not treated as an edit.
pub fn apply(files: &Files, state: &mut State, steps: Vec<Step>, quiet: bool) -> Result<Vec<(RelPath, Error)>> {
    let mut expected_hashes = BTreeMap::new();
    for step in steps.iter().filter(|step| step.action.is_some()) {
        if let Some(placed) = &step.placed {
            let before = state.placed.get(&step.path);
            if placed.version.is_some()
                && !step.is_replaced
                && let Some(prev) = before
                && !prev.writing
                && prev.link.is_none()
            {
                expected_hashes.insert(step.path.clone(), prev.hash.clone());
            }
            let (hash, link, custom_mode) = before
                .map_or_else(Default::default, |before| (before.hash.clone(), before.link.clone(), before.custom_mode));
            let written = Placed {
                hash,
                link,
                version: placed.version.clone(),
                edits: placed.edits.clone(),
                writing: true,
                custom_mode,
            };
            state.placed.insert(step.path.clone(), written);
        }
    }
    state.store()?;
    let mut failed = Vec::new();
    for step in steps {
        // Re-check hash immediately before overwriting an existing regular file so a concurrent editor save is not lost.
        if matches!(step.action, Some(Action::Write(_)))
            && let Some(expected) = expected_hashes.get(&step.path)
            && !step.path.join_to(files.root()).is_symlink()
        {
            let custom_mode = matches!(step.access, Access::Custom(ref spec) if spec.mode.is_some())
                || state.placed.get(&step.path).is_some_and(|p| p.custom_mode);
            let current = if custom_mode { files.bytes_hash_of(&step.path) } else { files.hash_of(&step.path) };
            let expected_cmp =
                if custom_mode { expected.split_whitespace().next().unwrap_or(expected) } else { expected };
            if let Ok(Some(current)) = current
                && current != expected_cmp
            {
                if let Some(entry) = state.placed.get_mut(&step.path) {
                    entry.writing = false;
                }
                failed.push((
                    step.path,
                    anyhow::anyhow!("file changed on disk while placing; run again to keep your edit"),
                ));
                continue;
            }
        }
        if let Err(error) = step.carry_out(files) {
            // Keep `writing: true` in `state.placed` so a truncated write (e.g. disk full) is never mistaken for an edit.
            failed.push((step.path, error));
            continue;
        }
        let is_link_write = matches!(
            &step.action,
            Some(Action::Write(Content::Link(_)) | Action::Replace(Content::Link(_)) | Action::Link(..))
        );
        if !is_link_write
            && !step.access.is_inherit()
            && step.placed.is_some()
            && (step.action.is_some() || step.reapply_access)
            && let Err(error) = files.checked_path(&step.path).and_then(|path| access::apply(&path, &step.access))
        {
            failed.push((step.path.clone(), error));
        }
        if !quiet {
            step.announce();
        }
        match step.placed {
            Some(placed) => state.placed.insert(step.path, placed),
            None => state.placed.remove(&step.path),
        };
    }
    state.store()?;
    Ok(failed)
}
